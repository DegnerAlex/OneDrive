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

//! Task entity + durable task pool (sqlite `tasks` table).
//!
//! One task is a single unit of sync work for exactly one file; the pool
//! is the engine's queue: analyze fills it, the executor drains it. Rows
//! persist across restarts, so an interrupted pass resumes on the next
//! one (crash recovery).

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::sync::Mutex as StdMutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// New or changed local file → push content to OneDrive.
    UploadFile,
    /// New or changed remote file → fetch into the local tree
    /// (`force` overwrite in place; `conflict` backs the local copy up
    /// under `<name>.<host>.<date><ext>` first).
    DownloadFile,
    /// Remote item deleted (`@removed`) → drop the local copy.
    RemoveLocal,
}

impl TaskKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskKind::UploadFile => "upload",
            TaskKind::DownloadFile => "download",
            TaskKind::RemoveLocal => "remove_local",
        }
    }

    pub fn from_str(s: &str) -> Option<TaskKind> {
        match s {
            "upload" => Some(TaskKind::UploadFile),
            "download" => Some(TaskKind::DownloadFile),
            "remove_local" => Some(TaskKind::RemoveLocal),
            _ => None,
        }
    }

    /// Executor ordering: downloads before uploads before removals
    /// (the original OneDrive client order — fetch fresh content first,
    /// then push local edits, then reconcile deletions).
    pub fn rank(&self) -> u8 {
        match self {
            TaskKind::DownloadFile => 0,
            TaskKind::UploadFile => 1,
            TaskKind::RemoveLocal => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncTask {
    /// Manifest `item_key`, or `"path:<local_path>"` for files that are
    /// not synced yet (no row, hence no item id).
    pub file_key: String,
    pub kind: TaskKind,
    /// Kind-specific: content URLs, paths, drive refs, flags, reason.
    pub payload: serde_json::Value,
    /// Human-readable cause, e.g. "local-changed", "remote-changed".
    pub reason: String,
    pub created_at: i64,
    pub attempts: u32,
}

impl SyncTask {
    pub fn new(file_key: String, kind: TaskKind, payload: serde_json::Value, reason: &str) -> Self {
        SyncTask {
            file_key,
            kind,
            payload,
            reason: reason.to_string(),
            created_at: crate::graph::now_ms(),
            attempts: 0,
        }
    }
}

/// Executor attempt cap: after this many failures a task is dropped
/// with a surfaced error instead of retrying forever.
pub const MAX_ATTEMPTS: u32 = 5;

/// Add a task for a file — REPLACES the previous task for the same
/// `file_key` (one entity per file; the newest decision wins). The
/// attempt counter is PRESERVED on replace: analyze re-enqueues the
/// same task every pass, and resetting it here would make the retry
/// cap unreachable (a permanently failing file would hammer the server
/// forever instead of surfacing an error after MAX_ATTEMPTS).
pub fn pool_put(conn: &StdMutex<Connection>, task: &SyncTask) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute(
        "INSERT INTO tasks (file_key, kind, payload, reason, created_at, attempts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(file_key) DO UPDATE SET
           kind = ?2, payload = ?3, reason = ?4, created_at = ?5,
           attempts = tasks.attempts",
        rusqlite::params![
            task.file_key,
            task.kind.as_str(),
            task.payload.to_string(),
            task.reason,
            task.created_at,
            task.attempts,
        ],
    );
}

fn task_from_row(r: &rusqlite::Row) -> rusqlite::Result<SyncTask> {
    let kind_str: String = r.get(1)?;
    let payload: String = r.get(2)?;
    Ok(SyncTask {
        file_key: r.get(0)?,
        kind: TaskKind::from_str(&kind_str).unwrap_or(TaskKind::DownloadFile),
        payload: serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null),
        reason: r.get(3)?,
        created_at: r.get(4)?,
        attempts: r.get::<_, i64>(5)?.max(0) as u32,
    })
}

const TASK_COLUMNS: &str = "file_key, kind, payload, reason, created_at, attempts";

/// Load the whole pool, ordered for the executor: downloads first, then
/// uploads, then removals; oldest within each kind.
pub fn pool_all(conn: &StdMutex<Connection>) -> Vec<SyncTask> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let mut stmt = match conn.prepare(&format!("SELECT {TASK_COLUMNS} FROM tasks")) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    match stmt.query_map([], task_from_row) {
        Ok(iter) => {
            let mut tasks: Vec<SyncTask> = iter.filter_map(Result::ok).collect();
            tasks.sort_by(|a, b| {
                a.kind
                    .rank()
                    .cmp(&b.kind.rank())
                    .then_with(|| a.created_at.cmp(&b.created_at))
                    .then_with(|| a.file_key.cmp(&b.file_key))
            });
            tasks
        }
        Err(_) => Vec::new(),
    }
}

pub fn pool_remove(conn: &StdMutex<Connection>, file_key: &str) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute(
        "DELETE FROM tasks WHERE file_key = ?1",
        rusqlite::params![file_key],
    );
}

/// The pending task for a file, if any (analyze consults this so a
/// queued conflict download is not replaced by a redundant upload).
pub fn pool_get(conn: &StdMutex<Connection>, file_key: &str) -> Option<SyncTask> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.query_row(
        &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE file_key = ?1"),
        rusqlite::params![file_key],
        task_from_row,
    )
    .ok()
}

/// Record one failed attempt; returns the new attempt count.
pub fn pool_bump_attempts(conn: &StdMutex<Connection>, file_key: &str) -> u32 {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute(
        "UPDATE tasks SET attempts = attempts + 1 WHERE file_key = ?1",
        rusqlite::params![file_key],
    );
    conn.query_row(
        "SELECT attempts FROM tasks WHERE file_key = ?1",
        rusqlite::params![file_key],
        |r| r.get::<_, i64>(0).map(|v| v.max(0) as u32),
    )
    .unwrap_or(u32::MAX)
}

#[cfg(test)]
pub fn pool_count(conn: &StdMutex<Connection>) -> usize {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.query_row("SELECT count(*) FROM tasks", [], |r| {
        r.get::<_, i64>(0).map(|v| v as usize)
    })
    .unwrap_or(0)
}
