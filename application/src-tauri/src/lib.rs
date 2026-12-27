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

//! BolierplateTauri / OneDrive — Tauri backend entry point.

mod auth;
mod commands;
mod components;
mod delta;
mod engine;
mod hash;
mod manifest;
mod shared_list;
mod task;
pub(crate) mod tray;

// The Graph helpers keep their canonical `crate::graph` path.
pub use components::graph;

use engine::SyncEngine;
use shared_list::SharedListCache;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // A second launch must not start a second engine on the same
            // sync folders — focus the existing window instead.
            crate::tray::open_main(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Debug)
                .targets([
                    // stdout: visible via `docker compose logs -f application`
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    // also mirror into the webview devtools console
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Webview),
                    // persistent log file inside the container
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                        file_name: Some("onedrive".into()),
                    }),
                ])
                .build(),
        )
        .manage(SyncEngine::default())
        .manage(SharedListCache::default())
        .setup(|app| {
            // The backend owns the token lifecycle (auth.json + refresh
            // loop); the engine's token slot is refreshed in place.
            use tauri::Manager;
            let engine = app.state::<SyncEngine>();
            let auth_dir = app.path().app_data_dir()?;
            let auth_state = auth::AuthState::new(
                engine.token.clone(),
                auth_dir.join("auth.json"),
            );
            app.manage(auth_state.clone());
            tauri::async_runtime::spawn(auth::run(
                auth_state.shared(),
                app.handle().clone(),
            ));
            tray::setup(app.handle())?;
            commands::migrate_container_paths(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            auth::auth_configure,
            auth::auth_login,
            auth::auth_logout,
            auth::auth_access_token,
            auth::auth_status,
            commands::graph_preload_shared_list,
            commands::graph_shared_list,
            commands::sync_start,
            commands::sync_update_settings,
            commands::sync_stop,
            commands::sync_resync,
            commands::local_files_exist,
            commands::download_drive_file,
            commands::open_url_externally,
            commands::open_local_file,
            commands::local_path_for_item
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, event| match event {
            // Closing the LAST window (the tray keeps the app alive) must
            // not terminate the process; an explicit app.exit(0) from the
            // tray passes a code and terminates normally.
            tauri::RunEvent::ExitRequested { code: None, api, .. } => {
                api.prevent_exit();
            }
            _ => {}
        });
}
