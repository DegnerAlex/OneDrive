// Copyright 2026 Alex Degner <alex@ergofox.me>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Analysis phase: decision matrix, remote walk/delta, local tree —
//! everything that FILLS the task pool.

use super::*;
// ---------------------------------------------------------------------------
// Decision matrix (pure — unit-tested)
// ---------------------------------------------------------------------------

/// What the executor should do about one file, given the local state and
/// the remote meta. The full matrix of §2.4 lives here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteAction {
    /// Fetch the remote version, overwriting in place.
    Download,
    /// Conflict: back the local copy up under `<name>.<host>.<date><ext>`
    /// first, then fetch the remote version into the original name.
    Conflict,
    /// Remote item is gone and the local copy is untouched → delete it.
    RemoveLocal,
    /// Remote item is gone but the local copy was modified → keep it.
    KeepLocalNotify,
    Nothing,
}

pub(crate) fn decide_remote_action(
    local: &LocalFileState,
    remote_changed: bool,
    remote_removed: bool,
) -> RemoteAction {
    use LocalFileState::{Matches, Missing, Modified};
    use RemoteAction::*;
    if remote_removed {
        return match local {
            Matches => RemoveLocal,
            Modified => KeepLocalNotify,
            Missing => Nothing,
        };
    }
    if !remote_changed {
        return Nothing;
    }
    match local {
        Matches => Download,
        Modified => Conflict,
        Missing => Download,
    }
}

/// The local copy state a download decision was based on: either the
/// file must be ABSENT, or it must still have the recorded (size,
/// mtime). The executor re-checks this before overwriting (req.
/// safety-A) so a user edit made in between is never replaced blind.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LocalExpect {
    Absent,
    Present { size: i64, mtime_ms: i64 },
}

pub(crate) fn download_payload(
    view: &str,
    drive_ref: &DriveRef,
    meta: &Value,
    item_id: &str,
    rel_path: &str,
    target: &Path,
    conflict: bool,
    force: bool,
    local_expect: Option<LocalExpect>,
) -> Value {
    let expected_local = match local_expect {
        Some(LocalExpect::Absent) => json!({ "absent": true }),
        Some(LocalExpect::Present { size, mtime_ms }) => {
            json!({ "size": size, "mtime_ms": mtime_ms })
        }
        None => Value::Null, // no check (conflict tasks are safe by construction)
    };
    json!({
        "url": drive_ref.content_url(item_id),
        "target": target.to_string_lossy(),
        "size": meta.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        "label": rel_path,
        "item_id": item_id,
        "drive_tag": drive_ref.tag(),
        "etag": field_str(meta, "eTag"),
        "ctag": field_str(meta, "cTag"),
        "remote_hash": remote_hash(meta),
        "conflict": conflict,
        "force": force,
        "expected_local": expected_local,
        "view": view,
    })
}

/// Analyze ONE remote file against the manifest + local disk and enqueue
/// the resulting task. Shared by the full walk and the delta listing.
pub(crate) async fn process_remote_file<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
    view: &str,
    drive_ref: &DriveRef,
    meta: &Value,
    rel_path: &str,
    target: &Path,
) {
    let Some(item_id) = field_str(meta, "id").map(str::to_string) else {
        return;
    };
    let row = manifest_by_item_key(ctx.conn, &item_id);
    let local = manifest::local_state(ctx.conn, target, &item_id);
    let changed = row.as_ref().map_or(true, |r| remote_item_changed(r, meta));
    let action = decide_remote_action(&local, changed, false);
    match action {
        RemoteAction::Download => {
            // A row-less download onto an existing local file is the
            // "re-checked item" case: the uncheck flow dropped the row.
            // Back the local copy up instead of overwriting blindly.
            let local_present = tokio::fs::metadata(target).await.is_ok();
            let conflict = row.is_none() && local_present;
            // Any existing local copy is overwritten in place (a
            // same-size remote edit must never be skipped by the
            // size-check inside download_to_file).
            let force = local_present;
            if matches!(local, LocalFileState::Missing) {
                if row.is_some() {
                    // The local copy is gone but the remote still exists:
                    // this is a restore (req. remote-7) — notify.
                    let _ = ctx.app.emit(
                        "sync-conflict-restore",
                        json!({ "file": rel_path, "reason": "local file missing — remote version restored" }),
                    );
                }
                let _ = ctx
                    .app
                    .emit("sync-progress", format!("{view}: downloading {rel_path}"));
            } else {
                let _ = ctx.app.emit(
                    "sync-progress",
                    format!("{view}: server copy changed — re-downloading {rel_path}"),
                );
            }
            // The decision-time local state: a plain overwrite must
            // still find the copy it was decided against (req.
            // safety-A); conflict tasks are safe by construction.
            let local_expect = if conflict {
                None
            } else if let LocalFileState::Matches = local {
                row.as_ref().map(|r| LocalExpect::Present {
                    size: r.size,
                    mtime_ms: r.local_mtime_ms,
                })
            } else {
                Some(LocalExpect::Absent)
            };
            pool_put(
                ctx.conn,
                &SyncTask::new(
                    item_id.clone(),
                    TaskKind::DownloadFile,
                    download_payload(
                        view, drive_ref, meta, &item_id, rel_path, target, conflict, force,
                        local_expect,
                    ),
                    if row.is_some() {
                        "remote-changed"
                    } else {
                        "remote-new"
                    },
                ),
            );
        }
        RemoteAction::Conflict => {
            let _ = ctx.app.emit(
                "sync-progress",
                format!("{view}: conflict — local and server copies of {rel_path} changed"),
            );
            pool_put(
                ctx.conn,
                &SyncTask::new(
                    item_id.clone(),
                    TaskKind::DownloadFile,
                    download_payload(
                        view, drive_ref, meta, &item_id, rel_path, target, true, true, None,
                    ),
                    "conflict-remote-changed-local-modified",
                ),
            );
        }
        RemoteAction::KeepLocalNotify => unreachable!("not in the !removed branch"),
        _ => {}
    }
}

