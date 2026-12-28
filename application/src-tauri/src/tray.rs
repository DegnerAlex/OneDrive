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

//! System tray: sync status, window control and sync start/stop —
//! fully Rust-side. The tray state is driven by the engine's own
//! emissions (`sync-progress-percent`, `sync-current`, listened via
//! `listen_any`) and the engine's running flag, so it works with the
//! main window closed (the webview is destroyed, the app continues).

use crate::commands::{start_engine, stop_engine, sync_settings_from_store};
use crate::engine::SyncEngine;
use log::{info, warn};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIcon;
use serde_json::Value;
use tauri::{AppHandle, Emitter, Listener, Manager, Runtime, Wry};

pub(crate) const TRAY_ICON_RUNNING: &[u8] = include_bytes!("../icons/tray-running.png");
pub(crate) const TRAY_ICON_PAUSED: &[u8] = include_bytes!("../icons/tray-paused.png");
const MAIN_WINDOW_LABEL: &str = "main";
const LOGIN_WINDOW_LABEL: &str = "signin";

// ---------------------------------------------------------------------------
// Pure presentation mapping (unit-tested)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayIconKind {
    Running,
    Paused,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TrayPresentation {
    pub icon: TrayIconKind,
    pub tooltip: String,
    pub toggle_label: &'static str,
}

/// State → presentation: running+busy = "Syncing: <file>", running idle
/// = "Sync running", everything else (not running / signed out) =
/// "Sync stopped" with the "Start sync" action.
pub(crate) fn presentation(
    running: bool,
    busy: bool,
    label: Option<&str>,
) -> TrayPresentation {
    match (running, busy) {
        (true, true) => TrayPresentation {
            icon: TrayIconKind::Running,
            tooltip: format!(
                "Synchronizing: {}",
                label.unwrap_or("…")
            ),
            toggle_label: "Stop synchronization",
        },
        (true, false) => TrayPresentation {
            icon: TrayIconKind::Running,
            tooltip: "Synchronization running".into(),
            toggle_label: "Stop synchronization",
        },
        _ => TrayPresentation {
            icon: TrayIconKind::Paused,
            tooltip: "Synchronization stopped".into(),
            toggle_label: "Start synchronization",
        },
    }
}

// ---------------------------------------------------------------------------
// Managed tray state
// ---------------------------------------------------------------------------

pub(crate) struct TrayState {
    tray: Mutex<Option<TrayIcon<Wry>>>,
    toggle_item: Mutex<MenuItem<Wry>>,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    busy: Mutex<bool>,
    label: Mutex<Option<String>>,
}

impl TrayState {
    pub(crate) fn apply<R: Runtime>(&self, app: &AppHandle<R>) {
        let running = self.running.load(Ordering::Relaxed);
        let busy = *self.busy.lock().unwrap_or_else(|p| p.into_inner());
        let label = self.label.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let p = presentation(running, busy, label.as_deref());
        if let Some(tray) = self.tray.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let bytes = match p.icon {
                TrayIconKind::Running => TRAY_ICON_RUNNING,
                TrayIconKind::Paused => TRAY_ICON_PAUSED,
            };
            if let Ok(image) = tauri::image::Image::from_bytes(bytes) {
                let _ = tray.set_icon(Some(image));
            }
            let _ = tray.set_tooltip(Some(p.tooltip.clone()));
        }
        if let Ok(item) = self.toggle_item.lock() {
            let _ = item.set_text(p.toggle_label);
        }
        let _ = app; // reserved: future app-side presentation tweaks
    }

    fn set_busy(&self, busy: bool, label: Option<String>) {
        *self.busy.lock().unwrap_or_else(|p| p.into_inner()) = busy;
        *self.label.lock().unwrap_or_else(|p| p.into_inner()) = label;
    }
}

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

