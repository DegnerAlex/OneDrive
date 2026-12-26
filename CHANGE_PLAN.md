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