/// Upsert the folder row for a remote folder meta (ctag identity).
pub(crate) fn record_folder_row(
    conn: &Arc<StdMutex<rusqlite::Connection>>,
    view: &str,
    drive_ref: &DriveRef,
    meta: &Value,
    item_id: &str,
    rel_path: &str,
    target: &Path,
) {
    let ctag = field_str(meta, "cTag").map(str::to_string);
    manifest_upsert_file(
        conn,
        &ManifestRow {
            item_key: item_id.to_string(),
            view: view.to_string(),
            rel_path: rel_path.to_string(),
            item_id: item_id.to_string(),
            drive_ref: drive_ref.tag(),
            kind: "folder".into(),
            etag: ctag.clone(),
            ctag,
            size: 0,
            local_mtime_ms: 0,
            local_path: target.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );
}

/// Excluded-subtree guards: for every currently-excluded item whose
/// folder path was recorded by a full walk, the drive path (for delta
/// listings) and the local path (for pool tasks) of the subtree root.
/// Entries for ids that are no longer excluded are ignored.
pub(crate) fn excluded_subtree_guards(
    conn: &Arc<StdMutex<rusqlite::Connection>>,
    excluded: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut drive = Vec::new();
    let mut local = Vec::new();
    for id in excluded {
        let Some(raw) = state_get(conn, &format!("exclpath:{id}")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(p) = v["drive"].as_str() {
            drive.push(p.to_string());
        }
        if let Some(p) = v["local"].as_str() {
            local.push(p.to_string());
        }
    }
    (drive, local)
}

/// True when `path` IS one of the subtree roots or lies inside one.
pub(crate) fn path_inside(path: &str, prefixes: &[String]) -> bool {
    prefixes
        .iter()
        .any(|p| path == p || path.starts_with(&format!("{p}/")))
}

/// Iteratively walk a remote folder (full-walk fallback / weekly
/// integrity pass): enqueue download/conflict tasks, recurse into
/// subfolders, record the manifest rows for folders.

/// Phase-level scan status for the status bar: labels the SILENT phases
/// (initial delta listings, shared-list rebuild) that otherwise leave the
/// progress bar active with a stale status text.
fn emit_scan_phase<R: tauri::Runtime>(ctx: &SyncContext<'_, R>, label: &str) {
    let _ = ctx
        .app
        .emit("sync-current", json!({ "dir": "scan", "file": label }));
}

/// Throttled "currently scanning" status event: at most one IPC emit per
/// 150 ms even when the walk touches thousands of files.
fn emit_scanning<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
    label: &str,
    last: &mut std::time::Instant,
) {
    if last.elapsed() >= std::time::Duration::from_millis(150) {
        let _ = ctx
            .app
            .emit("sync-current", json!({ "dir": "scan", "file": label }));
        *last = std::time::Instant::now();
    }
}

pub(crate) async fn analyze_children<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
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

    while let Some((url, dir, rel_dir)) = queue.pop() {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        let children = graph_paged(&url, ctx.token).await?;
        let excluded = ctx.excluded_ids();
        let mut last_scan_emit = std::time::Instant::now();
        for child in children {
            if ctx.cancelled() {
                return Err(CANCELLED.to_string());
            }
            let Some(id) = field_str(&child, "id").map(str::to_string) else {
                continue;
            };
            let name = field_str(&child, "name").unwrap_or("unnamed").to_string();
            let folder = child.get("folder").is_some();
            let child_target = dir.join(&name);
            let child_rel = join_rel(&rel_dir, &name);
            emit_scanning(ctx, &child_rel, &mut last_scan_emit);

            if excluded.contains(&id) {
                // Remember the excluded folder's drive + local path so
                // delta-only passes, the seed and the executor can
                // recognize its whole subtree WITHOUT descending into it
                // (delta is a flat recursive listing — child ids are not
                // in the excluded list, only the folder's id is).
                if folder {
                    if let Some(ppath) = child
                        .pointer("/parentReference/path")
                        .and_then(|v| v.as_str())
                    {
                        let drive_path =
                            crate::shared_list::percent_decode(&format!("{ppath}/{name}"));
                        state_set(
                            ctx.conn,
                            &format!("exclpath:{id}"),
                            &json!({
                                "drive": drive_path,
                                "local": child_target.to_string_lossy(),
                            })
                            .to_string(),
                        );
                    }
                }
                if let Err(e) =
                    delete_synced(ctx, drive_ref, Some(&id), None, folder, &child_target).await
                {
                    // A failed cleanup retried on the next full walk — but
                    // it must be VISIBLE (silent failures left orphaned
                    // local copies behind).
                    warn!("exclusion cleanup failed for {child_rel}: {e}");
                }
                continue;
            }

            if folder {
                tokio::fs::create_dir_all(&child_target)
                    .await
                    .map_err(|e| format!("mkdir {child_target:?} failed: {e}"))?;
                record_folder_row(
                    ctx.conn,
                    view,
                    drive_ref,
                    &child,
                    &id,
                    &child_rel,
                    &child_target,
                );
                queue.push((drive_ref.children_url(&id), child_target, child_rel));
            } else {
                process_remote_file(ctx, view, drive_ref, &child, &child_rel, &child_target).await;
            }
        }
    }
    Ok(())
}

