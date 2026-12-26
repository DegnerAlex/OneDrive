//! Tombstone processing (fs-watcher deletions) and the server-side
//! deletion sweep, incl. the req.-7 restore flow.

/// Enqueue the req.-7 restore: the local copy is gone but the server
/// still has (a changed) content — fetch it back into the original path
/// and tell the user why the file reappeared.
use super::*;
pub(crate) fn enqueue_restore<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
    view: &str,
    row: &ManifestRow,
    meta: Option<&Value>,
    reason: &str,
) {
    let drive_tag = row.drive_ref.clone();
    let mut payload = json!({
        "url": DriveRef::from_tag(&drive_tag)
            .map(|d| d.content_url(&row.item_id))
            .unwrap_or_default(),
        "target": row.local_path,
        "size": row.size.max(0) as u64,
        "label": row.rel_path,
        "item_id": row.item_id,
        "drive_tag": drive_tag,
        "etag": row.etag,
        "ctag": row.ctag,
        "remote_hash": meta.and_then(remote_hash),
        "conflict": false,
        "force": true,
        "view": view,
    });
    if let Some(m) = meta {
        payload["size"] = json!(
            m.get("size")
                .and_then(|v| v.as_u64())
                .unwrap_or(row.size.max(0) as u64)
        );
        payload["etag"] = json!(field_str(m, "eTag"));
        payload["ctag"] = json!(field_str(m, "cTag"));
    }
    pool_put(
        ctx.conn,
        &SyncTask::new(
            row.item_key.clone(),
            TaskKind::DownloadFile,
            payload,
            "restore-remote-changed",
        ),
    );
    let _ = ctx.app.emit(
        "sync-conflict-restore",
        json!({ "file": row.rel_path, "reason": reason }),
    );
}
/// Process tombstones recorded by the fs watcher: the user deleted these
/// files locally — remove them from the server when the remote version
/// still matches what we last synced, restore + notify when it changed
/// (req. remote-6/7), then clean up any local copy the download pass
/// resurrected.
pub(crate) async fn process_tombstones<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
) -> Result<(), String> {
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
                    info!(
                        "tombstone: remote copy changed — restoring: {}",
                        row.rel_path
                    );
                    // Remote changed since sync — restore its content
                    // into the original path and notify (req. remote-7).
                    enqueue_restore(
                        ctx,
                        &row.view,
                        &row,
                        Some(&meta),
                        "local deleted while remote changed",
                    );
                    // The row stays: the restore task refreshes it.
                    continue;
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
                ctx.tombstones
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(path.clone(), now_ms());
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
        let _ = ctx.app.emit(
            "sync-progress",
            format!("deleted on server: {}", row.rel_path),
        );
    }
    Ok(())
}
/// Files/folders deleted locally are deleted on the server too — but only
/// when the remote version still matches what we last synced (eTag/cTag)
/// AND the row belongs to the CURRENT sync folder: rows pointing outside
/// it are stale leftovers from a previous folder choice (the user MOVED
/// the sync target — they did not delete the files), so their server
/// copies must never be touched.
/// A changed remote copy is restored instead (req. remote-7).
/// Throttled per row via the shared `last_checked` map.
pub(crate) async fn sweep_remote_deletions<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    view: &str,
    dir: Option<&str>,
) -> Result<(), String> {
    let rows = manifest_rows_for_view(ctx.conn, view);
    let now = now_ms();
    info!("sweep {view}: {} rows", rows.len());
    for row in rows {
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        // Stale row from a previous sync folder: drop the row quietly,
        // keep the server copy.
        if let Some(dir) = dir {
            if !Path::new(&row.local_path).starts_with(dir) {
                info!(
                    "sweep {view}: row outside the sync folder — dropping row, server copy kept: {}",
                    row.rel_path
                );
                manifest_delete(ctx.conn, &row.item_key);
                continue;
            }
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
            info!("sweep: remote copy of {} changed — restoring", row.rel_path);
            enqueue_restore(
                ctx,
                view,
                &row,
                Some(&meta),
                "local deleted while remote changed",
            );
            continue; // row stays until the restore lands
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
        let _ = ctx.app.emit(
            "sync-progress",
            format!("{view}: deleted on server: {}", row.rel_path),
        );
    }
    Ok(())
}
