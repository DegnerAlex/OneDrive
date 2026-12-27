# Change Plan: System Tray Integration (status, background mode, window & sync control)

Source request: user — tray icon that must: (1) show sync status,
(2) let the app run without an open main window, (3) offer a menu to
open the main window, (4) offer a button to stop/start sync,
(5) show whether sync is running or stopped.

Status: PROPOSED — updated for the backend-auth architecture: the main
window is DESTROYED on close (no hidden webview) — the tray, engine and
token lifecycle are fully Rust-side.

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

# Change Plan: Auth in Backend (OAuth 2.0 + PKCE in Rust, no MSAL token dependency)

Source request: user — *"посмотри можно ли хранить токен авторизации в
backend и обновлять его тоже через backend?"* → analysis: yes, via a
standard OAuth code+PKCE flow in Rust (MSAL.js does not expose refresh
tokens and renews via browser iframes — not portable). User approved
recording as a plan.

Status: PROPOSED — prerequisite for the tray plan's R2 upgrade
(true windowless mode: the window can then be destroyed, not hidden).

## 1. Current state

- Tokens live ONLY in the webview: MSAL (`@azure/msal-browser`) keeps
  its cache in localStorage; renewal goes through hidden iframes /
  redirect; `acquireTokenSilent` never exposes the refresh token.
- The webview feeds the engine (`sync_set_token` + `sync-need-token`
  on 401 + a proactive refresh timer) — this is why the tray plan's R2
  hides the window instead of destroying it.
- The engine side is already token-agnostic (`token_slot` Arc +
  `sync_set_token`), the Graph layer reads `graph_base()` config.

## 2. Design

### 2.1 Login (the ONLY interactive step)

- `auth_login()` command: Rust builds the authorize URL (PKCE: 128-byte
  verifier + S256 challenge; scopes as today incl. `offline_access`;
  authority `…/common`) and opens it in the SYSTEM BROWSER, while a
  short-lived loopback HTTP listener (`http://127.0.0.1:<ephemeral
  port>/callback`) waits for the redirect.
- The callback hands the `code` (+ `state` check) to Rust; Rust exchanges
  it at the v2.0 token endpoint (`grant_type=authorization_code`) —
  access/refresh tokens land in the backend; the browser tab closes
  itself (a tiny inline "You can close this window" response).
- System browser (not the webview) is deliberate: session-cookie reuse,
  corporate SSO/Conditional Access behave exactly like onedrive.com.

### 2.2 Storage (backend)

- `auth.json` in the app data dir (next to `sync.sqlite`), mode 0600:
  `refresh_token`, account identity (`home_account_id`, `name`,
  `username`), issue timestamp. Access token stays in memory only.
- On app start: load + refresh → the engine and the webview both get a
  fresh access token without any user interaction. If the refresh token
  is expired/revoked (~90 days of inactivity, password change): emit
  `auth-required`, the tray shows "Sign-in required", opening the window
  offers the login button again.
- Logout: `auth_logout()` clears the file + memory and opens the Entra
  logout page in the browser (frontend profile caches are cleared as
  today).

### 2.3 Refresh loop (backend)

- One tokio task owns the token lifetime: proactive refresh at ~80 % of
  `expires_in` (with backoff on transient errors), reactive refresh on
  engine 401s — the engine calls `AuthState::invalidate()` in-process,
  no event round-trip to the webview.
- The engine keeps reading the same `token_slot` Arc; `AuthState`
  writes into it — zero changes to the pass loop.
- The `sync-need-token` event, the frontend refresh timer and the
  45-minute push all disappear.

### 2.4 Frontend

- MSAL is removed entirely (`src/auth/msal.ts` deleted, no iframes, no
  localStorage token cache).
- `auth_access_token()` command serves the frontend's own Graph calls
  (listing/search/profile): `graph.ts` fetches a token via invoke
  instead of MSAL; the 30 s timeout logic stays.
- Sign-in button → `auth_login()`; the app listens for
  `auth-ready` (proceed to the browser as today) and `auth-required`
  (show the signed-out screen with a login button).
- Profile/avatar flow unchanged except the token source.

### 2.5 Azure app registration (one-time prerequisite)

- The redirect URI from `VITE_AZURE_REDIRECT_URI` must live in the
  **"Mobile and desktop applications"** platform section (public
  client/native). If it is registered under **Single-page
  application**, the token exchange from the backend fails with
  AADSTS9002327 ("SPA tokens may only be redeemed via cross-origin
  requests") — move the URI to the native platform (encountered in
  practice; also surfaced by the improved token-endpoint diagnostics).
