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

//! SQLite manifest — source of truth for what the sync engine has synced.

use crate::graph::DriveRef;
use rusqlite::Connection;
use std::path::Path;
use std::sync::Mutex as StdMutex;
use tauri::Manager;

const MANIFEST_SQL: &str = "
CREATE TABLE IF NOT EXISTS manifest (
    item_key       TEXT PRIMARY KEY,
    view           TEXT NOT NULL,
    rel_path       TEXT NOT NULL,
    item_id        TEXT NOT NULL,
    drive_ref      TEXT NOT NULL,
    kind           TEXT NOT NULL,
    etag           TEXT,
    ctag           TEXT,
    size           INTEGER NOT NULL,
    local_mtime_ms INTEGER NOT NULL,
    local_path     TEXT NOT NULL,
    local_hash     TEXT,
    remote_hash    TEXT,
    prev_hash      TEXT,
    updated_at     INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_manifest_local_path ON manifest(local_path);
CREATE INDEX IF NOT EXISTS idx_manifest_view ON manifest(view, rel_path);

-- Durable task pool: one row per file (file_key PRIMARY KEY) so adding
-- a task for a file replaces the previous one. Survives restarts.
CREATE TABLE IF NOT EXISTS tasks (
    file_key   TEXT PRIMARY KEY,
    kind       TEXT NOT NULL,
    payload    TEXT NOT NULL,
    reason     TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    attempts   INTEGER NOT NULL DEFAULT 0
);

-- Append-only per-file hash history: every version the engine observed
-- on either side, deduplicated by (item_key, hash, side).
CREATE TABLE IF NOT EXISTS hash_history (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    item_key    TEXT NOT NULL,
    hash        TEXT NOT NULL,
    side        TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    action      TEXT NOT NULL,
    UNIQUE(item_key, hash, side)
);
CREATE INDEX IF NOT EXISTS idx_hash_history_item ON hash_history(item_key, recorded_at);

-- Generic key/value state: delta links, engine counters.
CREATE TABLE IF NOT EXISTS state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

pub fn open_manifest_db(app: &tauri::AppHandle) -> Result<Connection, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {dir:?}: {e}"))?;
    let conn = Connection::open(dir.join("sync.sqlite")).map_err(|e| e.to_string())?;
    // WAL + relaxed fsync: the manifest is rebuildable state.
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    // Multiple connections exist (sync engine + resync command) — wait
    // briefly on write locks instead of failing with SQLITE_BUSY.
    let _ = conn.pragma_update(None, "busy_timeout", 5000);
    conn.execute_batch(MANIFEST_SQL)
        .map_err(|e| e.to_string())?;
    migrate_kind_column(&conn)?;
    migrate_hash_columns(&conn)?;
    Ok(conn)
}

/// Older databases predate the `kind` column — add it in place.
fn migrate_kind_column(conn: &Connection) -> Result<(), String> {
    let has_kind: i64 = conn
        .query_row(
            "SELECT count(*) FROM pragma_table_info('manifest') WHERE name = 'kind'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_kind == 0 {
        conn.execute_batch("ALTER TABLE manifest ADD COLUMN kind TEXT NOT NULL DEFAULT 'file';")
            .map_err(|e| format!("manifest migration: {e}"))?;
    }
    Ok(())
}

/// Databases created before the hash columns existed — add them in place
/// (fresh databases already get them from the CREATE TABLE above).
fn migrate_hash_columns(conn: &Connection) -> Result<(), String> {
    for column in ["local_hash", "remote_hash", "prev_hash"] {
        let has: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('manifest') WHERE name = ?1",
                rusqlite::params![column],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has == 0 {
            conn.execute_batch(&format!("ALTER TABLE manifest ADD COLUMN {column} TEXT;"))
                .map_err(|e| format!("manifest migration ({column}): {e}"))?;
        }
    }
    Ok(())
}

/// In-memory manifest with the full schema — for tests.
#[cfg(test)]
pub(crate) fn open_in_memory_manifest() -> Connection {
    let conn = Connection::open_in_memory().expect("open in-memory sqlite");
    conn.execute_batch(MANIFEST_SQL).expect("manifest schema");
    migrate_kind_column(&conn).expect("manifest migration");
    migrate_hash_columns(&conn).expect("manifest migration");
    conn
}

/// File-backed sqlite for persistence tests (same schema as production).
#[cfg(test)]
pub(crate) fn open_manifest_at(path: &Path) -> Connection {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path).expect("open sqlite file");
    conn.execute_batch(MANIFEST_SQL).expect("manifest schema");
    migrate_kind_column(&conn).expect("manifest migration");
    migrate_hash_columns(&conn).expect("manifest migration");
    conn
}