/// Delta analysis for one synced root: consumes a stored deltaLink
/// (HTTP 410 → [`DeltaError::Gone`] so the caller can clear it and walk)
/// and feeds the same decision path as the full walk.
/// Delta enumeration for one sync root — THE scan plan.
///
/// `stored_link = None` → the INITIAL listing (the whole tree
/// recursively): used as the full-scan enumeration — the total is the
/// real listing size, 100 % = every item processed. `Some(link)` →
/// incremental delta. In both cases the (possibly new) deltaLink is
/// stored at the end.
pub(crate) async fn analyze_delta_scan<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
    view: &str,
    drive_ref: &DriveRef,
    root_item_id: Option<&str>,
    state_key: &str,
    base_rel: &str,
    base_path: &Path,
    stored_link: Option<String>,
) -> Result<(), DeltaError> {
    let start_url = delta_start_url(drive_ref, root_item_id);
    let (items, new_link) = fetch_delta(ctx.token, stored_link.as_deref(), &start_url).await?;
    // The scan plan: publish the real enumeration size — percent = items
    // processed / total, 100 % = all files scanned.
    ctx.pass_progress.begin_scan(items.len() as u64);
    let root_prefix = root_path_prefix(ctx.token, drive_ref, root_item_id)
        .await
        .map_err(|e| {
            ctx.pass_progress.end_scan();
            DeltaError::Other(e)
        })?;
    let excluded = ctx.excluded_ids();
    // A change INSIDE an excluded subtree must be ignored: delta is a
    // flat recursive listing and the changed item's own id is not in the
    // excluded list — only its (excluded) ancestor folder's id is.
    let (drive_guards, _) = excluded_subtree_guards(ctx.conn, &excluded);

    let mut last_scan_emit = std::time::Instant::now();
    for item in &items {
        if ctx.cancelled() {
            ctx.pass_progress.end_scan();
            return Err(DeltaError::Other(CANCELLED.to_string()));
        }
        // Every enumerated item counts toward the scan percent — even
        // skipped ones (root, excluded subtrees, unknown ids).
        ctx.pass_progress.scan_finish_one();
        ctx.pass_progress.emit_throttled(&ctx.app);
        let Some(id) = field_str(item, "id").map(str::to_string) else {
            continue;
        };
        if Some(id.as_str()) == root_item_id {
            continue; // the root itself, not a child
        }
        // The drive root of a /me enumeration: the delta listing includes
        // it (no root item id is known here) — never a child.
        if root_item_id.is_none()
            && item.get("folder").is_some()
            && field_str(item, "name") == Some("root")
            && item
                .pointer("/parentReference/path")
                .and_then(|v| v.as_str())
                .map_or(false, |p| p.ends_with("root:"))
        {
            continue;
        }
        if let Some(nm) = field_str(item, "name") {
            emit_scanning(ctx, nm, &mut last_scan_emit);
        }
        // Inside an excluded subtree → not part of this sync scope.
        if let Some(ppath) = item
            .pointer("/parentReference/path")
            .and_then(|v| v.as_str())
        {
            if path_inside(&percent_decode(ppath), &drive_guards) {
                continue;
            }
        }

        // Removed items (@removed) → deletion decisions.
        if item.get("@removed").is_some() {
            let Some(row) = manifest_by_item_key(ctx.conn, &id) else {
                continue; // we never synced it — nothing to do
            };
            if row.kind == "folder" {
                pool_put(
                    ctx.conn,
                    &SyncTask::new(
                        id.clone(),
                        TaskKind::RemoveLocal,
                        json!({ "target": row.local_path, "folder": true }),
                        "remote-removed",
                    ),
                );
                continue;
            }
            let local = manifest::local_state(ctx.conn, Path::new(&row.local_path), &id);
            match decide_remote_action(&local, false, true) {
                RemoteAction::RemoveLocal | RemoteAction::KeepLocalNotify => {
                    // The executor's RemoveLocal path deletes untouched
                    // copies and keeps user-modified ones under a marked
                    // backup name — nothing is lost either way.
                    if local == LocalFileState::Modified {
                        let _ = ctx.app.emit(
                            "sync-conflict-restore",
                            json!({ "file": row.rel_path, "reason": "deleted on the server while modified locally — kept as a backup copy" }),
                        );
                    }
                    pool_put(
                        ctx.conn,
                        &SyncTask::new(
                            id.clone(),
                            TaskKind::RemoveLocal,
                            json!({ "target": row.local_path, "folder": false }),
                            if matches!(local, LocalFileState::Modified) {
                                "remote-removed-local-modified"
                            } else {
                                "remote-removed"
                            },
                        ),
                    );
                }
                _ => {}
            }
            continue;
        }

        let rel = match rel_path_from_delta_item(item, &root_prefix) {
            Ok(rel) => rel,
            Err(e) => {
                ctx.pass_progress.end_scan();
                return Err(DeltaError::Other(e));
            }
        };
        let target = base_path.join(&rel);
        let manifest_rel = join_rel(base_rel, &rel);

        if excluded.contains(&id) {
            let folder = item.get("folder").is_some();
            let _ = delete_synced(ctx, drive_ref, Some(&id), None, folder, &target).await;
            continue;
        }

        if item.get("folder").is_some() {
            tokio::fs::create_dir_all(&target)
                .await
                .map_err(|e| DeltaError::Other(format!("mkdir {target:?}: {e}")))?;
            record_folder_row(ctx.conn, view, drive_ref, item, &id, &manifest_rel, &target);
        } else {
            process_remote_file(ctx, view, drive_ref, item, &manifest_rel, &target).await;
        }
    }

    // Scan complete: 100 % (every enumerated item processed), then the
    // counters clear for the next phase. The deltaLink is stored in both
    // modes — the next pass is incremental.
    ctx.pass_progress.emit(&ctx.app, "analyze", None);
    ctx.pass_progress.end_scan();
    state_set(ctx.conn, state_key, &new_link);
    Ok(())
}

