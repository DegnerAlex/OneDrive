//! Background sync engine: download, upload, deletions, fs watcher.

use crate::graph::{
    self, field_str, graph_paged, graph_request_item, join_rel, now_ms, DriveRef,
    CANCELLED, GRAPH_BASE,
};
use crate::manifest::{
    self, drive_root_id, local_file_action, manifest_by_item_key,
    manifest_by_local_path, manifest_delete, manifest_delete_subtree,
    manifest_rows_for_view, manifest_upsert_file, mtime_ms_of, open_manifest_db,
    remote_item_changed, LocalFileAction, ManifestRow,
};
use crate::shared_list::{build_shared_list, SharedListCache};
use notify::{RecursiveMode, Watcher};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SyncSettings {
    pub my_files_dir: Option<String>,
    pub shared_with_me_dir: Option<String>,
    pub excluded_ids: Vec<String>,
}

/// Live sync configuration, hot-swappable while the engine runs.
#[derive(Clone, Default)]
pub struct SyncDirsConfig {
    pub my_files_dir: Option<String>,
    pub shared_with_me_dir: Option<String>,
}

#[derive(Default)]
pub struct SyncEngine {
    pub running: Arc<AtomicBool>,
    pub handle: Arc<StdMutex<Option<JoinHandle<()>>>>,
    pub excluded: Arc<StdMutex<Vec<String>>>,
    pub dirs: Arc<StdMutex<SyncDirsConfig>>,
    /// Bumped on settings change / fs events: starts a new pass at once.
    pub epoch: Arc<AtomicU64>,
    /// Access token, refreshed by the frontend without engine restart.
    pub token: Arc<StdMutex<String>>,
    /// Locally deleted paths awaiting remote deletion (tombstones).
    pub tombstones: Arc<StdMutex<HashMap<String, i64>>>,
    pub shared_cache: SharedListCache,
}

impl SyncEngine {
    pub fn shared_cache_clone(&self) -> SharedListCache {
        SharedListCache(self.shared_cache.0.clone())
    }

    pub fn shared_cache_arc(
        &self,
    ) -> Arc<AsyncMutex<Option<crate::shared_list::CachedSharedList>>> {
        self.shared_cache.0.clone()
    }

    pub async fn shared_cache_get_fresh(
        &self,
    ) -> Option<crate::shared_list::CachedSharedList> {
        SharedListCache(self.shared_cache.0.clone())
            .get_fresh()
            .await
    }
}

/// A shared folder entry that can have a local upload counterpart.
pub struct FolderEntry {
    pub name: String,
    pub drive_ref: DriveRef,
    pub root_item_id: String,
    pub local_root: std::path::PathBuf,
}

/// Stream a file to disk. Returns Ok(true) when content was written,
/// Ok(false) when the local copy already matches (skip).
async fn download_file(
    url: &str,
    token: &str,
    dest: &Path,
    expected_size: u64,
    running: &AtomicBool,
) -> Result<bool, String> {
    if expected_size > 0 {
        if let Ok(meta) = tokio::fs::metadata(dest).await {
            if meta.len() == expected_size {
                return Ok(false); // already downloaded
            }
        }
    }
    let resp = crate::graph::http_client()
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download {url} -> {}", resp.status()));
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("create {dest:?} failed: {e}"))?;
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("read failed: {e}"))? {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("write failed: {e}"))?;
    }
    file.flush().await.map_err(|e| format!("flush failed: {e}"))?;
    Ok(true)
}

/// Rename a locally modified copy to `<stem>.<hostname>.<mtime><ext>`.
async fn rename_modified_copy(path: &Path) {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return;
    };
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown-host".into());
    let ts = meta
        .modified()
        .ok()
        .map(|t| chrono::DateTime::<chrono::Local>::from(t))
        .map(|dt| dt.format("%Y-%m-%d_%H-%M-%S").to_string())
        .unwrap_or_else(|| "unknown-date".into());
    let file_name = path
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let stem_len = file_name.len().saturating_sub(ext.len());
    let stem = file_name[..stem_len].to_string();

    let mut counter = 1u32;
    loop {
        let candidate_name = if counter == 1 {
            format!("{stem}.{host}.{ts}{ext}")
        } else {
            format!("{stem}.{host}.{ts}.{counter}{ext}")
        };
        let candidate = path.with_file_name(candidate_name);
        if tokio::fs::metadata(&candidate).await.is_err() {
            let _ = tokio::fs::rename(path, &candidate).await;
            return;
        }
        counter += 1;
    }
}

