# Change Plan: Remove Path Migration (absolute-path contract)

Source request: user — *"найди все похожие методы связанные с миграцией
путей из контейнера в хост и составь changeplan по их удалению; удали
также использование переменной HOME: путь, выбранный для синхронизации,
должен храниться абсолютным без дополнительных преобразований, и все
манипуляции с файлами должны производиться относительно этого пути"*.

Status: PROPOSED — awaiting approval.

## 1. Contract (what the code must guarantee)

- The sync folder path is chosen by the user via the native directory
  picker and stored **ABSOLUTE and VERBATIM** (`syncDirs` in the store,
  `SyncSettings`, manifest `local_path`).
- NO code component may translate, prefix, or otherwise transform
  stored paths — every file operation (engine walks, executor,
  portal open, tray) uses the stored absolute path as-is.
- The app never reads `HOME`/`$HOME` for path decisions.

## 2. Inventory: path-migration code to DELETE

| # | Item | Location |
|---|---|---|
| M1 | `migrate_container_paths` — rewrites settings `syncDirs` (`/srv/…`, `//sensey/…` → `$HOME/…`) and manifest `local_path` rows; clears the task pool | `commands.rs` (fn + helper imports `Arc/StdMutex` if unused elsewhere) |
| M2 | The `migrate_container_paths(app.handle())` call in the setup hook | `lib.rs` |
| M3 | `HOME` env read inside the (deleted) migration — plus the compose `HOME=/home/${USER}` env: with M1/M2 gone the APP no longer reads `HOME` for any path decision; the container env stays only as the toolchain/WebKit convenience and the mounts keep the `~/`-style sources with absolute container targets (dev plumbing, not app logic) | `docker-compose.yaml` |
| M4 | The mountinfo path-translation family (`resolve_host_path`, `unescape_mount_path`) — ALREADY removed earlier; verified absent | — |

Verified NOT related (kept): `migrate_kind_column` / `migrate_hash_columns`
(manifest SCHEMA migrations — version upgrades, not path translation);
the localStorage → store migration of unchecked IDs (IDs, not paths).

## 3. Behavior after removal

- A folder chosen natively (`/home/user/…` or any absolute path) is
  stored and used verbatim, both natively and in the dev container (the
  container mounts make the same absolute paths exist).
- No startup rewriting: the first boot after this change uses the
  stored paths as they are. Any legacy `/srv/…` rows (if present) are
  re-picked once by the user via the folder picker.
- `resolve_host_path`/portal translation stays removed: the stored path
  IS the host path (the AppImage and native runs are the same process
  context).

## 4. Files touched

- `src-tauri/src/commands.rs` — delete `migrate_container_paths` (and
  now-unused imports).
- `src-tauri/src/lib.rs` — delete the setup call.
- `docker-compose.yaml` — delete the `HOME=/home/${USER}` env line;
  mounts keep `~/` sources and absolute container targets.

## 5. Tests

- Existing engine tests unaffected (they never called the migration).
- Manual: boot after the change — no `settings: migrated…` /
  `manifest: migrated…` log lines; pick a folder → stored verbatim;
  sync, conflict flows unchanged.

# Change Plan: System Tray Integration (status, background mode, window & sync control)

Source request: user — tray icon that must: (1) show sync status,
(2) let the app run without an open main window, (3) offer a menu to
open the main window, (4) offer a button to stop/start sync,
(5) show whether sync is running or stopped.

Status: IN PROGRESS — the only remaining plan; everything else in this
file (backend auth, test plan, safety revisions) is implemented and has
been removed from here (see git history and code comments).

Done so far: tray assets (`tray-running.png` / `tray-paused.png`),
`tray-icon` + `image-png` features and `tauri-plugin-single-instance`
in Cargo.toml, the full `src-tauri/src/tray.rs` (presentation mapping,
listen_any hooks, toggle, window open/recreate), and the
`start_engine` / `stop_engine` / `sync_settings_from_store` extraction
in commands.rs.

Remaining: lib.rs wiring (mod tray, tray setup, single-instance plugin,
`RunEvent::ExitRequested` prevention, build+run refactor), the frontend
`sync-state-changed` listener, presentation-mapping tests, full test
run.

## 1. Current state (code-checked)

- **Backend auth is live**: tokens, the refresh loop and the durable
  session (`auth.json`) live in the Rust `auth` module; the engine runs
  with no webview at all. `sync_start` awaits `ensure_fresh` and reads
  the token slot — no webview involved.
- **Two window labels**: the main window (tauri.conf, title "onedrive",
  label "main") and the login window `"signin"` (created by
  `auth_login`, closes itself). Close handling applies to the main
  window only.
- No tray yet: closing the main window exits the app
  (last-window-close default), killing the background engine. The app
  exit needs `RunEvent::ExitRequested` prevention (code `None` =
  window-close initiated; an explicit `app.exit(0)` passes a code and
  is not prevented).
- `tauri` has no `tray-icon` feature; no single-instance guard.
- Settings live in the store file `onedrive.json` (app data dir; the
  frontend uses keys `syncRunning`, `syncDirs` = `{my-files,
  shared-with-me}`, `uncheckedSyncIds`) — the store plugin exposes a
  Rust-side API (`StoreExt`) with the same base dir and keys.
- The engine already emits the tray's data: `sync-progress-percent`
  (phase, percent, done/total) and `sync-current` (file being
  transferred) — Rust-side listeners (`app.listen_any`) can drive the
  tray without touching the frontend.
