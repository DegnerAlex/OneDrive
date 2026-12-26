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

//! Mock Graph server + algorithm scenario tests (Phase E).
//!
//! A stateful in-process wiremock server stands in for Graph; the
//! engine's base URL is redirected to it, so the real code paths
//! (analyze → task pool → executor, delta, conflicts, verification)
//! run end-to-end without touching Microsoft.

use super::*;
use crate::engine::testkit::{TestEnv, ctx_of, temp_dir, test_env};
use crate::graph::set_graph_base_for_test;
use crate::manifest::{history_for_item, state_get};
use crate::task::pool_count;
use serde_json::json;
use std::sync::atomic::AtomicU64;
use tokio::sync::Mutex as AsyncMutex;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub(crate) fn file_meta(id: &str, name: &str, size: u64, etag: &str, hash: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "size": size,
        "eTag": etag,
        "cTag": format!("c-{etag}"),
        "file": { "hashes": { "quickXorHash": hash } }
    })
}

/// Serve one children listing with the given items.
pub(crate) async fn children_mock(server: &MockServer, url_path: &str, items: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path(url_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": items })))
        .mount(server)
        .await;
}

pub(crate) async fn content_mock(server: &MockServer, item_id: &str, body: &'static [u8]) {
    Mock::given(method("GET"))
        .and(path(format!("/me/drive/items/{item_id}/content")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
        .mount(server)
        .await;
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

/// First sync: full walk seeds the manifest + downloads content, then
/// the deltaLink is stored; the second delta pass is a no-op.
#[tokio::test]
async fn first_sync_seeds_manifest_then_delta_pass_is_a_noop() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let hash = crate::hash::quickxor_b64(b"hello");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "a.txt", 5, "e1", &hash)],
    )
    .await;
    content_mock(&server, "f1", b"hello").await;
    // The delta-first enumeration: the INITIAL delta listing IS the
    // full-drive scan (recursive, known total).
    let f1_delta = {
        let mut m = file_meta("f1", "a.txt", 5, "e1", &hash);
        m["parentReference"] = json!({ "path": "/drive/root:" });
        m
    };
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [f1_delta],
            "@odata.deltaLink": format!("{}/deltalink", server.uri()),
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/deltalink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [],
            "@odata.deltaLink": format!("{}/deltalink", server.uri()),
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("first-sync");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    let mut ctx = ctx_of(app.handle(), &mut env).await;
    let result = analyze_remote_me(&mut ctx, "my-files", &dir).await;
    assert!(result.is_ok(), "analyze failed: {result:?}");

    // The full walk queued the file.
    assert_eq!(pool_count(&conn), 1);
    assert!(state_get(&conn, "delta:me").is_some(), "deltaLink seeded");

    // Execute the pool: content lands on disk, manifest + history fill.
    let executed = execute_task_pool(&mut ctx).await;
    assert!(executed.is_ok(), "execute failed: {executed:?}");
    let target = dir.join("a.txt");
    assert_eq!(std::fs::read(&target).unwrap(), b"hello");
    let row = manifest_by_item_key(&conn, "f1").expect("manifest row recorded");
    assert_eq!(row.remote_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(row.prev_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(pool_count(&conn), 0, "finished tasks leave the pool");
    let history = history_for_item(&conn, "f1");
    assert_eq!(history.len(), 2, "local + remote hash recorded");
    assert!(
        history
            .iter()
            .any(|(h, s, a)| h == &hash && s == "remote" && a == "download")
    );
    assert!(
        history
            .iter()
            .any(|(h, s, a)| h == &hash && s == "local" && a == "download")
    );

    // Second pass over the deltaLink: no changes → no tasks.
    let second = analyze_remote_me(&mut ctx, "my-files", &dir).await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(
        pool_count(&conn),
        0,
        "delta pass with no changes is a no-op"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A web-side edit produces a DownloadFile task that overwrites in
/// place and appends the new hashes to the file's history (req.
/// remote-8).
#[tokio::test]
async fn web_edit_downloads_and_appends_hash_history() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let old_hash = crate::hash::quickxor_b64(b"version one");
    let new_hash = crate::hash::quickxor_b64(b"version two, edited on the web");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "doc.txt", 30, "e2", &new_hash)],
    )
    .await;
    content_mock(&server, "f1", b"version two, edited on the web").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("web-edit");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Seed a synced row for the OLD version (with a stale etag).
    let target = dir.join("doc.txt");
    std::fs::write(&target, b"version one").unwrap();
    let meta = std::fs::metadata(&target).unwrap();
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
            size: meta.len() as i64,
            local_mtime_ms: mtime_ms_of(&meta).unwrap(),
            local_path: target.to_string_lossy().to_string(),
            local_hash: Some(old_hash.clone()),
            remote_hash: Some(old_hash.clone()),
            prev_hash: Some(old_hash.clone()),
        },
    );

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    execute_task_pool(&mut ctx).await.unwrap();

    // In-place overwrite (no rename): same path, new content.
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"version two, edited on the web"
    );
    let row = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(row.etag.as_deref(), Some("e2"), "etag refreshed");
    assert_eq!(row.prev_hash.as_deref(), Some(new_hash.as_str()));
    let history = history_for_item(&conn, "f1");
    assert!(
        history
            .iter()
            .any(|(h, s, a)| h == &new_hash && s == "remote" && a == "download")
    );
    assert!(
        history
            .iter()
            .any(|(h, s, a)| h == &new_hash && s == "local" && a == "download")
    );
    assert_eq!(pool_count(&conn), 0);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Local edit + remote edit → conflict: the local copy is backed up
