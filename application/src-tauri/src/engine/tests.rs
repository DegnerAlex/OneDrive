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

//! Engine unit tests (see also mock_graph.rs for Graph scenarios).

use super::testkit::*;
use super::*;
use crate::manifest::open_in_memory_manifest;
use crate::task::pool_all;
use crate::task::pool_count;
use serde_json::json;
use crate::components::graph::set_graph_base_for_test;
use crate::engine::mock_graph::{children_mock, content_mock, file_meta};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The user unchecks a row in the "My files" view → its id lands in
/// the excluded list → the next download pass calls `delete_synced`
/// for it. Expectation: the local copy is deleted, but the item on
/// the server must stay.
///
/// "Not on the server" is guaranteed by the manifest invariant: the
/// uncheck path drops the manifest row together with the local file.
/// The only engine paths that delete on the server from local state
/// are `sweep_remote_deletions` (iterates manifest rows) and
/// `process_tombstones` (resolves rows via the manifest) — with the
/// row gone both treat the item as "never synced" and skip it.
#[tokio::test]
async fn uncheck_deletes_local_file_but_not_the_server_copy() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    let dir = temp_dir("uncheck-my-files");
    let kept = dir.join("kept.txt");
    let unchecked = dir.join("unchecked.txt");
    std::fs::write(&kept, b"stays on the server").unwrap();
    std::fs::write(&unchecked, b"local copy goes away").unwrap();
    manifest_upsert_file(
        &conn,
        &synced_file_row("my-files", "item-keep", "kept.txt", &kept),
    );
    manifest_upsert_file(
        &conn,
        &synced_file_row("my-files", "item-uncheck", "unchecked.txt", &unchecked),
    );

    // Sanity: both local copies count as in-sync.
    assert!(matches!(
        manifest::local_state(&conn, &unchecked, "item-uncheck"),
        LocalFileState::Matches
    ));

    // The uncheck itself (delete_synced → remove_unchecked_file):
    // pure local-disk + manifest work, no Graph API involved.
    remove_unchecked_file(&conn, &unchecked, Some("item-uncheck"), None)
        .await
        .unwrap();

    // 1) The local copy is deleted from the sync folder.
    assert!(
        !unchecked.exists(),
        "unchecked file must be removed from the local sync folder"
    );

    // 2) The manifest no longer knows the item — this is what keeps
    //    the SERVER copy: the deletion sweep and tombstone processing
    //    only act on manifest rows, and there is none left.
    assert!(manifest_by_item_key(&conn, "item-uncheck").is_none());
    assert!(manifest_by_local_path(&conn, &unchecked).is_none());
    assert!(
        manifest_rows_for_view(&conn, "my-files")
            .iter()
            .all(|row| row.item_id != "item-uncheck"),
        "the unchecked item must not be in the manifest anymore"
    );

    // 3) Nothing else was touched: the other file stays synced.
    assert!(kept.exists());
    assert!(matches!(
        manifest::local_state(&conn, &kept, "item-keep"),
        LocalFileState::Matches
    ));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A locally modified file under an unchecked row must NOT be deleted
/// (data safety): it is renamed to `<name>.<hostname>.<mtime>` and its
/// manifest row is dropped, so the remote item stays untouched too.
#[tokio::test]
async fn uncheck_keeps_modified_local_copy_under_a_marked_name() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    let dir = temp_dir("uncheck-modified");
    let file = dir.join("edited.txt");
    std::fs::write(&file, b"brand new content, much longer").unwrap();

    // Manifest claims a different size/mtime than the file has →
    // `local_state` reports `Modified`.
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "item-mod".into(),
            view: "my-files".into(),
            rel_path: "edited.txt".into(),
            item_id: "item-mod".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("etag-1".into()),
            ctag: Some("ctag-1".into()),
            size: 3,
            local_mtime_ms: 1,
            local_path: file.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );
    assert!(matches!(
        manifest::local_state(&conn, &file, "item-mod"),
        LocalFileState::Modified
    ));

    remove_unchecked_file(&conn, &file, Some("item-mod"), None)
        .await
        .unwrap();

    // Original path is free, but a marked copy with the content is kept.
    assert!(!file.exists());
    let renamed: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(renamed.len(), 1, "exactly the renamed copy must remain");
    let name = &renamed[0];
    assert!(
        name.starts_with("edited.") && name.ends_with(".txt") && name != "edited.txt",
        "renamed copy must follow <stem>.<hostname>.<mtime><ext>, got {name}"
    );
    assert_eq!(
        std::fs::read(dir.join(name)).unwrap(),
        b"brand new content, much longer",
        "the renamed copy must keep the user's content"
    );

    // The manifest row is gone → sweep/tombstones never delete the
    // remote item for it.
    assert!(manifest_by_item_key(&conn, "item-mod").is_none());
    assert!(manifest_rows_for_view(&conn, "my-files").is_empty());

    std::fs::remove_dir_all(&dir).unwrap();
}

// -----------------------------------------------------------------
// Decision matrix (§2.4)
// -----------------------------------------------------------------

#[test]
fn decision_matrix_matches_changed_remote_downloads() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Matches, true, false),
        RemoteAction::Download
    );
}

#[test]
fn decision_matrix_modified_changed_remote_is_a_conflict() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Modified, true, false),
        RemoteAction::Conflict
    );
}

#[test]
fn decision_matrix_matches_removed_remote_removes_local() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Matches, false, true),
        RemoteAction::RemoveLocal
    );
}

#[test]
fn decision_matrix_modified_removed_remote_keeps_local() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Modified, false, true),
        RemoteAction::KeepLocalNotify
    );
}

#[test]
fn decision_matrix_modified_unchanged_remote_is_a_local_edit() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Modified, false, false),
        RemoteAction::Nothing
    );
}

#[test]
fn decision_matrix_matches_unchanged_remote_is_a_noop() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Matches, false, false),
        RemoteAction::Nothing
    );
}

#[test]
fn decision_matrix_missing_changed_remote_downloads() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Missing, true, false),
        RemoteAction::Download
    );
}

#[test]
fn decision_matrix_missing_removed_remote_is_a_noop() {
    assert_eq!(
        decide_remote_action(&LocalFileState::Missing, false, true),
        RemoteAction::Nothing
    );
}

// -----------------------------------------------------------------
// Conflict backup naming (req. remote-5.2/5.3)
// -----------------------------------------------------------------

#[test]
fn conflict_name_appends_host_and_date_once() {
    let name = conflict_backup_name("report.docx", "my-host", "2026-12-26_10-00-00");
    assert_eq!(name, "report.my-host.2026-12-26_10-00-00.docx");
}

/// The AIESEC incident: a previously conflicted copy that changed
/// again must NOT stack a second host/date pair — only the date
/// moves forward (req. remote-5.2/5.3).
#[test]
fn conflict_name_never_stacks_host_date_pairs() {
    let once = conflict_backup_name("report.docx", "my-host", "2026-12-26_10-00-00");
    let twice = conflict_backup_name(&once, "my-host", "2026-12-27_11-30-00");
    assert_eq!(
        twice, "report.my-host.2026-12-27_11-30-00.docx",
        "the old backup pattern must be replaced, not stacked"
    );
    // Even the legacy `.N` collision counter form normalizes.
    let legacy = "report.my-host.2026-12-26_10-00-00.2.docx";
    assert_eq!(
        conflict_backup_name(legacy, "my-host", "2026-12-27_11-30-00"),
        "report.my-host.2026-12-27_11-30-00.docx"
    );
}

#[test]
fn conflict_name_handles_dotfiles_and_no_extension() {
    assert_eq!(
        conflict_backup_name(".gitignore", "h", "2026-01-01_00-00-00"),
        ".gitignore.h.2026-01-01_00-00-00"
    );
    assert_eq!(
        conflict_backup_name("README", "h", "2026-01-01_00-00-00"),
        "README.h.2026-01-01_00-00-00"
    );
}

#[test]
fn strip_copy_suffixes_recovers_original_names() {
    assert_eq!(strip_copy_suffixes("a.h.2026-01-01_00-00-00.txt"), "a.txt");
    assert_eq!(
        strip_copy_suffixes("a.h.2026-01-01_00-00-00.2.txt"),
        "a.txt"
    );
    assert_eq!(
        strip_copy_suffixes("a.h.2026-01-01_00-00-00.h.2026-01-02_00-00-00.txt"),
        "a.txt"
    );
    assert_eq!(strip_copy_suffixes("plain.txt"), "plain.txt");
}

// -----------------------------------------------------------------
// Task pool (sqlite-backed, req. analyze-5..8)
// -----------------------------------------------------------------

fn up_task(key: &str) -> SyncTask {
    SyncTask::new(
        key.to_string(),
        TaskKind::UploadFile,
        json!({ "local_path": "/tmp/x" }),
        "local-changed",
    )
}