#[derive(Clone)]
pub struct ManifestRow {
    pub item_key: String,
    pub view: String,
    pub rel_path: String,
    pub item_id: String,
    pub drive_ref: String,
    pub kind: String,
    pub etag: Option<String>,
    pub ctag: Option<String>,
    pub size: i64,
    pub local_mtime_ms: i64,
    pub local_path: String,
    /// QuickXorHash (b64) of the local copy, when known.
    pub local_hash: Option<String>,
    /// quickXorHash from the Graph item.
    pub remote_hash: Option<String>,
    /// Hash of the version we last knew as "synced" — conflict
    /// resolution compares against this, not `local_hash`.
    pub prev_hash: Option<String>,
}

impl ManifestRow {
    /// True when the row's baseline is CONFIRMED: the synced version
    /// (`prev_hash`) is known and equals the recorded local content
    /// hash. Only rows in this state may be cheap-skipped by the
    /// analyze phase, and their transfers are considered complete.
    pub fn is_verified_synced(&self) -> bool {
        self.prev_hash.is_some() && self.prev_hash == self.local_hash
    }
}

pub fn mtime_ms_of(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)
}

fn row_from(r: &rusqlite::Row) -> rusqlite::Result<ManifestRow> {
    Ok(ManifestRow {
        item_key: r.get(0)?,
        view: r.get(1)?,
        rel_path: r.get(2)?,
        item_id: r.get(3)?,
        drive_ref: r.get(4)?,
        kind: r.get(5)?,
        etag: r.get(6)?,
        ctag: r.get(7)?,
        size: r.get(8)?,
        local_mtime_ms: r.get(9)?,
        local_path: r.get(10)?,
        local_hash: r.get(11)?,
        remote_hash: r.get(12)?,
        prev_hash: r.get(13)?,
    })
}

const ROW_COLUMNS: &str = "item_key, view, rel_path, item_id, drive_ref, kind, etag, ctag, \
     size, local_mtime_ms, local_path, local_hash, remote_hash, prev_hash";

pub fn manifest_upsert_file(conn: &StdMutex<Connection>, row: &ManifestRow) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let now = crate::graph::now_ms();
    let _ = conn.execute(
        "INSERT INTO manifest (item_key, view, rel_path, item_id, drive_ref, kind, etag, ctag, size, local_mtime_ms, local_path, local_hash, remote_hash, prev_hash, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(item_key) DO UPDATE SET
           view=?2, rel_path=?3, item_id=?4, drive_ref=?5, kind=?6, etag=?7, ctag=?8,
           size=?9, local_mtime_ms=?10, local_path=?11,
           -- hash columns are preserved when a re-upsert carries no value
           -- (folder rows, eager refreshes) so known hashes survive.
           local_hash=COALESCE(?12, local_hash),
           remote_hash=COALESCE(?13, remote_hash),
           prev_hash=COALESCE(?14, prev_hash),
           updated_at=?15",
        rusqlite::params![
            row.item_key,
            row.view,
            row.rel_path,
            row.item_id,
            row.drive_ref,
            row.kind,
            row.etag,
            row.ctag,
            row.size,
            row.local_mtime_ms,
            row.local_path,
            row.local_hash,
            row.remote_hash,
            row.prev_hash,
            now
        ],
    );
}

pub fn manifest_by_local_path(conn: &StdMutex<Connection>, path: &Path) -> Option<ManifestRow> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.query_row(
        &format!("SELECT {ROW_COLUMNS} FROM manifest WHERE local_path = ?1"),
        rusqlite::params![path.to_string_lossy()],
        row_from,
    )
    .ok()
}

pub fn manifest_by_item_key(conn: &StdMutex<Connection>, item_key: &str) -> Option<ManifestRow> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.query_row(
        &format!("SELECT {ROW_COLUMNS} FROM manifest WHERE item_key = ?1"),
        rusqlite::params![item_key],
        row_from,
    )
    .ok()
}

pub fn manifest_rows_for_view(conn: &StdMutex<Connection>, view: &str) -> Vec<ManifestRow> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let mut stmt = match conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM manifest WHERE view = ?1"
    )) {
        Ok(stmt) => stmt,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map(rusqlite::params![view], row_from);
    match rows {
        Ok(iter) => iter.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

pub fn manifest_delete(conn: &StdMutex<Connection>, item_key: &str) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute(
        "DELETE FROM manifest WHERE item_key = ?1",
        rusqlite::params![item_key],
    );
    // A file's hash history dies together with its manifest row.
    let _ = conn.execute(
        "DELETE FROM hash_history WHERE item_key = ?1",
        rusqlite::params![item_key],
    );
    // Pending tasks for a dropped row would reference a file that is no
    // longer in sync scope.
    let _ = conn.execute(
        "DELETE FROM tasks WHERE file_key = ?1",
        rusqlite::params![item_key],
    );
}

/// Remove all rows under a locally deleted directory (inclusive).
/// Hash history and pending tasks of those items die with them.
pub fn manifest_delete_subtree(conn: &StdMutex<Connection>, local_path: &str) {
    let mut conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(_) => return,
    };
    let _ = tx.execute(
        "DELETE FROM hash_history WHERE item_key IN (
             SELECT item_key FROM manifest WHERE local_path = ?1 OR local_path LIKE ?2
         )",
        rusqlite::params![local_path, format!("{local_path}/%")],
    );
    let _ = tx.execute(
        "DELETE FROM tasks WHERE file_key IN (
             SELECT item_key FROM manifest WHERE local_path = ?1 OR local_path LIKE ?2
         )",
        rusqlite::params![local_path, format!("{local_path}/%")],
    );
    let _ = tx.execute(
        "DELETE FROM manifest WHERE local_path = ?1 OR local_path LIKE ?2",
        rusqlite::params![local_path, format!("{local_path}/%")],
    );
    let _ = tx.commit();
}

