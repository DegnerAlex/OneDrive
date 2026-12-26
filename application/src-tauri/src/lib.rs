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

mod commands;
mod components;
mod delta;
mod engine;
mod hash;
mod manifest;
mod shared_list;
mod task;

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
        .invoke_handler(tauri::generate_handler![
            commands::graph_preload_shared_list,
            commands::graph_shared_list,
            commands::sync_start,
            commands::sync_update_settings,
            commands::sync_set_token,
            commands::sync_stop,
            commands::sync_resync,
            commands::local_files_exist,
            commands::download_drive_file,
            commands::open_url_externally,
            commands::open_local_file,
            commands::local_path_for_item
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