fn down_task(key: &str) -> SyncTask {
    SyncTask::new(
        key.to_string(),
        TaskKind::DownloadFile,
        json!({ "url": "http://x", "target": "/tmp/x" }),
        "remote-changed",
    )
}

/// Adding N tasks for the same file leaves exactly one row — the
/// newest replaces the previous (req. analyze-8).
#[test]
fn pool_put_replaces_previous_task_for_the_same_file() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    for _ in 0..5 {
        pool_put(&conn, &up_task("item-1"));
    }
    assert_eq!(pool_count(&conn), 1, "one row per file, always");
    pool_put(&conn, &down_task("item-1"));
    let all = pool_all(&conn);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].kind, TaskKind::DownloadFile, "the new decision wins");
}

/// A replaced task keeps its attempt count — otherwise analyze
/// re-enqueues would make the retry cap unreachable.
#[test]
fn pool_put_preserves_attempts_on_replace() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    pool_put(&conn, &up_task("keep-attempts"));
    pool_bump_attempts(&conn, "keep-attempts");
    pool_bump_attempts(&conn, "keep-attempts");
    pool_put(&conn, &down_task("keep-attempts"));
    let all = pool_all(&conn);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].attempts, 2, "attempts survive the replace");
}

/// Different files keep their own tasks.
#[test]
fn pool_keeps_one_row_per_file() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    pool_put(&conn, &up_task("a"));
    pool_put(&conn, &down_task("b"));
    assert_eq!(pool_count(&conn), 2);
}

/// The pool persists across a connection reopen (crash recovery,
/// req. analyze-7) — file-backed sqlite.
#[test]
fn pool_survives_connection_reopen() {
    let dir = temp_dir("pool-reopen");
    let db = dir.join("sync.sqlite");
    {
        let conn = Arc::new(StdMutex::new(crate::manifest::open_manifest_at(&db)));
        pool_put(&conn, &up_task("persist-1"));
        pool_put(&conn, &down_task("persist-2"));
    }
    let conn = Arc::new(StdMutex::new(crate::manifest::open_manifest_at(&db)));
    let tasks = pool_all(&conn);
    assert_eq!(tasks.len(), 2, "pending tasks survive an app restart");
    assert_eq!(
        tasks[0].kind,
        TaskKind::DownloadFile,
        "executor order preserved"
    );
    pool_remove(&conn, "persist-1");
    assert_eq!(pool_count(&conn), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A failed task keeps its attempt count and is retried until the
/// cap, then dropped.
#[test]
fn failed_tasks_accumulate_attempts_and_are_dropped_at_the_cap() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    pool_put(&conn, &up_task("flaky"));
    for i in 1..MAX_ATTEMPTS {
        assert_eq!(pool_bump_attempts(&conn, "flaky"), i);
    }
    assert_eq!(pool_count(&conn), 1, "still retried below the cap");
    assert_eq!(pool_bump_attempts(&conn, "flaky"), MAX_ATTEMPTS);
    // Executor drops at the cap:
    pool_remove(&conn, "flaky");
    assert_eq!(pool_count(&conn), 0);
}

/// Executor ordering: downloads run before uploads, removals last
/// (req. parity-3) — pool_all sorts by kind rank.
#[test]
fn pool_ordering_downloads_before_uploads_before_removals() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    pool_put(&conn, &up_task("u1"));
    pool_put(&conn, &down_task("d1"));
    pool_put(
        &conn,
        &SyncTask::new(
            "r1".to_string(),
            TaskKind::RemoveLocal,
            json!({}),
            "remote-removed",
        ),
    );
    let tasks = pool_all(&conn);
    let kinds: Vec<TaskKind> = tasks.iter().map(|t| t.kind).collect();
    assert_eq!(
        kinds,
        vec![
            TaskKind::DownloadFile,
            TaskKind::UploadFile,
            TaskKind::RemoveLocal
        ]
    );
}

