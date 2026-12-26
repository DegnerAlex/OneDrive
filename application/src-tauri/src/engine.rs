//! Background sync engine: download, upload, deletions, fs watcher.
//! All pass functions share a [`SyncContext`] so signatures stay small.

use crate::graph::{
    download_to_file, field_str, graph_paged, graph_request_item, join_rel,
    now_ms, DriveRef, CANCELLED, GRAPH_BASE,
};
use crate::manifest::{
    self, drive_root_id, manifest_by_item_key, manifest_by_local_path, manifest_delete,
    manifest_delete_subtree, manifest_rows_for_view, manifest_upsert_file,
    mtime_ms_of, open_manifest_db, remote_item_changed, LocalFileState, ManifestRow,
};
use crate::shared_list::{build_shared_list, SharedListCache};
use log::{debug, info};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use notify::{RecursiveMode, Watcher};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncReadExt;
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

/// Shared per-pass state threaded through every engine function.
pub struct SyncContext<'a> {
    pub token: &'a str,
    pub conn: &'a Arc<StdMutex<rusqlite::Connection>>,
    pub dirs: &'a SyncDirsConfig,
    pub excluded: &'a Arc<StdMutex<Vec<String>>>,
    pub tombstones: &'a Arc<StdMutex<HashMap<String, i64>>>,
    pub shared_cache: &'a SharedListCache,
    pub running: &'a Arc<AtomicBool>,
    pub app: &'a AppHandle,
    pub last_checked: &'a mut HashMap<String, i64>,
    /// Files downloaded during the current pass (drives progress events).
    /// Shared with download tasks, so they can count in parallel.
    pub progress: &'a Arc<AtomicU64>,
}

impl SyncContext<'_> {
    fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn cancelled(&self) -> bool {
        !self.running()
    }

    /// Uniform error reporting: "401" raises "sync-need-token" so the
    /// frontend can refresh the token without restarting the engine.
    fn report(&self, scope: &str, error: &str) {
        if error.contains("401") {
            let _ = self.app.emit("sync-need-token", ());
        }
        let _ = self.app.emit("sync-error", format!("{scope}: {error}"));
    }
}


/// Rename a locally modified copy to `<stem>.<hostname>.<mtime><ext>`.
/// True for a `YYYY-MM-DD_HH-MM-SS` timestamp segment used by the
/// engine's modified-copy names.
fn is_ts_segment(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 19
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'_'
        || b[13] != b'-'
        || b[16] != b'-'
    {
        return false;
    }
    s.chars().enumerate().all(|(i, c)| {
        matches!(i, 4 | 7 | 10 | 13 | 16) || c.is_ascii_digit()
    })
}

/// Recover the original file name from an engine-produced modified-copy
/// name: `<stem>.<host>.<ts>[.<host>.<ts>...].<ext>` -> `<stem>.<ext>`.
fn strip_copy_suffixes(file_name: &str) -> String {
    let mut segs: Vec<&str> = file_name.split('.').collect();
    if segs.len() < 2 {
        return file_name.to_string();
    }
    let ext = segs.pop().unwrap_or("");
    loop {
        // Drop trailing `(<host>, <ts>)` pairs.
        if segs.len() >= 2 && is_ts_segment(segs[segs.len() - 1]) {
            segs.pop();
            segs.pop();
        } else {
            break;
        }
    }
    if segs.is_empty() {
        file_name.to_string()
    } else {
        format!("{}.{}", segs.join("."), ext)
    }
}

/// True for the local "modified copy" names the engine itself creates
/// when it keeps user-edited files instead of overwriting/deleting them
/// (`<stem>.<hostname>.YYYY-MM-DD_HH-MM-SS[.N].<ext>`). These must never
/// be uploaded back to the server — they are local-only backups.
fn is_modified_copy(file_name: &str) -> bool {
    file_name.split('.').any(is_ts_segment)
}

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