/// under `name.<host>.<date>.ext` (host+date once), the remote content
/// lands under the original name, and the backup is never uploaded.
#[tokio::test]
async fn conflict_backs_up_local_copy_and_takes_remote() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let remote_hash = crate::hash::quickxor_b64(b"remote wins after conflict");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "plan.txt", 27, "e9", &remote_hash)],
    )
    .await;
    content_mock(&server, "f1", b"remote wins after conflict").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("conflict");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // A synced row whose local copy the user has since modified (size
    // mismatch → local_state reports Modified).
    let target = dir.join("plan.txt");
    std::fs::write(&target, b"my local edit").unwrap();
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "f1".into(),
            view: "my-files".into(),
            rel_path: "plan.txt".into(),
            item_id: "f1".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: 999, // not the on-disk size → Modified
            local_mtime_ms: 1,
            local_path: target.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    execute_task_pool(&mut ctx).await.unwrap();

    // The remote content wins the original name...
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"remote wins after conflict"
    );
    // ...and the local edit is preserved under a marked backup name.
    let backup: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n != "plan.txt")
        .collect();
    assert_eq!(backup.len(), 1, "exactly one backup: {backup:?}");
    assert!(
        backup[0].starts_with("plan.") && backup[0].ends_with(".txt"),
        "backup name pattern: {}",
        backup[0]
    );
    let segments: Vec<&str> = backup[0].trim_end_matches(".txt").split('.').collect();
    assert_eq!(segments.len(), 3, "host+date exactly once: {segments:?}");
    assert_eq!(
        std::fs::read(dir.join(&backup[0])).unwrap(),
        b"my local edit",
        "the backup keeps the user's content"
    );
    // The refreshed row describes the new remote version.
    let row = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(row.prev_hash.as_deref(), Some(remote_hash.as_str()));
    assert_eq!(pool_count(&conn), 0);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A corrupted download (server hash ≠ downloaded bytes) is retried,
/// never recorded as synced (req. parity-4).
#[tokio::test]
async fn corrupted_download_is_retried_not_marked_synced() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let wrong_hash = crate::hash::quickxor_b64(b"definitely not the content");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "bad.txt", 5, "e1", &wrong_hash)],
    )
    .await;
    content_mock(&server, "f1", b"hello").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("corrupt");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    execute_task_pool(&mut ctx).await.unwrap();

    // The task stays in the pool with an attempt counted…
    let tasks = pool_all(&conn);
    assert_eq!(tasks.len(), 1, "the failed task is retried");
    assert_eq!(tasks[0].attempts, 1);
    // …and nothing was recorded as synced.
    assert!(
        manifest_by_item_key(&conn, "f1").is_none(),
        "a hash-mismatched file is never marked synced"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// An expired deltaLink (HTTP 410) clears itself and the pass falls
/// back to a full walk (req. remote-2).
#[tokio::test]
async fn expired_delta_link_falls_back_to_full_walk() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let hash = crate::hash::quickxor_b64(b"walked");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "w.txt", 6, "e1", &hash)],
    )
    .await;
    content_mock(&server, "f1", b"walked").await;
    Mock::given(method("GET"))
        .and(path("/deltalink"))
        .respond_with(ResponseTemplate::new(410))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("delta-gone");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    state_set(&conn, "delta:me", &format!("{}/deltalink", server.uri()));

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();

    // The 410 cleared the stale link and the full walk still queued
    // the file for download.
    assert!(
        state_get(&conn, "delta:me").is_none(),
        "expired link is dropped"
    );
    assert_eq!(pool_count(&conn), 1, "full walk fallback ran");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A 429 with `Retry-After` is honored once and the request succeeds