/// A shared folder entry that can have a local upload counterpart.
pub struct FolderEntry {
    pub name: String,
    pub drive_ref: DriveRef,
    pub root_item_id: String,
    pub local_root: PathBuf,
}

/// Analyze one view's remote side: my-files via the delta API (with a
/// full-walk fallback), shared entries via the merged list.
/// Returns folder entries for the local upload analysis.
pub(crate) async fn analyze_view<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    view: &str,
    dir: &str,
) -> Result<Vec<FolderEntry>, String> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| format!("mkdir {dir:?} failed: {e}"))?;

    if view == "my-files" {
        analyze_remote_me(ctx, view, Path::new(dir)).await?;
        return Ok(vec![]);
    }

    // shared-with-me: merged list (cache-aware) + analyze each entry.
    info!("pass: shared-with-me starting");
    emit_scan_phase(ctx, "shared folders list");
    let list = build_shared_list(ctx.token, ctx.shared_cache).await?;
    info!("pass: shared list built ({} entries)", list.len());
    // The scan plan: the merged list is the enumeration — total known,
    // percent = entries processed / total.
    ctx.pass_progress.begin_scan(list.len() as u64);
    let mut folder_entries: Vec<FolderEntry> = Vec::new();
    for item in list {
        if ctx.cancelled() {
            ctx.pass_progress.end_scan();
            return Err(CANCELLED.to_string());
        }
        ctx.pass_progress.scan_finish_one();
        ctx.pass_progress.emit_throttled(&ctx.app);
        let name = field_str(&item, "name").unwrap_or("unnamed").to_string();
        emit_scan_phase(ctx, &name);
        let target = Path::new(dir).join(&name);
        let key = crate::shared_list::dedupe_key(&item);

        if ctx
            .excluded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&key)
        {
            if let Some(remote) = item.get("remoteItem") {
                let drive_id = remote
                    .pointer("/parentReference/driveId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let item_id = field_str(remote, "id").unwrap_or_default().to_string();
                let drive_ref = DriveRef::Drive(drive_id);
                let folder = remote.get("folder").is_some();
                let _ = delete_synced(ctx, &drive_ref, Some(&item_id), None, folder, &target).await;
            } else if let Some(rp) = item.get("remotePath") {
                let user = field_str(rp, "user").unwrap_or_default().to_string();
                let path = field_str(rp, "path").unwrap_or_default();
                let children_url =
                    format!("{}/users/{user}/drive/root:/{path}:/children", graph_base());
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
                analyze_shared_folder(ctx, view, &name, &drive_ref, &item_id, &target).await?;
                folder_entries.push(FolderEntry {
                    name: name.clone(),
                    drive_ref: drive_ref.clone(),
                    root_item_id: item_id.clone(),
                    local_root: target.to_path_buf(),
                });
                record_shared_folder_row(ctx, view, &name, &item_id, &drive_ref, &target).await;
            } else {
                // Top-level shared FILE entry: decide like any file.
                let row = manifest_by_item_key(ctx.conn, &key);
                let size = remote
                    .get("size")
                    .and_then(|v| v.as_u64())
                    .or_else(|| item.get("size").and_then(|v| v.as_u64()))
                    .unwrap_or(0);
                // One stat serves both the presence check and the
                // unmodified comparison.
                let stat = tokio::fs::metadata(&target).await.ok();
                let unmodified = match (&row, &stat) {
                    (Some(r), Some(m)) => {
                        r.size == m.len() as i64 && mtime_ms_of(m) == Some(r.local_mtime_ms)
                    }
                    _ => false,
                };
                let local_now = stat.is_some();
                let changed = row
                    .as_ref()
                    .map(|r| remote_item_changed(r, &item))
                    .unwrap_or(true);
                if local_now && unmodified && !changed {
                    continue; // up to date
                }
                if local_now && !unmodified {
                    // Locally modified — conflict only when the server
                    // changed too; a local-only edit is handled by the
                    // upload analysis.
                    if changed {
                        let mut payload = download_payload(
                            view, &drive_ref, &item, &item_id, &name, &target, true, true, None,
                        );
                        payload["size"] = json!(size);
                        pool_put(
                            ctx.conn,
                            &SyncTask::new(
                                key.clone(),
                                TaskKind::DownloadFile,
                                payload,
                                "conflict-remote-changed-local-modified",
                            ),
                        );
                    }
                    continue;
                }
                if !local_now && row.is_some() {
                    let _ = ctx.app.emit(
                        "sync-conflict-restore",
                        json!({ "file": name, "reason": "local file missing — remote version restored" }),
                    );
                }
                // Restore (row known, copy missing) or first download —
                // the decision assumes the copy is ABSENT (req.
                // safety-A).
                let mut payload = download_payload(
                    view,
                    &drive_ref,
                    &item,
                    &item_id,
                    &name,
                    &target,
                    false,
                    unmodified,
                    if row.is_some() {
                        Some(LocalExpect::Absent)
                    } else {
                        None
                    },
                );
                payload["size"] = json!(size);
                pool_put(
                    ctx.conn,
                    &SyncTask::new(
                        key.clone(),
                        TaskKind::DownloadFile,
                        payload,
                        if row.is_some() {
                            "remote-changed"
                        } else {
                            "remote-new"
                        },
                    ),
                );
            }
        } else if let Some(rp) = item.get("remotePath") {
            let user = field_str(rp, "user").unwrap_or_default().to_string();
            let drive_ref = DriveRef::User(user.clone());
            let root_id = drive_root_id(ctx.token, &drive_ref).await?;
            analyze_shared_folder(ctx, view, &name, &drive_ref, &root_id, &target).await?;
            folder_entries.push(FolderEntry {
                name: name.clone(),
                drive_ref: drive_ref.clone(),
                root_item_id: root_id.clone(),
                local_root: target.to_path_buf(),
            });
            record_shared_folder_row(ctx, view, &name, &root_id, &drive_ref, &target).await;
        } else if field_str(&item, "webUrl").is_some() {
            let _ = ctx.app.emit(
                "sync-progress",
                format!("{view}: no Graph URL for {name} — skipped"),
            );
        }
    }
    // Shared-list scan complete: 100 % of the entries processed.
    ctx.pass_progress.emit(&ctx.app, "analyze", None);
    ctx.pass_progress.end_scan();
    Ok(folder_entries)
}

