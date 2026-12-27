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

//! Tauri commands exposed to the frontend.

use crate::engine::{SyncDirsConfig, SyncEngine, SyncSettings};
use crate::graph::{DriveRef, http_client};
use crate::shared_list::CachedSharedList;
use serde_json::Value;
use std::sync::{Arc, Mutex as StdMutex};
use std::sync::atomic::Ordering;
use log::info;
use tauri::{AppHandle, Emitter, Runtime, State};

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

/// Start (or restart) the background sync engine. The token comes from
/// the backend auth state (kept fresh by the auth module).
#[tauri::command]
pub async fn sync_start(
    settings: SyncSettings,
    engine: State<'_, SyncEngine>,
    auth: State<'_, crate::auth::AuthState>,
    app: AppHandle,
) -> Result<(), String> {
    start_engine(&app, &engine, &auth, settings).await
}

/// The engine start shared by the command and the tray toggle.
pub(crate) async fn start_engine(
    app: &AppHandle,
    engine: &SyncEngine,
    auth: &crate::auth::AuthState,
    settings: SyncSettings,
) -> Result<(), String> {
    // Make sure a fresh access token is in the slot before the engine
    // reads it (a no-op when the auth loop just refreshed).
    auth.shared().ensure_fresh(app).await?;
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
            crate::auth::AuthState(auth.shared()),
        ),
        app.clone(),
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
    stop_engine(&engine);
    Ok(())
}

/// The engine stop shared by the command and the tray toggle.
pub(crate) fn stop_engine(engine: &SyncEngine) {
    engine.running.store(false, Ordering::Relaxed);
    if let Some(handle) = engine
        .handle
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        handle.abort();
    }
}

