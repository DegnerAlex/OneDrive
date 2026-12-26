# OneDrive

A **Microsoft OneDrive desktop client** built with Tauri 2 + Preact, developed entirely inside Docker containers.

The whole dev loop — the frontend (Vite dev server) and the native part (Rust / `cargo tauri dev`) — runs in Docker containers, so the host needs neither a Rust toolchain nor Node.js: just Docker and Docker Compose. The webview window is forwarded to the host (Wayland / X11), so the app opens as a regular window on your desktop.

## Features

### Authentication

- **Microsoft sign-in** — MSAL v5 (`@azure/msal-browser`), redirect flow with PKCE against the `common` authority; both personal and work/school accounts. Consent for all scopes happens on the first sign-in.
- **Delegated Graph scopes** — `User.Read`, `Files.ReadWrite`, `Files.ReadWrite.All`, `Sites.ReadWrite.All` (write scopes are required for uploads, `Sites.ReadWrite.All` covers SharePoint-backed shared folders), `offline_access` (refresh tokens for the background engine).
- **Persistent session** — the MSAL token cache lives in `localStorage` and survives app restarts; without a cached account a cookie-based silent SSO (`ssoSilent`) restores the session without interaction.
- **Token lifecycle** — silent renewal with a redirect fallback when interaction is required. The sync engine gets fresh tokens hot-swapped: it requests one via the `sync-need-token` event and the frontend also pushes a new token proactively every 45 minutes — no engine restart.

### File browser