/// Delta-or-walk analysis for one shared folder root.
pub(crate) async fn analyze_shared_folder<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    view: &str,
    name: &str,
    drive_ref: &DriveRef,
    root_item_id: &str,
    target: &Path,
) -> Result<(), String> {
    let state_key = format!("delta:{}:{}", drive_ref.tag(), root_item_id);
    let stored = state_get(ctx.conn, &state_key);
    let walk_last = state_get(ctx.conn, "walk:shared:last")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or_else(now_ms);
    let full_walk_due = now_ms() - walk_last >= WEEKLY_WALK_MS;

    // Incremental delta (stored link, no weekly walk due).
    if let Some(link) = stored.filter(|_| !full_walk_due) {
        match analyze_delta_scan(
            ctx,
            view,
            drive_ref,
            Some(root_item_id),
            &state_key,
            name,
            target,
            Some(link),
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(DeltaError::Gone) => {
                info!("pass: deltaLink for {name} expired — full enumeration");
                state_delete(ctx.conn, &state_key);
            }
            Err(DeltaError::Other(e)) => {
                if is_throttle_error(&e) {
                    // Throttled — a full enumeration would multiply the
                    // request volume and deepen the throttle. The link is
                    // still valid, so defer this root to the next pass.
                    info!("pass: delta for {name} throttled — deferred to the next pass");
                    return Ok(());
                }
                info!("pass: delta for {name} failed ({e}) — enumeration fallback");
            }
        }
    }

    // The scan plan: the INITIAL delta listing enumerates the whole
    // subtree with a KNOWN total (percent = items processed / total,
    // 100 % = all files scanned) — replacing the old silent walk-then-seed
    // (a 7k-tree listing took ~3.5 silent minutes). The recursive walk
    // stays as the fallback below.
    match analyze_delta_scan(
        ctx,
        view,
        drive_ref,
        Some(root_item_id),
        &state_key,
        name,
        target,
        None,
    )
    .await
    {
        Ok(()) => {
            state_set(ctx.conn, "walk:shared:last", &now_ms().to_string());
            info!("pass: shared root {name} scanned (delta enumeration)");
            return Ok(());
        }
        Err(DeltaError::Other(e)) if is_throttle_error(&e) => {
            info!("pass: initial enumeration for {name} throttled — deferred to the next pass");
            return Ok(());
        }
        Err(_) => {
            info!("pass: initial delta enumeration for {name} failed — walk fallback");
        }
    }

    emit_scan_phase(ctx, name);
    analyze_children(
        ctx,
        drive_ref.children_url(root_item_id),
        drive_ref,
        name,
        target,
        view,
    )
    .await?;
    state_set(ctx.conn, "walk:shared:last", &now_ms().to_string());
    // After the fallback walk, seed the link WITHOUT re-processing (the
    // walk already decided every item).
    if state_get(ctx.conn, &state_key).is_none() {
        emit_scan_phase(ctx, &format!("{name}: initial scan"));
        match fetch_delta(
            ctx.token,
            None,
            &delta_start_url(drive_ref, Some(root_item_id)),
        )
        .await
        {
            Ok((_items, link)) => {
                state_set(ctx.conn, &state_key, &link);
                info!("pass: deltaLink seeded for shared root {name}");
            }
            Err(_) => {
                info!("pass: delta seeding deferred for shared root {name}");
            }
        }
    }
    Ok(())
}