/// Remove a previously synced item from the local disk. Files the user
/// modified locally or created themselves are NOT deleted — they are
/// renamed to `<name>.<hostname>.<mtime>` so nothing is lost.
async fn delete_synced(
    conn: &StdMutex<rusqlite::Connection>,
    drive_ref: &DriveRef,
    item_id: Option<&str>,
    children_url_override: Option<String>,
    folder: bool,
    target: &Path,
    running: &AtomicBool,
    token: &str,
) -> Result<(), String> {
    if !folder {
        if tokio::fs::metadata(target).await.is_ok() {
            match local_file_action(conn, target) {
                LocalFileAction::Delete => {
                    tokio::fs::remove_file(target)
                        .await
                        .map_err(|e| format!("delete failed: {e}"))?;
                }
                LocalFileAction::Keep => {
                    // Locally modified / user-created — keep under a marked
                    // name and drop the manifest row (the remote-deletion
                    // sweep must not touch the remote item).
                    if let Some(row) = manifest_by_local_path(conn, target) {
                        manifest_delete(conn, &row.item_key);
                    }
                    rename_modified_copy(target).await;
                }
            }
        }
        return Ok(());
    }

    let Some(root_url) =
        children_url_override.or_else(|| item_id.map(|id| drive_ref.children_url(id)))
    else {
        return Ok(());
    };
    if tokio::fs::metadata(target).await.is_err() {
        return Ok(()); // nothing was synced locally
    }
    let mut stack: Vec<(String, std::path::PathBuf)> =
        vec![(root_url, target.to_path_buf())];
    let mut dirs_to_remove: Vec<std::path::PathBuf> = vec![target.to_path_buf()];
    while let Some((url, dir)) = stack.pop() {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let children = graph_paged(&url, token).await.unwrap_or_default();
        for child in children {
            let Some(cid) = field_str(&child, "id").map(str::to_string) else {
                continue;
            };
            let cname = field_str(&child, "name").unwrap_or("unnamed").to_string();
            let cfolder = child.get("folder").is_some();
            let cpath = dir.join(&cname);
            if cfolder {
                stack.push((drive_ref.children_url(&cid), cpath.clone()));
                dirs_to_remove.push(cpath);
            } else if tokio::fs::metadata(&cpath).await.is_ok() {
                match local_file_action(conn, &cpath) {
                    LocalFileAction::Delete => {
                        let _ = tokio::fs::remove_file(&cpath).await;
                    }
                    LocalFileAction::Keep => {
                        if let Some(row) = manifest_by_local_path(conn, &cpath) {
                            manifest_delete(conn, &row.item_key);
                        }
                        rename_modified_copy(&cpath).await;
                    }
                }
            }
        }
    }
    dirs_to_remove.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    for d in dirs_to_remove {
        let _ = tokio::fs::remove_dir(&d).await;
    }
    Ok(())
}

/// Process tombstones recorded by the fs watcher: the user deleted these
/// files locally — remove them from the server when the remote version
/// still matches what we last synced, then clean up the local copy if the
/// download pass resurrected it.
async fn process_tombstones(
    conn: &StdMutex<rusqlite::Connection>,
    tombstones: &Arc<StdMutex<HashMap<String, i64>>>,
    running: &AtomicBool,
    app: &AppHandle,
    token: &str,
) -> Result<(), String> {
    let entries: Vec<(String, i64)> = {
        let mut map = tombstones.lock().unwrap();
        map.drain().collect()
    };
    for (path, _) in entries {
        if !running.load(Ordering::Relaxed) {
            // Re-insert remaining work; entries consumed so far are done.
            return Err(CANCELLED.to_string());
        }
        let Some(row) = manifest_by_local_path(conn, Path::new(&path)) else {
            continue; // user-created or never synced — local deletion only
        };
        let drive_ref = match DriveRef::from_tag(&row.drive_ref) {
            Some(r) => r,
            None => continue,
        };
        let url = drive_ref.item_url(&row.item_id);
        match graph_request_item(&url, token).await {
            Ok(meta) => {
                if remote_item_changed(&row, &meta) {
                    // Remote changed since sync — keep the remote copy.
                } else {
                    let _ = crate::manifest::delete_remote(&crate::graph::http_client(), token, &drive_ref, &row.item_id).await;
                    if row.kind == "folder" {
                        manifest_delete_subtree(conn, &row.local_path);
                    }
                }
            }
            Err(e) if e.contains("404") => {} // already gone remotely
            Err(e) => {
                tombstones.lock().unwrap().insert(path.clone(), now_ms());
                let _ = app.emit(
                    "sync-progress",
                    format!("delete check {} deferred: {e}", row.rel_path),
                );
                continue;
            }
        }
        // Clean up any resurrected local copy (the download pass may have
        // restored it between the delete event and this pass).
        let local = Path::new(&path);
        if tokio::fs::metadata(local).await.is_ok() {
            let _ = tokio::fs::remove_file(local).await;
            let _ = tokio::fs::remove_dir(local).await;
        }
        manifest_delete(conn, &row.item_key);
        let _ = app.emit(
            "sync-progress",
            format!("deleted on server: {}", row.rel_path),
        );
    }
    Ok(())
}

