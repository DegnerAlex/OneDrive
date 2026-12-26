# OneDrive

A **native Linux OneDrive desktop client** built with Tauri 2 + Preact: browse your OneDrive, and keep any folders on your machine continuously in sync with the cloud — in both directions, with a background engine that reacts to changes within seconds.

At its core it is a full **two-way sync engine** (Rust background task) with content-hash verified transfers, a durable local task pool, delta-API change monitoring, conflict-safe backups and deletion mirroring — wrapped in a KDE-Breeze-styled file browser. Authentication uses standard Microsoft OAuth, so both personal and work/school accounts work.

The development environment runs entirely in Docker containers (no host Rust/Node toolchain needed); the built app is a regular desktop window (Wayland / X11).

## Features

### Authentication

- **Microsoft sign-in** — OAuth 2.0 redirect flow with PKCE against the `common` authority; both personal and work/school accounts. Consent for all scopes happens on the first sign-in.
- **Delegated Graph scopes** — `User.Read`, `Files.ReadWrite`, `Files.ReadWrite.All`, `Sites.ReadWrite.All` (write scopes are required for uploads, `Sites.ReadWrite.All` covers SharePoint-backed shared folders), `offline_access` (refresh tokens for the background engine).
- **Persistent session** — the auth token cache survives app restarts; without a cached account a cookie-based silent single sign-on restores the session without interaction.
- **Token lifecycle** — silent renewal with a redirect fallback when interaction is required. The sync engine gets fresh tokens hot-swapped: it requests one via the `sync-need-token` event and the frontend also pushes a new token proactively every 45 minutes — no engine restart.

### File browser

