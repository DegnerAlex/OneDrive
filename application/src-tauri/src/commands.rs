//! Tauri commands exposed to the frontend.

use crate::engine::{SyncDirsConfig, SyncEngine, SyncSettings};
use crate::graph::{DriveRef, http_client};
use crate::shared_list::CachedSharedList;
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Emitter, State};

/// Build the shared list in the background, cache it and emit
/// "shared-list-updated" when done.
#[tauri::command]
pub async fn graph_preload_shared_list(
    access_token: String,
    engine: State<'_, SyncEngine>,
    app: AppHandle,
) -> Result<(), String> {
    let shared_cache = engine.shared_cache_clone();
    tokio::spawn(async move {
        match crate::shared_list::build_shared_list(&access_token, &shared_cache).await {
            Ok(items) => {
                let _ = app.emit("shared-list-updated", items.len());
            }
            Err(e) => log::error!("[onedrive] rust preload failed: {e}"),
        }
    });
    Ok(())
}

/// Return the cached list, or null when missing/older than TTL.
#[tauri::command]
pub async fn graph_shared_list(
    engine: State<'_, SyncEngine>,
) -> Result<Option<CachedSharedList>, String> {
    Ok(engine.shared_cache_get_fresh().await)
}

/// Start (or restart) the background sync engine.
#[tauri::command]
pub async fn sync_start(
    access_token: String,
    settings: SyncSettings,
    engine: State<'_, SyncEngine>,
    app: AppHandle,
) -> Result<(), String> {
    engine.running.store(false, Ordering::Relaxed);
    if let Some(handle) = engine
        .handle
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        handle.abort();
    }
    *engine.excluded.lock().unwrap_or_else(|p| p.into_inner()) = settings.excluded_ids.clone();
    *engine.dirs.lock().unwrap_or_else(|p| p.into_inner()) = SyncDirsConfig {
        my_files_dir: settings.my_files_dir.clone(),
        shared_with_me_dir: settings.shared_with_me_dir.clone(),
    };
    *engine.token.lock().unwrap_or_else(|p| p.into_inner()) = access_token.clone();
    engine.epoch.fetch_add(1, Ordering::Relaxed);
    engine.running.store(true, Ordering::Relaxed);
    let handle = tokio::spawn(crate::engine::run_engine(
        engine.token.clone(),
        (
            engine.excluded.clone(),
            engine.dirs.clone(),
            engine.epoch.clone(),
            engine.tombstones.clone(),
            engine.shared_cache_arc(),
            engine.renames.clone(),
        ),
        app,
        engine.running.clone(),
    ));
    *engine.handle.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
    Ok(())
}