/// my-files remote analysis: delta with fallback; weekly full walk;
/// seeds the deltaLink after the first full walk.
pub(crate) async fn analyze_remote_me<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    view: &str,
    dir: &Path,
) -> Result<(), String> {
    let state_key = "delta:me";
    // A fresh database counts as "walked just now" — the weekly counter
    // only triggers once a previous full walk was recorded.
    let walk_last = state_get(ctx.conn, "walk:my-files:last")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or_else(now_ms);
    let full_walk_due = now_ms() - walk_last >= WEEKLY_WALK_MS;
    let stored = state_get(ctx.conn, state_key);

    // Incremental delta (stored link, no weekly walk due).
    if let Some(link) = stored.filter(|_| !full_walk_due) {
        match analyze_delta_scan(
            ctx,
            view,
            &DriveRef::Me,
            None,
            state_key,
            "",
            dir,
            Some(link),
        )
        .await
        {
            Ok(()) => {
                info!("pass: my-files delta done");
                return Ok(());
            }
            Err(DeltaError::Gone) => {
                info!("pass: deltaLink expired — full enumeration");
                state_delete(ctx.conn, state_key);
            }
            Err(DeltaError::Other(e)) => {
                if is_throttle_error(&e) {
                    // Throttled — defer; the link stays valid, the next
                    // pass retries delta.
                    info!("pass: my-files delta throttled — deferred to the next pass");
                    return Ok(());
                }
                info!("pass: my-files delta failed ({e}) — enumeration fallback");
            }
        }
    }

    // The scan plan: the INITIAL delta listing enumerates the whole drive
    // recursively with a KNOWN total (first run, weekly integrity, or
    // delta failure) — percent = items processed / total, 100 % = all
    // files scanned. Replaces the old silent walk + silent seed.
    match analyze_delta_scan(ctx, view, &DriveRef::Me, None, state_key, "", dir, None).await {
        Ok(()) => {
            state_set(ctx.conn, "walk:my-files:last", &now_ms().to_string());
            info!("pass: my-files scanned (delta enumeration)");
            return Ok(());
        }
        Err(DeltaError::Other(e)) if is_throttle_error(&e) => {
            info!("pass: initial drive enumeration throttled — deferred to the next pass");
            return Ok(());
        }
        Err(_) => {
            info!("pass: initial delta enumeration failed — walk fallback");
        }
    }

    // Fallback: the recursive walk decides every item (indeterminate bar,
    // labeled "Scanning <folder>"), then the link is seeded WITHOUT
    // re-processing — the walk already decided everything.
    analyze_children(
        ctx,
        format!("{}/me/drive/root/children", graph_base()),
        &DriveRef::Me,
        "",
        dir,
        view,
    )
    .await?;
    state_set(ctx.conn, "walk:my-files:last", &now_ms().to_string());
    if state_get(ctx.conn, state_key).is_none() {
        emit_scan_phase(ctx, "drive: initial scan");
        match fetch_delta(ctx.token, None, &delta_start_url(&DriveRef::Me, None)).await {
            Ok((_items, link)) => {
                state_set(ctx.conn, state_key, &link);
                info!("pass: deltaLink seeded for my-files");
            }
            Err(_) => {
                info!("pass: delta seeding deferred to the next pass");
            }
        }
    }
    Ok(())
}

