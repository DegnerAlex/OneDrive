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

//! Shared test scaffolding: temp dirs, an in-memory engine environment
//! and fake manifest rows — used by both the unit tests and the
//! mock-Graph scenario tests.

use super::*;
use crate::manifest::open_in_memory_manifest;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex as AsyncMutex;

/// Unique per-test temp dir under the system temp directory.
pub(crate) fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "onedrive-test-{}-{nanos}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An in-memory engine environment: sqlite + tombstones + exclusion
/// list + running flag, everything a [`SyncContext`] needs without a
/// live Graph.
pub(crate) struct TestEnv {
    pub conn: Arc<StdMutex<rusqlite::Connection>>,
    pub dir: PathBuf,
    pub tombstones: Arc<StdMutex<HashMap<String, i64>>>,
    pub renames: Arc<StdMutex<HashMap<String, String>>>,
    pub excluded: Arc<StdMutex<Vec<String>>>,
    pub running: Arc<AtomicBool>,
    pub progress: Arc<AtomicU64>,
    pub pass_progress: PassProgress,
    pub shared: SharedListCache,
    pub last_checked: HashMap<String, i64>,
}

pub(crate) fn test_env(name: &str) -> TestEnv {
    TestEnv {
        conn: Arc::new(StdMutex::new(open_in_memory_manifest())),
        dir: temp_dir(name),
        tombstones: Arc::new(StdMutex::new(HashMap::new())),
        renames: Arc::new(StdMutex::new(HashMap::new())),
        excluded: Arc::new(StdMutex::new(Vec::new())),
        running: Arc::new(AtomicBool::new(true)),
        progress: Arc::new(AtomicU64::new(0)),
        pass_progress: PassProgress::default(),
        shared: SharedListCache(Arc::new(AsyncMutex::new(None))),
        last_checked: HashMap::new(),
    }
}

/// A manifest row that matches the actual file on disk, so
/// `local_state` reports `Matches` (the "synced, untouched" case).
pub(crate) fn synced_file_row(
    view: &str,
    item_id: &str,
    rel_path: &str,
    local_path: &Path,
) -> ManifestRow {
    let meta = std::fs::metadata(local_path).unwrap();
    ManifestRow {
        item_key: item_id.to_string(),
        view: view.to_string(),
        rel_path: rel_path.to_string(),
        item_id: item_id.to_string(),
        drive_ref: "me".to_string(),
        kind: "file".into(),
        etag: Some("etag-1".into()),
        ctag: Some("ctag-1".into()),
        size: meta.len() as i64,
        local_mtime_ms: mtime_ms_of(&meta).unwrap(),
        local_path: local_path.to_string_lossy().to_string(),
        local_hash: None,
        remote_hash: None,
        prev_hash: None,
    }
}

/// Build a [`SyncContext`] over the test environment (any runtime —
/// production `Wry` or the mock runtime of `tauri::test`).
pub(crate) async fn ctx_of<'a, RR: tauri::Runtime>(
    app: &'a AppHandle<RR>,
    env: &'a mut TestEnv,
) -> SyncContext<'a, RR> {
    SyncContext {
        token: "fake-token",
        conn: &env.conn,
        excluded: &env.excluded,
        tombstones: &env.tombstones,
        renames: &env.renames,
        shared_cache: &env.shared,
        running: &env.running,
        app,
        last_checked: &mut env.last_checked,
        progress: &env.progress,
        pass_progress: &env.pass_progress,
    }
}