/// Hot-swap settings while the engine runs: new exclusions / target
/// folders apply on the next pass, and the engine wakes immediately.
#[tauri::command]
pub async fn sync_update_settings(
    settings: SyncSettings,
    engine: State<'_, SyncEngine>,
) -> Result<(), String> {
    *engine.excluded.lock().unwrap_or_else(|p| p.into_inner()) = settings.excluded_ids;
    *engine.dirs.lock().unwrap_or_else(|p| p.into_inner()) = SyncDirsConfig {
        my_files_dir: settings.my_files_dir,
        shared_with_me_dir: settings.shared_with_me_dir,
    };
    engine.epoch.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Hot-swap the access token without restarting the engine (called by
/// the frontend on a timer and on "sync-need-token").
#[tauri::command]
pub async fn sync_set_token(
    access_token: String,
    engine: State<'_, SyncEngine>,
) -> Result<(), String> {
    *engine.token.lock().unwrap_or_else(|p| p.into_inner()) = access_token;
    Ok(())
}

/// Full re-sync (req. parity-9 / local-storage-2): drop and rebuild
/// every sync structure — the task pool, the manifest, the delta links
/// and the hash history are cleared; the next pass does a full two-sided
/// walk and re-seeds fresh deltaLinks. Preferences (folders, unchecked
/// items) are untouched.
#[tauri::command]
pub async fn sync_resync(engine: State<'_, SyncEngine>, app: AppHandle) -> Result<(), String> {
    use crate::manifest::open_manifest_db;
    let conn = open_manifest_db(&app)?;
    conn.execute_batch(
        "DELETE FROM tasks;
         DELETE FROM manifest;
         DELETE FROM hash_history;
         DELETE FROM state;",
    )
    .map_err(|e| format!("resync: {e}"))?;
    // Wake the engine: the next pass rebuilds everything from scratch.
    engine.epoch.fetch_add(1, Ordering::Relaxed);
    log::info!("[onedrive] full re-sync requested: sync structures cleared");
    Ok(())
}

/// Stop the background sync engine.
#[tauri::command]
pub async fn sync_stop(engine: State<'_, SyncEngine>) -> Result<(), String> {
    engine.running.store(false, Ordering::Relaxed);
    if let Some(handle) = engine
        .handle
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        handle.abort();
    }
    Ok(())
}

/// Stream a drive item to an arbitrary local path (the save dialog).
#[tauri::command]
pub async fn download_drive_file(
    drive_ref_tag: String,
    item_id: String,
    dest_path: String,
    access_token: String,
) -> Result<(), String> {
    let drive_ref = DriveRef::from_tag(&drive_ref_tag).ok_or("unknown drive reference")?;
    let url = drive_ref.content_url(&item_id);
    let resp = http_client()
        .get(&url)
        .bearer_auth(&access_token)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download {url} -> {}", resp.status()));
    }
    let mut file = tokio::fs::File::create(&dest_path)
        .await
        .map_err(|e| format!("create {dest_path:?} failed: {e}"))?;
    let mut resp = resp;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("read failed: {e}"))?
    {
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("write failed: {e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("flush failed: {e}"))?;
    Ok(())
}

/// For each relative path (within the view's sync folder) report whether
/// the file exists on local disk — powers the "local presence" column.
#[tauri::command]
pub async fn local_files_exist(dir: String, rel_paths: Vec<String>) -> Result<Vec<bool>, String> {
    let base = std::path::Path::new(&dir);
    Ok(rel_paths
        .iter()
        .map(|rel| base.join(rel).exists())
        .collect())
}

/// Open a URL in the HOST's default browser. The container has no
/// browser/gvfs, so we talk to the host's xdg-desktop-portal over the
/// mounted D-Bus session bus, with xdg-open/gio as fallbacks.
///
/// The host session bus only accepts connections from the uid that owns
/// it, and the app may run as root — so every helper call drops
/// privileges to the bus owner's uid via setpriv.
#[tauri::command]
pub async fn open_url_externally(url: String) -> Result<(), String> {
    use std::process::Command;

    // unix:path=/run/user/<uid>/bus → <uid>
    let addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let uid = addr
        .split("/run/user/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("1000")
        .to_string();

    let run = |prog: &str, args: &[&str]| -> Result<std::process::Output, String> {
        Command::new("setpriv")
            .args(["--reuid", &uid, "--regid", &uid, "--clear-groups"])
            .arg(prog)
            .args(args)
            .output()
            .map_err(|e| format!("spawn {prog} failed: {e}"))
    };

    // 1) xdg-desktop-portal (host) — the reliable route from containers.
    let portal = run(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.OpenURI",
            "",   // parent window
            &url, // uri
            "{}", // options
        ],
    );
    if let Ok(out) = portal {
        if out.status.success() {
            return Ok(());
        }
        log::warn!(
            "[onedrive] portal open failed: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    // 2) xdg-open (as the host user, $BROWSER of the host session applies)
    if let Ok(out) = run("xdg-open", &[&url]) {
        if out.status.success() {
            return Ok(());
        }
        log::warn!(
            "[onedrive] xdg-open failed: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    // 3) gio (last resort — fails without gvfs)
    if let Ok(out) = run("gio", &["open", &url]) {
        if out.status.success() {
            return Ok(());
        }
        return Err(format!(
            "gio open failed: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    Err("no URL opener available (gdbus/xdg-open/gio)".into())
}
