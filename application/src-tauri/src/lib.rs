//! BolierplateTauri / OneDrive — Tauri backend entry point.

mod commands;
mod components;
mod engine;
mod manifest;
mod shared_list;

// The Graph helpers keep their canonical `crate::graph` path.
pub use components::graph;

use engine::SyncEngine;
use shared_list::SharedListCache;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Debug)
                .targets([
                    // stdout: visible via `docker compose logs -f application`
                    tauri_plugin_log::Target::new(
                        tauri_plugin_log::TargetKind::Stdout,
                    ),
                    // also mirror into the webview devtools console
                    tauri_plugin_log::Target::new(
                        tauri_plugin_log::TargetKind::Webview,
                    ),
                    // persistent log file inside the container
                    tauri_plugin_log::Target::new(
                        tauri_plugin_log::TargetKind::LogDir {
                            file_name: Some("onedrive".into()),
                        },
                    ),
                ])
                .build(),
        )
        .manage(SyncEngine::default())
        .manage(SharedListCache::default())
        .invoke_handler(tauri::generate_handler![
            commands::graph_preload_shared_list,
            commands::graph_shared_list,
            commands::sync_start,
            commands::sync_update_settings,
            commands::sync_set_token,
            commands::sync_stop,
            commands::local_files_exist,
            commands::download_drive_file,
            commands::open_url_externally
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