- The `client_id` and scopes stay as they are.

## 3. Files touched

- `src-tauri/src/auth/` (new module): `mod.rs` (state + refresh loop +
  commands), `oauth.rs` (URL builder, PKCE, token exchange/refresh),
  `store.rs` (`auth.json` load/save, 0600).
- `src-tauri/src/lib.rs` — module init, command registration,
  `auth-required`/`auth-ready` events.
- `src-tauri/src/engine/mod.rs` — 401 handling switches from
  `sync-need-token` to `AuthState::invalidate()` (one line).
- `src/auth/msal.ts` — deleted; `src/components/graph.ts`, `App.tsx`,
  `main.tsx` — token source and login flow switch.
- `package.json` — `@azure/msal-browser` removed.

## 4. Tests

- `oauth.rs`: authorize-URL builder (PKCE challenge, scopes, state);
  token exchange and refresh request shapes against a wiremock token
  endpoint (success, error, 400 invalid_grant → auth-required).
- `store.rs`: `auth.json` round-trip, 0600 permissions, corrupted file
  → signed-out state (no crash).
- `auth/mod.rs`: refresh loop (proactive tick, reactive invalidate,
  backoff), `auth_access_token` returns a fresh token, logout clears
  everything.
- Engine: 401 → invalidate → next pass succeeds with the refreshed
  token (replaces the `sync-need-token` flow).
- Manual acceptance: login via the system browser, token persists
  across app restarts with NO interaction, sync runs with the window
  closed and destroyed, logout clears the session.

## 5. Migration & rollout order

- One-time re-login for the user (the MSAL cache is not convertible —
  the RT is inaccessible by design).
- Apply BEFORE the tray plan: after this lands, the tray plan's R2
  upgrades from "hide the window" to "the window may be destroyed" and
  the tray toggle works without a live webview.

## 6. Risks

- Refresh token on disk in plaintext — the standard trade-off of native
  OneDrive-class clients; optional hardening: OS keyring crate later.
- `common` multi-tenant authority + refresh tokens — standard behavior.
- Entra policy changes (Conditional Access, session lifetime) can force
  re-login — surfaced as `auth-required`, same UX as today's redirect
  fallback.

# Change Plan: Sync Algorithm Test Plan (coverage for run_pass, folders, upload machinery)

Source request: user — *"проанализируй какие тесты необходимо добавить
для проверки алгоритма синхронизации"* → analysis done; user approved
recording as a plan and implementing.

Status: **APPLIED** — 13 new tests + 2 code fixes surfaced by the
analysis (stale `.part` cleanup; `remove_local_tree` keeps unsynced
user files). 78/78 green.

## T0. Stale `.part` cleanup — code fix + test (was a real gap)
A process killed mid-download leaves `<name>.download-*.part` in the
sync folder forever: analyze skips them, the watcher ignores them —
nobody deletes them.

Fix: at pass start, before any analyze, remove every `*.part` FILE
under the configured sync dirs (passes are sequential, so no temp can
belong to a live transfer at that moment). The watcher already filters
`.part` events, so the cleanup produces no tombstones.

## T1. Full-pass convergence (run_pass end-to-end)
- `full_pass_converges_conflict_in_one_pass` — web edit + local edit of
  one file in a single `run_pass`: conflict backup created, remote
  version downloaded, the redundant upload task (queued by the local
  analyze before the download landed) is dropped by the existing
  verified-row revalidation; deltaLink stored.
- `rename_claimed_before_tombstone_in_full_pass` — a rename pair AND
  the watcher's Remove event for the old path in the same pass: the
  rename phase wins, the server is PATCHed, never DELETEd.

## T2. Folder tombstones end-to-end
- `local_folder_delete_mirrors_to_server` — folder deleted locally →
  tombstone → server DELETE (unchanged remote) → subtree rows gone.
- `remote_folder_removal_keeps_modified_and_unsynced_files` — `@removed`
  folder → `remove_local_tree`: synced copies deleted, modified copies
  AND never-synced user files kept (rows dropped first, so the
  classification happens before the drop).
- `recreated_folder_at_tombstone_is_reconciled` — a directory present
  at a folder tombstone path → presence-wins: no server deletion, rows
  and files stay.

## T3. Folder rename
- `folder_rename_rewrites_subtree_rows_and_patches_server` — the folder
  row and all child rows get the new local paths and rel-path prefixes;
  children are not re-uploaded; no delete+re-upload.

## T4. Upload machinery
- `nested_local_upload_creates_missing_folders` — `a/b/c.txt` with no
  rows: FolderResolver lists and creates each missing folder server-side,
  then uploads into the deepest one.