/// afterwards (Phase F3 backoff helper).
#[tokio::test]
async fn throttled_graph_call_retries_after_retry_after() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let hash = crate::hash::quickxor_b64(b"throttled");
    // First hit: 429 (one time only), afterwards the normal listing.
    Mock::given(method("GET"))
        .and(path("/me/drive/root/children"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "0")
                .set_body_json(json!({ "error": { "code": "throttled" } })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "t.txt", 9, "e1", &hash)],
    )
    .await;
    content_mock(&server, "f1", b"throttled").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("throttle");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    execute_task_pool(&mut ctx).await.unwrap();

    assert_eq!(std::fs::read(dir.join("t.txt")).unwrap(), b"throttled");
    assert_eq!(pool_count(&conn), 0);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// `@removed` on a delta listing: an untouched local copy is removed;
/// a locally modified copy is kept and reported (req. remote-6/7).
#[tokio::test]
async fn delta_removed_items_drive_local_removal_decisions() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // The deltaLink itself reports the removals.
    Mock::given(method("GET"))
        .and(path("/deltalink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                { "id": "gone", "@removed": { "reason": "deleted" } },
                { "id": "kept", "@removed": { "reason": "deleted" } }
            ],
            "@odata.deltaLink": format!("{}/deltalink", server.uri()),
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("delta-removed");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    // Start with a seeded deltaLink so the pass goes straight to delta.
    state_set(&conn, "delta:me", &format!("{}/deltalink", server.uri()));

    // "gone": synced and untouched → RemoveLocal task.
    let gone = dir.join("gone.txt");
    std::fs::write(&gone, b"").unwrap();
    let gm = std::fs::metadata(&gone).unwrap();
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "gone".into(),
            view: "my-files".into(),
            rel_path: "gone.txt".into(),
            item_id: "gone".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c1".into()),
            size: gm.len() as i64,
            local_mtime_ms: mtime_ms_of(&gm).unwrap(),
            local_path: gone.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );

    // "kept": modified locally → stays on disk.
    let kept = dir.join("kept.txt");
    std::fs::write(&kept, b"modified by user").unwrap();
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "kept".into(),
            view: "my-files".into(),
            rel_path: "kept.txt".into(),
            item_id: "kept".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c1".into()),
            size: 999, // mismatch → Modified
            local_mtime_ms: 1,
            local_path: kept.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();

    let tasks = pool_all(&conn);
    let removed = tasks
        .iter()
        .find(|t| t.file_key == "gone")
        .expect("RemoveLocal task for the untouched copy");
    assert_eq!(removed.kind, TaskKind::RemoveLocal);
    assert!(
        !tasks
            .iter()
            .any(|t| t.file_key == "kept" && t.kind != TaskKind::RemoveLocal),
        "the modified local copy is never overwritten; it is kept via the removal path"
    );

    // Execute: "gone.txt" is deleted from disk (after its row); the
    // modified "kept.txt" survives as a marked backup copy.
    execute_task_pool(&mut ctx).await.unwrap();
    assert!(
        !gone.exists(),
        "untouched copy removed with the remote item"
    );
    assert!(!kept.exists(), "the original name is freed");
    let backup: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        backup
            .iter()
            .any(|n| n.starts_with("kept.") && n.ends_with(".txt")),
        "the modified copy is kept under a marked backup name: {backup:?}"
    );
    assert_eq!(
        std::fs::read(dir.join(&backup.iter().find(|n| n.starts_with("kept.")).unwrap())).unwrap(),
        b"modified by user",
        "the backup keeps the user's content"
    );
    assert!(manifest_by_item_key(&conn, "gone").is_none());
    assert!(
        manifest_by_item_key(&conn, "kept").is_none(),
        "kept copy's row is dropped so the sweep never deletes remote items for it"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A re-checked item (previously excluded, now synced again) MUST be
/// re-downloaded even though the delta listing never reports it: its
/// remote copy did not change since the link was stored. Reconciling
/// the exclusion transition drops the delta links and forces a full
/// walk that reconsiders the item.
#[tokio::test]
async fn re_checked_item_is_re_synced_after_exclusion() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let hash = crate::hash::quickxor_b64(b"re-checked");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "back.txt", 10, "e1", &hash)],
    )
    .await;
    content_mock(&server, "f1", b"re-checked").await;
    // The initial delta listing carries the item (delta-first
    // enumeration), while the STORED link reports no changes — a
    // delta-only pass would never surface the re-checked item.
    let re_item = {
        let mut m = file_meta("f1", "back.txt", 10, "e1", &hash);
        m["parentReference"] = json!({ "path": "/drive/root:" });
        m
    };
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [re_item],
            "@odata.deltaLink": format!("{}/deltalink", server.uri()),
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/deltalink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [],
            "@odata.deltaLink": format!("{}/deltalink", server.uri()),
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("re-check");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Previous pass state: "f1" was excluded. The user has now checked
    // it again (engine excluded list is empty) — but the file is gone
    // locally and has no manifest row.
    state_set(&conn, "delta:me", &format!("{}/deltalink", server.uri()));
    state_set(&conn, "excluded_ids", &json!(["f1"]).to_string());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    reconcile_exclusions(&mut ctx).await;

    // The transition dropped the delta links → this pass is a full walk.
    assert!(
        state_get(&conn, "delta:me").is_none(),
        "delta links must be cleared on a re-check transition"
    );
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    execute_task_pool(&mut ctx).await.unwrap();

    // The file is back on disk and recorded — no longer ignored.
    let target = dir.join("back.txt");
    assert_eq!(std::fs::read(&target).unwrap(), b"re-checked");
    let row = manifest_by_item_key(&conn, "f1").expect("re-checked item must be synced");
    assert_eq!(row.prev_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(pool_count(&conn), 0);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// The re-check flow can leave a stale local copy under the original
/// name while the manifest row is gone: the row-less download must back
/// that copy up (conflict) instead of overwriting it blindly.
#[tokio::test]
async fn rowless_download_backs_up_existing_local_copy() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let hash = crate::hash::quickxor_b64(b"fresh server copy");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "kept.txt", 17, "e1", &hash)],
    )
    .await;
    content_mock(&server, "f1", b"fresh server copy").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("rowless-conflict");
    let dir = env.dir.clone();

    // No manifest row (uncheck dropped it), but a local copy still
    // exists under the original name.
    let target = dir.join("kept.txt");
    std::fs::write(&target, b"precious local data").unwrap();

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    execute_task_pool(&mut ctx).await.unwrap();

    // Remote content under the original name; the local copy preserved
    // as a marked backup.
    assert_eq!(std::fs::read(&target).unwrap(), b"fresh server copy");
    let backup: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n != "kept.txt")
        .collect();
    assert_eq!(backup.len(), 1, "exactly one backup: {backup:?}");
    assert_eq!(
        std::fs::read(dir.join(&backup[0])).unwrap(),
        b"precious local data",
        "the stale local copy must be preserved"
    );
    let row = manifest_by_item_key(&env.conn, "f1").unwrap();
    assert_eq!(row.prev_hash.as_deref(), Some(hash.as_str()));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A remote edit that keeps the file SIZE identical (etag/hash change
/// only) must still be re-fetched: `download_to_file`'s size-shortcut
/// skips only when `force` is false — and force used to be derived from
/// the conflict flag, which is false for this case. Regression test for
/// the review finding (the file would retry forever and never update).
#[tokio::test]
async fn same_size_remote_edit_is_still_downloaded() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // Same byte length, different content → different hash, new etag.
    let old_hash = crate::hash::quickxor_b64(b"version-one!!");
    let new_hash = crate::hash::quickxor_b64(b"version-two!!");
    assert_eq!(old_hash.len(), new_hash.len());
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f1", "same.txt", 13, "e2", &new_hash)],
    )
    .await;
    content_mock(&server, "f1", b"version-two!!").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("same-size");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    let target = dir.join("same.txt");
    std::fs::write(&target, b"version-one!!").unwrap();
    let meta = std::fs::metadata(&target).unwrap();
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "f1".into(),
            view: "my-files".into(),
            rel_path: "same.txt".into(),
            item_id: "f1".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: meta.len() as i64,
            local_mtime_ms: mtime_ms_of(&meta).unwrap(),
            local_path: target.to_string_lossy().to_string(),
            local_hash: Some(old_hash.clone()),
            prev_hash: Some(old_hash.clone()),
            remote_hash: Some(old_hash.clone()),
        },
    );

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    execute_task_pool(&mut ctx).await.unwrap();

    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"version-two!!",
        "a same-size remote edit must be fetched (force=true)"
    );
    let row = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(row.prev_hash.as_deref(), Some(new_hash.as_str()));
    assert_eq!(pool_count(&conn), 0);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Engine restart with pending pool tasks: tasks persisted in sqlite