- **Two views** — *My files* (the user's own drive) and *Shared with me*, the latter merged and deduplicated from three Graph sources: root shortcuts, direct sharing grants (`/me/drive/sharedWithMe`), and Office Graph insights (`/me/insights/shared`) for files shared via Teams/SharePoint.
- **Instant "Shared with me"** — right after sign-in the Rust backend rebuilds the shared list in the background and caches it (5 min TTL); the view opens from the cache and refreshes silently when the preload finishes. The JS side keeps its own 5-minute view cache so switching views is instant; the Refresh button bypasses it.
- **Navigation** — breadcrumbs with per-kind addressing: own-drive folders by path, shared folders by `driveId + itemId`, insight folder stubs via parsed OneDrive-for-Business personal-site URLs (`/personal/{upn}/Documents/…` → `/users/{upn}/drive`).
- **Search** — *My files*: full-drive search via Graph `search(q='…')`, results are navigable to their containing folder; *Shared with me*: client-side filtering.
- **Listing details** — folders first, then case-insensitive by name; size/date columns (folders show their `childCount`); full-name tooltips on truncated names (custom instant tooltips, no native `title` delay); a "Shared" tag marks shared entries.
- **Open & save** — clicking a file that already exists in the sync folder opens the **local copy with the host's default application** (its default editor) — no web redirect; everything else opens in the *host's* default browser via its `webUrl` (routed through the host `xdg-desktop-portal` over the mounted D-Bus session, with `xdg-open`/`gio` fallbacks), or is saved anywhere with the native "Save as" dialog, streaming the download straight to disk.
- **Local presence** — in folders under sync, a column shows which files already exist on disk; checked with a debounced, batched IPC call for the whole page.
- **Live refresh** — after every sync pass the current listing re-fetches silently (no spinner, no flicker), so added/deleted files and presence icons stay current while a folder is open.
- **Debug mode** — `?debug=1` shows per-source item counts (root / direct grants / insights).

### Profile & settings

- **Profile row** — avatar (Graph photo, cached as a data URL), display name, sign-out, and an "Open OneDrive in browser" button (drive `webUrl`, cached).
- **Sync folder per view** — native directory picker; one target folder for *Private files*, one for *Shared files*, independently set or cleared. Clearing one view stops only that view; the other keeps syncing.
- **Exclusions** — per-item checkboxes (plus check-all/none on the header), persisted locally and hot-pushed to the running engine; applies from the next pass.
- **Persistent sync state** — the running flag, folder targets and exclusions survive restarts; if sync was running before relaunch, the engine restarts automatically.
- **Status surfaced** — sync errors appear in a notification banner, "Sync paused: …" is shown while a target folder is missing, and the banner clears itself after a clean pass.

### Sync engine (Rust background task)

- **Bidirectional** — a download pass walks the remote tree iteratively and fetches changes into the view's folder; an upload pass walks the local tree and pushes files not yet in the manifest.
- **Content identity** — OneDrive-for-Business QuickXorHash computed locally with the identical algorithm; every transfer is verified against the server-side hash before it is marked synced.
- **Verified baseline** — the manifest stores the last verified-synced version (`prev_hash`) plus the observed `local_hash`/`remote_hash`; "changed" decisions compare against the baseline, never against timestamps alone.
- **Uploads** — via chunked upload sessions (5 MiB chunks); an empty placeholder item is created first (a 409 conflict adopts the existing item), and missing remote subfolders are created automatically along the path.
- **Remote monitoring** — the Graph **delta API** with a persisted `deltaLink` per root (the my-files root and every shared folder root); expired links (HTTP 410) and transient failures fall back to a full walk, **throttling defers the root to the next pass instead** (a walk would deepen the throttle), and a weekly integrity walk self-heals drift.
- **Durable task pool** — a local database table holds one task per file (the newest decision replaces the previous one); tasks survive restarts, are revalidated by content hash before execution, and failed ones retry up to 5 times before surfacing an error.
- **Conflict safety** — locally modified or user-created files are never overwritten or deleted — they are renamed to `<name>.<hostname>.<date>` instead (host + date exactly once, no stacking on repeats).
- **Deletion mirroring** — local deletions (fs-watcher tombstones plus a sweep of the manifest) delete the remote item only when its eTag/cTag still matches the last-synced version; rows outside the current sync folder are scope leftovers and never touch the server.
- **Instant reaction** — a recursive filesystem watcher bumps the engine epoch within ~1 s; a clean pass picks changes up in ~2–5 s. Status-bar events show the file being scanned/downloaded/uploaded.
- **Resilience** — 401 triggers a hot token refresh without an engine restart; throttling (429/503) honors `Retry-After` across up to 4 retries within a request, transient network errors retry once in-request; the engine idles (and reports "paused") while target folders are missing; unknown errors are surfaced in the UI.

### UI

- **Breeze styling** — KDE Plasma look: flat buttons, Dolphin-style breadcrumbs and a compact icon-only places sidebar (43 px rail), thin scrollbars (custom `theme.css`).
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

1. Choose **Sync folder** targets: one for *Private files*, one for *Shared files* (buttons in the profile row; persisted locally together with exclusions and the running flag).
2. **Start** launches the Rust engine: downloads land in the per-view folders, new local files are uploaded (placeholder + chunked upload session), local deletions are mirrored when the remote version is unchanged.
3. Excluding an item (checkbox) removes its local copy (renaming locally modified ones) and deletes it on the server if versions match.
4. A recursive fs watcher makes new files upload within seconds; passes repeat every 60 s.

## Sync algorithm (detailed)

The engine keeps **all sync state in one local SQLite database** (`app data dir/sync.sqlite`, WAL mode) and repeats a **pass** every ≤ 60 seconds — woken instantly by filesystem events or hot settings updates. The engine code is split by responsibility: `engine/analyze.rs` (decision matrix + remote/local scans that *fill* the pool), `engine/executor.rs` (drains the pool), `engine/tombstones.rs` (deletion mirroring), `engine/cleanup.rs` (local removals) and `engine/conflict.rs` (backup naming).

### Storage

| Table | Purpose |
|---|---|
| `manifest` | one row per synced item: identity (item id, drive ref, view, rel/local path), server identity (`eTag`/`cTag`), size/mtime, and three content hashes — `local_hash`, `remote_hash`, and `prev_hash` (the last **verified-synced** version) |
| `tasks` | durable task pool; **one row per file** (`file_key` PRIMARY KEY) — the newest decision replaces the previous one; survives restarts and crashes |
| `hash_history` | append-only journal of every version observed on either side; deduplicated by `(item_key, hash, side)`, the newest 20 kept per file |
| `state` | delta links per root, weekly-walk counters, the exclusion snapshot and excluded-subtree path guards |

### One pass

```mermaid
flowchart TD
    START(["fs event or ≤60 s timer"]) --> REC["Reconcile exclusions"]
    REC -->|"re-checked"| RC["Clear delta links → full walk this pass"]
    REC -->|"newly excluded"| NE["Drop rows + local copies<br/>modified copies kept as backups"]
    REC --> T["Process tombstones<br/>fs-watcher deletions"]
    T -->|"remote unchanged"| D1["DELETE server copy + drop row"]
    T -->|"remote changed"| D2["Restore content + notify"]
    T --> RA["Remote analyze<br/>delta API; throttled → defer<br/>else full-walk fallback"]
    RA -->|"new / changed remote"| P1["Download task"]
    RA -->|"local and remote changed"| P2["Conflict task"]
    RA -->|"remote removed"| P3["RemoveLocal task"]
    RA -->|"locally modified, remote intact"| SKIP["no-op<br/>upload analysis decides"]
    RA --> LA["Local analyze<br/>size + mtime + QuickXorHash"]
    LA -->|"new / changed local"| P4["Upload task"]
    LA -->|"content already on server"| BASE["Adopt baseline<br/>no transfer"]
    LA -->|"mtime only moved"| HEAL["Refresh row<br/>no task"]
    SKIP --> EX["Executor drains the pool"]
    P1 --> EX
    P2 --> EX
    P3 --> EX
    P4 --> EX
    BASE --> EX
    HEAL --> EX
    EX --> DL["Downloads, 4 parallel<br/>≤2000 per pass<br/>conflict backups first"]
    DL --> V1{"QuickXorHash match?"}
    V1 -->|"yes"| UP["Uploads, 2 parallel"]
    V1 -->|"no"| RTRY["attempts + 1<br/>never marked synced"]
    UP --> V2{"QuickXorHash match?"}
    V2 -->|"yes"| RM["Removals<br/>row dropped before delete"]
    V2 -->|"no"| RTRY
    RTRY --> SW["Sweep: rows without a local file<br/>inside the CURRENT folder only"]
    RM --> SW
    SW -->|"remote unchanged"| DEL["DELETE server copy"]
    SW -->|"remote changed"| REST["Restore + notify"]
    SW -->|"row outside folder"| KEEP["drop row, server kept"]
    DEL --> UI["sync-updated → UI refresh"]
    REST --> UI
    KEEP --> UI
    UI --> IDLE(["idle ≤60 s, woken by events"])
```

### Decision matrix (per item)

| Local state | Remote vs baseline | Action |
|---|---|---|
| matches baseline | changed | Download (overwrite in place) |
| matches baseline | unchanged | nothing |
| modified locally | changed | **Conflict**: backup `name.<host>.<date>.ext` + download |
| modified locally | unchanged | nothing (local edit, upload task) |
| missing locally | changed | Download (restore + notify) |
| missing locally | unchanged | nothing (sweep deletes server copy) |
| — | removed remotely, local untouched | delete local copy |
| — | removed remotely, local modified | keep modified copy as backup + notify |

On the local side the cheap check (size + mtime) is only trusted for rows with a **verified baseline** (`prev_hash == local_hash`); anything else is hashed and re-decided, so a lost upload task is re-enqueued instead of silently orphaning an edit.

### Task lifecycle

```mermaid
stateDiagram-v2
    [*] --> Queued: analyze enqueues, one row per file
    Queued --> Running: executor, downloads before uploads
    Running --> Synced: hash verification passed
    Synced --> [*]: row + hash history updated, task removed
    Running --> Retrying: hash mismatch or network error
    Retrying --> Queued: attempts + 1
    Retrying --> Dropped: 5 failures
    Dropped --> [*]: sync-error surfaced
```

### Safety invariants

- A transfer is marked synced only after a **QuickXorHash verification** against the server-side hash; a mismatched file is never recorded.
- `prev_hash` advances only after a successful transfer, and every success appends to `hash_history`.
- A local file is deleted only after its manifest row is gone — except conflict backups and verified in-place overwrites.
- Locally modified files are never overwritten under their original name; they are backed up first, and the backup is never uploaded (`name.<host>.<date>` is recognized and shielded).
- Excluded items — and entire excluded subtrees, recognized by recorded path guards — never touch the server; re-checking an item clears the delta links so the next walk re-syncs it.
- The deletion sweep only acts on rows inside the **current** sync folder: switching folders drops stale rows without touching the server.
- Stale tasks are revalidated **by content hash** before execution; a killed process never leaves a task that would re-transfer identical data.
- All Graph requests honor `Retry-After` and retry transient network errors once; throttling is ridden out within a request (up to 4 `Retry-After` waits), and a throttled delta listing defers the root to the next pass instead of escalating to a full walk — throttling and blips self-heal without failing the pass.

### Reaction time

| Phase | Cost |
|---|---|
| fs event → engine wake | ≤ 1 s (1 s sleep granularity) |
| delta analyze + local scan | ~1–3 s (hash cache, stale-while-revalidate shared list) |
| executor pickup | downloads first, then uploads |
| full walks (after transitions, weekly) | ~1–3 min for large trees — the status bar shows the file being scanned; after the first walk every root keeps a deltaLink, so later passes go incremental |

### Recovery

- **Crash / restart** — pending pool tasks resume from SQLite.
- **Full re-sync** — the profile-row button clears every table and rebuilds from a two-sided walk.
- **Server-side data safety net** — deleted items remain in the OneDrive recycle bin for ~30 days.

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
- `quickxorhash` — QuickXorHash (OneDrive for Business content identity)
- `log` — logging facade

## Release verification checklist (real OneDrive)

Run `docker compose up` against a real tenant and walk the matrix —
these are the scenarios the automated mock-Graph test suite
(`cargo test --lib`) covers deterministically:

1. **First sync** — choose both sync folders, start sync: the manifest
   is seeded, all remote files download, a deltaLink is stored.
2. **No-op pass** — wait for the next pass with no changes: nothing
   re-uploads or re-downloads.
3. **Web-side edit** — edit a file on onedrive.com: the local copy is
   refreshed in place within a pass.
4. **Local edit** — edit a synced file locally: the new version uploads.
5. **Conflict** — edit the same file locally AND on the web: the local
   copy is kept as `name.<hostname>.<date>.ext` (host + date exactly
   once, no stacking on repeats), the web version takes the original
   name, and a notification appears.
6. **Local delete (unchanged remote)** — delete a file locally: the
   server copy is removed too.
7. **Local delete (changed remote)** — delete a file locally after
   editing it on the web: the server content is restored locally and a
   notification explains why.
8. **Remote delete** — delete a file on the web: an untouched local
   copy disappears; a locally modified copy is kept as a marked backup.
9. **Full re-sync** — press "Full re-sync": every sync table
   (`manifest`, `tasks`, `hash_history`, `state`) is cleared and
   rebuilt from a two-sided walk.
10. **Restart recovery** — queue work (e.g. a large upload), kill the
    app mid-pass, restart: pending tasks resume from the sqlite pool.

## License

Apache License 2.0 — © 2026 Alex Degner (alex@ergofox.me)