- `upload_adopts_existing_item_on_409` — the placeholder POST conflicts →
  the existing remote item is adopted (no duplicate file).
- `empty_file_upload_creates_placeholder_without_session` — a 0-byte
  file gets a placeholder and a verified baseline WITHOUT an upload
  session.
- `upload_task_dropped_when_local_file_vanished` — the file disappeared
  between analyze and execute: the task leaves the pool, no request.

## T5. Sweeps and shared view (P2)
- `sweep_respects_per_row_throttle` — a row checked less than 5 minutes
  ago is skipped (no requests).
- `shared_top_level_local_edit_with_remote_change_is_a_conflict` — the
  top-level shared file decision branches.

## Out of scope / accepted as covered
- Delta no-op second pass (`first_sync_seeds_manifest_then_delta_pass_is_a_noop`
  already covers it), retry-cap and pool ordering (covered), rename to
  an occupied name and rename-then-edit (P3), manifest schema migration
  (P3), known-vector QuickXorHash (round-trip consistency suffices).

# Change Plan: Safety Revision 2 (remaining data-safety windows)

Source request: user — repeat safety analysis after Revision 1; user
decisions: **D and E ignored** (excluded-children folder-cascade semantics
stays as is), **F applied now** with the backup format kept as
`<name>.<host>.<ts>.<ext>` (no new marker).

## A. Download-time local revalidation — APPLIED
Decision "download over" is made in analyze; the executor overwrites
without re-checking. A user edit (or a newly created file) between
decision and execution is silently replaced by the remote version —
the last real local-edit-loss window.

Fix: record `(size, mtime)` of the local copy at decision time in the
download payload; `run_download_batch` stats the target first: absent
or changed since the decision → drop the task (next pass re-decides),
never overwrite blind. One stat per download.

## B. Presence-wins for identical resurrected copies — APPLIED
Tombstone + a local copy whose hash equals the baseline currently
deletes BOTH copies. But identical presence can mean "the user undid
the deletion" (trash restore keeps mtime) — deleting again is an
accidental-deletion amplifier.

Fix: a tombstone only executes when the path is genuinely ABSENT; an
identical copy present → drop the tombstone, keep copy + row (the file
stays consistent everywhere). Trade-off: a deletion with an immediate
undo looks like "the file came back" — acceptable vs destroying a
restored copy. With A, the engine-race source of identical copies
mostly disappears.

## C. Top-level shared files — APPLIED (upload path added)
`analyze_local_tree` runs per folder entry only; local edits/new files
directly in the shared root are never uploaded (deletions DO propagate
— asymmetric). Options: (a) upload via `remoteItem.parentReference`
(medium), or (b) minimum: UI notice "this file is download-only".
Also unify the manifest key for such rows (dedupe-key vs item id).

## F. Backup-name recognition + watcher noise — APPLIED
Backup format stays `<name>.<host>.<ts>.<ext>` (user decision — no new
marker). `is_modified_copy` now requires the EXACT engine pattern — a
timestamp segment immediately preceded by THIS machine's host segment
(or the reserved `server` pseudo-host used by upload snapshots), with
the optional `.N` collision counter and the no-extension variant.
A user file that merely contains a timestamp
(`report.2025-01-01_10-00-00.pdf`) is no longer silently skipped from
syncing. The watcher ignores `.part` temporaries (no rename pairs, no
tombstones for them).

# Change Plan: Data Safety Revision (local edits, server copies, accidental deletions)

Status: APPLIED — all five items implemented, 6 new tests, 61/61 green.

Source request: user — *"проанализируй алгоритм синхронизации с точки
зрения сохранности локальных изменений … и сохранности файлов на
сервере, защите от случайных удалений"* → analysis done; user approved
applying ALL proposals.

Scope: `application/src-tauri/src/engine/*`, `manifest.rs`,
`components/graph.rs`, `commands.rs` + `engine/tests.rs`. No frontend
changes. No new dependencies.

## 1. Verified safety properties (kept as-is)

- Conflict flow backs local edits up (`<name>.<host>.<ts>.<ext>`);
  modified copies are never uploaded or deleted.
- Server deletion happens ONLY via tombstones/sweep, and only when the
  remote copy still matches the last synced version (hash-first check);
  a changed remote copy is restored instead.
- Transfers verified by QuickXorHash; unverified content is never
  marked synced. Task revalidation by hash prevents re-transfers.
- "Manifest row dropped before the file" invariant + folder-scope guard
  shield the server from the engine's own cleanups.

