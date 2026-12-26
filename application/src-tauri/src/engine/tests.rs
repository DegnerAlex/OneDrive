//! Engine unit tests (see also mock_graph.rs for Graph scenarios).

use super::testkit::*;
use super::*;
use crate::manifest::open_in_memory_manifest;
use crate::task::pool_all;
use crate::task::pool_count;
use serde_json::json;
use crate::components::graph::set_graph_base_for_test;
use crate::engine::mock_graph::{content_mock, file_meta};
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
/// earlier cleanup that was interrupted between dropping the rows
/// and deleting the files) must still have its leftover local
/// copies removed — by the recorded subtree path, not by rows.
#[tokio::test]
async fn reconcile_cleans_orphaned_files_of_excluded_folder() {
    let app = tauri::test::mock_app();
    let mut env = test_env("reconcile-orphan");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Excluded folder, recorded by a full walk…
    let host = current_host();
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
    // …but its manifest rows are gone while the synced copies remain.
    let orphaned = dir.join("excluded-folder");
    std::fs::create_dir_all(orphaned.join("sub")).unwrap();
    std::fs::write(orphaned.join("synced.txt"), b"synced copy").unwrap();
    let backup_name = format!("edited.{host}.2026-12-26_10-00-00.txt");
    std::fs::write(orphaned.join(&backup_name), b"user edit kept as backup").unwrap();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    reconcile_exclusions(&mut ctx).await;

    assert!(
        !orphaned.join("synced.txt").exists(),
        "the synced copy must be removed"
    );
    assert!(
        orphaned.join(&backup_name).exists(),
        "user-modified copies are still kept under their marked names"
    );
    // The folder itself stays: it still holds the user's backup copy
    // (an emptied excluded folder WOULD be removed by this path).
    assert!(
        orphaned.exists(),
        "the dir is kept while it holds the backup"
    );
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