/// Build the tray, hook the engine emissions and register the menu.
pub(crate) fn setup(app: &AppHandle<Wry>) -> Result<(), Box<dyn std::error::Error>> {
    let engine = app.state::<SyncEngine>();
    let running = engine.running.clone();
    let auth = app.state::<crate::auth::AuthState>().shared();

    let open_item = MenuItem::with_id(app, "open", "Open window", true, None::<&str>)?;
    let toggle_item =
        MenuItem::with_id(app, "toggle", "Start synchronization", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    // Separator before Quit: destructive/action cluster apart from the
    // status and toggle entries.
    let quit_separator = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(
        app,
        &[&open_item, &toggle_item, &quit_separator, &quit_item],
    )?;

    let tray = tauri::tray::TrayIconBuilder::with_id("tray")
        .icon(tauri::image::Image::from_bytes(TRAY_ICON_RUNNING)?)
        .tooltip("Synchronization stopped")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(move |app, event| {
            match event.id().as_ref() {
                "open" => open_main(app),
                "toggle" => {
                    let app = app.clone();
                    let auth = auth.clone();
                    tauri::async_runtime::spawn(async move {
                        toggle_sync(&app, crate::auth::AuthState(auth)).await;
                    });
                }
                "quit" => {
                    info!("tray: quit requested");
                    app.exit(0);
                }
                _ => {}
            }
        })
        .build(app)?;

    let state = TrayState {
        tray: Mutex::new(Some(tray)),
        toggle_item: Mutex::new(toggle_item),
        running,
        busy: Mutex::new(false),
        label: Mutex::new(None),
    };
    state.apply(app);
    app.manage(state);

    // The engine's own emissions drive busy/label — the same events the
    // status bar consumes, listened Rust-side via listen_any.
    let progress_app = app.clone();
    app.listen_any("sync-progress-percent", move |event| {
        let payload: Value = serde_json::from_str(event.payload()).unwrap_or(Value::Null);
        let phase = payload["phase"].as_str().unwrap_or("");
        let app = progress_app.clone();
        crate::tray::with_state(&app, |state| {
            let busy = phase == "analyze" || phase == "transfer";
            state.set_busy(busy, None);
            state.apply(&app.clone());
        });
    });
    let current_app = app.clone();
    app.listen_any("sync-current", move |event| {
        let payload: Value = serde_json::from_str(event.payload()).unwrap_or(Value::Null);
        let file = payload["file"].as_str().map(str::to_string);
        let app = current_app.clone();
        crate::tray::with_state(&app, |state| {
            state.set_busy(true, file);
            state.apply(&app.clone());
        });
    });

    Ok(())
}

/// Apply a tray-state operation through the managed handle (no-op when
/// the tray was not built).
pub(crate) fn with_state<R: Runtime>(
    app: &AppHandle<R>,
    f: impl FnOnce(&TrayState),
) {
    if let Some(state) = app.try_state::<TrayState>() {
        f(&state);
    }
}

/// Recreate the tray presentation from the current engine state.
pub(crate) fn apply(app: &AppHandle<Wry>) {
    with_state(app, |state| state.apply(app));
}

/// The sync start/stop entry point for the tray menu (Rust-direct: no
/// webview involved). Reads the persisted settings, flips the flag and
/// drives the engine through the same functions the commands use.
async fn toggle_sync(app: &AppHandle<Wry>, auth: crate::auth::AuthState) {
    let engine = app.state::<SyncEngine>();
    let running = engine.running.load(Ordering::Relaxed);
    if running {
        stop_engine(&engine);
        persist_running(app, false);
        info!("tray: sync stopped");
    } else {
        let settings = sync_settings_from_store(app);
        match start_engine(app, &engine, &auth, settings).await {
            Ok(()) => {
                persist_running(app, true);
                info!("tray: sync started");
            }
            Err(e) => {
                warn!("tray: sync start failed: {e}");
                // Keep the tray "stopped"; a signed-out start surfaces as
                // "not signed in".
                persist_running(app, false);
            }
        }
    }
    let _ = app.emit(
        "sync-state-changed",
        engine.running.load(Ordering::Relaxed),
    );
    apply(app);
}

/// Persist the running flag in the store file (the same key the
/// frontend uses), so the next boot restores the tray's decision.
fn persist_running(app: &AppHandle<Wry>, running: bool) {
    use tauri_plugin_store::StoreExt;
    if let Ok(store) = app.store("onedrive.json") {
        let _ = store.set("syncRunning", running);
        let _ = store.save();
    }
}

/// Show + focus the main window; recreate it when it was destroyed by a
/// previous close (the webview boots fresh and restores its state).
pub(crate) fn open_main(app: &AppHandle<Wry>) {
    match app.get_webview_window(MAIN_WINDOW_LABEL) {
        Some(window) => {
            let _ = window.show();
            let _ = window.set_focus();
        }
        None => {
            let window_config = app.config().app.windows.first().cloned();
            if let Some(config) = window_config {
                if let Err(e) = tauri::WebviewWindowBuilder::from_config(app, &config)
                    .expect("window config")
                    .build()
                {
                    warn!("tray: main window recreate failed: {e}");
                }
            }
        }
    }
    // The login window is not part of this flow — leave it alone.
    let _ = LOGIN_WINDOW_LABEL;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state → presentation mapping: running idle/busy, stopped,
    /// and signed-out (not running) all render the right tooltip,
    /// icon variant and toggle label.
    #[test]
    fn presentation_maps_all_tray_states() {
        // Running, idle.
        let p = presentation(true, false, None);
        assert_eq!(p.icon, TrayIconKind::Running);
        assert_eq!(p.tooltip, "Synchronization running");
        assert_eq!(p.toggle_label, "Stop synchronization");
        // Running, pass in progress — with and without a file label.
        let p = presentation(true, true, Some("doc.txt"));
        assert_eq!(p.icon, TrayIconKind::Running);
        assert_eq!(p.tooltip, "Synchronizing: doc.txt");
        assert_eq!(p.toggle_label, "Stop synchronization");
        let p = presentation(true, true, None);
        assert_eq!(p.tooltip, "Synchronizing: …");
        // Stopped wins over busy (the engine is not running).
        let p = presentation(false, true, Some("doc.txt"));
        assert_eq!(p.icon, TrayIconKind::Paused);
        assert_eq!(p.tooltip, "Synchronization stopped");
        assert_eq!(p.toggle_label, "Start synchronization");
        // Plain stopped.
        let p = presentation(false, false, None);
        assert_eq!(p.icon, TrayIconKind::Paused);
        assert_eq!(p.toggle_label, "Start synchronization");
    }
}