/// Exclusion handling for a single synced file: drop its manifest row and
/// remove the local copy — or, when the user modified or created the file,
/// keep it under a marked `<name>.<hostname>.<mtime>` name instead.
///
/// The server is never touched here, by design: deleting the manifest row
/// is exactly what shields the remote item from the remote-deletion sweep
/// (`sweep_remote_deletions` only acts on manifest rows) and from
/// fs-watcher tombstones (they resolve via the manifest to "never synced").
async fn remove_unchecked_file(
    conn: &Arc<StdMutex<rusqlite::Connection>>,
    target: &Path,
    item_id: Option<&str>,
    server_size: Option<u64>,
) -> Result<(), String> {
    let meta = match tokio::fs::metadata(target).await {
        Ok(m) => m,
        Err(_) => return Ok(()), // nothing was synced locally
    };
    let name = target
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();

    // Row known -> authoritative verdict.
    match manifest::local_state(conn, target, item_id.unwrap_or("")) {
        LocalFileState::Matches => {
            manifest_delete(conn, item_id.unwrap_or(""));
            return tokio::fs::remove_file(target)
                .await
                .map_err(|e| format!("delete failed: {e}"));
        }
        LocalFileState::Modified => {
            if let Some(row) = manifest_by_local_path(conn, target) {
                manifest_delete(conn, &row.item_key);
            }
            rename_modified_copy(target).await;
            return Ok(());
        }
        LocalFileState::Missing => {}
    }

    // No manifest row (rows were wiped by an earlier pass):
    // - A byte-size match against the server item means this is an
    //   orphaned synced copy or our own modified-copy duplicate — the
    //   server copy remains, so the local one can go.
    // - Otherwise, already-renamed backups stay untouched (no suffix
    //   stacking); genuine user files are renamed once, then left alone.
    if server_size == Some(meta.len()) {
        if let Some(row) = manifest_by_local_path(conn, target) {
            manifest_delete(conn, &row.item_key);
        }
        return tokio::fs::remove_file(target)
            .await
            .map_err(|e| format!("delete failed: {e}"));
    }
    if is_modified_copy(&name) {
        return Ok(()); // keep the existing backup under its current name
    }
    if let Some(row) = manifest_by_local_path(conn, target) {
        manifest_delete(conn, &row.item_key);
    }
    rename_modified_copy(target).await;
    Ok(())
}