/// are executed after the "restart" (fresh connection) (req.
/// analyze-7).
#[tokio::test]
async fn pending_tasks_execute_after_restart() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let hash = crate::hash::quickxor_b64(b"after restart");
    content_mock(&server, "f1", b"after restart").await;

    let _guard = set_graph_base_for_test(&server.uri());

    let dir = temp_dir("restart-pool");
    let db = dir.join("sync.sqlite");
    let task = SyncTask::new(
        "f1".to_string(),
        TaskKind::DownloadFile,
        json!({
            "url": format!("{}/me/drive/items/f1/content", server.uri()),
            "target": dir.join("r.txt").to_string_lossy(),
            "size": 13,
            "label": "r.txt",
            "item_id": "f1",
            "drive_tag": "me",
            "etag": "e1",
            "ctag": "c-e1",
            "remote_hash": hash,
            "conflict": false,
            "force": false,
            "view": "my-files",
        }),
        "remote-changed",
    );
    {
        // "First app run": queue a task, then "crash".
        let conn = Arc::new(StdMutex::new(crate::manifest::open_manifest_at(&db)));
        pool_put(&conn, &task);
    }
    // "Restart": a fresh connection over the same sqlite file.
    let conn = Arc::new(StdMutex::new(crate::manifest::open_manifest_at(&db)));
    let mut env = TestEnv {
        conn: conn.clone(),
        dir: dir.clone(),
        tombstones: Arc::new(StdMutex::new(HashMap::new())),
        renames: Arc::new(StdMutex::new(HashMap::new())),
        excluded: Arc::new(StdMutex::new(Vec::new())),
        running: Arc::new(AtomicBool::new(true)),
        progress: Arc::new(AtomicU64::new(0)),
        pass_progress: Default::default(),
        shared: SharedListCache(Arc::new(AsyncMutex::new(None))),
        last_checked: HashMap::new(),
    };
    assert_eq!(pool_count(&conn), 1, "the pool survived the restart");
    let mut ctx = ctx_of(app.handle(), &mut env).await;
    execute_task_pool(&mut ctx).await.unwrap();
    assert_eq!(std::fs::read(dir.join("r.txt")).unwrap(), b"after restart");
    assert_eq!(pool_count(&conn), 0);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A pass containing both changed-remote and changed-local files runs