/// Files/folders deleted locally (rows whose local_path is gone) are
/// deleted on the server too — but only when the remote version still
/// matches what we last synced. Throttled per row via `last_checked`.
async fn sweep_remote_deletions(
    conn: &StdMutex<rusqlite::Connection>,
    view: &str,
    last_checked: &mut HashMap<String, i64>,
    running: &AtomicBool,
    app: &AppHandle,
    token: &str,
) -> Result<(), String> {
    let rows = manifest_rows_for_view(conn, view);
    let now = now_ms();
    for row in rows {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        if let Some(checked) = last_checked.get(&row.item_key) {
            if now - checked < 300_000 {
                continue; // checked recently
            }
        }
        last_checked.insert(row.item_key.clone(), now);
        if tokio::fs::metadata(Path::new(&row.local_path))
            .await
            .is_ok()
        {
            continue; // still on disk — nothing to delete
        }
        let drive_ref = match DriveRef::from_tag(&row.drive_ref) {
            Some(r) => r,
            None => continue,
        };
        let url = drive_ref.item_url(&row.item_id);
        let meta = match graph_request_item(&url, token).await {
            Ok(meta) => meta,
            Err(e) if e.contains("404") => {
                manifest_delete(conn, &row.item_key);
                continue; // remote already gone
            }
            Err(e) => {
                let _ = app.emit(
                    "sync-progress",
                    format!("{view}: delete check {} deferred: {e}", row.rel_path),
                );
                continue;
            }
        };

        if remote_item_changed(&row, &meta) {
            let _ = app.emit(
                "sync-progress",
                format!(
                    "{view}: remote copy of {} changed since sync — kept",
                    row.rel_path
                ),
            );
            manifest_delete(conn, &row.item_key);
            continue;
        }
        crate::manifest::delete_remote(&crate::graph::http_client(), token, &drive_ref, &row.item_id)
            .await?;
        if row.kind == "folder" {
            manifest_delete_subtree(conn, &row.local_path);
        }
        manifest_delete(conn, &row.item_key);
        let _ = app.emit(
            "sync-progress",
            format!("{view}: deleted on server: {}", row.rel_path),
        );
    }
    Ok(())
}