/// Remove a previously synced item from the local disk. Files the user
/// modified locally or created themselves are NOT deleted — they are
/// renamed to `<name>.<hostname>.<mtime>` so nothing is lost.
async fn delete_synced(
    ctx: &mut SyncContext<'_>,
    drive_ref: &DriveRef,
    item_id: Option<&str>,
    children_url_override: Option<String>,
    folder: bool,
    target: &Path,
) -> Result<(), String> {
    if !folder {
        remove_unchecked_file(ctx.conn, target, item_id, None).await?;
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
    // Server children by name (exact and stripped-of-copy-suffixes) so
    // row-less local files can be identified as synced-copy orphans.
    let mut server_sizes: std::collections::HashMap<String, u64> =
        std::collections::HashMap::new();
    let mut stack: Vec<(String, std::path::PathBuf)> =
        vec![(root_url, target.to_path_buf())];
    let mut dirs_to_remove: Vec<std::path::PathBuf> = vec![target.to_path_buf()];
    while let Some((url, dir)) = stack.pop() {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        let children = graph_paged(&url, ctx.token).await.unwrap_or_default();
        for child in children {
            let Some(cid) = field_str(&child, "id").map(str::to_string) else {
                continue;
            };
            let cname = field_str(&child, "name").unwrap_or("unnamed").to_string();
            let cfolder = child.get("folder").is_some();
            let csize = child.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let cpath = dir.join(&cname);
            if cfolder {
                stack.push((drive_ref.children_url(&cid), cpath.clone()));
                dirs_to_remove.push(cpath);
            } else {
                server_sizes.insert(cname.clone(), csize);
                let stripped = strip_copy_suffixes(&cname);
                server_sizes.entry(stripped).or_insert(csize);
                let _ =
                    remove_unchecked_file(ctx.conn, &cpath, Some(&cid), Some(csize))
                        .await;
            }
        }
    }
    // Drop manifest rows for the whole subtree AFTER the file loop (the
    // loop needs them to tell "synced" from "user-modified") but BEFORE
    // removing dirs: the fs watcher records every Remove event as a
    // tombstone, and leftover rows would make the next pass treat those
    // events as user deletions and wipe the items on the server too.
    manifest_delete_subtree(ctx.conn, &target.to_string_lossy());
    dirs_to_remove.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    for d in dirs_to_remove {
        let _ = tokio::fs::remove_dir(&d).await;
    }
    Ok(())
}

/// Process tombstones recorded by the fs watcher: the user deleted these
/// files locally — remove them from the server when the remote version
/// still matches what we last synced, then clean up any local copy the
/// download pass resurrected.
async fn process_tombstones(ctx: &mut SyncContext<'_>) -> Result<(), String> {
    let entries: Vec<(String, i64)> = {
        let mut map = ctx.tombstones.lock().unwrap_or_else(|p| p.into_inner());
        map.drain().collect()
    };
    info!("tombstones: {} entries queued", entries.len());
    for (path, _) in entries {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        let Some(row) = manifest_by_local_path(ctx.conn, Path::new(&path)) else {
            continue; // user-created or never synced — local deletion only
        };
        let drive_ref = match DriveRef::from_tag(&row.drive_ref) {
            Some(r) => r,
            None => continue,
        };
        let url = drive_ref.item_url(&row.item_id);
        match graph_request_item(&url, ctx.token).await {
            Ok(meta) => {
                if remote_item_changed(&row, &meta) {
                    info!("tombstone: remote copy changed — kept: {}", row.rel_path);
                    // Remote changed since sync — keep the remote copy.
                    manifest_delete(ctx.conn, &row.item_key);
                } else {
                    crate::manifest::delete_remote(
                        crate::graph::http_client(),
                        ctx.token,
                        &drive_ref,
                        &row.item_id,
                    )
                    .await?;
                    info!("tombstone: deleted on server: {}", row.rel_path);
                    if row.kind == "folder" {
                        manifest_delete_subtree(ctx.conn, &row.local_path);
                    }
                }
            }
            Err(e) if e.contains("404") => {} // already gone remotely
            Err(e) => {
                ctx.tombstones.lock().unwrap_or_else(|p| p.into_inner()).insert(path.clone(), now_ms());
                let _ = ctx.app.emit(
                    "sync-progress",
                    format!("delete check {} deferred: {e}", row.rel_path),
                );
                continue;
            }
        }
        // Clean up any resurrected local copy.
        let local = Path::new(&path);
        let _ = tokio::fs::remove_file(local).await;
        let _ = tokio::fs::remove_dir(local).await;
        manifest_delete(ctx.conn, &row.item_key);
        let _ = ctx
            .app
            .emit("sync-progress", format!("deleted on server: {}", row.rel_path));
    }
    Ok(())
}

/// Files/folders deleted locally are deleted on the server too — but only
/// when the remote version still matches what we last synced (eTag/cTag).
/// Throttled per row via the shared `last_checked` map.
async fn sweep_remote_deletions(ctx: &mut SyncContext<'_>, view: &str) -> Result<(), String> {
    let rows = manifest_rows_for_view(ctx.conn, view);
    let now = now_ms();
    info!("sweep {view}: {} rows", rows.len());
    for row in rows {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        if let Some(checked) = ctx.last_checked.get(&row.item_key) {
            if now - checked < 300_000 {
                continue; // checked recently
            }
        }
        ctx.last_checked.insert(row.item_key.clone(), now);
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
        let meta = match graph_request_item(&url, ctx.token).await {
            Ok(meta) => meta,
            Err(e) if e.contains("404") => {
                manifest_delete(ctx.conn, &row.item_key);
                continue; // remote already gone
            }
            Err(e) => {
                let _ = ctx.app.emit(
                    "sync-progress",
                    format!("{view}: delete check {} deferred: {e}", row.rel_path),
                );
                continue;
            }
        };

        if remote_item_changed(&row, &meta) {
            let _ = ctx.app.emit(
                "sync-progress",
                format!(
                    "{view}: remote copy of {} changed since sync — kept",
                    row.rel_path
                ),
            );
            manifest_delete(ctx.conn, &row.item_key);
            continue;
        }
        crate::manifest::delete_remote(
            crate::graph::http_client(),
            ctx.token,
            &drive_ref,
            &row.item_id,
        )
        .await?;
        if row.kind == "folder" {
            manifest_delete_subtree(ctx.conn, &row.local_path);
        }
        manifest_delete(ctx.conn, &row.item_key);
        let _ = ctx
            .app
            .emit("sync-progress", format!("{view}: deleted on server: {}", row.rel_path));
    }
    Ok(())
}

/// Iteratively walk a remote folder: download files (never overwriting
/// locally modified ones), queue subfolders, record the manifest.
async fn walk_children(
    ctx: &mut SyncContext<'_>,
    children_url: String,
    drive_ref: &DriveRef,
    rel_prefix: &str,
    target: &Path,
    view: &str,
) -> Result<(), String> {
    tokio::fs::create_dir_all(target)
        .await
        .map_err(|e| format!("mkdir {target:?} failed: {e}"))?;

    let mut queue: Vec<(String, std::path::PathBuf, String)> =
        vec![(children_url, target.to_path_buf(), rel_prefix.to_string())];
    let mut batch: Vec<DownloadJob> = Vec::new();

    while let Some((url, dir, rel_dir)) = queue.pop() {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        let children = graph_paged(&url, ctx.token).await?;
        for child in children {
            if ctx.cancelled() {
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

            if ctx.excluded.lock().unwrap_or_else(|p| p.into_inner()).contains(&id) {
                let _ = delete_synced(
                    ctx, drive_ref, Some(&id), None, folder, &child_target,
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
                    ctx.conn,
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
                // For untouched local copies, also check whether the SERVER
                // version changed (edited on the web or by a colleague):
                // refresh it, but overwrite in place (no local delete — the
                // fs watcher would mistake that for a user deletion).
                let mut force = false;
                match manifest::local_state(ctx.conn, &child_target, &id) {
                    LocalFileState::Matches => {
                        let changed = match manifest_by_item_key(ctx.conn, &id) {
                            Some(row) => remote_item_changed(&row, &child),
                            None => true,
                        };
                        if !changed {
                            continue; // already up to date
                        }
                        force = true;
                        let _ = ctx.app.emit(
                            "sync-progress",
                            format!("{view}: server copy changed — re-downloading {name}"),
                        );
                    }
                    LocalFileState::Modified => {
                        let _ = ctx.app.emit(
                            "sync-progress",
                            format!("{view}: local {name} modified — download skipped"),
                        );
                        continue;
                    }
                    LocalFileState::Missing => {}
                }
                batch.push(DownloadJob {
                    url: drive_ref.content_url(&id),
                    target: child_target,
                    size,
                    label: child_rel.clone(),
                    force,
                    item_key: id.clone(),
                    item_id: id.clone(),
                    drive_tag: drive_ref.tag(),
                    etag: field_str(&child, "eTag").map(str::to_string),
                    ctag: field_str(&child, "cTag").map(str::to_string),
                });
            }
        }
        // Download this directory's queued files in parallel.
        run_download_batch(ctx, view, std::mem::take(&mut batch)).await?;
    }
    Ok(())
}

/// One queued file download: everything a spawned task needs to fetch
/// the content and record it in the manifest without touching `ctx`.
struct DownloadJob {
    url: String,
    target: std::path::PathBuf,
    size: u64,
    label: String, // for failure messages (file name or relative path)
    /// Overwrite an existing local copy even when the size matches
    /// (used when the SERVER version changed; avoids a delete+recreate
    /// that the fs watcher would mistake for a user deletion).
    force: bool,
    item_key: String,
    item_id: String,
    drive_tag: String,
    etag: Option<String>,
    ctag: Option<String>,
}

/// How many files are downloaded concurrently during a pass.
const DOWNLOAD_CONCURRENCY: usize = 4;

/// Download a batch of files with bounded parallelism. Each finished
/// file is recorded in the manifest immediately (with its real mtime).
/// Returns failure messages; contains CANCELLED when the user stopped
/// the engine mid-download.
async fn run_download_batch(
    ctx: &mut SyncContext<'_>,
    view: &str,
    jobs: Vec<DownloadJob>,
) -> Result<(), String> {
    if jobs.is_empty() {
        return Ok(());
    }
    info!("download batch: {} files, {} parallel", jobs.len(), DOWNLOAD_CONCURRENCY);
    let sem = Arc::new(tokio::sync::Semaphore::new(DOWNLOAD_CONCURRENCY));
    let conn = ctx.conn.clone();
    let running = ctx.running.clone();
    let progress = ctx.progress.clone();
    let token = ctx.token.to_string();
    let app = ctx.app.clone();
    let view = view.to_string();

    let mut handles = Vec::with_capacity(jobs.len());
    for job in jobs {
        let permit = sem
            .clone()
            .acquire_owned()
            .await
            .expect("download semaphore is never closed");
        // Each task gets its own clone of the shared state.
        let conn = conn.clone();
        let running = running.clone();
        let progress = progress.clone();
        let token = token.clone();
        let app = app.clone();
        let view = view.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let _ = app.emit(
                "sync-current",
                serde_json::json!({ "dir": "down", "file": job.label }),
            );
            let downloaded = download_to_file(
                &job.url, &token, &job.target, job.size, &running, job.force,
            )
            .await;
            match downloaded {
                Ok(_) => {
                    let mtime = tokio::fs::metadata(&job.target)
                        .await
                        .ok()
                        .and_then(|m| mtime_ms_of(&m))
                        .unwrap_or(0);
                    manifest_upsert_file(
                        &conn,
                        &ManifestRow {
                            item_key: job.item_key.clone(),
                            view: view.clone(),
                            rel_path: job.label.clone(),
                            item_id: job.item_id.clone(),
                            drive_ref: job.drive_tag.clone(),
                            kind: "file".into(),
                            etag: job.etag.clone(),
                            ctag: job.ctag.clone(),
                            size: job.size as i64,
                            local_mtime_ms: mtime,
                            local_path: job.target.to_string_lossy().to_string(),
                        },
                    );
                    let done = progress.fetch_add(1, Ordering::Relaxed) + 1;
                    if done % 25 == 0 {
                        let _ = app.emit(
                            "sync-progress",
                            format!("{view}: {} files downloaded", done),
                        );
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }));
    }

    let mut cancelled = false;
    let mut failures: Vec<String> = Vec::new();
    info!("download batch: all {} tasks joined", handles.len());
    for handle in handles {
        match handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) if e == CANCELLED => cancelled = true,
            Ok(Err(e)) => failures.push(e),
            Err(join_err) => failures.push(format!("download task: {join_err}")),
        }
    }
    if cancelled {
        return Err(CANCELLED.to_string());
    }
    for failure in failures {
        let _ = ctx
            .app
            .emit("sync-progress", format!("{view}: FAILED {}", failure));
    }
    Ok(())
}

/// A shared folder entry that can have a local upload counterpart.
pub struct FolderEntry {
    pub name: String,
    pub drive_ref: DriveRef,
    pub root_item_id: String,
    pub local_root: std::path::PathBuf,
}

/// Download pass for one view. Returns folder entries for the upload pass.
async fn sync_view(
    ctx: &mut SyncContext<'_>,
    view: &str,
    dir: &str,
) -> Result<Vec<FolderEntry>, String> {
    if view == "my-files" {
        walk_children(
            ctx,
            format!("{GRAPH_BASE}/me/drive/root/children"),
            &DriveRef::Me,
            "",
            Path::new(dir),
            view,
        )
        .await?;
        return Ok(vec![]);
    }

    // shared-with-me: merged list (cache-aware) + walk each entry.
    info!("pass: shared-with-me starting");
    let list = build_shared_list(ctx.token, ctx.shared_cache).await?;
    info!("pass: shared list built ({} entries)", list.len());
    let mut folder_entries: Vec<FolderEntry> = Vec::new();
    let mut batch: Vec<DownloadJob> = Vec::new();
    for item in list {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        let name = field_str(&item, "name").unwrap_or("unnamed").to_string();
        info!("pass: shared entry {name:?}");
        let target = Path::new(dir).join(&name);
        let key = crate::shared_list::dedupe_key(&item);

        if ctx.excluded.lock().unwrap_or_else(|p| p.into_inner()).contains(&key) {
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
                    ctx, &drive_ref, Some(&item_id), None, folder, &target,
                )
                .await;
            } else if let Some(rp) = item.get("remotePath") {
                let user = field_str(rp, "user").unwrap_or_default().to_string();
                let path = field_str(rp, "path").unwrap_or_default();
                let children_url =
                    format!("{GRAPH_BASE}/users/{user}/drive/root:/{path}:/children");
                let _ = delete_synced(
                    ctx,
                    &DriveRef::User(user),
                    None,
                    Some(children_url),
                    true,
                    &target,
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
                    ctx,
                    drive_ref.children_url(&item_id),
                    &drive_ref,
                    &name,
                    &target,
                    view,
                )
                .await?;
                folder_entries.push(FolderEntry {
                    name: name.clone(),
                    drive_ref: drive_ref.clone(),
                    root_item_id: item_id.clone(),
                    local_root: target.to_path_buf(),
                });
                record_shared_folder_row(
                    ctx, view, &name, &item_id, &drive_ref, &target,
                )
                .await;
            } else {
                // Never overwrite a locally modified top-level file.
                let mut force = false;
                if let Some(row) = manifest_by_item_key(ctx.conn, &key) {
                    let local_state_now = tokio::fs::metadata(&target).await.ok();
                    let unmodified = local_state_now.as_ref().map_or(false, |meta| {
                        row.size == meta.len() as i64
                            && mtime_ms_of(meta) == Some(row.local_mtime_ms)
                    });
                    // Up to date only when the local copy is untouched AND
                    // the server version is still the one we synced.
                    if local_state_now.is_some()
                        && unmodified
                        && !remote_item_changed(&row, &item)
                    {
                        continue;
                    }
                    if unmodified {
                        // Server copy is newer — refresh the synced copy
                        // in place (no local delete: the fs watcher would
                        // mistake that for a user deletion).
                        force = true;
                        let _ = ctx.app.emit(
                            "sync-progress",
                            format!("{view}: server copy changed — re-downloading {name}"),
                        );
                    } else if local_state_now.is_none() {
                        continue; // file is not on disk — keep the old rule
                    } else {
                        continue; // locally modified — never overwritten
                    }
                }
                let size = remote
                    .get("size")
                    .and_then(|v| v.as_u64())
                    .or_else(|| item.get("size").and_then(|v| v.as_u64()))
                    .unwrap_or(0);
                batch.push(DownloadJob {
                    url: drive_ref.content_url(&item_id),
                    target: target.clone(),
                    size,
                    label: name.clone(),
                    force,
                    item_key: key.clone(),
                    item_id: item_id.clone(),
                    drive_tag: drive_ref.tag(),
                    etag: field_str(&item, "eTag").map(str::to_string),
                    ctag: field_str(&item, "cTag").map(str::to_string),
                });
            }
        } else if let Some(rp) = item.get("remotePath") {
            let user = field_str(rp, "user").unwrap_or_default().to_string();
            let path = field_str(rp, "path").unwrap_or_default();
            let drive_ref = DriveRef::User(user.clone());
            walk_children(
                ctx,
                format!("{GRAPH_BASE}/users/{user}/drive/root:/{path}:/children"),
                &drive_ref,
                &name,
                &target,
                view,
            )
            .await?;
            // Root id + folder row for the upload/deletion passes.
            let root_id = drive_root_id(ctx.token, &drive_ref).await?;
            folder_entries.push(FolderEntry {
                name: name.clone(),
                drive_ref: drive_ref.clone(),
                root_item_id: root_id.clone(),
                local_root: target.to_path_buf(),
            });
            record_shared_folder_row(ctx, view, &name, &root_id, &drive_ref, &target)
                .await;
        } else if field_str(&item, "webUrl").is_some() {
            let _ = ctx.app.emit(
                "sync-progress",
                format!("{view}: no Graph URL for {name} — skipped"),
            );
        }
    }
    // Download the queued shared files in parallel.
    run_download_batch(ctx, view, batch).await?;
    Ok(folder_entries)
}