// ---------------------------------------------------------------------------
// Key/value state (delta links, engine counters)
// ---------------------------------------------------------------------------

pub fn state_get(conn: &StdMutex<Connection>, key: &str) -> Option<String> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.query_row(
        "SELECT value FROM state WHERE key = ?1",
        rusqlite::params![key],
        |r| r.get(0),
    )
    .ok()
}

pub fn state_set(conn: &StdMutex<Connection>, key: &str, value: &str) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute(
        "INSERT INTO state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = ?2",
        rusqlite::params![key, value],
    );
}

pub fn state_delete(conn: &StdMutex<Connection>, key: &str) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute("DELETE FROM state WHERE key = ?1", rusqlite::params![key]);
}

/// Drop all stored delta links. The next analysis pass then does a full
/// walk — required when items transition from excluded back to synced
/// (a delta listing only reports server-side changes, so a re-checked
/// item whose remote copy never changed would otherwise be ignored
/// until the weekly integrity walk).
pub fn state_clear_delta_links(conn: &StdMutex<Connection>) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute("DELETE FROM state WHERE key LIKE 'delta:%'", []);
}

// ---------------------------------------------------------------------------
// Hash history — append-only journal of every observed version (§2.2b)
// ---------------------------------------------------------------------------

/// History retention: keep at most this many entries per file.
const HISTORY_KEEP: i64 = 20;

/// Record one observed version for a file. Deduplicated by the UNIQUE
/// constraint (unchanged content re-synced does not grow the table);
/// retention prunes to the newest [`HISTORY_KEEP`] entries per file.
pub fn history_insert(
    conn: &StdMutex<Connection>,
    item_key: &str,
    hash: &str,
    side: &str,
    action: &str,
) {
    let mut conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let now = crate::graph::now_ms();
    if let Ok(tx) = conn.transaction() {
        let _ = tx.execute(
            "INSERT INTO hash_history (item_key, hash, side, recorded_at, action)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(item_key, hash, side) DO NOTHING",
            rusqlite::params![item_key, hash, side, now, action],
        );
        let _ = tx.execute(
            "DELETE FROM hash_history WHERE item_key = ?1 AND id NOT IN (
                 SELECT id FROM hash_history WHERE item_key = ?1
                 ORDER BY recorded_at DESC, id DESC LIMIT ?2
             )",
            rusqlite::params![item_key, HISTORY_KEEP],
        );
        let _ = tx.commit();
    }
}