/// A stale upload task whose file is ALREADY verified-synced (the
/// upload completed in an earlier run that died before dropping the
/// task) must be dropped without uploading again.
#[tokio::test]
async fn stale_upload_task_for_verified_row_is_dropped_without_upload() {
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let app = tauri::test::mock_app();
    let env = test_env("stale-upload");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let file = dir.join("done.mp4");
    std::fs::write(&file, b"already uploaded content").unwrap();
    let hash = crate::hash::local_hash(&file).unwrap();
    let file_size = std::fs::metadata(&file).unwrap().len();
    let mut row = synced_file_row("my-files", "item-s", "done.mp4", &file);
    row.local_hash = Some(hash.clone());
    row.prev_hash = Some(hash.clone());
    row.remote_hash = Some(hash.clone());
    manifest_upsert_file(&conn, &row);

    let task = SyncTask::new(
        "item-s".to_string(),
        TaskKind::UploadFile,
        json!({
            "view": "my-files",
            "drive_tag": "me",
            "rel_path": "done.mp4",
            "local_path": file.to_string_lossy(),
            "parent_rel": "",
            "rel_root": "",
            "root_item_id": "root",
            "file_name": "done.mp4",
            "size": file_size,
            "local_hash": hash,
            "item_id": "item-s",
        }),
        "local-changed",
    );
    pool_put(&conn, &task);

    let result = run_upload_task(
        "fake-token".to_string(),
        conn.clone(),
        env.running.clone(),
        app.handle().clone(),
        task,
    )
    .await;

    assert!(
        result.is_ok(),
        "stale task must be dropped, not attempted (it would fail against the dead Graph base)"
    );
    assert_eq!(pool_count(&conn), 0, "the stale task left the pool");
    assert!(
        std::fs::read(&file).unwrap() == b"already uploaded content",
        "the local file was not touched"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A stale download task whose row already reflects exactly the
/// queued remote version (and the local copy matches) must be
/// dropped by the executor instead of re-downloading.
#[tokio::test]
async fn stale_download_task_for_synced_row_is_dropped_without_download() {
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let app = tauri::test::mock_app();
    let mut env = test_env("stale-download");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let file = dir.join("done.txt");
    std::fs::write(&file, b"already fetched").unwrap();
    // After a successful, verified download the row's baseline IS the
    // remote hash: prev == local == remote == hash(content).
    let hash = crate::hash::local_hash(&file).unwrap();
    let mut row = synced_file_row("my-files", "item-d", "done.txt", &file);
    row.local_hash = Some(hash.clone());
    row.prev_hash = Some(hash.clone());
    row.remote_hash = Some(hash.clone());
    manifest_upsert_file(&conn, &row);

    let task = SyncTask::new(
        "item-d".to_string(),
        TaskKind::DownloadFile,
        json!({
            "url": "http://127.0.0.1:1/never-reached",
            "target": file.to_string_lossy(),
            "size": 14,
            "label": "done.txt",
            "item_id": "item-d",
            "drive_tag": "me",
            "etag": "e-old",
            "ctag": "c-e-old",
            "remote_hash": hash,
            "conflict": false,
            "force": false,
            "view": "my-files",
        }),
        "remote-changed",
    );
    pool_put(&conn, &task);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    execute_task_pool(&mut ctx).await.unwrap();

    assert_eq!(
        pool_count(&conn),
        0,
        "the obsolete download was dropped, not attempted"
    );
    assert!(
        std::fs::read(&file).unwrap() == b"already fetched",
        "the local file was not touched"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// -----------------------------------------------------------------
// Hash history (req. remote-8)
// -----------------------------------------------------------------

#[test]
fn hash_history_dedupes_and_prunes_to_twenty() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    for i in 0..25 {
        history_insert(&conn, "item", &format!("hash-{i}"), "local", "upload");
    }
    // Same content synced again must not grow the table:
    history_insert(&conn, "item", "hash-24", "local", "upload");
    let entries = manifest::history_for_item(&conn, "item");
    assert_eq!(entries.len(), 20, "retention keeps the last 20 per file");
    assert_eq!(entries[0].0, "hash-24", "the newest entry is first");
}

#[test]
fn hash_history_dies_with_the_manifest_row() {
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    let dir = temp_dir("history-delete");
    let file = dir.join("f.txt");
    std::fs::write(&file, b"data").unwrap();
    manifest_upsert_file(
        &conn,
        &synced_file_row("my-files", "item-h", "f.txt", &file),
    );
    history_insert(&conn, "item-h", "hash-x", "local", "upload");
    assert_eq!(manifest::history_for_item(&conn, "item-h").len(), 1);

    manifest_delete(&conn, "item-h");
    assert!(
        manifest::history_for_item(&conn, "item-h").is_empty(),
        "deleting a file removes its history rows together with the row"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// -----------------------------------------------------------------
// Analyze phase (req. analyze-1, analyze-6)
// -----------------------------------------------------------------

/// An excluded folder whose manifest rows are ALREADY GONE (an
/// earlier cleanup that was interrupted between dropping the rows and
/// deleting the files): the leftover copies are row-less, so the
/// cleanup classifies them against the SERVER children — a name+size
/// match is an engine copy (deleted); local-only content (user files,
/// modified-copy backups) is untouched.
#[tokio::test]
async fn reconcile_cleans_orphaned_files_of_excluded_folder() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let copy_hash = crate::hash::quickxor_b64(b"synced copy");
    children_mock(
        &server,
        "/me/drive/items/item-folder/children",
        vec![file_meta("c1", "synced.txt", 11, "e1", &copy_hash)],
    )
    .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("reconcile-orphan");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    let host = current_host();

    // Excluded folder, recorded by a full walk…
    let folder_id = "item-folder".to_string();
    *env.excluded.lock().unwrap_or_else(|p| p.into_inner()) = vec![folder_id.clone()];
    state_set(
        &conn,
        &format!("exclpath:{folder_id}"),
        &json!({
            "drive": "/drive/root:/excluded-folder",
            "local": dir.join("excluded-folder").to_string_lossy(),
        })
        .to_string(),
    );
    // …but its manifest rows are gone while the copies remain.
    let orphaned = dir.join("excluded-folder");
    std::fs::create_dir_all(orphaned.join("sub")).unwrap();
    std::fs::write(orphaned.join("synced.txt"), b"synced copy").unwrap();
    let backup_name = format!("edited.{host}.2026-12-26_10-00-00.txt");
    std::fs::write(orphaned.join(&backup_name), b"user edit kept as backup").unwrap();
    // A never-synced user file — no server counterpart either.
    std::fs::write(orphaned.join("mine.txt"), b"my own content").unwrap();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    reconcile_exclusions(&mut ctx).await;

    assert!(
        !orphaned.join("synced.txt").exists(),
        "the orphaned engine copy must be removed (server-matched)"
    );
    assert!(
        orphaned.join(&backup_name).exists(),
        "user-modified copies are still kept under their marked names"
    );
    assert!(
        orphaned.join("mine.txt").exists(),
        "never-synced user files are never deleted"
    );
    // The folder itself stays: it still holds the user's content.
    assert!(orphaned.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Unchecking must take effect IMMEDIATELY, without waiting for a
/// delta/walk encounter: any manifest row whose item is excluded is
/// cleaned up on the next pass — local copy deleted (untouched) or
/// kept as a marked backup (modified), row + history + pending
/// tasks dropped. The server copy is never touched here.
#[tokio::test]
async fn reconcile_exclusions_cleans_local_state_of_excluded_items() {
    let app = tauri::test::mock_app();
    let mut env = test_env("reconcile-cleanup");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Checked file: synced, on disk, row present.
    let checked = dir.join("checked.txt");
    std::fs::write(&checked, b"checked content").unwrap();
    manifest_upsert_file(
        &conn,
        &synced_file_row("my-files", "item-checked", "checked.txt", &checked),
    );

    // Untouched file that was JUST unchecked (row + local copy remain
    // from before the uncheck — delta would never report it again).
    let unchecked = dir.join("unchecked-now.txt");
    std::fs::write(&unchecked, b"synced copy goes away").unwrap();
    manifest_upsert_file(
        &conn,
        &synced_file_row(
            "my-files",
            "item-unchecked",
            "unchecked-now.txt",
            &unchecked,
        ),
    );
    // Its content was edited by the user after syncing — a genuinely
    // different length so local_state reports Modified regardless of
    // timestamp resolution.
    std::fs::write(&unchecked, b"much longer user edit, definitely changed").unwrap();
    history_insert(&conn, "item-unchecked", "some-hash", "local", "upload");
    pool_put(
        &conn,
        &SyncTask::new(
            "item-unchecked".to_string(),
            TaskKind::DownloadFile,
            json!({}),
            "remote-changed",
        ),
    );

    // The engine now runs with "item-unchecked" excluded. The
    // previous pass recorded the same set (so this is not a
    // re-check) — the enforcement must still clean the row up.
    *env.excluded.lock().unwrap_or_else(|p| p.into_inner()) = vec!["item-unchecked".to_string()];
    env.last_checked.clear();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    reconcile_exclusions(&mut ctx).await;

    // 1) Untouched... rather modified copy: kept under a backup
    //    name, original path freed, row/history/tasks gone.
    assert!(!unchecked.exists(), "original path must be freed");
    let backup: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("unchecked-now."))
        .collect();
    assert_eq!(backup.len(), 1, "modified copy kept as backup: {backup:?}");
    assert_eq!(
        std::fs::read(dir.join(&backup[0])).unwrap(),
        b"much longer user edit, definitely changed"
    );
    assert!(manifest_by_item_key(&conn, "item-unchecked").is_none());
    assert!(manifest::history_for_item(&conn, "item-unchecked").is_empty());
    assert_eq!(pool_count(&conn), 0, "pending tasks die with the row");

    // 2) The checked file is untouched: content, row, no tasks.
    assert!(checked.exists());
    assert!(matches!(
        manifest::local_state(&conn, &checked, "item-checked"),
        LocalFileState::Matches
    ));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// `analyze_local_tree` enqueues `UploadFile` for a changed file and
/// nothing for an untouched one (temp-dir based).
#[tokio::test]
async fn analyze_local_tree_enqueues_upload_only_for_changed_files() {
    let app = tauri::test::mock_app();
    let mut env = test_env("analyze-local");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let untouched = dir.join("untouched.txt");
    std::fs::write(&untouched, b"same content").unwrap();
    let mut untouched_row = synced_file_row("my-files", "item-a", "untouched.txt", &untouched);
    // A verified-synced baseline (prev == local) is what makes the
    // cheap check skip the file entirely.
    let untouched_hash = crate::hash::local_hash(&untouched).unwrap();
    untouched_row.prev_hash = Some(untouched_hash.clone());
    untouched_row.local_hash = Some(untouched_hash);
    manifest_upsert_file(&conn, &untouched_row);

    let changed = dir.join("changed.txt");
    std::fs::write(&changed, b"new content").unwrap();
    let mut row = synced_file_row("my-files", "item-b", "changed.txt", &changed);
    row.prev_hash = Some("oldhash".into());
    row.local_hash = Some("oldhash".into());
    row.local_mtime_ms = 1; // stale mtime → the cheap check must fail
    manifest_upsert_file(&conn, &row);

    let fresh = dir.join("fresh.txt");
    std::fs::write(&fresh, b"brand new file").unwrap();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_local_tree(&mut ctx, &DriveRef::Me, "root", &dir, "", "my-files")
        .await
        .unwrap();

    let kinds: HashMap<String, TaskKind> = pool_all(&conn)
        .into_iter()
        .map(|t| (t.file_key.clone(), t.kind))
        .collect();
    assert!(!kinds.contains_key("item-a"), "untouched file: no task");
    assert_eq!(
        kinds.get("item-b"),
        Some(&TaskKind::UploadFile),
        "changed file: upload queued"
    );
    assert!(
        kinds.contains_key(&format!("path:{}", fresh.to_string_lossy())),
        "new file: upload queued under its path key"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// THE test04-bug regression test: a file whose size/mtime match
/// its manifest row, but whose row has NO confirmed baseline
/// (prev_hash unknown — e.g. a legacy row or an upload that never
/// completed), must be re-enqueued for upload instead of being
/// silently skipped as "unchanged". Otherwise a local edit whose
/// upload task was lost is orphaned forever.
#[tokio::test]
async fn analyze_local_tree_reenqueues_lost_upload_without_baseline() {
    // The baseline-adoption path fetches the item meta from Graph;
    // point it at a dead address so the fetch fails instantly and
    // the upload is enqueued (the fall-through behavior under test).
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let app = tauri::test::mock_app();
    let mut env = test_env("analyze-baseline");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let file = dir.join("test04.txt");
    let content = b"sdfasdf\nadsf\na\nsdf\nsadf\nasdf\n";
    std::fs::write(&file, content).unwrap();

    // Row matches the disk exactly (size + mtime) but has no
    // prev_hash and no remote_hash — the "upload never happened"
    // state.
    let mut row = synced_file_row("my-files", "item-t4", "test04.txt", &file);
    row.local_hash = Some(crate::hash::local_hash(&file).unwrap());
    row.prev_hash = None;
    row.remote_hash = None;
    manifest_upsert_file(&conn, &row);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_local_tree(&mut ctx, &DriveRef::Me, "root", &dir, "", "my-files")
        .await
        .unwrap();

    let kinds: HashMap<String, TaskKind> = pool_all(&conn)
        .into_iter()
        .map(|t| (t.file_key.clone(), t.kind))
        .collect();
    assert_eq!(
        kinds.get("item-t4"),
        Some(&TaskKind::UploadFile),
        "a row without a verified baseline must be re-uploaded, not skipped"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A local file whose content matches the synced baseline but whose
/// mtime moved must NOT be re-uploaded (mtime-touch only).
#[tokio::test]
async fn analyze_local_tree_touches_mtime_without_reupload() {
    let app = tauri::test::mock_app();
    let mut env = test_env("analyze-mtime");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let file = dir.join("touched.txt");
    std::fs::write(&file, b"stable content").unwrap();
    let mut row = synced_file_row("my-files", "item-t", "touched.txt", &file);
    let hash = crate::hash::local_hash(&file).unwrap();
    row.prev_hash = Some(hash.clone());
    row.local_hash = Some(hash);
    row.local_mtime_ms -= 1000; // stale mtime → cheap check fails
    manifest_upsert_file(&conn, &row);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_local_tree(&mut ctx, &DriveRef::Me, "root", &dir, "", "my-files")
        .await
        .unwrap();

    assert!(
        pool_all(&conn).is_empty(),
        "hash == prev_hash: content is the synced version, no task"
    );
    // The row's mtime was refreshed (self-heal), so the next pass
    // takes the cheap path.
    let healed = manifest_by_item_key(&conn, "item-t").unwrap();
    let meta = std::fs::metadata(&file).unwrap();
    assert_eq!(healed.local_mtime_ms, mtime_ms_of(&meta).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

// -----------------------------------------------------------------
// Status-bar progress (PassProgress accounting)
// -----------------------------------------------------------------

/// Every processed task counts exactly once toward the status-bar
/// progress: completed, stale-revalidated and dropped tasks alike.
#[tokio::test]
async fn progress_counts_every_processed_task() {
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let app = tauri::test::mock_app();
    let mut env = test_env("progress-count");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // 1) A stale upload task → revalidated (processed, no transfer).
    let stale = dir.join("stale.txt");
    std::fs::write(&stale, b"already synced").unwrap();
    let mut row = synced_file_row("my-files", "item-stale", "stale.txt", &stale);
    let hash = crate::hash::local_hash(&stale).unwrap();
    row.local_hash = Some(hash.clone());
    row.prev_hash = Some(hash.clone());
    row.remote_hash = Some(hash.clone());
    manifest_upsert_file(&conn, &row);
    pool_put(
        &conn,
        &SyncTask::new(
            "item-stale".to_string(),
            TaskKind::UploadFile,
            json!({
                "view": "my-files", "drive_tag": "me",
                "rel_path": "stale.txt", "local_path": stale.to_string_lossy(),
                "file_name": "stale.txt", "size": 13, "item_id": "item-stale",
            }),
            "local-changed",
        ),
    );

    // 2) A RemoveLocal task → processed (row + local copy dropped).
    let removed = dir.join("remove-me.txt");
    std::fs::write(&removed, b"synced copy").unwrap();
    manifest_upsert_file(
        &conn,
        &synced_file_row("my-files", "item-rm", "remove-me.txt", &removed),
    );
    pool_put(
        &conn,
        &SyncTask::new(
            "item-rm".to_string(),
            TaskKind::RemoveLocal,
            json!({ "target": removed.to_string_lossy(), "folder": false }),
            "remote-removed",
        ),
    );

    // 3) A download task against the dead Graph base → fails, but still
    //    counts as processed (attempt +1, retried next pass).
    pool_put(
        &conn,
        &SyncTask::new(
            "item-dl".to_string(),
            TaskKind::DownloadFile,
            json!({ "url": "http://127.0.0.1:1/x", "target": dir.join("d.txt").to_string_lossy(),
                    "size": 1, "label": "d.txt", "item_id": "item-dl", "drive_tag": "me",
                    "view": "my-files", "conflict": false, "force": false }),
            "remote-new",
        ),
    );

    let executed = execute_task_pool(&mut ctx_of(app.handle(), &mut env).await)
        .await
        .unwrap();
    assert_eq!(executed, 3);

    let (done, total) = env.pass_progress.snapshot();
    assert_eq!(total, 3, "all queued tasks became progress units");
    assert_eq!(done, 3, "every processed task counted exactly once");
    assert_eq!(env.pass_progress.percent(), Some(100));

    // The stale task's row still exists (verified) and the removal
    // actually removed its file — the counters reflect real work.
    assert!(manifest_by_item_key(&conn, "item-stale").is_some());
    assert!(!removed.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Percent math: `1 of 3` → 33 %; a pass with no tasks reports no
/// percent at all (the frontend hides the bar).
#[tokio::test]
async fn progress_percent_math() {
    let mut env = test_env("progress-math");
    env.pass_progress.set_total(3);
    env.pass_progress.finish_one();
    assert_eq!(env.pass_progress.percent(), Some(33));
    env.pass_progress.finish_one();
    assert_eq!(env.pass_progress.percent(), Some(66));
    env.pass_progress.finish_one();
    assert_eq!(env.pass_progress.percent(), Some(100));

    // Reset for a new pass: a fresh PassProgress.
    env.pass_progress = PassProgress::default();
    assert_eq!(env.pass_progress.percent(), None, "total 0 → no percent");
    env.pass_progress.set_total(5);
    assert_eq!(env.pass_progress.percent(), Some(0), "queued → 0 %");
}


// ---------------------------------------------------------------------------
// Data Safety Revision (req. safety-1..5)
// ---------------------------------------------------------------------------

/// S1: the user deleted a file and re-created DIFFERENT content under
/// the same name before the pass. The tombstone must NOT delete the
/// server copy and must NOT destroy the new content — the upload
/// analysis picks it up as a local change.
#[tokio::test]
async fn tombstone_resurrected_content_is_uploaded_not_deleted() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let old_hash = crate::hash::quickxor_b64(b"server original");
    // DELETE must never be reached: mount it failing so any call would
    // re-queue the tombstone and fail the emptiness assertion below.
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("resurrect-new");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let target = dir.join("note.txt");
    std::fs::write(&target, b"new user content").unwrap();
    let row = ManifestRow {
        item_key: "f1".into(),
        view: "my-files".into(),
        rel_path: "note.txt".into(),
        item_id: "f1".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: 14,
        local_mtime_ms: mtime_ms_of(&std::fs::metadata(&target).unwrap()).unwrap(),
        local_path: target.to_string_lossy().to_string(),
        local_hash: Some(old_hash.clone()),
        prev_hash: Some(old_hash.clone()),
        remote_hash: Some(old_hash.clone()),
    };
    manifest_upsert_file(&conn, &row);
    env.tombstones
        .lock()
        .unwrap()
        .insert(target.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_tombstones(&mut ctx).await.unwrap();
    // The upload analysis then treats the copy as a local change.
    analyze_local_tree(&mut ctx, &DriveRef::Me, "root", &dir, "", "my-files")
        .await
        .unwrap();

    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"new user content",
        "the re-created content must survive"
    );
    assert!(
        manifest_by_item_key(&conn, "f1").is_some(),
        "the row must stay (the item is still being synced)"
    );
    assert!(
        env.tombstones.lock().unwrap().is_empty(),
        "the tombstone was consumed without a server deletion"
    );
    assert!(
        !pool_all(&conn).is_empty(),
        "the new content must be queued for upload"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// B (presence-wins): a baseline-equal copy reappearing at a
/// tombstone path — most likely the user UNDID the deletion (trash
/// restore) — is kept everywhere: the tombstone is drained without a
/// server deletion, the copy and its row stay.
#[tokio::test]
async fn tombstone_identical_copy_is_kept_presence_wins() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let old_hash = crate::hash::quickxor_b64(b"server original");
    // DELETE must never be reached: mount it failing so any call would
    // re-queue the tombstone and fail the emptiness assertion below.
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("resurrect-old");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // The local copy is the same content that was last synced.
    let target = dir.join("note.txt");
    std::fs::write(&target, b"server original").unwrap();
    let row = ManifestRow {
        item_key: "f1".into(),
        view: "my-files".into(),
        rel_path: "note.txt".into(),
        item_id: "f1".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: 14,
        local_mtime_ms: mtime_ms_of(&std::fs::metadata(&target).unwrap()).unwrap(),
        local_path: target.to_string_lossy().to_string(),
        local_hash: Some(old_hash.clone()),
        prev_hash: Some(old_hash.clone()),
        remote_hash: Some(old_hash.clone()),
    };
    manifest_upsert_file(&conn, &row);
    env.tombstones
        .lock()
        .unwrap()
        .insert(target.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_tombstones(&mut ctx).await.unwrap();

    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"server original",
        "the restored copy must survive"
    );
    assert!(
        manifest_by_item_key(&conn, "f1").is_some(),
        "the row must stay — the item is still synced"
    );
    assert!(
        env.tombstones.lock().unwrap().is_empty(),
        "the tombstone was drained without executing the deletion"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// S2: the server copy changed since the manifest baseline while an
/// upload was queued. The upload completes, AND the diverged server
/// version is first snapshotted to a marked backup file.
#[tokio::test]
async fn upload_snapshots_diverged_server_copy() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let baseline_hash = crate::hash::quickxor_b64(b"baseline version");
    let server_hash = crate::hash::quickxor_b64(b"server changed version");
    let local_hash = crate::hash::quickxor_b64(b"local new content");
    let server_meta = file_meta("f1", "doc.txt", 21, "e2", &server_hash);
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(server_meta))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"server changed version".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/f1/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "uploadUrl": format!("{}/upload-session", server.uri())
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/upload-session"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "eTag": "e3",
            "cTag": "c-e3",
            "file": { "hashes": { "quickXorHash": local_hash } }
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let env = test_env("upload-snapshot");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let target = dir.join("doc.txt");
    std::fs::write(&target, b"local new content").unwrap();
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "f1".into(),
            view: "my-files".into(),
            rel_path: "doc.txt".into(),
            item_id: "f1".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: 16,
            local_mtime_ms: mtime_ms_of(&std::fs::metadata(&target).unwrap()).unwrap(),
            local_path: target.to_string_lossy().to_string(),
            local_hash: Some(baseline_hash.clone()),
            prev_hash: Some(baseline_hash.clone()),
            remote_hash: Some(baseline_hash.clone()),
        },
    );

    let task = SyncTask::new(
        "f1".to_string(),
        TaskKind::UploadFile,
        json!({
            "view": "my-files",
            "drive_tag": "me",
            "rel_path": "doc.txt",
            "local_path": target.to_string_lossy(),
            "parent_rel": "",
            "rel_root": "",
            "root_item_id": "root",
            "file_name": "doc.txt",
            "size": 16,
            "mtime_ms": 0,
            "item_id": "f1",
        }),
        "local-changed",
    );

    run_upload_task(
        "fake-token".to_string(),
        conn.clone(),
        env.running.clone(),
        app.handle().clone(),
        task,
    )
    .await
    .unwrap();

    // The diverged server version is preserved locally.
    let backups: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy() != "doc.txt")
        .collect();
    assert_eq!(backups.len(), 1, "one server snapshot backup: {backups:?}");
    assert_eq!(
        std::fs::read(&backups[0]).unwrap(),
        b"server changed version"
    );
    assert!(
        backups[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".server."),
        "the backup is recognizably a server-snapshot copy"
    );
    // The upload completed and updated the baseline.
    let row = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(row.prev_hash.as_deref(), Some(local_hash.as_str()));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// S4: a local rename propagates as a server-side rename — the row is
/// rewritten, no upload/delete task is created, the tombstone left by
/// the watcher's Remove event is dropped.
#[tokio::test]
async fn local_rename_moves_server_item() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "f1" })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("rename");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // The file now lives under the new name only.
    let old = dir.join("old-name.txt");
    let new = dir.join("new-name.txt");
    std::fs::write(&new, b"same content").unwrap();
    let row = synced_file_row("my-files", "f1", "old-name.txt", &new);
    let mut row = ManifestRow { ..row };
    row.rel_path = "old-name.txt".into();
    row.local_path = old.to_string_lossy().to_string();
    manifest_upsert_file(&conn, &row);

    env.renames.lock().unwrap().insert(
        old.to_string_lossy().to_string(),
        new.to_string_lossy().to_string(),
    );
    // The watcher also recorded the Remove event of the old path.
    env.tombstones
        .lock()
        .unwrap()
        .insert(old.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_renames(&mut ctx).await.unwrap();

    let row = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(row.local_path, new.to_string_lossy());
    assert_eq!(row.rel_path, "new-name.txt");
    assert!(
        manifest_by_local_path(&conn, &old).is_none(),
        "the old path no longer owns the row"
    );
    assert!(
        env.tombstones.lock().unwrap().is_empty(),
        "the Remove event was the rename, not a deletion"
    );
    assert!(
        pool_all(&conn).is_empty(),
        "no re-upload of renamed content"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// S3: a download whose content fails hash verification must leave the
/// previous local copy intact (no partial overwrite, no .part leftovers).
#[tokio::test]
async fn failed_verification_leaves_old_local_copy() {
    let server = MockServer::start().await;
    content_mock(&server, "f1", b"corrupt bytes on the wire").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let dir = temp_dir("verify-fail");
    let dest = dir.join("file.txt");
    std::fs::write(&dest, b"good old local copy").unwrap();

    let expected = crate::hash::quickxor_b64(b"expected server content");
    let result = crate::components::graph::download_to_file(
        &format!("{}/me/drive/items/f1/content", server.uri()),
        "fake-token",
        &dest,
        0,
        &AtomicBool::new(true),
        true,
        Some(expected.as_str()),
    )
    .await;

    assert!(result.is_err(), "verification must fail");
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"good old local copy",
        "the old copy must survive a failed download"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(leftovers, vec!["file.txt"], "no .part leftovers");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// S5: a "Matches" copy (size + mtime equal) whose CONTENT diverged
/// from the baseline is backed up, not deleted.
#[tokio::test]
async fn matches_with_diverged_content_is_backed_up_not_deleted() {
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let conn = Arc::new(StdMutex::new(open_in_memory_manifest()));
    let dir = temp_dir("matches-diverged");
    let target = dir.join("file.txt");

    // Same length, different content — the edit preserved size+mtime.
    std::fs::write(&target, b"edited-10x").unwrap();
    let baseline_hash = crate::hash::quickxor_b64(b"baselin-10x");
    let mut row = synced_file_row("my-files", "f1", "file.txt", &target);
    row.local_hash = Some(baseline_hash.clone());
    row.prev_hash = Some(baseline_hash.clone());
    manifest_upsert_file(&conn, &row);
    assert!(
        matches!(
            crate::manifest::local_state(&conn, &target, "f1"),
            LocalFileState::Matches
        ),
        "size+mtime equal — the legacy classification says Matches"
    );

    remove_unchecked_file(&conn, &target, Some("f1"), None)
        .await
        .unwrap();

    assert!(
        !target.exists(),
        "the original name is freed for the excluded item"
    );
    let backups: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(backups.len(), 1, "exactly one backup: {backups:?}");
    assert_eq!(std::fs::read(&backups[0]).unwrap(), b"edited-10x");
    assert!(manifest_by_item_key(&conn, "f1").is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// F: `is_modified_copy` recognizes ONLY the exact engine backup
/// pattern `<name>.<host>.<ts>[.N].<ext>` with this machine's host (or
/// the reserved "server" pseudo-host) — user files that merely contain
/// a timestamp must sync normally.
#[test]
fn modified_copy_names_require_this_host() {
    let host = current_host();
    let ts = "2026-01-01_00-00-00";
    // Engine backups in every documented shape.
    assert!(is_modified_copy(&format!("doc.{host}.{ts}.txt")));
    assert!(is_modified_copy(&format!("doc.{host}.{ts}")));
    assert!(is_modified_copy(&format!("doc.{host}.{ts}.2.txt")));
    assert!(is_modified_copy(&format!("doc.{host}.{ts}.2")));
    assert!(is_modified_copy(&format!("doc.{host}.unknown-date.txt")));
    // Server-snapshot backups (reserved pseudo-host).
    assert!(is_modified_copy(&format!("doc.{SNAPSHOT_HOST}.{ts}.txt")));
    // User files with timestamps are NOT backups.
    assert!(!is_modified_copy("report.2026-01-01_10-00-00.pdf"));
    assert!(!is_modified_copy(&format!("report.other-host.{ts}.pdf")));
    assert!(!is_modified_copy(&format!("report.{ts}")));
    assert!(!is_modified_copy("plain.txt"));
    assert!(!is_modified_copy(&format!("plain.{host}.txt")));
}

/// A: a plain-overwrite download whose local copy changed since the
/// decision (a user edit between analyze and execute) is DROPPED — the
/// user content survives, the task re-decides next pass.
#[tokio::test]
async fn download_dropped_when_local_changed_since_decision() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // DELETE guards prove no destructive path ran.
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("reval-edit");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // The decision was made while the copy matched the baseline...
    let target = dir.join("doc.txt");
    std::fs::write(&target, b"baseline content!").unwrap();
    let baseline_hash = crate::hash::quickxor_b64(b"baseline content!");
    let mut row = synced_file_row("my-files", "f1", "doc.txt", &target);
    row.local_hash = Some(baseline_hash.clone());
    row.prev_hash = Some(baseline_hash.clone());
    row.remote_hash = Some(baseline_hash.clone());
    manifest_upsert_file(&conn, &row);

    // ...but the user edited the file before execution.
    std::fs::write(&target, b"user edit meanwhile").unwrap();
    let task = SyncTask::new(
        "f1".to_string(),
        TaskKind::DownloadFile,
        json!({
            "url": format!("{}/me/drive/items/f1/content", server.uri()),
            "target": target.to_string_lossy(),
            "size": 17,
            "label": "doc.txt",
            "item_id": "f1",
            "drive_tag": "me",
            "remote_hash": crate::hash::quickxor_b64(b"fresh remote!!"),
            "conflict": false,
            "force": true,
            "expected_local": {
                "size": 17,
                "mtime_ms": row.local_mtime_ms
            },
            "view": "my-files"
        }),
        "remote-changed",
    );
    pool_put(&conn, &task);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    execute_task_pool(&mut ctx).await.unwrap();

    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"user edit meanwhile",
        "the fresh user edit must NOT be replaced by the remote version"
    );
    assert_eq!(
        pool_count(&conn), 0,
        "the dropped task left the pool (re-decided next pass)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A: a restore download (decision assumed the copy ABSENT) must not
/// overwrite content the user created at that path in the meantime.
#[tokio::test]
async fn download_dropped_when_user_created_file_before_restore() {
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let app = tauri::test::mock_app();
    let mut env = test_env("reval-created");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let target = dir.join("restored.txt");
    std::fs::write(&target, b"user created this").unwrap();
    let task = SyncTask::new(
        "f1".to_string(),
        TaskKind::DownloadFile,
        json!({
            "url": "http://127.0.0.1:1/me/drive/items/f1/content",
            "target": target.to_string_lossy(),
            "size": 10,
            "label": "restored.txt",
            "item_id": "f1",
            "drive_tag": "me",
            "conflict": false,
            "force": true,
            "expected_local": { "absent": true },
            "view": "my-files"
        }),
        "restore-remote-changed",
    );
    pool_put(&conn, &task);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    execute_task_pool(&mut ctx).await.unwrap();

    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"user created this",
        "the user's new content must not be overwritten by the restore"
    );
    assert_eq!(pool_count(&conn), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// C: a local edit of an already-synced top-level shared file is
/// uploaded in place (the row carries the remote item id); a brand-new
/// unsynced file at that level stays local with a notice.
#[tokio::test]
async fn shared_root_file_edit_is_uploaded() {
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let app = tauri::test::mock_app();
    let mut env = test_env("shared-root");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Synced top-level shared file, then edited by the user.
    let target = dir.join("shared-file.txt");
    std::fs::write(&target, b"edited locally!").unwrap();
    let baseline_hash = crate::hash::quickxor_b64(b"synced content");
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "shared:file.txt".into(),
            view: "shared-with-me".into(),
            rel_path: "shared-file.txt".into(),
            item_id: "remote-file-1".into(),
            drive_ref: "drives:d-1".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: 14,
            local_mtime_ms: 0,
            local_path: target.to_string_lossy().to_string(),
            local_hash: Some(baseline_hash.clone()),
            prev_hash: Some(baseline_hash.clone()),
            remote_hash: Some(baseline_hash.clone()),
        },
    );
    // An unsynced new file stays local.
    let stray = dir.join("stray.txt");
    std::fs::write(&stray, b"local only").unwrap();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_shared_root_files(&mut ctx, &dir).await.unwrap();

    let tasks = pool_all(&conn);
    assert_eq!(tasks.len(), 1, "exactly the synced file's upload: {tasks:?}");
    let task = &tasks[0];
    assert_eq!(task.kind, TaskKind::UploadFile);
    assert_eq!(task.file_key, "shared:file.txt");
    assert_eq!(task.payload["item_id"], "remote-file-1");
    assert_eq!(task.payload["drive_tag"], "drives:d-1");
    assert!(
        std::fs::read(&stray).unwrap() == b"local only"
            && manifest_by_local_path(&conn, &stray).is_none()
            && !tasks.iter().any(|t| t.file_key.contains("stray")),
        "unsynced top-level files are not uploaded"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Test Plan: T0 stale .part cleanup, T2 folder tombstones, T3 folder
// rename, T5 sweep throttle
// ---------------------------------------------------------------------------

/// T0: a process killed mid-download leaves `*.part` files behind;
/// nothing else deletes them. The pass-start cleanup removes every
/// `.part` under the sync dirs and nothing else.
#[tokio::test]
async fn stale_part_files_are_cleaned_at_pass_start() {
    let dir = temp_dir("part-cleanup");
    let nested = dir.join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(dir.join("doc.txt.download-123-0.part"), b"partial").unwrap();
    std::fs::write(nested.join("x.download-1-2.part"), b"partial").unwrap();
    std::fs::write(dir.join("real.txt"), b"keep me").unwrap();
    std::fs::write(dir.join("plain.part-looks-like"), b"keep me too").unwrap();

    cleanup_part_files(&[dir.to_string_lossy().to_string()]).await;

    assert!(!dir.join("doc.txt.download-123-0.part").exists());
    assert!(!nested.join("x.download-1-2.part").exists());
    assert!(dir.join("real.txt").exists());
    assert!(dir.join("plain.part-looks-like").exists(), "not a .part suffix");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T2: deleting a FOLDER locally mirrors to the server (unchanged
/// remote) and drops the whole subtree of manifest rows.
#[tokio::test]
async fn local_folder_delete_mirrors_to_server() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let meta = json!({
        "id": "f1", "name": "gone", "folder": { "childCount": 1 },
        "eTag": "e1", "cTag": "c-e1"
    });
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(meta))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("folder-tombstone");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // The folder (and everything inside) is gone locally; rows remain.
    let folder = dir.join("gone");
    let row = ManifestRow {
        item_key: "f1".into(),
        view: "my-files".into(),
        rel_path: "gone".into(),
        item_id: "f1".into(),
        drive_ref: "me".into(),
        kind: "folder".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: 0,
        local_mtime_ms: 0,
        local_path: folder.to_string_lossy().to_string(),
        local_hash: None,
        remote_hash: None,
        prev_hash: None,
    };
    manifest_upsert_file(&conn, &row);
    let child = ManifestRow {
        item_key: "f2".into(),
        view: "my-files".into(),
        rel_path: "gone/a.txt".into(),
        item_id: "f2".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: 10,
        local_mtime_ms: 0,
        local_path: folder.join("a.txt").to_string_lossy().to_string(),
        local_hash: None,
        remote_hash: None,
        prev_hash: None,
    };
    manifest_upsert_file(&conn, &child);
    env.tombstones
        .lock()
        .unwrap()
        .insert(folder.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_tombstones(&mut ctx).await.unwrap();

    assert!(manifest_by_item_key(&conn, "f1").is_none());
    assert!(manifest_by_item_key(&conn, "f2").is_none(), "subtree rows die with the folder");
    assert!(env.tombstones.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T2 (presence-wins for folders): content re-created at a folder
/// tombstone path — nothing is deleted anywhere, the row stays for the
/// analyze/sweep phases to reconcile.
#[tokio::test]
async fn recreated_folder_at_tombstone_is_reconciled() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("folder-recreated");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // The folder EXISTS again with fresh user content.
    let folder = dir.join("gone");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("new.txt"), b"fresh user content").unwrap();
    let mut row = synced_file_row("my-files", "f1", "gone", &folder);
    row.kind = "folder".into();
    row.ctag = Some("c-e1".into());
    row.etag = Some("e1".into());
    row.local_mtime_ms = 0;
    manifest_upsert_file(&conn, &row);
    env.tombstones
        .lock()
        .unwrap()
        .insert(folder.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_tombstones(&mut ctx).await.unwrap();

    assert_eq!(
        std::fs::read(folder.join("new.txt")).unwrap(),
        b"fresh user content",
        "the re-created folder and its content must survive"
    );
    assert!(manifest_by_item_key(&conn, "f1").is_some(), "the row stays for reconciliation");
    assert!(env.tombstones.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T2: a remotely deleted folder clears the local SYNCED copies but
/// keeps modified-copy backups AND never-synced user files (the folder
/// stays while it holds them).
#[tokio::test]
async fn remote_folder_removal_keeps_modified_and_unsynced_files() {
    let app = tauri::test::mock_app();
    let mut env = test_env("remote-folder-removed");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    let host = current_host();

    let folder = dir.join("gone");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("synced.txt"), b"synced content").unwrap();
    let backup = format!("edit.{host}.2026-12-26_10-00-00.txt");
    std::fs::write(folder.join(&backup), b"local edit").unwrap();
    std::fs::write(folder.join("mine.txt"), b"never synced").unwrap();

    let mut row = synced_file_row("my-files", "f1", "gone", &folder);
    row.kind = "folder".into();
    row.ctag = Some("c-f1".into());
    manifest_upsert_file(&conn, &row);
    let child = synced_file_row("my-files", "f2", "gone/synced.txt", &folder.join("synced.txt"));
    manifest_upsert_file(&conn, &child);

    // The @removed flow: a RemoveLocal task for the folder.
    let task = SyncTask::new(
        "f1".to_string(),
        TaskKind::RemoveLocal,
        json!({ "target": folder.to_string_lossy(), "folder": true }),
        "remote-removed",
    );
    pool_put(&conn, &task);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    execute_task_pool(&mut ctx).await.unwrap();

    assert!(!folder.join("synced.txt").exists(), "the synced copy goes with the folder");
    assert!(
        folder.join(&backup).exists(),
        "modified-copy backups are kept"
    );
    assert!(
        folder.join("mine.txt").exists(),
        "never-synced user files survive a remote folder deletion"
    );
    assert!(folder.exists(), "the folder stays while it holds user content");
    assert!(
        manifest_by_item_key(&conn, "f1").is_none()
            && manifest_by_item_key(&conn, "f2").is_none(),
        "subtree rows are gone"
    );
    assert_eq!(pool_count(&conn), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T3: renaming a FOLDER patches the server once and rewrites the
/// whole subtree of rows (paths and rel prefixes); children are not
/// re-uploaded.
#[tokio::test]
async fn folder_rename_rewrites_subtree_rows_and_patches_server() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "f1" })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("folder-rename");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let old = dir.join("old");
    let new = dir.join("new");
    std::fs::create_dir_all(new.join("sub")).unwrap();
    std::fs::write(new.join("a.txt"), b"aaa").unwrap();
    std::fs::write(new.join("sub").join("b.txt"), b"bbb").unwrap();

    let mut folder = synced_file_row("my-files", "f1", "old", &new);
    folder.kind = "folder".into();
    folder.local_path = old.to_string_lossy().to_string();
    folder.local_mtime_ms = 0;
    manifest_upsert_file(&conn, &folder);
    let mut a = synced_file_row("my-files", "f2", "old/a.txt", &new.join("a.txt"));
    a.local_path = old.join("a.txt").to_string_lossy().to_string();
    manifest_upsert_file(&conn, &a);
    let mut b = synced_file_row("my-files", "f3", "old/sub/b.txt", &new.join("sub").join("b.txt"));
    b.local_path = old.join("sub").join("b.txt").to_string_lossy().to_string();
    manifest_upsert_file(&conn, &b);

    env.renames.lock().unwrap().insert(
        old.to_string_lossy().to_string(),
        new.to_string_lossy().to_string(),
    );
    env.tombstones
        .lock()
        .unwrap()
        .insert(old.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_renames(&mut ctx).await.unwrap();

    let f1 = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(f1.local_path, new.to_string_lossy());
    assert_eq!(f1.rel_path, "new");
    let f2 = manifest_by_item_key(&conn, "f2").unwrap();
    assert_eq!(f2.local_path, new.join("a.txt").to_string_lossy());
    assert_eq!(f2.rel_path, "new/a.txt");
    let f3 = manifest_by_item_key(&conn, "f3").unwrap();
    assert_eq!(f3.local_path, new.join("sub").join("b.txt").to_string_lossy());
    assert_eq!(f3.rel_path, "new/sub/b.txt");
    assert!(pool_all(&conn).is_empty(), "children are not re-uploaded");
    assert!(env.tombstones.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T5: a row checked less than 5 minutes ago is skipped by the sweep —
/// no request, no restore task, the row stays until its slot expires.
#[tokio::test]
async fn sweep_respects_per_row_throttle() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // If the throttle were ignored, the sweep would fetch meta and,
    // finding a changed remote, enqueue a RESTORE task.
    let meta = file_meta("f1", "throttled.txt", 10, "e2", &crate::hash::quickxor_b64(b"changed!!"));
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(meta))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("sweep-throttle");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // The file is missing locally (sweep premise), row remains.
    let row = ManifestRow {
        item_key: "f1".into(),
        view: "my-files".into(),
        rel_path: "throttled.txt".into(),
        item_id: "f1".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: 10,
        local_mtime_ms: 1000,
        local_path: dir.join("throttled.txt").to_string_lossy().to_string(),
        local_hash: None,
        remote_hash: None,
        prev_hash: None,
    };
    manifest_upsert_file(&conn, &row);
    // Checked seconds ago → inside the 5-minute slot.
    env.last_checked.insert("f1".to_string(), now_ms() - 1000);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    sweep_remote_deletions(&mut ctx, "my-files", Some(dir.to_str().unwrap())).await
        .unwrap();

    assert!(manifest_by_item_key(&conn, "f1").is_some(), "the row survives the throttled check");
    assert!(pool_all(&conn).is_empty(), "no restore task was enqueued");
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Test Plan: T1 run_pass convergence, T4 upload machinery
// ---------------------------------------------------------------------------

/// T1: a full pass — remote changed AND locally modified in the same
/// pass. The remote analyze queues a conflict download, the local
/// analyze sees the queued task and does not replace it with an upload;
/// the executor backs the local copy up and fetches the web version.
/// The redundant upload never reaches the server, the deltaLink lands.
#[tokio::test]
async fn full_pass_converges_conflict_in_one_pass() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let web_hash = crate::hash::quickxor_b64(b"web version!!");
    let mut remote_meta = file_meta("f1", "doc.txt", 13, "e2", &web_hash);
    remote_meta["parentReference"] = json!({ "path": "/drive/root:" });
    // Initial delta enumeration: one changed file + a deltaLink.
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [remote_meta],
            "@odata.deltaLink": format!("{}/me/drive/root/delta/link-1", server.uri())
        })))
        .mount(&server)
        .await;
    content_mock(&server, "f1", b"web version!!").await;
    // Drive root id for the local-walk root.
    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "root" })))
        .mount(&server)
        .await;
    // The shared view is empty.
    Mock::given(method("GET"))
        .and(path("/me/drive/sharedWithMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/insights/shared"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;
    // No stray server deletions, no unexpected upload sessions.
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/f1/createUploadSession"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("full-pass-conflict");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    let shared_dir = dir.join("shared");
    std::fs::create_dir_all(&shared_dir).unwrap();

    // Local copy, modified after the last sync (row's mtime is stale).
    let target = dir.join("doc.txt");
    std::fs::write(&target, b"local edit!!").unwrap();
    let baseline_hash = crate::hash::quickxor_b64(b"baseline!");
    let row = ManifestRow {
        item_key: "f1".into(),
        view: "my-files".into(),
        rel_path: "doc.txt".into(),
        item_id: "f1".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: 9,
        local_mtime_ms: 1000,
        local_path: target.to_string_lossy().to_string(),
        local_hash: Some(baseline_hash.clone()),
        prev_hash: Some(baseline_hash.clone()),
        remote_hash: Some(baseline_hash.clone()),
    };
    manifest_upsert_file(&conn, &row);

    let dirs = SyncDirsConfig {
        my_files_dir: Some(dir.to_string_lossy().to_string()),
        shared_with_me_dir: Some(shared_dir.to_string_lossy().to_string()),
    };
    let mut ctx = ctx_of(app.handle(), &mut env).await;
    run_pass(&mut ctx, &dirs).await.unwrap();

    // The web version takes the original name…
    assert_eq!(std::fs::read(&target).unwrap(), b"web version!!");
    // …the local edit is preserved as a marked backup…
    let host = current_host();
    let backups: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("doc.{host}."))
        })
        .collect();
    assert_eq!(backups.len(), 1, "one conflict backup: {backups:?}");
    assert_eq!(std::fs::read(&backups[0]).unwrap(), b"local edit!!");
    // …the row is verified against the web version…
    let row = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(row.prev_hash.as_deref(), Some(web_hash.as_str()));
    // …the pool is drained, and the delta link is stored.
    assert!(pool_all(&conn).is_empty(), "no upload was made for the conflict file");
    assert!(state_get(&conn, "delta:me").is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T1: a rename pair AND the watcher's Remove event for the old path
/// arrive in the same pass — the rename phase claims both: one server
/// PATCH, no deletion, no re-upload.
#[tokio::test]
async fn rename_claimed_before_tombstone_in_full_pass() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let mut new_meta = file_meta("f1", "new.txt", 8, "e1", &crate::hash::quickxor_b64(b"content!"));
    new_meta["parentReference"] = json!({ "path": "/drive/root:" });
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [new_meta],
            "@odata.deltaLink": "http://delta-link"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "root" })))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "f1" })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/sharedWithMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/insights/shared"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("full-pass-rename");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    let shared_dir = dir.join("shared");
    std::fs::create_dir_all(&shared_dir).unwrap();

    // The renamed file on disk; the row still points at the old path.
    let old = dir.join("old.txt");
    let new = dir.join("new.txt");
    std::fs::write(&new, b"content!").unwrap();
    let meta = std::fs::metadata(&new).unwrap();
    let hash = crate::hash::local_hash(&new).unwrap();
    let row = ManifestRow {
        item_key: "f1".into(),
        view: "my-files".into(),
        rel_path: "old.txt".into(),
        item_id: "f1".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: meta.len() as i64,
        local_mtime_ms: mtime_ms_of(&meta).unwrap(),
        local_path: old.to_string_lossy().to_string(),
        local_hash: Some(hash.clone()),
        prev_hash: Some(hash.clone()),
        remote_hash: Some(hash.clone()),
    };
    manifest_upsert_file(&conn, &row);

    env.renames.lock().unwrap().insert(
        old.to_string_lossy().to_string(),
        new.to_string_lossy().to_string(),
    );
    env.tombstones
        .lock()
        .unwrap()
        .insert(old.to_string_lossy().to_string(), now_ms());

    let dirs = SyncDirsConfig {
        my_files_dir: Some(dir.to_string_lossy().to_string()),
        shared_with_me_dir: Some(shared_dir.to_string_lossy().to_string()),
    };
    let mut ctx = ctx_of(app.handle(), &mut env).await;
    run_pass(&mut ctx, &dirs).await.unwrap();

    let row = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(row.local_path, new.to_string_lossy());
    assert_eq!(row.rel_path, "new.txt");
    assert!(
        pool_all(&conn).is_empty(),
        "the renamed content is not re-uploaded"
    );
    assert!(state_get(&conn, "delta:me").is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T4: uploading a deeply nested new file creates every missing folder
/// along the path (two folder creations) before the content upload.
#[tokio::test]
async fn nested_local_upload_creates_missing_folders() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let local_hash = crate::hash::quickxor_b64(b"nested content");
    Mock::given(method("GET"))
        .and(path("/me/drive/items/root/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/root/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "fa", "name": "a", "folder": {}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/fa/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/fa/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "fb", "name": "b", "folder": {}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/fb/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/fb/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "fc", "name": "c.txt", "file": {},
            "eTag": "e1", "cTag": "c-e1"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/fc/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "uploadUrl": format!("{}/upload-session", server.uri())
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/upload-session"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "eTag": "e2", "cTag": "c-e2",
            "file": { "hashes": { "quickXorHash": local_hash } }
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let env = test_env("nested-upload");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let file = dir.join("a").join("b").join("c.txt");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"nested content").unwrap();
    let size = std::fs::metadata(&file).unwrap().len();

    let task = SyncTask::new(
        "path:a/b/c.txt".to_string(),
        TaskKind::UploadFile,
        json!({
            "view": "my-files",
            "drive_tag": "me",
            "rel_path": "a/b/c.txt",
            "local_path": file.to_string_lossy(),
            "parent_rel": "a/b",
            "rel_root": "",
            "root_item_id": "root",
            "file_name": "c.txt",
            "size": size,
            "mtime_ms": 0,
            "item_id": null,
        }),
        "local-new",
    );

    run_upload_task(
        "fake-token".to_string(),
        conn.clone(),
        env.running.clone(),
        app.handle().clone(),
        task,
    )
    .await
    .unwrap();

    let row = manifest_by_item_key(&conn, "fc").unwrap();
    assert_eq!(row.item_id, "fc");
    assert_eq!(row.rel_path, "a/b/c.txt");
    assert_eq!(row.prev_hash.as_deref(), Some(local_hash.as_str()));
    assert!(pool_count(&conn) == 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T4: a placeholder creation conflict (409) adopts the EXISTING remote
/// item instead of duplicating it.
#[tokio::test]
async fn upload_adopts_existing_item_on_409() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let local_hash = crate::hash::quickxor_b64(b"the upload");
    Mock::given(method("POST"))
        .and(path("/me/drive/items/root/children"))
        .respond_with(ResponseTemplate::new(409))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/root/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [file_meta("existing", "file.txt", 10, "e1",
                &crate::hash::quickxor_b64(b"other bytes"))]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/existing/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "uploadUrl": format!("{}/upload-session", server.uri())
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/upload-session"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "eTag": "e2", "cTag": "c-e2",
            "file": { "hashes": { "quickXorHash": local_hash } }
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let env = test_env("adopt-409");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let file = dir.join("file.txt");
    std::fs::write(&file, b"the upload").unwrap();
    let size = std::fs::metadata(&file).unwrap().len();

    let task = SyncTask::new(
        "path:file.txt".to_string(),
        TaskKind::UploadFile,
        json!({
            "view": "my-files",
            "drive_tag": "me",
            "rel_path": "file.txt",
            "local_path": file.to_string_lossy(),
            "parent_rel": "",
            "rel_root": "",
            "root_item_id": "root",
            "file_name": "file.txt",
            "size": size,
            "mtime_ms": 0,
            "item_id": null,
        }),
        "local-new",
    );

    run_upload_task(
        "fake-token".to_string(),
        conn.clone(),
        env.running.clone(),
        app.handle().clone(),
        task,
    )
    .await
    .unwrap();

    let row = manifest_by_item_key(&conn, "existing").unwrap();
    assert_eq!(row.item_id, "existing", "the existing item was adopted");
    assert_eq!(row.prev_hash.as_deref(), Some(local_hash.as_str()));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T4: an EMPTY file uploads through a placeholder only — no upload
/// session is ever created — and still gets a verified baseline.
#[tokio::test]
async fn empty_file_upload_creates_placeholder_without_session() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/root/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "pe", "name": "empty.txt", "file": {},
            "eTag": "e1", "cTag": "c-e1"
        })))
        .mount(&server)
        .await;
    // The session endpoint FAILS: a 0-byte upload must never touch it.
    Mock::given(method("POST"))
        .and(path("/me/drive/items/pe/createUploadSession"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let env = test_env("empty-upload");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let file = dir.join("empty.txt");
    std::fs::write(&file, b"").unwrap();

    let task = SyncTask::new(
        "path:empty.txt".to_string(),
        TaskKind::UploadFile,
        json!({
            "view": "my-files",
            "drive_tag": "me",
            "rel_path": "empty.txt",
            "local_path": file.to_string_lossy(),
            "parent_rel": "",
            "rel_root": "",
            "root_item_id": "root",
            "file_name": "empty.txt",
            "size": 0,
            "mtime_ms": 0,
            "item_id": null,
        }),
        "local-new",
    );

    run_upload_task(
        "fake-token".to_string(),
        conn.clone(),
        env.running.clone(),
        app.handle().clone(),
        task,
    )
    .await
    .unwrap();

    let row = manifest_by_item_key(&conn, "pe").unwrap();
    assert_eq!(row.size, 0);
    assert!(
        row.is_verified_synced(),
        "the empty file's baseline is verified (no session needed)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T4: a local file that vanishes between analyze and execution drops
/// its upload task quietly — no request is made at all.
#[tokio::test]
async fn upload_task_dropped_when_local_file_vanished() {
    let _graph_guard = crate::components::graph::set_graph_base_for_test("http://127.0.0.1:1");
    let app = tauri::test::mock_app();
    let env = test_env("vanished-upload");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let task = SyncTask::new(
        "path:gone.txt".to_string(),
        TaskKind::UploadFile,
        json!({
            "view": "my-files",
            "drive_tag": "me",
            "rel_path": "gone.txt",
            "local_path": dir.join("gone.txt").to_string_lossy(),
            "parent_rel": "",
            "rel_root": "",
            "root_item_id": "root",
            "file_name": "gone.txt",
            "size": 10,
            "mtime_ms": 0,
            "item_id": null,
        }),
        "local-new",
    );
    pool_put(&conn, &task);

    run_upload_task(
        "fake-token".to_string(),
        conn.clone(),
        env.running.clone(),
        app.handle().clone(),
        task,
    )
    .await
    .unwrap();

    assert_eq!(pool_count(&conn), 0, "the task left the pool quietly");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// T5: a locally edited top-level shared file whose server copy ALSO
/// changed becomes a conflict task (the snapshot flow protects the
/// server version at execution).
#[tokio::test]
async fn shared_top_level_local_edit_with_remote_change_is_a_conflict() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let web_hash = crate::hash::quickxor_b64(b"web new!!");
    Mock::given(method("GET"))
        .and(path("/me/drive/sharedWithMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [
            {
                "id": "g1", "name": "top.txt", "size": 10,
                "eTag": "e2", "file": {},
                "remoteItem": {
                    "id": "r-top",
                    "parentReference": { "driveId": "d-1" },
                    "file": { "hashes": { "quickXorHash": web_hash } },
                    "size": 10
                }
            }
        ] })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/insights/shared"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": [] })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("shared-conflict");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Local copy present and modified, no row (first-sync state).
    let target = dir.join("top.txt");
    std::fs::write(&target, b"local edit").unwrap();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_view(&mut ctx, "shared-with-me", dir.to_str().unwrap())
        .await
        .unwrap();

    let tasks = pool_all(&conn);
    assert_eq!(tasks.len(), 1, "one conflict task: {tasks:?}");
    assert_eq!(tasks[0].kind, TaskKind::DownloadFile);
    assert_eq!(tasks[0].file_key, "r-top");
    assert_eq!(tasks[0].payload["conflict"], true);
    std::fs::remove_dir_all(&dir).unwrap();
}