/// all downloads before any upload (req. parity-3).
#[tokio::test]
async fn executor_runs_downloads_before_uploads() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let remote_hash = crate::hash::quickxor_b64(b"fresh from the server");
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![file_meta("f-down", "down.txt", 21, "e5", &remote_hash)],
    )
    .await;
    content_mock(&server, "f-down", b"fresh from the server").await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("ordering");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Changed-remote file (row with stale etag; local matches size).
    let down = dir.join("down.txt");
    std::fs::write(&down, b"old synced copy here").unwrap();
    let dm = std::fs::metadata(&down).unwrap();
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "f-down".into(),
            view: "my-files".into(),
            rel_path: "down.txt".into(),
            item_id: "f-down".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: dm.len() as i64,
            local_mtime_ms: mtime_ms_of(&dm).unwrap(),
            local_path: down.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    // Remote analysis queues the download…
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    // …and the local analysis queues an upload for a second file.
    let up = dir.join("up.txt");
    std::fs::write(&up, b"local edit to upload").unwrap();

    let mut row = ManifestRow {
        item_key: "f-up".into(),
        view: "my-files".into(),
        rel_path: "up.txt".into(),
        item_id: "f-up".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: 999,
        local_mtime_ms: 1,
        local_path: up.to_string_lossy().to_string(),
        local_hash: None,
        remote_hash: None,
        prev_hash: None,
    };
    manifest_upsert_file(&conn, &row);
    row.prev_hash = Some("different".into());
    manifest_upsert_file(&conn, &row);
    analyze_local_tree(&mut ctx, &DriveRef::Me, "root", &dir, "", "my-files")
        .await
        .unwrap();

    let tasks = pool_all(&conn);
    let downloads = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::DownloadFile)
        .count();
    let uploads = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::UploadFile)
        .count();
    assert!(
        downloads >= 1 && uploads >= 1,
        "both kinds queued: {downloads}/{uploads}"
    );
    // pool_all sorts downloads first (parity-3).
    assert_eq!(tasks.first().unwrap().kind, TaskKind::DownloadFile);

    // Executing with the upload endpoint absent must still complete the
    // download first — verify the downloaded content landed while the
    // upload failed (retry), proving the order.
    execute_task_pool(&mut ctx).await.unwrap();
    assert_eq!(std::fs::read(&down).unwrap(), b"fresh from the server");
    let dl_task = pool_all(&conn).into_iter().find(|t| t.file_key == "f-up");
    assert!(
        dl_task.is_some(),
        "the upload (no mock endpoint) was attempted after the download completed and is being retried"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// The delta seed after the first full walk covers the WHOLE drive —
/// including items the user unchecked. It must not re-queue downloads
/// for excluded items (the walk filtered them; the seed used to leak
/// them back into the pool).
#[tokio::test]
async fn delta_seed_does_not_leak_excluded_items() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // Both a checked and an EXCLUDED file exist remotely.
    let checked = file_meta(
        "f-checked",
        "checked.txt",
        7,
        "e1",
        &crate::hash::quickxor_b64(b"checked"),
    );
    let excluded = file_meta(
        "f-excluded",
        "excluded.txt",
        8,
        "e1",
        &crate::hash::quickxor_b64(b"excluded"),
    );
    children_mock(
        &server,
        "/me/drive/root/children",
        vec![checked.clone(), excluded.clone()],
    )
    .await;
    content_mock(&server, "f-checked", b"checked").await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [checked, excluded],
            "@odata.deltaLink": format!("{}/deltalink", server.uri()),
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("seed-leak");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    // The user unchecked "excluded" — it never enters the engine.
    *env.excluded.lock().unwrap_or_else(|p| p.into_inner()) = vec!["f-excluded".to_string()];

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    let keys: Vec<String> = pool_all(&conn).into_iter().map(|t| t.file_key).collect();
    assert!(
        keys.contains(&"f-checked".to_string()),
        "the checked file is queued: {keys:?}"
    );
    assert!(
        !keys.contains(&"f-excluded".to_string()),
        "the excluded file must never be queued (seed leak): {keys:?}"
    );
    // Executor honors the guard even if something leaked.
    execute_task_pool(&mut ctx).await.unwrap();
    assert_eq!(std::fs::read(dir.join("checked.txt")).unwrap(), b"checked");
    assert!(
        !dir.join("excluded.txt").exists(),
        "the excluded file must not be downloaded"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A legacy row (pre-hashing engine) without prev_hash/remote_hash whose
/// content the server ALREADY has must adopt the server version as its
/// verified baseline — NOT re-upload 100 MB of identical data.
#[tokio::test]
async fn legacy_row_with_matching_server_content_is_adopted_not_reuploaded() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let hash = crate::hash::quickxor_b64(b"already on the server");
    let meta = file_meta("f1", "big.mp4", 20, "e1", &hash);
    children_mock(&server, "/me/drive/root/children", vec![meta.clone()]).await;
    // The adoption path fetches the item meta directly.
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(meta))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("adopt-baseline");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // Local file exists, row matches it byte-for-byte (size + mtime) but
    // has no baseline (legacy row).
    let target = dir.join("big.mp4");
    std::fs::write(&target, b"already on the server").unwrap();
    let fm = std::fs::metadata(&target).unwrap();
    let row = ManifestRow {
        item_key: "f1".into(),
        view: "my-files".into(),
        rel_path: "big.mp4".into(),
        item_id: "f1".into(),
        drive_ref: "me".into(),
        kind: "file".into(),
        etag: Some("e1".into()),
        ctag: Some("c-e1".into()),
        size: fm.len() as i64,
        local_mtime_ms: mtime_ms_of(&fm).unwrap(),
        local_path: target.to_string_lossy().to_string(),
        local_hash: Some(hash.clone()),
        prev_hash: None,
        remote_hash: None,
    };
    manifest_upsert_file(&conn, &row);

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    analyze_local_tree(&mut ctx, &DriveRef::Me, "root", &dir, "", "my-files")
        .await
        .unwrap();

    assert!(
        pool_all(&conn).is_empty(),
        "identical server content must be adopted as the baseline, not re-uploaded"
    );
    let healed = manifest_by_item_key(&conn, "f1").unwrap();
    assert_eq!(healed.prev_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(healed.remote_hash.as_deref(), Some(hash.as_str()));
    assert!(target.exists(), "the local file stays untouched");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A change INSIDE an excluded subtree must be ignored by delta-only
/// passes: delta is a flat recursive listing, so the changed item's own
/// id is not excluded — only its ancestor folder is. The walk records
/// excluded folders' paths (`exclpath:{id}`); delta filters on them.
#[tokio::test]
async fn delta_change_inside_excluded_subtree_is_ignored() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // The delta reports an edit deep inside the excluded folder
    // "31_ergofox" — its own id is NOT in the excluded list.
    let mut inside_item = file_meta(
        "child-inside",
        "edited-inside.txt",
        5,
        "e9",
        &crate::hash::quickxor_b64(b"leak?"),
    );
    inside_item["parentReference"] = json!({ "path": "/drive/root:/31_ergofox/sub" });
    Mock::given(method("GET"))
        .and(path("/deltalink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [inside_item],
            "@odata.deltaLink": format!("{}/deltalink", server.uri()),
        })))
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("delta-subtree");
    let conn = env.conn.clone();
    let dir = env.dir.clone();
    state_set(&conn, "delta:me", &format!("{}/deltalink", server.uri()));
    // The walk recorded the excluded folder's paths:
    //   drive: /drive/root:/31_ergofox, local: <dir>/31_ergofox
    // The edited item's parentReference.path is "/drive/root:/31_ergofox/sub".
    state_set(
        &conn,
        "exclpath:01DDFEFBUGQ6BL6VVHHVELHVUNZOCY6WD7",
        &json!({
            "drive": "/drive/root:/31_ergofox",
            "local": dir.join("31_ergofox").to_string_lossy(),
        })
        .to_string(),
    );
    *env.excluded.lock().unwrap_or_else(|p| p.into_inner()) =
        vec!["01DDFEFBUGQ6BL6VVHHVELHVUNZOCY6WD7".to_string()];

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    analyze_remote_me(&mut ctx, "my-files", &dir).await.unwrap();
    assert!(
        pool_all(&conn).is_empty(),
        "a change inside an excluded subtree must not be queued"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Changing the sync folder must NEVER delete server content: rows
/// pointing outside the current folder are stale scope leftovers —
/// the row is dropped, the server copy is kept (DELETE must not be
/// called at all).
#[tokio::test]
async fn sweep_never_deletes_server_copies_of_rows_outside_the_sync_folder() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // The remote item still exists and is healthy — but no DELETE
    // request may ever arrive.
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "f1", "name": "gone.txt", "size": 6,
            "eTag": "e1", "cTag": "c-e1",
            "file": { "hashes": { "quickXorHash": "AAAA" } }
        })))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("sweep-outside");
    let conn = env.conn.clone();
    let dir = env.dir.clone();

    // The row points into the OLD folder (/srv/OneDrivePrivat-like),
    // while the CURRENT sync folder is the env's fresh temp dir.
    let old_root = temp_dir("sweep-outside-old");
    let old_path = old_root.join("gone.txt");
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: "f1".into(),
            view: "my-files".into(),
            rel_path: "gone.txt".into(),
            item_id: "f1".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: 6,
            local_mtime_ms: 0,
            local_path: old_path.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    sweep_remote_deletions(&mut ctx, "my-files", Some(&dir.to_string_lossy()))
        .await
        .unwrap();

    assert!(
        manifest_by_item_key(&conn, "f1").is_none(),
        "the stale row is dropped from the manifest"
    );
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(&old_root);
}