#[cfg(test)]
pub(crate) fn history_for_item(
    conn: &StdMutex<Connection>,
    item_key: &str,
) -> Vec<(String, String, String)> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let mut stmt = match conn.prepare(
        "SELECT hash, side, action FROM hash_history WHERE item_key = ?1 ORDER BY recorded_at DESC, id DESC",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    match stmt.query_map(rusqlite::params![item_key], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    }) {
        Ok(rows) => rows.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

/// Compare a local file against the manifest row:
/// - `Matches`  — present and unchanged since sync (safe to skip/delete)
/// - `Modified` — present but changed by the user (never overwrite)
/// - `Missing`  — absent locally (row may still exist, or never synced)
#[derive(Debug, PartialEq)]
pub enum LocalFileState {
    Matches,
    Modified,
    Missing,
}

pub fn local_state(conn: &StdMutex<Connection>, path: &Path, item_key: &str) -> LocalFileState {
    let Ok(meta) = std::fs::metadata(path) else {
        return LocalFileState::Missing;
    };
    let mtime = mtime_ms_of(&meta);
    match manifest_by_item_key(conn, item_key) {
        Some(mut row) if row.size == meta.len() as i64 && row.local_mtime_ms >= 0 => {
            // Legacy rows (mtime recorded as 0) are re-baselined to the
            // actual file mtime when the size matches — otherwise every
            // file downloaded before the fix would look "modified".
            if row.local_mtime_ms == 0 && mtime.is_some() {
                row.local_mtime_ms = mtime.unwrap();
                let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
                let _ = conn.execute(
                    "UPDATE manifest SET local_mtime_ms = ?1 WHERE item_key = ?2",
                    rusqlite::params![row.local_mtime_ms, row.item_key],
                );
            }
            if Some(row.local_mtime_ms) == mtime {
                LocalFileState::Matches
            } else {
                LocalFileState::Modified
            }
        }
        Some(_) => LocalFileState::Modified,
        None => LocalFileState::Missing,
    }
}

pub async fn drive_root_id(token: &str, drive_ref: &DriveRef) -> Result<String, String> {
    let url = format!("{}/root?$select=id", drive_ref.base());
    let body = crate::graph::graph_request_item(&url, token).await?;
    crate::graph::field_str(&body, "id")
        .map(str::to_string)
        .ok_or_else(|| "drive root has no id".to_string())
}

pub fn remote_item_changed(row: &ManifestRow, meta: &serde_json::Value) -> bool {
    match row.kind.as_str() {
        "folder" => crate::graph::field_str(meta, "cTag") != row.ctag.as_deref(),
        _ => {
            // Hash-first comparison: when both sides know the content
            // hash it is authoritative (etag/size can miss edits).
            if let (Some(stored), Some(current)) =
                (row.remote_hash.as_deref(), crate::graph::remote_hash(meta))
            {
                return stored != current;
            }
            let etag_match = crate::graph::field_str(meta, "eTag") == row.etag.as_deref();
            let size_match = meta.get("size").and_then(|v| v.as_i64()) == Some(row.size);
            !(row.etag.is_some() && etag_match || (!row.etag.is_some() && size_match))
        }
    }
}

/// Record a newly observed local state during the analyze phase:
/// refreshed size/mtime and (optionally) the freshly computed
/// QuickXorHash of the local copy.
pub fn manifest_update_local_meta(
    conn: &StdMutex<Connection>,
    item_key: &str,
    size: i64,
    mtime_ms: i64,
    local_hash: Option<&str>,
) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute(
        "UPDATE manifest SET size = ?2, local_mtime_ms = ?3, \
         local_hash = COALESCE(?4, local_hash) WHERE item_key = ?1",
        rusqlite::params![item_key, size, mtime_ms, local_hash],
    );
}

/// Rename a remote item (server-side rename, no delete+re-upload):
/// the OneDrive version history survives. Same-directory names only.
pub async fn rename_remote(
    client: &reqwest::Client,
    token: &str,
    drive_ref: &crate::components::graph::DriveRef,
    item_id: &str,
    new_name: &str,
) -> Result<(), String> {
    let resp = crate::components::graph::send_with_backoff(
        client
            .patch(&drive_ref.item_url(item_id))
            .bearer_auth(token)
            .json(&serde_json::json!({ "name": new_name })),
    )
    .await
    .map_err(|e| format!("remote rename failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("remote rename -> {}", resp.status()));
    }
    Ok(())
}

/// All manifest rows at `local_path` itself or anywhere under it —
/// used by the rename flow to rewrite prefixes of a subtree.
pub fn manifest_rows_under(
    conn: &StdMutex<Connection>,
    local_path: &str,
) -> Vec<ManifestRow> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let like = format!(
        "{}!/%",
        local_path.replace('!', "!!").replace('%', "!%").replace('_', "!")
    );
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM manifest \
         WHERE local_path = ?1 OR local_path LIKE ?2 ESCAPE '!' ORDER BY local_path"
    )) else {
        return Vec::new();
    };
    let Ok(iter) = stmt.query_map(
        rusqlite::params![local_path, like],
        |r| {
            Ok(ManifestRow {
                item_key: r.get(0)?,
                view: r.get(1)?,
                rel_path: r.get(2)?,
                item_id: r.get(3)?,
                drive_ref: r.get(4)?,
                kind: r.get(5)?,
                etag: r.get(6)?,
                ctag: r.get(7)?,
                size: r.get(8)?,
                local_mtime_ms: r.get(9)?,
                local_path: r.get(10)?,
                local_hash: r.get(11)?,
                remote_hash: r.get(12)?,
                prev_hash: r.get(13)?,
            })
        },
    ) else {
        return Vec::new();
    };
    iter.flatten().collect()
}

/// DELETE a remote item (folder deletes its children server-side).
pub async fn delete_remote(
    client: &reqwest::Client,
    token: &str,
    drive_ref: &DriveRef,
    item_id: &str,
) -> Result<(), String> {
    let resp = crate::graph::send_with_backoff(
        client
            .delete(&drive_ref.item_url(item_id))
            .bearer_auth(token),
    )
    .await
    .map_err(|e| format!("remote delete failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("remote delete -> {}", resp.status()));
    }
    Ok(())
}