## 2. Gaps found (each = one work item)

### S1. Resurrected-content deletion (data loss, both sides)
User deletes a file/folder and re-creates content under the same name
before the next pass. `process_tombstones` deletes the unchanged server
item AND blindly removes the "resurrected" local copy — the new user
content is destroyed on both sides. Files: `tombstones.rs:125-133`;
folders additionally `cleanup.rs:114` (via RemoveLocal).

**Fix:** hash-check the local copy before resolving a tombstone.
File: hash == baseline (`prev_hash`, fallback `local_hash`) → old synced
copy (engine race / trash restore) → current behavior (remote delete +
local cleanup). Hash differs → NEW user content → drop the tombstone,
keep the row and the copy; the upload analysis syncs it up (protected
by S2). Hash fails → keep the tombstone, retry next pass.
Folder: a directory present at the tombstone path → drop the tombstone
and let analyze/sweep reconcile (never `remove_dir` blind).

### S2. Upload "replace" without conflict revalidation (server edit lost)
The decision to upload was made during analyze; by execution time the
server copy may have changed (another device, throttled delta window).
`upload_via_session` uses `conflictBehavior: "replace"` — the server
edit is silently overwritten (recoverable only via OneDrive version
history). File: `executor.rs` `run_upload_task`.

**Fix:** preflight GET of the item before the upload session:
- row known → compare with the baseline (`remote_item_changed`);
- no row (adopted 409 placeholder) → any existing content counts;
- diverged → download the CURRENT server content to a backup
  `<name>.server.<ts>.<ext>` (matched by `is_modified_copy`, never
  re-uploaded), emit `sync-conflict`, THEN upload the local version.
- meta fetch fails (not 404) → fail-closed: keep the task, retry next
  pass — never overwrite what cannot be verified. 404 → nothing on the
  server to protect.

### S3. Downloads write in place (corrupt copy can masquerade as an edit)
`download_to_file` truncates the target and streams into it; a cancel/
crash mid-download leaves a partial file that later classifies as
`Modified` and is preserved as a bogus backup. File:
`components/graph.rs`.

**Fix:** stream into `<name>.download-<pid>-<n>.part` inside the target
directory, verify the QuickXorHash against the server hash BEFORE the
target is touched, then atomic `rename`. Verification failure deletes
the temp and leaves the old local copy intact. `analyze_local_tree`
skips `*.part` (in-flight temporaries are never uploaded).

### S4. Renames are delete+re-upload (history loss, 2× traffic)
The watcher records only Remove events: a rename propagates as a server
DELETE of the old name plus a fresh UPLOAD (OneDrive version history
lost; failure window with the file nowhere). Files: `engine/mod.rs`
(watcher), new `process_renames`.

**Fix:** record `Modify(Name)` pairs (old→new) in an engine-level
renames map. A pass step BEFORE tombstones: when the manifest knows the
old row (and no different row occupies the new path, same parent dir)
→ server-side rename (`PATCH {"name"}`), rewrite the row(s)
(subtree for folders), drop the tombstone recorded for the old path.
Unknown pairs → existing flows unchanged. Cross-dir moves stay
delete+re-upload (documented limitation).

### S5. Deletion decisions based on size+mtime only
`remove_unchecked_file` (Matches → delete) can remove an in-place edit
that preserved size+mtime. File: `cleanup.rs`.

**Fix:** before deleting a "Matches" copy, verify by QuickXorHash
(cache makes this free for unchanged files); a mismatch takes the
Modified flow (backup rename) instead of deletion.

## 3. Tests (engine/tests.rs / mock_graph.rs)

1. `tombstone_resurrected_content_is_uploaded_not_deleted` — new
   content under a deleted name: server copy survives, local copy
   survives, upload task enqueued.
2. `tombstone_identical_resurrected_copy_is_cleaned` — baseline-equal
   copy: server delete + local cleanup (old behavior preserved).
3. `upload_snapshots_diverged_server_copy` — server changed since
   baseline: upload completes AND `<name>.server.<ts>` backup exists
   with the server bytes.
4. `failed_verification_leaves_old_local_copy` — wrong server bytes:
   download fails, destination still holds the old content, no
   manifest update.
5. `local_rename_moves_server_item` — rename recorded → PATCH sent,
   rows rewritten, no upload/delete of the file.
6. `matches_with_diverged_content_is_backed_up_not_deleted` — S5.

## 4. Out of scope (recorded for later)

- Cross-directory moves (server-side move with parentReference patch).
- Empty-file verification baseline (0-byte rows re-probe meta each
  pass — harmless).