/// Local deletion with an UNCHANGED remote → the server copy is deleted
/// too (req. remote-6).
#[tokio::test]
async fn tombstone_with_unchanged_remote_deletes_it_on_the_server() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    // Item metadata: same etag as the row → unchanged remote.
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "f1", "name": "gone.txt", "size": 6,
            "eTag": "e1", "cTag": "c-e1",
            "file": { "hashes": { "quickXorHash": "AAAA" } }
        })))
        .mount(&server)
        .await;
    // The server DELETE must be called exactly once.
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("tombstone-delete");
    let dir = env.dir.clone();

    // The file was deleted locally; the row still exists and the fs
    // watcher recorded the tombstone.
    let path = dir.join("gone.txt"); // already gone from disk
    manifest_upsert_file(
        &env.conn,
        &ManifestRow {
            item_key: "f1".into(),
            view: "my-files".into(),
            rel_path: "gone.txt".into(),
            item_id: "f1".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: 6,
            local_mtime_ms: 0,
            local_path: path.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );
    env.tombstones
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(path.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_tombstones(&mut ctx).await.unwrap();

    // The row is gone (nothing for the sweep to act on), the DELETE
    // hit the mock exactly once.
    assert!(manifest_by_item_key(&env.conn, "f1").is_none());

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Local deletion with a CHANGED remote → the remote content is
/// restored into the original path and the user is notified
/// (req. remote-7); nothing is deleted on the server.
#[tokio::test]
async fn tombstone_with_changed_remote_restores_the_content() {
    let app = tauri::test::mock_app();
    let server = MockServer::start().await;
    let restored_hash = crate::hash::quickxor_b64(b"web edited content");
    Mock::given(method("GET"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "f1", "name": "gone.txt", "size": 18,
            "eTag": "e2", "cTag": "c-e2",
            "file": { "hashes": { "quickXorHash": restored_hash } }
        })))
        .mount(&server)
        .await;
    content_mock(&server, "f1", b"web edited content").await;
    // The server must NOT be deleted.
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/f1"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let _guard = set_graph_base_for_test(&server.uri());
    let mut env = test_env("tombstone-restore");
    let dir = env.dir.clone();

    let path = dir.join("gone.txt");
    manifest_upsert_file(
        &env.conn,
        &ManifestRow {
            item_key: "f1".into(),
            view: "my-files".into(),
            rel_path: "gone.txt".into(),
            item_id: "f1".into(),
            drive_ref: "me".into(),
            kind: "file".into(),
            etag: Some("e1".into()),
            ctag: Some("c-e1".into()),
            size: 6,
            local_mtime_ms: 0,
            local_path: path.to_string_lossy().to_string(),
            local_hash: None,
            remote_hash: None,
            prev_hash: None,
        },
    );
    env.tombstones
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(path.to_string_lossy().to_string(), now_ms());

    let mut ctx = ctx_of(app.handle(), &mut env).await;
    process_tombstones(&mut ctx).await.unwrap();
    // The restore task is queued and executed within the same pass.
    execute_task_pool(&mut ctx).await.unwrap();

    // The content is back, verified, recorded — the row lives on.
    assert_eq!(std::fs::read(&path).unwrap(), b"web edited content");
    let row = manifest_by_item_key(&env.conn, "f1").expect("row kept for the restored file");
    assert_eq!(row.etag.as_deref(), Some("e2"));
    assert_eq!(row.prev_hash.as_deref(), Some(restored_hash.as_str()));
    assert!(
        history_for_item(&env.conn, "f1")
            .iter()
            .any(|(h, _, _)| h == &restored_hash)
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