/// Folder row (cTag verified) so the deletion sweep can check it.
pub(crate) async fn record_shared_folder_row<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    view: &str,
    name: &str,
    item_id: &str,
    drive_ref: &DriveRef,
    target: &Path,
) {
    let meta = graph_request_item(&drive_ref.item_url(item_id), ctx.token)
        .await
        .unwrap_or_default();
    let ctag = field_str(&meta, "cTag").map(str::to_string);
    manifest_upsert_file(
        ctx.conn,
        &ManifestRow {
            item_key: format!("dir:{name}"),
            view: view.to_string(),
            rel_path: name.to_string(),
            item_id: item_id.to_string(),
            drive_ref: drive_ref.tag(),
            kind: "folder".into(),
            etag: ctag.clone(),
            ctag,
            size: 0,
            local_mtime_ms: 0,
            local_path: target.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );
}

// ---------------------------------------------------------------------------
// Local analysis — fills the task pool with uploads (req. analyze-1,2)
// ---------------------------------------------------------------------------

/// Walk the local tree and enqueue uploads:
/// - cheap check first (size + mtime equal to the manifest row) → skip;
/// - no row → `UploadFile` (new local file);
/// - row exists and the content hash differs from `prev_hash` →
///   `UploadFile` (local changed) and refresh the row's local state;
/// - hash equals the synced version (mtime just touched) → only refresh
///   the row, no task.
/// The sync decision for ONE local file (shared by the recursive tree
/// walk and the shared-root scan, req. safety-C). Enqueues uploads for
/// new/changed content; skips in-flight temporaries, engine backups and
/// excluded items; adopts legacy rows when the server already holds the
/// same content.
pub(crate) async fn analyze_local_file<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
    drive_ref: &DriveRef,
    root_item_id: &str,
    view: &str,
    child_rel: &str,
    path: &Path,
    meta: &std::fs::Metadata,
    excluded: &[String],
) {
    let name = path
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();
    // Local-only modified-copy backups are never uploaded.
    if is_modified_copy(&name) {
        return;
    }
    // In-flight download temporaries (req. safety-3) are never
    // uploaded — they are not user content.
    if name.ends_with(".part") {
        return;
    }
    let Some(row) = manifest_by_local_path(ctx.conn, path) else {
        // New local file (never synced) — upload it.
        if pool_get(ctx.conn, &format!("path:{}", path.to_string_lossy())).is_some() {
            return; // already queued in a previous pass
        }
        enqueue_upload(
            ctx,
            drive_ref,
            root_item_id,
            view,
            child_rel,
            path,
            meta,
            None,
        );
        return;
    };
    if excluded.contains(&row.item_id) {
        return; // unchecked — the remote analysis deletes it
    }
    // Cheap check: size + mtime unchanged AND the row is in a
    // VERIFIED-synced state (prev_hash == local_hash) → skip
    // entirely. A row without a confirmed baseline (legacy row,
    // or an upload that never completed) must NOT be skipped:
    // analyze records the observed size/mtime/hash before the
    // upload runs, so a lost upload task would otherwise leave
    // the change orphaned forever — the file would look
    // "unchanged" while its content never reached the server.
    let baseline_verified = row.is_verified_synced();
    if row.size == meta.len() as i64
        && row.local_mtime_ms >= 0
        && Some(row.local_mtime_ms) == mtime_ms_of(meta)
        && baseline_verified
    {
        return;
    }
    // Hash the content to classify the change.
    let hash = match crate::hash::local_hash(path) {
        Ok(h) => h,
        Err(_) => return,
    };
    let prev = row.prev_hash.as_deref();
    let remote_known = row.remote_hash.as_deref();
    let unchanged =
        prev == Some(hash.as_str()) || (prev.is_none() && remote_known == Some(hash.as_str()));
    if unchanged {
        if prev.is_none() {
            // Baseline self-heal: adopt the hash as the synced
            // version so the next pass can cheap-skip (covers the
            // refresh AND the row's size/mtime in one write).
            let mut healed = row.clone();
            healed.prev_hash = Some(hash.clone());
            healed.local_hash = Some(hash.clone());
            healed.size = meta.len() as i64;
            healed.local_mtime_ms = mtime_ms_of(meta).unwrap_or(0);
            manifest_upsert_file(ctx.conn, &healed);
        } else {
            // Content is the synced version — only the mtime moved.
            manifest_update_local_meta(
                ctx.conn,
                &row.item_key,
                meta.len() as i64,
                mtime_ms_of(meta).unwrap_or(0),
                Some(&hash),
            );
        }
        return;
    }
    if pool_get(ctx.conn, &row.item_key).is_some() {
        // A task (e.g. a conflict download) is already queued for
        // this file — never replace it with a redundant upload.
        manifest_update_local_meta(
            ctx.conn,
            &row.item_key,
            meta.len() as i64,
            mtime_ms_of(meta).unwrap_or(0),
            Some(&hash),
        );
        return;
    }
    // No verified baseline AND no known remote hash: a legacy row
    // (written by the pre-hashing engine) or an upload that never
    // completed. Before pushing the content up, ask the server
    // whether it already HAS this exact content — if so, adopt it
    // as the baseline instead of re-uploading (matters for
    // 100 MB+ files the old engine synced fine).
    if row.prev_hash.is_none() && row.remote_hash.is_none() {
        match graph_request_item(&drive_ref.item_url(&row.item_id), ctx.token).await {
            Ok(item_meta) => {
                let mut patched = row.clone();
                patched.size = meta.len() as i64;
                patched.local_mtime_ms = mtime_ms_of(meta).unwrap_or(0);
                patched.local_hash = Some(hash.clone());
                patched.remote_hash = remote_hash(&item_meta).map(str::to_string);
                if patched.remote_hash.as_deref() == Some(hash.as_str()) {
                    // Server content == local content → verified
                    // baseline, no transfer needed.
                    patched.prev_hash = Some(hash.clone());
                    manifest_upsert_file(ctx.conn, &patched);
                    return;
                }
                manifest_upsert_file(ctx.conn, &patched);
                enqueue_upload(
                    ctx,
                    drive_ref,
                    root_item_id,
                    view,
                    child_rel,
                    path,
                    meta,
                    Some(&patched),
                );
                return;
            }
            Err(_) => {} // meta fetch failed → fall through to the upload
        }
    }
    manifest_update_local_meta(
        ctx.conn,
        &row.item_key,
        meta.len() as i64,
        mtime_ms_of(meta).unwrap_or(0),
        Some(&hash),
    );
    enqueue_upload(
        ctx,
        drive_ref,
        root_item_id,
        view,
        child_rel,
        path,
        meta,
        Some(&row),
    );
}