/// Iteratively walk a remote folder: download files (unless locally
/// modified — never overwrite user edits), queue subfolders, record the
/// manifest.
#[allow(clippy::too_many_arguments)]
async fn walk_children(
    conn: &StdMutex<rusqlite::Connection>,
    children_url: String,
    drive_ref: &DriveRef,
    rel_prefix: &str,
    target: &Path,
    excluded: &Arc<StdMutex<Vec<String>>>,
    running: &AtomicBool,
    view: &str,
    app: &AppHandle,
    token: &str,
) -> Result<(), String> {
    tokio::fs::create_dir_all(target)
        .await
        .map_err(|e| format!("mkdir {target:?} failed: {e}"))?;

    let mut queue: Vec<(String, std::path::PathBuf, String)> =
        vec![(children_url, target.to_path_buf(), rel_prefix.to_string())];

    while let Some((url, dir, rel_dir)) = queue.pop() {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let children = graph_paged(&url, token).await?;
        for child in children {
            if !running.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_string());
            }
            let Some(id) = field_str(&child, "id").map(str::to_string) else {
                continue;
            };
            let name = field_str(&child, "name").unwrap_or("unnamed").to_string();
            let folder = child.get("folder").is_some();
            let size = child.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let child_target = dir.join(&name);
            let child_rel = join_rel(&rel_dir, &name);

            if excluded.lock().unwrap().contains(&id) {
                let _ = delete_synced(
                    conn, drive_ref, Some(&id), None, folder, &child_target, running, token,
                )
                .await;
                continue;
            }

            if folder {
                tokio::fs::create_dir_all(&child_target)
                    .await
                    .map_err(|e| format!("mkdir {child_target:?} failed: {e}"))?;
                let ctag = field_str(&child, "cTag");
                manifest_upsert_file(
                    conn,
                    &ManifestRow {
                        item_key: id.clone(),
                        view: view.to_string(),
                        rel_path: child_rel.clone(),
                        item_id: id.clone(),
                        drive_ref: drive_ref.tag(),
                        kind: "folder".into(),
                        etag: ctag.map(str::to_string),
                        ctag: ctag.map(str::to_string),
                        size: 0,
                        local_mtime_ms: 0,
                        local_path: child_target.to_string_lossy().to_string(),
                    },
                );
                queue.push((drive_ref.children_url(&id), child_target, child_rel));
            } else {
                // Never overwrite a locally modified file (data safety).
                if let Some(row) = manifest_by_item_key(conn, &id) {
                    let local_state = tokio::fs::metadata(&child_target).await.ok();
                    let unmodified = local_state.as_ref().map_or(false, |meta| {
                        row.size == meta.len() as i64
                            && mtime_ms_of(meta) == Some(row.local_mtime_ms)
                    });
                    if local_state.is_none() {
                        // Row exists but the file is gone — user deleted it
                        // locally; the deletion sweep will handle the remote.
                        continue;
                    }
                    if !unmodified {
                        let _ = app.emit(
                            "sync-progress",
                            format!("{view}: local {name} modified — download skipped"),
                        );
                        continue;
                    }
                }
                let content_url = drive_ref.content_url(&id);
                match download_file(&content_url, token, &child_target, size, running).await {
                    Ok(_) => {
                        manifest_upsert_file(
                            conn,
                            &ManifestRow {
                                item_key: id.clone(),
                                view: view.to_string(),
                                rel_path: child_rel.clone(),
                                item_id: id.clone(),
                                drive_ref: drive_ref.tag(),
                                kind: "file".into(),
                                etag: field_str(&child, "eTag").map(str::to_string),
                                ctag: field_str(&child, "cTag").map(str::to_string),
                                size: size as i64,
                                local_mtime_ms: 0,
                                local_path: child_target.to_string_lossy().to_string(),
                            },
                        );
                        let _ = app.emit(
                            "sync-progress",
                            format!("{view}: {}", child_target.display()),
                        );
                    }
                    Err(e) if e == CANCELLED => return Err(e),
                    Err(e) => {
                        let _ = app.emit(
                            "sync-progress",
                            format!("{view}: FAILED {name}: {e}"),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Download pass for one view. Returns folder entries for the upload pass.
async fn sync_view(
    conn: &StdMutex<rusqlite::Connection>,
    view: &str,
    dir: &str,
    excluded: &Arc<StdMutex<Vec<String>>>,
    shared_cache: &SharedListCache,
    running: &AtomicBool,
    app: &AppHandle,
    token: &str,
) -> Result<Vec<FolderEntry>, String> {
    if view == "my-files" {
        walk_children(
            conn,
            format!("{GRAPH_BASE}/me/drive/root/children"),
            &DriveRef::Me,
            "",
            Path::new(dir),
            excluded,
            running,
            view,
            app,
            token,
        )
        .await?;
        return Ok(vec![]);
    }

    // shared-with-me: merged list (cache-aware) + walk each entry.
    let list = build_shared_list(token, shared_cache).await?;
    let mut folder_entries: Vec<FolderEntry> = Vec::new();
    for item in list {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let name = field_str(&item, "name").unwrap_or("unnamed").to_string();
        let target = Path::new(dir).join(&name);
        let key = crate::shared_list::dedupe_key(&item);

        if excluded.lock().unwrap().contains(&key) {
            if let Some(remote) = item.get("remoteItem") {
                let drive_id = remote
                    .pointer("/parentReference/driveId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let item_id = field_str(remote, "id").unwrap_or_default().to_string();
                let drive_ref = DriveRef::Drive(drive_id);
                let folder = remote.get("folder").is_some();
                let _ = delete_synced(
                    conn, &drive_ref, Some(&item_id), None, folder, &target, running, token,
                )
                .await;
            } else if let Some(rp) = item.get("remotePath") {
                let user = field_str(rp, "user").unwrap_or_default().to_string();
                let path = field_str(rp, "path").unwrap_or_default();
                let children_url =
                    format!("{GRAPH_BASE}/users/{user}/drive/root:/{path}:/children");
                let _ = delete_synced(
                    conn,
                    &DriveRef::User(user),
                    None,
                    Some(children_url),
                    true,
                    &target,
                    running,
                    token,
                )
                .await;
            }
            continue;
        }

        if let Some(remote) = item.get("remoteItem") {
            let drive_id = remote
                .pointer("/parentReference/driveId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let item_id = field_str(remote, "id").unwrap_or_default().to_string();
            let drive_ref = DriveRef::Drive(drive_id);
            if remote.get("folder").is_some() {
                walk_children(
                    conn,
                    drive_ref.children_url(&item_id),
                    &drive_ref,
                    &name,
                    &target,
                    excluded,
                    running,
                    view,
                    app,
                    token,
                )
                .await?;
                folder_entries.push(FolderEntry {
                    name: name.clone(),
                    drive_ref: drive_ref.clone(),
                    root_item_id: item_id.clone(),
                    local_root: target.to_path_buf(),
                });
                record_shared_folder_row(conn, view, &name, &item_id, &drive_ref, &target, token).await;
            } else {
                // Never overwrite a locally modified top-level file.
                if let Some(row) = manifest_by_item_key(conn, &key) {
                    let local_state = tokio::fs::metadata(&target).await.ok();
                    let unmodified = local_state.as_ref().map_or(false, |meta| {
                        row.size == meta.len() as i64
                            && mtime_ms_of(meta) == Some(row.local_mtime_ms)
                    });
                    if local_state.is_none() || !unmodified {
                        continue;
                    }
                }
                let size = remote
                    .get("size")
                    .and_then(|v| v.as_u64())
                    .or_else(|| item.get("size").and_then(|v| v.as_u64()))
                    .unwrap_or(0);
                let content_url = drive_ref.content_url(&item_id);
                match download_file(&content_url, token, &target, size, running).await {
                    Ok(_) => {
                        manifest_upsert_file(
                            conn,
                            &ManifestRow {
                                item_key: key.clone(),
                                view: view.to_string(),
                                rel_path: name.clone(),
                                item_id: item_id.clone(),
                                drive_ref: drive_ref.tag(),
                                kind: "file".into(),
                                etag: field_str(&item, "eTag").map(str::to_string),
                                ctag: field_str(&item, "cTag").map(str::to_string),
                                size: size as i64,
                                local_mtime_ms: 0,
                                local_path: target.to_string_lossy().to_string(),
                            },
                        );
                        let _ =
                            app.emit("sync-progress", format!("{view}: {}", target.display()));
                    }
                    Err(e) if e != CANCELLED => {
                        let _ = app.emit(
                            "sync-progress",
                            format!("{view}: FAILED {name}: {e}"),
                        );
                    }
                    Err(e) => return Err(e),
                }
            }
        } else if let Some(rp) = item.get("remotePath") {
            let user = field_str(rp, "user").unwrap_or_default().to_string();
            let path = field_str(rp, "path").unwrap_or_default();
            let drive_ref = DriveRef::User(user.clone());
            walk_children(
                conn,
                format!("{GRAPH_BASE}/users/{user}/drive/root:/{path}:/children"),
                &drive_ref,
                &name,
                &target,
                excluded,
                running,
                view,
                app,
                token,
            )
            .await?;
            // Root id + folder row for the upload/deletion passes.
            let root_id = drive_root_id(token, &drive_ref).await?;
            folder_entries.push(FolderEntry {
                name: name.clone(),
                drive_ref: drive_ref.clone(),
                root_item_id: root_id.clone(),
                local_root: target.to_path_buf(),
            });
            record_shared_folder_row(conn, view, &name, &root_id, &drive_ref, &target, token)
                .await;
        } else if field_str(&item, "webUrl").is_some() {
            let _ = app.emit(
                "sync-progress",
                format!("{view}: no Graph URL for {name} — skipped"),
            );
        }
    }
    Ok(folder_entries)
}

/// Folder row (cTag verified) so the deletion sweep can check it.
async fn record_shared_folder_row(
    conn: &StdMutex<rusqlite::Connection>,
    view: &str,
    name: &str,
    item_id: &str,
    drive_ref: &DriveRef,
    target: &Path,
    token: &str,
) {
    let meta = graph_request_item(&drive_ref.item_url(item_id), token)
        .await
        .unwrap_or_default();
    manifest_upsert_file(
        conn,
        &ManifestRow {
            item_key: format!("dir:{name}"),
            view: view.to_string(),
            rel_path: name.to_string(),
            item_id: item_id.to_string(),
            drive_ref: drive_ref.tag(),
            kind: "folder".into(),
            etag: field_str(&meta, "cTag").map(str::to_string),
            ctag: field_str(&meta, "cTag").map(str::to_string),
            size: 0,
            local_mtime_ms: 0,
            local_path: target.to_string_lossy().to_string(),
        },
    );
}

// ---------------------------------------------------------------------------
// Upload pass — new local files are pushed to OneDrive
// ---------------------------------------------------------------------------

/// Resolves relative directory paths to remote folder item ids, creating
/// missing folders along the way. Seeds from a known root id.
struct FolderResolver {
    cache: HashMap<String, String>,
    root_item_id: String,
    rel_root: String,
}

impl FolderResolver {
    fn new(root_item_id: String, rel_root: &str) -> Self {
        let mut cache = HashMap::new();
        if !rel_root.is_empty() {
            cache.insert(rel_root.to_string(), root_item_id.clone());
        }
        Self {
            cache,
            root_item_id,
            rel_root: rel_root.to_string(),
        }
    }

    async fn resolve(
        &mut self,
        drive_ref: &DriveRef,
        rel_dir: &str,
        token: &str,
    ) -> Result<String, String> {
        if rel_dir == self.rel_root {
            return Ok(self.root_item_id.clone());
        }
        if let Some(id) = self.cache.get(rel_dir) {
            return Ok(id.clone());
        }
        let segments: Vec<&str> = rel_dir.split('/').collect();
        let mut parent_id = self.root_item_id.clone();
        for i in 0..segments.len() {
            let rel_so_far = segments[..=i].join("/");
            let seg = segments[i];
            parent_id = match self.cache.get(&rel_so_far) {
                Some(id) => id.clone(),
                None => {
                    let url = drive_ref.children_post_url(&parent_id);
                    let children = graph_paged(&url, token).await.unwrap_or_default();
                    let existing = children
                        .iter()
                        .find(|c| field_str(c, "name") == Some(seg))
                        .and_then(|c| field_str(c, "id").map(str::to_string));
                    match existing {
                        Some(id) => id,
                        None => {
                            create_child_folder(drive_ref, &parent_id, seg, token).await?
                        }
                    }
                }
            };
            self.cache.insert(rel_so_far.clone(), parent_id.clone());
        }
        Ok(self.cache.get(rel_dir).cloned().unwrap_or(parent_id))
    }
}

async fn create_child_folder(
    drive_ref: &DriveRef,
    parent_id: &str,
    name: &str,
    token: &str,
) -> Result<String, String> {
    let url = drive_ref.children_post_url(parent_id);
    let resp = crate::graph::http_client()
        .post(&url)
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": name, "folder": {} }))
        .send()
        .await
        .map_err(|e| format!("create folder failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("create folder {name} -> {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    field_str(&body, "id")
        .map(str::to_string)
        .ok_or_else(|| "created folder has no id".into())
}

/// Create an empty placeholder drive item (also obtains the item id for an
/// upload session). Falls back to adopting an existing item on 409.
async fn create_placeholder(
    drive_ref: &DriveRef,
    parent_id: &str,
    name: &str,
    token: &str,
) -> Result<(String, Option<String>, Option<String>), String> {
    let url = drive_ref.children_post_url(parent_id);
    let resp = crate::graph::http_client()
        .post(&url)
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": name, "file": {} }))
        .send()
        .await
        .map_err(|e| format!("create placeholder failed: {e}"))?;
    if resp.status() == reqwest::StatusCode::CONFLICT {
        let children = graph_paged(&url, token).await.unwrap_or_default();
        if let Some(existing) = children
            .iter()
            .find(|c| field_str(c, "name") == Some(name))
        {
            let id = field_str(existing, "id").unwrap_or_default().to_string();
            return Ok((
                id,
                field_str(existing, "eTag").map(str::to_string),
                field_str(existing, "cTag").map(str::to_string),
            ));
        }
        return Err(format!("placeholder {name} -> 409, not found in parent"));
    }
    if !resp.status().is_success() {
        return Err(format!("placeholder {name} -> {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok((
        field_str(&body, "id").unwrap_or_default().to_string(),
        field_str(&body, "eTag").map(str::to_string),
        field_str(&body, "cTag").map(str::to_string),
    ))
}

/// Upload local file content to an existing drive item via an upload
/// session (chunked, 5 MiB). Returns (eTag, cTag) of the final item.
async fn upload_via_session(
    drive_ref: &DriveRef,
    item_id: &str,
    local: &Path,
    size: u64,
    token: &str,
    running: &AtomicBool,
) -> Result<(Option<String>, Option<String>), String> {
    let session_url = drive_ref.create_upload_session_url(item_id);
    let resp = crate::graph::http_client()
        .post(&session_url)
        .bearer_auth(token)
        .json(&serde_json::json!({
            "item": { "@microsoft.graph.conflictBehavior": "replace" }
        }))
        .send()
        .await
        .map_err(|e| format!("upload session failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("upload session -> {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let upload_url = field_str(&body, "uploadUrl")
        .ok_or("upload session has no uploadUrl")?
        .to_string();

    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|e| format!("open {local:?} failed: {e}"))?;
    const CHUNK: usize = 5 * 1024 * 1024;
    let mut offset: u64 = 0;
    loop {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let mut buf = vec![0u8; CHUNK];
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let end = offset + n as u64 - 1;
        let range = format!("bytes {offset}-{end}/{size}");
        let resp = crate::graph::http_client()
            .put(&upload_url)
            .bearer_auth(token)
            .header("Content-Range", range)
            .header("Content-Length", n.to_string())
            .body(buf[..n].to_vec())
            .send()
            .await
            .map_err(|e| format!("chunk upload failed: {e}"))?;
        let status = resp.status();
        if status != reqwest::StatusCode::CREATED
            && status != reqwest::StatusCode::OK
            && status != reqwest::StatusCode::ACCEPTED
        {
            return Err(format!("chunk upload -> {status}"));
        }
        let is_final = offset + n as u64 >= size;
        if is_final {
            let body: Value = resp.json().await.unwrap_or_default();
            return Ok((
                field_str(&body, "eTag").map(str::to_string),
                field_str(&body, "cTag").map(str::to_string),
            ));
        }
        offset += n as u64;
    }
    Ok((None, None))
}

/// Walk the local tree and upload files not present in the manifest.
async fn upload_local_tree(
    conn: &StdMutex<rusqlite::Connection>,
    drive_ref: &DriveRef,
    resolver: &mut FolderResolver,
    local_root: &Path,
    rel_prefix: &str,
    view: &str,
    running: &AtomicBool,
    app: &AppHandle,
    token: &str,
) -> Result<(), String> {
    let mut stack: Vec<(std::path::PathBuf, String)> =
        vec![(local_root.to_path_buf(), rel_prefix.to_string())];
    while let Some((dir, rel_dir)) = stack.pop() {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(e) => e,
            Err(_) => continue,
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| format!("readdir failed: {e}"))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            let child_rel = join_rel(&rel_dir, &name);
            let path = entry.path();
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push((path, child_rel));
            } else if manifest_by_local_path(conn, &path).is_none() {
                // New local file (never synced) — upload it.
                let (parent_rel, file_name) = match child_rel.rsplit_once('/') {
                    Some((d, n)) => (d.to_string(), n.to_string()),
                    None => (String::new(), child_rel.clone()),
                };
                let parent_id = resolver.resolve(drive_ref, &parent_rel, token).await?;
                let size = meta.len();
                let (item_id, etag, ctag) =
                    create_placeholder(drive_ref, &parent_id, &file_name, token).await?;
                let (etag, ctag) = if size > 0 {
                    upload_via_session(drive_ref, &item_id, &path, size, token, running)
                        .await
                        .map_err(|e| {
                            if e == CANCELLED {
                                e
                            } else {
                                format!("upload {file_name}: {e}")
                            }
                        })?
                } else {
                    (etag, ctag)
                };
                manifest_upsert_file(
                    conn,
                    &ManifestRow {
                        item_key: item_id.clone(),
                        view: view.to_string(),
                        rel_path: child_rel.clone(),
                        item_id: item_id.clone(),
                        drive_ref: drive_ref.tag(),
                        kind: "file".into(),
                        etag,
                        ctag,
                        size: size as i64,
                        local_mtime_ms: mtime_ms_of(&meta).unwrap_or(0),
                        local_path: path.to_string_lossy().to_string(),
                    },
                );
                let _ = app.emit(
                    "sync-progress",
                    format!("{view}: uploaded {}", path.display()),
                );
            }
        }
    }
    Ok(())
}

/// One full pass: deletions + downloads + uploads for both views. Errors
/// propagate to the caller (401 handling / UI reporting happen there).
#[allow(clippy::too_many_arguments)]
pub async fn run_pass(
    token: &str,
    conn: &Arc<StdMutex<rusqlite::Connection>>,
    dirs_snapshot: &SyncDirsConfig,
    excluded: &Arc<StdMutex<Vec<String>>>,
    tombstones: &Arc<StdMutex<HashMap<String, i64>>>,
    shared_cache: &SharedListCache,
    running: &AtomicBool,
    app: &AppHandle,
    last_checked: &mut HashMap<String, i64>,
) -> Result<(), String> {
        // --- my-files ---
        if let Some(dir) = dirs_snapshot.my_files_dir.clone() {
            // Deletions BEFORE the download pass, otherwise deleted files
            // are restored from the server.
            if let Err(e) =
                process_tombstones(&conn, &tombstones, &running, &app, token).await
            {
                if e == CANCELLED {
                    return Err(CANCELLED.to_string());
                }
                let _ = app.emit("sync-error", format!("my-files deletions: {e}"));
            }
            if let Err(e) = sync_view(
                &conn, "my-files", &dir, &excluded, &shared_cache, &running, &app, token,
            )
            .await
            {
                if e == CANCELLED {
                    return Err(CANCELLED.to_string());
                }
                emit_pass_error(&app, "my-files", &e);
            }
            if !running.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_string());
            }
            match drive_root_id(token, &DriveRef::Me).await {
                Ok(root_id) => {
                    let mut resolver = FolderResolver::new(root_id, "");
                    if let Err(e) = upload_local_tree(
                        &conn,
                        &DriveRef::Me,
                        &mut resolver,
                        Path::new(&dir),
                        "",
                        "my-files",
                        &running,
                        &app,
                        token,
                    )
                    .await
                    {
                        if e == CANCELLED {
                            return Err(CANCELLED.to_string());
                        }
                        emit_pass_error(&app, "my-files upload", &e);
                    }
                }
                Err(e) => emit_pass_error(&app, "my-files upload", &e),
            }
            if let Err(e) =
                sweep_remote_deletions(conn, "my-files", last_checked, running, app, token)
                    .await
            {
                if e == CANCELLED {
                    return Err(CANCELLED.to_string());
                }
                let _ = app.emit("sync-error", format!("my-files deletions: {e}"));
            }
        } else {
            let _ = app.emit(
                "sync-progress",
                "my-files: no sync folder selected — skipped",
            );
        }
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        // --- shared-with-me ---
        if let Some(dir) = dirs_snapshot.shared_with_me_dir.clone() {
            if let Err(e) =
                process_tombstones(&conn, &tombstones, &running, &app, token).await
            {
                if e == CANCELLED {
                    return Err(CANCELLED.to_string());
                }
                let _ = app.emit("sync-error", format!("shared-with-me deletions: {e}"));
            }
            let entries = match sync_view(
                &conn, "shared-with-me", &dir, &excluded, &shared_cache, &running, &app, token,
            )
            .await
            {
                Ok(entries) => entries,
                Err(e) => {
                    if e == CANCELLED {
                        return Err(CANCELLED.to_string());
                    }
                    emit_pass_error(&app, "shared-with-me", &e);
                    Vec::new()
                }
            };
            for entry in entries {
                if !running.load(Ordering::Relaxed) {
                    return Err(CANCELLED.to_string());
                }
                let mut resolver =
                    FolderResolver::new(entry.root_item_id.clone(), &entry.name);
                if let Err(e) = upload_local_tree(
                    &conn,
                    &entry.drive_ref,
                    &mut resolver,
                    &entry.local_root,
                    &entry.name,
                    "shared-with-me",
                    &running,
                    &app,
                    token,
                )
                .await
                {
                    if e == CANCELLED {
                        return Err(CANCELLED.to_string());
                    }
                    emit_pass_error(
                        &app,
                        &format!("shared-with-me upload ({})", entry.name),
                        &e,
                    );
                }
            }
            if let Err(e) = sweep_remote_deletions(
                conn,
                "shared-with-me",
                last_checked,
                running,
                app,
                token,
            )
            .await
            {
                if e == CANCELLED {
                    return Err(CANCELLED.to_string());
                }
                let _ = app.emit("sync-error", format!("shared-with-me deletions: {e}"));
            }
        } else {
            let _ = app.emit(
                "sync-progress",
                "shared-with-me: no sync folder selected — skipped",
            );
        }
        // The pass touched state — tell the UI so open folder listings and
        // local-presence icons can refresh.
        let _ = app.emit("sync-updated", ());
    Ok(())
}


/// One sync pass per view + polling loop, with an fs watcher so newly
/// created local files upload within seconds instead of a poll cycle.
pub async fn run_engine(
    token_slot: Arc<StdMutex<String>>,
    engine_state: (
        Arc<StdMutex<Vec<String>>>,
        Arc<StdMutex<SyncDirsConfig>>,
        Arc<AtomicU64>,
        Arc<StdMutex<HashMap<String, i64>>>,
        Arc<AsyncMutex<Option<crate::shared_list::CachedSharedList>>>,
    ),
    app: AppHandle,
    running: Arc<AtomicBool>,
) {
    let (excluded, dirs, epoch, tombstones, shared_cache_arc) = engine_state;
    let shared_cache = SharedListCache(shared_cache_arc);
    let conn = match open_manifest_db(&app) {
        Ok(c) => Arc::new(StdMutex::new(c)),
        Err(e) => {
            let _ = app.emit("sync-error", format!("manifest db: {e}"));
            return;
        }
    };
    let mut watcher: Option<Box<dyn Watcher + Send>> = None;
    let mut watch_targets: Vec<String> = Vec::new();
    let mut last_checked: HashMap<String, i64> = HashMap::new();
    loop {
        if !running.load(Ordering::Relaxed) {
            return;
        }
        let token = token_slot.lock().unwrap().clone();
        let dirs_snapshot = dirs.lock().unwrap().clone();

        // Recursive fs watcher on the sync dirs: file events (create,
        // write, delete) wake the engine immediately.
        let want_watch: Vec<String> = [
            dirs_snapshot.my_files_dir.clone(),
            dirs_snapshot.shared_with_me_dir.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if want_watch != watch_targets {
            watcher = None; // dropping the old watcher stops it
            watch_targets = want_watch.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            match notify::recommended_watcher(tx) {
                Ok(mut w) => {
                    for dir in &watch_targets {
                        let _ = w.watch(Path::new(dir), RecursiveMode::Recursive);
                    }
                    let wake_epoch = epoch.clone();
                    let wake_running = running.clone();
                    let wake_tomb = tombstones.clone();
                    std::thread::spawn(move || {
                        // Channel closes when the watcher is dropped.
                        for res in rx {
                            if let Ok(event) = res {
                                if matches!(event.kind, notify::EventKind::Remove(_)) {
                                    let mut tombs = wake_tomb.lock().unwrap();
                                    for p in &event.paths {
                                        tombs.insert(
                                            p.to_string_lossy().to_string(),
                                            now_ms(),
                                        );
                                    }
                                }
                                wake_epoch.fetch_add(1, Ordering::Relaxed);
                            }
                            if !wake_running.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                    });
                    watcher = Some(Box::new(w));
                }
                Err(e) => {
                    let _ = app.emit("sync-error", format!("fs watcher: {e}"));
                }
            }
        }

        match run_pass(
            &token,
            &conn,
            &dirs_snapshot,
            &excluded,
            &tombstones,
            &shared_cache,
            &running,
            &app,
            &mut last_checked,
        )
        .await
        {
            Ok(()) => {
                // A clean pass resets the visible error state.
                let _ = app.emit("sync-cleared", ());
                let _ = app.emit("sync-updated", ());
            }
            Err(e) if e == CANCELLED => return,
            Err(e) if e.contains("401") => {
                // Token expired — ask the frontend for a fresh one and
                // retry the pass as soon as it arrives (within ~12s).
                let _ = app.emit("sync-need-token", ());
                let stale = token.clone();
                let mut refreshed = false;
                for _ in 0..12 {
                    if !running.load(Ordering::Relaxed) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if *token_slot.lock().unwrap() != stale {
                        refreshed = true;
                        break;
                    }
                }
                if refreshed {
                    continue; // immediate new pass with the fresh token
                }
                let _ = app.emit(
                    "sync-error",
                    format!("token expired and no refresh arrived: {e}"),
                );
            }
            Err(e) => {
                let _ = app.emit("sync-error", e);
            }
        }

        // Sleep between passes; wake early on settings change / fs events.
        let start_epoch = epoch.load(Ordering::Relaxed);
        for _ in 0..60 {
            if !running.load(Ordering::Relaxed) {
                return;
            }
            if epoch.load(Ordering::Relaxed) != start_epoch {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Uniform error reporting: "401" in the message raises "sync-need-token"
/// so the frontend can refresh the token without restarting the engine.
fn emit_pass_error(app: &AppHandle, scope: &str, error: &str) {
    if error.contains("401") {
        let _ = app.emit("sync-need-token", ());
    }
    let _ = app.emit("sync-error", format!("{scope}: {error}"));
}