/// Read the persisted sync settings from the store file (the same
/// `onedrive.json` the frontend uses) — the tray toggle's data source.
pub(crate) fn sync_settings_from_store<R: Runtime>(
    app: &AppHandle<R>,
) -> SyncSettings {
    use tauri_plugin_store::StoreExt;
    let empty = serde_json::json!({});
    let read = |key: &str| -> Value {
        app.store("onedrive.json")
            .ok()
            .and_then(|store| store.get(key))
            .unwrap_or_else(|| empty.clone())
    };
    let dirs = read("syncDirs");
    SyncSettings {
        my_files_dir: dirs["my-files"].as_str().map(str::to_string),
        shared_with_me_dir: dirs["shared-with-me"].as_str().map(str::to_string),
        excluded_ids: read("uncheckedSyncIds")
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    }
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

/// Percent-encode a path into a `file://` URI. Escapes everything
/// outside the unreserved set plus `/` — German umlauts and spaces in
/// file names must not break the URI.
fn file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// One-time migration: settings and manifest rows saved while the app
/// ran in the container hold non-existent paths (`/srv/…`, old
/// mountinfo artifacts like `//sensey/…`). For every path that does not
/// exist on disk but `<HOME>/<basename>` does, rewrite it to the home
/// path — IDENTICAL in the container and in a native prod run, and
/// always ABSOLUTE. Stale pool tasks (old payloads) are dropped; the
/// next pass re-decides everything with the fresh rows.
pub(crate) fn migrate_container_paths(app: &tauri::AppHandle) {
    use crate::manifest::{manifest_rows_for_view, manifest_upsert_file, open_manifest_db};
    use crate::task::{pool_all, pool_remove};
    use tauri_plugin_store::StoreExt;
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    if !home.starts_with('/') {
        return; // absolute paths only
    }
    let home = home.trim_end_matches('/').to_string();

    // --- settings: syncDirs ---
    if let Ok(store) = app.store("onedrive.json") {
        if let Some(Value::Object(dirs)) = store.get("syncDirs") {
            let mut migrated = serde_json::Map::new();
            let mut changed = false;
            for (key, value) in dirs {
                if let Some(p) = value.as_str() {
                    let basename = p.rsplit('/').next().unwrap_or_default().to_string();
                    let home_variant = format!("{home}/{basename}");
                    let replacement = if std::fs::metadata(p).is_ok() {
                        None
                    } else if !basename.is_empty()
                        && std::fs::metadata(&home_variant).is_ok()
                    {
                        changed = true;
                        Some(home_variant)
                    } else {
                        None
                    };
                    migrated.insert(
                        key.clone(),
                        Value::String(replacement.unwrap_or_else(|| p.to_string())),
                    );
                } else {
                    migrated.insert(key, value);
                }
            }
            if changed {
                let _ = store.set("syncDirs", Value::Object(migrated));
                let _ = store.save();
                info!("settings: migrated legacy container paths to home paths");
            }
        }
    }

    // --- manifest rows: local_path prefixes ---
    let conn = match open_manifest_db(app) {
        Ok(c) => Arc::new(StdMutex::new(c)),
        Err(_) => return,
    };
    let mut manifest_changed = false;
    for view in ["my-files", "shared-with-me"] {
        for mut row in manifest_rows_for_view(&conn, view) {
            if !row.local_path.starts_with("/srv/") {
                continue;
            }
            let new_path = format!("{home}{}", &row.local_path[4..]);
            if !std::path::Path::new(&new_path).is_absolute()
                || !std::fs::metadata(&new_path).is_ok()
            {
                continue;
            }
            row.local_path = new_path;
            manifest_upsert_file(&conn, &row);
            manifest_changed = true;
        }
    }
    if !manifest_changed {
        return;
    }
    info!("manifest: migrated legacy container paths to home paths");
    // Stale tasks reference the old paths in their payloads — drop them;
    // the next pass re-decides every file from the fresh rows.
    for task in pool_all(&conn) {
        pool_remove(&conn, &task.file_key);
    }
}

/// Open a URI through the HOST session: xdg-desktop-portal first (the
/// reliable route from containers), xdg-open and gio as fallbacks.
/// `local_fallback` is the path visible INSIDE this process (the bind
/// mount) for the xdg-open/gio fallbacks — the portal needs the HOST
/// path in `uri`, but the container-side tools only see `/srv/…`.
/// The host session bus only accepts connections from the uid that owns
/// it, and the app may run as root — so every helper call drops
/// privileges to the bus owner's uid via setpriv.
fn open_via_host(uri: &str, local_fallback: Option<&str>) -> Result<(), String> {
    use std::process::Command;

    // unix:path=/run/user/<uid>/bus → <uid>
    let addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let uid = addr
        .split("/run/user/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("1000")
        .to_string();

    // setpriv is ONLY for a root-run process dropping privileges to the
    // bus owner. The app now runs AS the host user (uid 1000) — setpriv
    // would fail (setgroups is not permitted for non-root) and is
    // unnecessary.
    let run = |prog: &str, args: &[&str]| -> Result<std::process::Output, String> {
        let same_uid = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .ok()
            .and_then(|addr| {
                addr.split("/run/user/")
                    .nth(1)
                    .and_then(|rest| rest.split('/').next())
                    .map(|bus_uid| bus_uid.to_string())
            })
            .map(|bus_uid| bus_uid == uid)
            .unwrap_or(true);
        if same_uid {
            return Command::new(prog)
                .args(args)
                .output()
                .map_err(|e| format!("spawn {prog} failed: {e}"));
        }
        Command::new("setpriv")
            .args(["--reuid", &uid, "--regid", &uid, "--clear-groups"])
            .arg(prog)
            .args(args)
            .output()
            .map_err(|e| format!("spawn {prog} failed: {e}"))
    };

    // 1) xdg-desktop-portal (host) — the reliable route from containers.
    // NOTE the doubled segment: gdbus splits the argument at the LAST
    // dot into interface + method, so the interface is
    // org.freedesktop.portal.OpenURI and the METHOD is OpenURI.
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
            "org.freedesktop.portal.OpenURI.OpenURI",
            "",   // parent window
            uri,  // uri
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
    let fallback = local_fallback.unwrap_or(uri);
    if let Ok(out) = run("xdg-open", &[fallback]) {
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
    if let Ok(out) = run("gio", &["open", fallback]) {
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

/// Open a http(s) URL in the HOST's default browser (see `open_via_host`).
#[tauri::command]
pub async fn open_url_externally(url: String) -> Result<(), String> {
    open_via_host(&url, None)
}

/// Open a local file with the OS default application using the local
/// toolchain (gio → xdg-open → kde-open). This is the NATIVE path: the
/// app runs on the host, the path is directly resolvable and the
/// default app for the MIME type launches on the spot.
fn open_via_local_tools(path: &str) -> Result<(), String> {
    use std::process::Command;
    let run = |prog: &str, args: &[&str]| -> Result<std::process::Output, String> {
        Command::new(prog)
            .args(args)
            .output()
            .map_err(|e| format!("spawn {prog} failed: {e}"))
    };
    for (prog, args) in [
        ("gio", vec!["open", path]),
        ("xdg-open", vec![path]),
        ("kde-open", vec![path]),
    ] {
        match run(prog, &args) {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                log::info!(
                    "[onedrive] {prog} open failed: {} {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Err(e) => log::info!("[onedrive] {prog} unavailable: {e}"),
        }
    }
    Err("no local file opener available (gio/xdg-open/kde-open)".into())
}

/// Open a LOCAL file with the host's default application (the default
/// editor for its MIME type). Used when the clicked file already exists
/// in the sync folder — the local copy replaces the web redirect.
///
/// - NATIVE build: the file is opened directly (gio/xdg-open), the
///   default app launches on the spot.
/// - CONTAINER dev build: the file lives on a bind mount (`/srv/…` ↔
///   `~/…`, injected via `ONEDRIVE_HOST_*`), so the host session is
///   reached through xdg-desktop-portal with the HOST path; when the
///   host lacks an OpenURI portal implementation the error surfaces and
///   the frontend falls back to the web URL.
#[tauri::command]
pub async fn open_local_file(path: String) -> Result<(), String> {
    if !std::path::Path::new(&path).exists() {
        return Err(format!("local file not found: {path}"));
    }
    // The container and a native run use IDENTICAL paths for the sync
    // folders — no translation needed. The host portal (OpenURI) is the
    // reliable route from the container; the local tools are the native
    // route. Both receive the same path.
    open_via_host(&file_uri(&path), Some(&path)).or_else(|e| {
        log::warn!("[onedrive] host open failed ({e}) — falling back to local tools");
        open_via_local_tools(&path)
    })
}

/// Resolve the LOCAL path of a synced file by its drive item id — the
/// manifest is authoritative (works for search results too, where the
/// folder-relative presence map does not apply). `None` when the file
/// was never synced. Shared entries must pass the REMOTE item id (the
/// manifest keys them by the remote item, not the sharedWithMe id).
#[tauri::command]
pub async fn local_path_for_item(
    app: tauri::AppHandle,
    item_id: String,
) -> Result<Option<String>, String> {
    let conn = crate::manifest::open_manifest_db(&app)?;
    let mut stmt = conn
        .prepare(
            "SELECT local_path FROM manifest
             WHERE item_id = ?1 AND kind = 'file' LIMIT 1",
        )
        .map_err(|e| e.to_string())?;
    let path: Option<String> = stmt
        .query_row([&item_id], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other.to_string()),
        })?;
    // A row is not proof the copy is on disk (a pending restore, an
    // excluded item mid-cleanup) — only an existing file counts.
    match path {
        Some(p) if std::path::Path::new(&p).exists() => Ok(Some(p)),
        _ => Ok(None),
    }
}
