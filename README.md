# OneDrive (BoilerplateTauri)

A **Microsoft OneDrive desktop client** built with Tauri 2 + Preact, developed entirely inside Docker containers.

The whole dev loop — the frontend (Vite dev server) and the native part (Rust / `cargo tauri dev`) — runs in Docker containers, so the host needs neither a Rust toolchain nor Node.js: just Docker and Docker Compose. The webview window is forwarded to the host (Wayland / X11), so the app opens as a regular window on your desktop.

## Features

- **Microsoft sign-in** — MSAL v5 (`@azure/msal-browser`), PKCE + redirect flow, silent SSO on restart, automatic token refresh for the background engine.
- **File browser** — My files and Shared with me views (direct grants, `sharedWithMe`, Office Graph insights), breadcrumbs navigation, search, sorting by name/size/date, full-name tooltips.
- **Breeze UI** — KDE Plasma styled components (flat buttons, Dolphin-style breadcrumbs and places panel, thin scrollbars).
- **Sync engine** (Rust, background tokio task):
  - bidirectional: downloads changes from OneDrive, uploads new local files;
  - per-view sync folders (Private files / Shared files are configured independently);
  - per-item exclusions (checkboxes) with a SQLite manifest (`WAL`), synced-state signatures (size + mtime, eTag/cTag) so locally modified files are never overwritten or deleted — they are renamed with a `hostname.date` suffix;
  - local deletions propagate to the server only when versions match;
  - instant reaction to file changes via a recursive fs watcher (`notify`);
  - 401 → hot token refresh (no engine restart), unknown errors surfaced in the UI.

## What's inside

| Component | Description |
|---|---|
| `application/` | The Tauri app: Preact frontend (`src/`), Rust backend (`src-tauri/`), mounted into the containers as `/srv`. |
| `application/src/auth/msal.ts` | MSAL configuration and Graph token acquisition. |
| `application/src/graph.ts` | Microsoft Graph layer: listings, search, shared-with-me sources. |
| `application/src/onedrive/Browser.tsx` | File browser UI (sidebar, breadcrumbs, table, checkboxes, search). |
| `application/src-tauri/src/engine.rs` | Rust sync engine (download/upload/deletions/fs watcher). |
| `application/src-tauri/src/manifest.rs` | SQLite sync manifest (WAL). |
| `docker/frontend/Dockerfile` | Node.js 22 + pnpm, build tools (gcc, make, etc.). Runs the Vite dev server on port `1422`. |
| `docker/application/Dockerfile` | Rust toolchain + `tauri-cli`, Tauri system dependencies (WebKitGTK etc.), Node.js 22 + pnpm. Runs `cargo tauri dev`. |
| `docker-compose.yaml` | Two services (`frontend`, `application`): GUI passthrough (Wayland/X11), host D-Bus, GPU (`/dev/dri`), FUSE for the AppImage bundler, persistent cargo-registry volume. GPU passthrough works on both NVIDIA (Container Toolkit) and AMD/Intel hosts out of the box (`/dev/dri` covers Vulkan via RADV and OpenCL via Mesa). |

## Requirements

- Linux (Wayland or X11 session)
- Docker + Docker Compose v2
- GPU passthrough works on NVIDIA (Container Toolkit) and AMD/Intel hosts out of the box (`/dev/dri` covers Vulkan via RADV and OpenCL via Mesa)
- A Microsoft Entra ID app registration (see below)

## Azure setup

1. Register an app at portal.azure.com → **Microsoft Entra ID → App registrations**:
   - Supported account types: *Personal Microsoft accounts and work/school accounts*
   - Platform: **Single-page application**, redirect URIs: `http://localhost:1420` (dev) and `tauri://localhost` (production)
2. Put the *Application (client) ID* into `application/.env.local` as `VITE_AZURE_CLIENT_ID`.
3. Delegated Graph scopes used by the app: `User.Read`, `Files.ReadWrite`, `Files.ReadWrite.All`, `Sites.ReadWrite.All`, `offline_access` (write scopes are required for uploads; consent happens on first sign-in).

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

## License

Apache License 2.0 — © 2026 Alex Degner (alex@ergofox.me)