- **Two views** — *My files* (the user's own drive) and *Shared with me*, the latter merged and deduplicated from three Graph sources: root shortcuts, direct sharing grants (`/me/drive/sharedWithMe`), and Office Graph insights (`/me/insights/shared`) for files shared via Teams/SharePoint.
- **Instant "Shared with me"** — right after sign-in the Rust backend rebuilds the shared list in the background and caches it (5 min TTL); the view opens from the cache and refreshes silently when the preload finishes. The JS side keeps its own 5-minute view cache so switching views is instant; the Refresh button bypasses it.
- **Navigation** — breadcrumbs with per-kind addressing: own-drive folders by path, shared folders by `driveId + itemId`, insight folder stubs via parsed OneDrive-for-Business personal-site URLs (`/personal/{upn}/Documents/…` → `/users/{upn}/drive`).
- **Search** — *My files*: full-drive search via Graph `search(q='…')`, results are navigable to their containing folder; *Shared with me*: client-side filtering.
- **Listing details** — folders first, then case-insensitive by name; size/date columns; full-name tooltips on truncated names (custom instant tooltips, no native `title` delay); folders show child counts.
- **Open & save** — any file opens in the *host's* default browser via its `webUrl` (routed through the host `xdg-desktop-portal` over the mounted D-Bus session, with `xdg-open`/`gio` fallbacks), or is saved anywhere with the native "Save as" dialog, streaming the download straight to disk.
- **Local presence** — in folders under sync, a column shows which files already exist on disk; checked with a debounced, batched IPC call for the whole page.
- **Live refresh** — after every sync pass the current listing re-fetches silently (no spinner, no flicker), so added/deleted files and presence icons stay current while a folder is open.
- **Debug mode** — `?debug=1` shows per-source item counts (root / direct grants / insights).

### Profile & settings

- **Profile row** — avatar (Graph photo, cached as a data URL), display name, sign-out, and an "Open OneDrive in browser" button (drive `webUrl`, cached).
- **Sync folder per view** — native directory picker; one target folder for *Private files*, one for *Shared files*, independently set or cleared. Clearing one view stops only that view; the other keeps syncing.
- **Exclusions** — per-item checkboxes (plus check-all/none on the header), persisted in the Tauri store and hot-pushed to the running engine; applies from the next pass.
- **Persistent sync state** — the running flag, folder targets and exclusions survive restarts; if sync was running before relaunch, the engine restarts automatically.
- **Status surfaced** — sync errors appear in a notification banner, "Sync paused: …" is shown while a target folder is missing, and the banner clears itself after a clean pass.

### Sync engine (Rust, background tokio task)

- **Bidirectional** — a download pass walks the remote tree iteratively and fetches changes into the view's folder; an upload pass walks the local tree and pushes files not yet in the manifest.
- **Uploads** — via chunked upload sessions (5 MiB chunks); an empty placeholder item is created first (a 409 conflict adopts the existing item), and missing remote subfolders are created automatically along the path.
- **Conflict safety** — a SQLite manifest (WAL mode) stores the synced-state signature of every item (size + mtime, eTag/cTag). Locally modified or user-created files are never overwritten or deleted — they are renamed to `<name>.<hostname>.<mtime>` instead.
- **Deletion mirroring** — local deletions (fs-watcher tombstones plus a sweep of the manifest) delete the remote item only when its eTag/cTag still matches the last-synced version; the sweep is throttled per row.
- **Instant reaction** — a recursive filesystem watcher (`notify`) queues newly created local files for upload within seconds instead of waiting for the next poll; full passes repeat every 60 seconds.
- **Hot reconfiguration** — exclusions, target folders and token swaps apply while the engine is running (an epoch bump wakes it immediately); restarting the sync aborts and replaces the previous engine task.
- **Resilience** — a 401 triggers a hot token refresh without an engine restart; the engine idles (and reports "paused") while target folders are missing; unknown errors are surfaced in the UI.

### UI

- **Breeze styling** — KDE Plasma look: flat buttons, Dolphin-style breadcrumbs and places sidebar, thin scrollbars (custom `theme.css`).
- **Fixed-height layout** — breadcrumbs on top, places panel beside the file list; only the file list scrolls.

## Quick start

```bash
# 1. Build and start the dev environment
docker compose build
docker compose up

# 2. Sign in with your Microsoft account in the app window
```

`application` depends on `frontend` — the Vite dev server comes up first, then Tauri opens a window on the host.

## How sync works

1. Choose **Sync folder** targets: one for *Private files*, one for *Shared files* (buttons in the profile row; stored in the Tauri store together with exclusions and the running flag).
2. **Start** launches the Rust engine: downloads land in the per-view folders, new local files are uploaded (placeholder + chunked upload session), local deletions are mirrored when the remote version is unchanged.
3. Excluding an item (checkbox) removes its local copy (renaming locally modified ones) and deletes it on the server if versions match.
4. A recursive fs watcher makes new files upload within seconds; passes repeat every 60 s.

## Implementation notes

- **`network_mode: host`** — frontend and Tauri talk to the host directly; HMR and the dev server work without port forwarding.
- **GDK_BACKEND=x11** — WebKitGTK does not receive file drops on native Wayland, so the webview runs under XWayland.
- **APPIMAGE_EXTRACT_AND_RUN=1** — `linuxdeploy` (the AppImage bundler) is itself an AppImage and cannot mount squashfs without FUSE.
- **Host D-Bus with privilege drop** — URLs and the app open through the host's `xdg-desktop-portal`; helper calls (`gdbus`) run via `setpriv` with the bus owner's uid, since the container may run as root and the host session bus rejects other uids.
- **`cargo-registry` volume** — persistent cargo registry: `gen/android` references crates by absolute paths, which must survive across `docker compose run` sessions.
- **UID/GID** — passed via build args (`${UID:-1000}`) so files created in the container belong to your user on the host.
- **Shared with me** — built from three Graph sources (`/me/drive/root` shortcuts, `/me/drive/sharedWithMe`, `/me/insights/shared`); folders without a drive reference are navigated via parsed personal-site URLs (`/users/{upn}/drive`).

## Libraries

### Frontend

**Runtime dependencies**

- `preact` + `@preact/compat` — UI framework with a React-compatible layer
- `bulma` + `react-bulma-components` — styling and UI components
- `react-icons` — icon set
- `prop-types` — component prop validation
- `@azure/msal-browser` — Microsoft Authentication Library (OAuth 2.0 / PKCE for the OneDrive API)
- `@tauri-apps/api` — Tauri JavaScript API
- `@tauri-apps/plugin-dialog` — native dialogs
- `@tauri-apps/plugin-log` — logging
- `@tauri-apps/plugin-opener` — opening URLs / files
- `@tauri-apps/plugin-store` — persistent key-value store (sync folder settings)

**Dev dependencies**

- `vite` + `@preact/preset-vite` — build tooling, dev server / HMR on port `1422`
- `typescript` — type checking (`tsc && vite build`)
- `@tauri-apps/cli` — Tauri CLI on the JS side

### Backend

- `tauri` 2 — application framework
- `tauri-plugin-opener`, `tauri-plugin-dialog`, `tauri-plugin-log`, `tauri-plugin-store` — Tauri plugins (Rust side)
- `tauri-build` — Tauri build integration (build dependency)
- `tokio` — async runtime for the background sync engine
- `reqwest` — HTTP client for the Microsoft Graph / OneDrive REST API (JSON + rustls-tls)
- `rusqlite` — SQLite sync manifest (bundled, WAL)
- `notify` — recursive filesystem watcher
- `serde` / `serde_json` — serialization
- `chrono` — date/time handling
- `log` — logging facade

## License

Apache License 2.0 — © 2026 Alex Degner (alex@ergofox.me)