/// Top-level files of the shared root (req. safety-C): local edits of
/// ALREADY-SYNCED files are uploaded in place — the row carries the
/// remote item id, no folder resolution is needed. Brand-new files at
/// that level have no remote destination (the root merges many shared
/// sources) and stay local, with a notice.
pub(crate) async fn analyze_shared_root_files<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    dir: &Path,
) -> Result<(), String> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    let mut collected: Vec<(PathBuf, String, std::fs::Metadata)> = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| format!("readdir failed: {e}"))?
    {
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if meta.is_dir() {
            continue; // folders are covered by the per-entry walks
        }
        collected.push((
            entry.path(),
            entry.file_name().to_string_lossy().to_string(),
            meta,
        ));
    }
    ctx.pass_progress.begin_scan(collected.len() as u64);
    let excluded = ctx.excluded_ids();
    for (path, name, meta) in &collected {
        if ctx.cancelled() {
            ctx.pass_progress.end_scan();
            return Err(CANCELLED.to_string());
        }
        ctx.pass_progress.scan_finish_one();
        ctx.pass_progress.emit_throttled(&ctx.app);
        let Some(row) = manifest_by_local_path(ctx.conn, path) else {
            let _ = ctx.app.emit(
                "sync-progress",
                format!("shared-with-me: {name} is not synced — left as a local-only file"),
            );
            continue;
        };
        let Some(drive_ref) = DriveRef::from_tag(&row.drive_ref) else {
            continue;
        };
        analyze_local_file(
            ctx,
            &drive_ref,
            "", // unused: the row carries the remote item id
            &row.view,
            &row.rel_path,
            path,
            meta,
            &excluded,
        )
        .await;
    }
    ctx.pass_progress.emit(&ctx.app, "analyze", None);
    ctx.pass_progress.end_scan();
    Ok(())
}

pub(crate) async fn analyze_local_tree<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    drive_ref: &DriveRef,
    root_item_id: &str,
    local_root: &Path,
    rel_prefix: &str,
    view: &str,
) -> Result<(), String> {
    info!("analyze local: scanning {rel_prefix:?} under {local_root:?}");
    // One fetch for the whole tree (the per-file helper takes a slice —
    // ctx.excluded_ids() clones the list on every call).
    let excluded = ctx.excluded_ids();

    // Phase 1 — COLLECT: stat-only walk of the local tree. The total is
    // the real file count → the scan percent is honest, 100 % = every
    // file visited.
    let mut collected: Vec<(PathBuf, String, std::fs::Metadata)> = Vec::new();
    let mut stack: Vec<(PathBuf, String)> =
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
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            if meta.is_dir() {
                stack.push((path, child_rel));
                continue;
            }
            collected.push((path, child_rel, meta));
        }
    }
    ctx.pass_progress.begin_scan(collected.len() as u64);

    // Phase 2 — PROCESS with percent (hashes on demand; the cache keeps
    // repeats free).
    let mut last_scan_emit = std::time::Instant::now();
    for (path, child_rel, meta) in &collected {
        if ctx.cancelled() {
            ctx.pass_progress.end_scan();
            return Err(CANCELLED.to_string());
        }
        ctx.pass_progress.scan_finish_one();
        ctx.pass_progress.emit_throttled(&ctx.app);
        emit_scanning(ctx, child_rel, &mut last_scan_emit);
        analyze_local_file(
            ctx,
            drive_ref,
            root_item_id,
            view,
            child_rel,
            path,
            meta,
            &excluded,
        )
        .await;
    }
    // Scan complete: 100 % of the collected files processed.
    ctx.pass_progress.emit(&ctx.app, "analyze", None);
    ctx.pass_progress.end_scan();
    Ok(())
}

/// Enqueue an UploadFile task for one local file.
pub(crate) fn enqueue_upload<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
    drive_ref: &DriveRef,
    root_item_id: &str,
    view: &str,
    child_rel: &str,
    path: &Path,
    meta: &std::fs::Metadata,
    row: Option<&ManifestRow>,
) {
    let (parent_rel, file_name) = match child_rel.rsplit_once('/') {
        Some((d, n)) => (d.to_string(), n.to_string()),
        None => (String::new(), child_rel.to_string()),
    };
    let rel_root = if view == "my-files" {
        ""
    } else {
        child_rel.split('/').next().unwrap_or("")
    };
    let file_key = match row {
        Some(r) => r.item_key.clone(),
        None => format!("path:{}", path.to_string_lossy()),
    };
    let reason = match row {
        Some(_) => "local-changed",
        None => "local-new",
    };
    pool_put(
        ctx.conn,
        &SyncTask::new(
            file_key,
            TaskKind::UploadFile,
            json!({
                "view": view,
                "drive_tag": drive_ref.tag(),
                "rel_path": child_rel,
                "local_path": path.to_string_lossy(),
                "parent_rel": parent_rel,
                "rel_root": rel_root,
                "root_item_id": root_item_id,
                "file_name": file_name,
                "size": meta.len(),
                "mtime_ms": mtime_ms_of(meta).unwrap_or(0),
                "item_id": row.map(|r| r.item_id.clone()),
            }),
            reason,
        ),
    );
}