/// Folder row (cTag verified) so the deletion sweep can check it.
async fn record_shared_folder_row(
    ctx: &mut SyncContext<'_>,
    view: &str,
    name: &str,
    item_id: &str,
    drive_ref: &DriveRef,
    target: &Path,
) {
    let meta = graph_request_item(&drive_ref.item_url(item_id), ctx.token)
        .await
        .unwrap_or_default();
    manifest_upsert_file(
        ctx.conn,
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
        ctx: &mut SyncContext<'_>,
        drive_ref: &DriveRef,
        rel_dir: &str,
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
                    let children = graph_paged(&url, ctx.token).await.unwrap_or_default();
                    let existing = children
                        .iter()
                        .find(|c| field_str(c, "name") == Some(seg))
                        .and_then(|c| field_str(c, "id").map(str::to_string));
                    match existing {
                        Some(id) => id,
                        None => {
                            create_child_folder(ctx, drive_ref, &parent_id, seg).await?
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
    ctx: &mut SyncContext<'_>,
    drive_ref: &DriveRef,
    parent_id: &str,
    name: &str,
) -> Result<String, String> {
    let url = drive_ref.children_post_url(parent_id);
    let resp = crate::graph::http_client()
        .post(&url)
        .bearer_auth(ctx.token)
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
    ctx: &mut SyncContext<'_>,
    drive_ref: &DriveRef,
    parent_id: &str,
    name: &str,
) -> Result<(String, Option<String>, Option<String>), String> {
    let url = drive_ref.children_post_url(parent_id);
    let resp = crate::graph::http_client()
        .post(&url)
        .bearer_auth(ctx.token)
        .json(&serde_json::json!({ "name": name, "file": {} }))
        .send()
        .await
        .map_err(|e| format!("create placeholder failed: {e}"))?;
    if resp.status() == reqwest::StatusCode::CONFLICT {
        // Item already exists remotely — adopt it.
        let children = graph_paged(&url, ctx.token).await.unwrap_or_default();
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
    ctx: &mut SyncContext<'_>,
    drive_ref: &DriveRef,
    item_id: &str,
    local: &Path,
    size: u64,
) -> Result<(Option<String>, Option<String>), String> {
    let session_url = drive_ref.create_upload_session_url(item_id);
    let resp = crate::graph::http_client()
        .post(&session_url)
        .bearer_auth(ctx.token)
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
        if ctx.cancelled() {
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
            .bearer_auth(ctx.token)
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
    ctx: &mut SyncContext<'_>,
    drive_ref: &DriveRef,
    resolver: &mut FolderResolver,
    local_root: &Path,
    rel_prefix: &str,
    view: &str,
) -> Result<(), String> {
    info!("upload tree: scanning {rel_prefix:?} under {local_root:?}");
    let mut stack: Vec<(std::path::PathBuf, String)> =
        vec![(local_root.to_path_buf(), rel_prefix.to_string())];
    while let Some((dir, rel_dir)) = stack.pop() {
        if ctx.cancelled() {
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
            } else if manifest_by_local_path(ctx.conn, &path).is_none() {
                // Local-only modified-copy backups are never uploaded.
                if is_modified_copy(&name) {
                    continue;
                }
                // New local file (never synced) — upload it.
                let (parent_rel, file_name) = match child_rel.rsplit_once('/') {
                    Some((d, n)) => (d.to_string(), n.to_string()),
                    None => (String::new(), child_rel.clone()),
                };
                let parent_id =
                    resolver.resolve(ctx, drive_ref, &parent_rel).await?;
                let _ = ctx.app.emit(
                    "sync-current",
                    serde_json::json!({ "dir": "up", "file": child_rel }),
                );
                let size = meta.len();
                let (item_id, etag, ctag) =
                    create_placeholder(ctx, drive_ref, &parent_id, &file_name).await?;
                let (etag, ctag) = if size > 0 {
                    upload_via_session(ctx, drive_ref, &item_id, &path, size)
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
                    ctx.conn,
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
                let _ = ctx.app.emit(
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
async fn run_pass(ctx: &mut SyncContext<'_>, dirs_snapshot: &SyncDirsConfig) -> Result<(), String> {
    process_tombstones(ctx).await?;
    info!("pass: tombstones processed");

    // --- my-files ---
    if let Some(dir) = dirs_snapshot.my_files_dir.clone() {
        sync_view(ctx, "my-files", &dir).await?;
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        info!("pass: my-files walk done");
        let root_id = drive_root_id(ctx.token, &DriveRef::Me).await?;
        let mut resolver = FolderResolver::new(root_id, "");
        upload_local_tree(ctx, &DriveRef::Me, &mut resolver, Path::new(&dir), "", "my-files")
            .await?;
        sweep_remote_deletions(ctx, "my-files").await?;
        info!("pass: my-files sweep done");
    } else {
        let _ = ctx
            .app
            .emit("sync-progress", "my-files: no sync folder selected — skipped");
    }
    if ctx.cancelled() {
        return Err(CANCELLED.to_string());
    }

    // --- shared-with-me ---
    if let Some(dir) = dirs_snapshot.shared_with_me_dir.clone() {
        let entries = sync_view(ctx, "shared-with-me", &dir).await?;
        for entry in entries {
            if ctx.cancelled() {
                return Err(CANCELLED.to_string());
            }
            let mut resolver =
                FolderResolver::new(entry.root_item_id.clone(), &entry.name);
            upload_local_tree(
                ctx,
                &entry.drive_ref,
                &mut resolver,
                &entry.local_root,
                &entry.name,
                "shared-with-me",
            )
            .await?;
        }
        sweep_remote_deletions(ctx, "shared-with-me").await?;
        info!("pass: shared-with-me sweep done");
    } else {
        let _ = ctx.app.emit(
            "sync-progress",
            "shared-with-me: no sync folder selected — skipped",
        );
    }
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
    let mut pass_no: u64 = 0;
    loop {
        if !running.load(Ordering::Relaxed) {
            return;
        }
        let token = token_slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let dirs_snapshot = dirs.lock().unwrap_or_else(|p| p.into_inner()).clone();

        // Sync needs a target folder for BOTH views. While any is missing
        // the engine idles (emitting "sync-paused") and wakes as soon as
        // the user picks the missing folders (settings change).
        let mut missing: Vec<&str> = Vec::new();
        if dirs_snapshot.my_files_dir.is_none() {
            missing.push("Private files");
        }
        if dirs_snapshot.shared_with_me_dir.is_none() {
            missing.push("Shared files");
        }
        if !missing.is_empty() {
            let _ = app.emit(
                "sync-paused",
                format!("choose sync folders: {}", missing.join(", ")),
            );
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
            continue;
        }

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
                                    let mut tombs = wake_tomb.lock().unwrap_or_else(|p| p.into_inner());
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

        pass_no += 1;
        info!("sync pass {pass_no}: starting (my_files={:?}, shared={:?})",
              dirs_snapshot.my_files_dir, dirs_snapshot.shared_with_me_dir);
        let progress = Arc::new(AtomicU64::new(0));
        let mut ctx = SyncContext {
            token: &token,
            conn: &conn,
            dirs: &dirs_snapshot,
            excluded: &excluded,
            tombstones: &tombstones,
            shared_cache: &shared_cache,
            running: &running,
            app: &app,
            last_checked: &mut last_checked,
            progress: &progress,
        };
        match run_pass(&mut ctx, &dirs_snapshot).await {
            Ok(()) => {
                info!("sync pass {pass_no}: completed cleanly");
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
                    if *token_slot.lock().unwrap_or_else(|p| p.into_inner()) != stale {
                        refreshed = true;
                        break;
                    }
                }
                let _ = app.emit("sync-updated", ());
                if refreshed {
                    continue; // immediate new pass with the fresh token
                }
                let _ = app.emit(
                    "sync-error",
                    format!("token expired and no refresh arrived: {e}"),
                );
            }
            Err(e) => {
                info!("sync pass {pass_no}: failed: {e}");
                // The pass may have partially changed state — refresh the UI.
                let _ = app.emit("sync-updated", ());
                let _ = app.emit("sync-error", e);
            }
        }

        // The pass is over — clear the "currently syncing file" indicator.
        let _ = app.emit("sync-current", serde_json::Value::Null);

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::open_in_memory_manifest;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Unique per-test temp dir under the system temp directory.
    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "onedrive-test-{}-{nanos}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A manifest row that matches the actual file on disk, so
    /// `local_state` reports `Matches` (the "synced, untouched" case).
    fn synced_file_row(
        view: &str,
        item_id: &str,
        rel_path: &str,
        local_path: &Path,
    ) -> ManifestRow {
        let meta = std::fs::metadata(local_path).unwrap();
        ManifestRow {
            item_key: item_id.to_string(),
            view: view.to_string(),
            rel_path: rel_path.to_string(),
            item_id: item_id.to_string(),
            drive_ref: "me".to_string(),
            kind: "file".into(),
            etag: Some("etag-1".into()),
            ctag: Some("ctag-1".into()),
            size: meta.len() as i64,
            local_mtime_ms: mtime_ms_of(&meta).unwrap(),
            local_path: local_path.to_string_lossy().to_string(),
        }
    }

    /// The user unchecks a row in the "My files" view → its id lands in
    /// the excluded list → the next download pass calls `delete_synced`
    /// for it. Expectation: the local copy is deleted, but the item on
    /// the server must stay.
    ///
    /// "Not on the server" is guaranteed by the manifest invariant: the
    /// uncheck path drops the manifest row together with the local file.
    /// The only engine paths that delete on the server from local state
    /// are `sweep_remote_deletions` (iterates manifest rows) and
    /// `process_tombstones` (resolves rows via the manifest) — with the
    /// row gone both treat the item as "never synced" and skip it.
    #[tokio::test]
    async fn uncheck_deletes_local_file_but_not_the_server_copy() {
        let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
        let dir = temp_dir("uncheck-my-files");
        let kept = dir.join("kept.txt");
        let unchecked = dir.join("unchecked.txt");
        std::fs::write(&kept, b"stays on the server").unwrap();
        std::fs::write(&unchecked, b"local copy goes away").unwrap();
        manifest_upsert_file(&conn, &synced_file_row("my-files", "item-keep", "kept.txt", &kept));
        manifest_upsert_file(
            &conn,
            &synced_file_row("my-files", "item-uncheck", "unchecked.txt", &unchecked),
        );

        // Sanity: both local copies count as in-sync.
        assert!(matches!(
            manifest::local_state(&conn, &unchecked, "item-uncheck"),
            LocalFileState::Matches
        ));

        // The uncheck itself (delete_synced → remove_unchecked_file):
        // pure local-disk + manifest work, no Graph API involved.
        remove_unchecked_file(&conn, &unchecked, Some("item-uncheck"), None)
            .await
            .unwrap();

        // 1) The local copy is deleted from the sync folder.
        assert!(
            !unchecked.exists(),
            "unchecked file must be removed from the local sync folder"
        );

        // 2) The manifest no longer knows the item — this is what keeps
        //    the SERVER copy: the deletion sweep and tombstone processing
        //    only act on manifest rows, and there is none left.
        assert!(manifest_by_item_key(&conn, "item-uncheck").is_none());
        assert!(manifest_by_local_path(&conn, &unchecked).is_none());
        assert!(
            manifest_rows_for_view(&conn, "my-files")
                .iter()
                .all(|row| row.item_id != "item-uncheck"),
            "the unchecked item must not be in the manifest anymore"
        );

        // 3) Nothing else was touched: the other file stays synced.
        assert!(kept.exists());
        assert!(matches!(
            manifest::local_state(&conn, &kept, "item-keep"),
            LocalFileState::Matches
        ));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A locally modified file under an unchecked row must NOT be deleted
    /// (data safety): it is renamed to `<name>.<hostname>.<mtime>` and its
    /// manifest row is dropped, so the remote item stays untouched too.
    #[tokio::test]
    async fn uncheck_keeps_modified_local_copy_under_a_marked_name() {
        let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
        let dir = temp_dir("uncheck-modified");
        let file = dir.join("edited.txt");
        std::fs::write(&file, b"brand new content, much longer").unwrap();

        // Manifest claims a different size/mtime than the file has →
        // `local_state` reports `Modified`.
        manifest_upsert_file(&conn, &ManifestRow {
            item_key: "item-mod".into(),
            view: "my-files".into(),
            rel_path: "edited.txt".into(),
            item_id: "item-mod".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("etag-1".into()),
            ctag: Some("ctag-1".into()),
            size: 3,
            local_mtime_ms: 1,
            local_path: file.to_string_lossy().to_string(),
        });
        assert!(matches!(
            manifest::local_state(&conn, &file, "item-mod"),
            LocalFileState::Modified
        ));

        remove_unchecked_file(&conn, &file, Some("item-mod"), None)
            .await
            .unwrap();

        // Original path is free, but a marked copy with the content is kept.
        assert!(!file.exists());
        let renamed: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(renamed.len(), 1, "exactly the renamed copy must remain");
        let name = &renamed[0];
        assert!(
            name.starts_with("edited.") && name.ends_with(".txt") && name != "edited.txt",
            "renamed copy must follow <stem>.<hostname>.<mtime><ext>, got {name}"
        );
        assert_eq!(
            std::fs::read(dir.join(name)).unwrap(),
            b"brand new content, much longer",
            "the renamed copy must keep the user's content"
        );

        // The manifest row is gone → sweep/tombstones never delete the
        // remote item for it.
        assert!(manifest_by_item_key(&conn, "item-mod").is_none());
        assert!(manifest_rows_for_view(&conn, "my-files").is_empty());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