- The frontend toggle flow (`handleToggleSync`) persists `syncRunning`
  and calls `sync_start`/`sync_stop` — after the refactor these wrap
  shared plain-Rust functions the tray reuses.
- The app runs natively on Wayland (KDE): the tray uses the
  StatusNotifierItem protocol (appindicator) — provided by KDE Plasma;
  the container only builds, the dev app runs on the host.

## 2. Design

### R2 — run without an open window (destroy, don't hide)

- Closing the main window DESTROYS the webview (no prevent_close): the
  frontend state dies with it and is rebuilt on the next open (boot:
  `auth_status` → signed-in UI; store-restored settings).
- The app must NOT exit: `.build()` + `.run(|app, event| ...)` and
  `RunEvent::ExitRequested { code: None, .. } → api.prevent_exit()`
  (a window-close initiated exit passes no code; the tray's explicit
  `app.exit(0)` does and terminates normally).
- The engine, auth refresh loop and tray all live in Rust and continue.

### R1+R5 — status display (icon + tooltip), Rust-side state

- Tray built in `lib.rs` setup (`tauri::tray::TrayIconBuilder`,
  `tray-icon` feature): icon + tooltip + menu.
- State is driven ENTIRELY in Rust (no frontend controller):
  - **running** — the `SyncEngine.running` flag (Arc, managed): set by
    `start_engine`/`stop_engine` (both the commands and the tray
    toggle go through them);
  - **busy + label** — `app.listen_any("sync-progress-percent")`
    (phase != "idle" → busy) and `app.listen_any("sync-current")`
    (the file label): the same emissions the status bar already
    consumes;
  - **signed-out** — `AuthState` reports it: with no session the tray
    shows "stopped / sign-in required" and "Start sync" fails fast
    with a clear error.
- Three presentation states: **Running, idle** (colored icon, tooltip
  "Sync running"); **Running, pass in progress** (tooltip "Syncing:
  <file>"); **Stopped** (grayscale icon, tooltip "Sync stopped").
- Assets: two 32×32 PNG variants under `src-tauri/icons/`
  (`tray-running.png`, `tray-paused.png` — grayscale derived from the
  app icon).
- State → (icon, tooltip, menu label) mapping: one pure Rust function
  (unit-tested), applied through the managed `TrayState` handle.

### R3 — open the main window

- Menu item "Open OneDrive":
  - the window object still exists but hidden → `show()` + `set_focus()`;
  - the window was destroyed (closed earlier) → recreate it with
    `WebviewWindowBuilder::from_config(app, &config.windows[0])` — the
    frontend boots fresh (auth status, store-restored settings).
- `tauri-plugin-single-instance` (new dependency): a second launch
  focuses/shows the existing window instead of starting a second engine
  on the same sync folders.

### R4 — stop/start sync from the tray (Rust-direct)

- Refactor: the bodies of the `sync_start`/`sync_stop` commands move
  into plain-Rust `start_engine(...)` / `stop_engine(...)` (the commands
  become thin wrappers) — the tray toggle calls the same functions.
- The tray toggle (menu item):
  1. reads `syncRunning` (+ `syncDirs`, `uncheckedSyncIds` when
     starting) from the store Rust API;
  2. flips the flag and persists it;
  3. starts/stops the engine via the shared functions;
  4. emits `sync-state-changed` so an OPEN frontend keeps its UI in
     sync (the frontend adds one listener setting `syncRunning`).
- Signed-out: `start_engine` fails on `ensure_fresh` ("not signed in")
  — the tray stays "stopped"; the menu item could show
  "Sign in required" via the auth state.
- The frontend toggle path is unchanged and converges on the same
  functions, so both entry points stay consistent.

### Menu

```
Open OneDrive
─────────────
Stop sync | Start sync     (label follows state)
─────────────
Quit
```

## 3. Files touched

- `src-tauri/Cargo.toml` — `tray-icon` feature, `tauri-plugin-single-instance`.
- `src-tauri/src/lib.rs` — `.build()` + `.run(RunEvent)` with exit
  prevention, tray setup, single-instance, main-window close handling.
- `src-tauri/src/tray.rs` (new) — `TrayState` (managed handle: icon,
  menu items, tooltip), the pure state→presentation mapping, the
  `listen_any` hooks, the toggle handler.
- `src-tauri/src/commands.rs` — `start_engine`/`stop_engine` extraction.
- `src-tauri/icons/tray-running.png`, `tray-paused.png` (new assets).
- `src/App.tsx` — one listener for `sync-state-changed` (tray-driven
  toggle syncs the UI); no tray controller needed (the state is
  Rust-side).

## 4. Tests

- Rust: the pure state→(icon, tooltip, menu label) mapping — running
  idle/busy, stopped, signed-out; the toggle handler against the store
  Rust API (mock settings: flip → persisted → engine started/stopped).
- Existing engine tests keep passing (`start_engine`/`stop_engine` are
  the same code paths).
- Manual acceptance checklist (real desktop):
  1. close the window → webview destroyed, app keeps running, tray icon
     present, sync continues;
  2. tray "Open OneDrive" → the window is recreated and boots straight
     to the signed-in UI;
  3. tray "Stop sync" → engine stops, tray shows the paused icon and
     "Start sync"; the stopped state persists across restarts;
  4. tray "Start sync" → engine runs again, tray flips back;
  5. tray "Quit" → the process exits fully;
  6. launching a second instance focuses the existing window.

