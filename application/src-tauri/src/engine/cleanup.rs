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

//! Local removals: unchecked items, RemoveLocal tasks, folder trees.

use super::*;
// ---------------------------------------------------------------------------
// Local removals (unchecked items, RemoveLocal tasks, tombstone cleanup)
// ---------------------------------------------------------------------------

/// Exclusion handling for a single synced file: drop its manifest row and
/// remove the local copy — or, when the user modified or created the file,
/// keep it under a marked `<name>.<hostname>.<mtime>` name instead.
///
/// The server is never touched here, by design: deleting the manifest row
/// is exactly what shields the remote item from the remote-deletion sweep
/// (`sweep_remote_deletions` only acts on manifest rows) and from
/// fs-watcher tombstones (they resolve via the manifest to "never synced").
pub(crate) async fn remove_unchecked_file(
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
            // Content check before deletion (req. safety-5): size+mtime
            // can miss an in-place edit. The hash cache makes this free
            // for unchanged files; a mismatch takes the Modified flow —
            // the user's content is kept under a marked backup name.
            if let Some(row) = manifest_by_item_key(conn, item_id.unwrap_or("")) {
                if let Ok(hash) = crate::hash::local_hash(target) {
                    let baseline = row.prev_hash.as_deref().or(row.local_hash.as_deref());
                    if let Some(base) = baseline {
                        if base != hash.as_str() {
                            manifest_delete(conn, &row.item_key);
                            rename_to_conflict_backup(target).await;
                            return Ok(());
                        }
                    }
                }
            }
            manifest_delete(conn, item_id.unwrap_or(""));
            return tokio::fs::remove_file(target)
                .await
                .map_err(|e| format!("delete failed: {e}"));
        }
        LocalFileState::Modified => {
            if let Some(row) = manifest_by_local_path(conn, target) {
                manifest_delete(conn, &row.item_key);
            }
            rename_to_conflict_backup(target).await;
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
    rename_to_conflict_backup(target).await;
    Ok(())
}

/// Remove a whole local folder for a remotely deleted item: modified
/// files inside are kept as marked backups, synced copies are deleted.
/// Manifest rows (and their hash history) die with the folder.
pub(crate) async fn remove_local_tree(
    conn: &Arc<StdMutex<rusqlite::Connection>>,
    target: &Path,
) -> Result<(), String> {
    // Walk the local tree and classify BEFORE dropping rows: a file
    // with a manifest row is a synced copy (engine-owned), a file
    // without one is either a modified-copy backup or NEVER-SYNCED
    // user content — both must survive (a remotely deleted folder must
    // not destroy content that never reached the server).
    let mut stack: Vec<PathBuf> = vec![target.to_path_buf()];
    let mut dirs: Vec<PathBuf> = vec![target.to_path_buf()];
    let mut synced: Vec<PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let p = entry.path();
            if p.is_dir() {
                dirs.push(p.clone());
                stack.push(p);
            } else if manifest_by_local_path(conn, &p).is_some() {
                synced.push(p);
            }
        }
    }
    // Drop rows FIRST — the invariant: a local file is deleted only
    // after its manifest row is gone.
    let target_str = target.to_string_lossy().to_string();
    manifest_delete_subtree(conn, &target_str);
    for file in &synced {
        let _ = tokio::fs::remove_file(file).await;
    }
    dirs.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    for d in &dirs {
        let _ = tokio::fs::remove_dir(d).await; // fails harmlessly while kept files remain
    }
    Ok(())
}

/// Remove a previously synced item from the local disk. Files the user
/// modified locally or created themselves are NOT deleted — they are
/// renamed to `<name>.<hostname>.<mtime>` so nothing is lost.
pub(crate) async fn delete_synced<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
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
    let mut server_sizes: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut stack: Vec<(String, std::path::PathBuf)> = vec![(root_url, target.to_path_buf())];
    let mut dirs_to_remove: Vec<std::path::PathBuf> = vec![target.to_path_buf()];
    while let Some((url, dir)) = stack.pop() {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        // Propagate listing failures: silently continuing would drop the
        // manifest rows while leaving the local copies behind (an
        // orphaned state the next pass could no longer clean up by id).
        let children = graph_paged(&url, ctx.token).await?;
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
                let _ = remove_unchecked_file(ctx.conn, &cpath, Some(&cid), Some(csize)).await;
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

/// Remove stale download temporaries (`*.part`) left behind by a killed
/// process (req. safety-3): analyze skips them and the watcher ignores
/// them, so nothing else would ever delete them. Passes are sequential,
/// so at pass start no `.part` can belong to a live transfer — every
/// one found is stale by definition.
pub(crate) async fn cleanup_part_files(dirs: &[String]) {
    for dir in dirs {
        let mut stack: Vec<PathBuf> = vec![PathBuf::from(dir)];
        while let Some(d) = stack.pop() {
            let Ok(mut entries) = tokio::fs::read_dir(&d).await else {
                continue;
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let p = entry.path();
                let Ok(meta) = entry.metadata().await else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(p);
                } else if p.to_string_lossy().ends_with(".part") {
                    let _ = tokio::fs::remove_file(&p).await;
                }
            }
        }
    }
}
