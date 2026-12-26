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
    updated_at     INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_manifest_local_path ON manifest(local_path);
CREATE INDEX IF NOT EXISTS idx_manifest_view ON manifest(view, rel_path);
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
    conn.execute_batch(MANIFEST_SQL).map_err(|e| e.to_string())?;
    migrate_kind_column(&conn)?;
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
        conn.execute_batch(
            "ALTER TABLE manifest ADD COLUMN kind TEXT NOT NULL DEFAULT 'file';",
        )
        .map_err(|e| format!("manifest migration: {e}"))?;
    }
    Ok(())
}

/// In-memory manifest with the full schema — for tests.
#[cfg(test)]
pub(crate) fn open_in_memory_manifest() -> Connection {
    let conn = Connection::open_in_memory().expect("open in-memory sqlite");
    conn.execute_batch(MANIFEST_SQL).expect("manifest schema");
    migrate_kind_column(&conn).expect("manifest migration");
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
    })
}

const ROW_COLUMNS: &str =
    "item_key, view, rel_path, item_id, drive_ref, kind, etag, ctag, size, local_mtime_ms, local_path";

pub fn manifest_upsert_file(
    conn: &StdMutex<Connection>,
    row: &ManifestRow,
) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let now = crate::graph::now_ms();
    let _ = conn.execute(
        "INSERT INTO manifest (item_key, view, rel_path, item_id, drive_ref, kind, etag, ctag, size, local_mtime_ms, local_path, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(item_key) DO UPDATE SET
           view=?2, rel_path=?3, item_id=?4, drive_ref=?5, kind=?6, etag=?7, ctag=?8,
           size=?9, local_mtime_ms=?10, local_path=?11, updated_at=?12",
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
            now
        ],
    );
}

pub fn manifest_by_local_path(
    conn: &StdMutex<Connection>,
    path: &Path,
) -> Option<ManifestRow> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.query_row(
        &format!(
            "SELECT {ROW_COLUMNS} FROM manifest WHERE local_path = ?1"
        ),
        rusqlite::params![path.to_string_lossy()],
        row_from,
    )
    .ok()
}

pub fn manifest_by_item_key(
    conn: &StdMutex<Connection>,
    item_key: &str,
) -> Option<ManifestRow> {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.query_row(
        &format!(
            "SELECT {ROW_COLUMNS} FROM manifest WHERE item_key = ?1"
        ),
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
}

/// Remove all rows under a locally deleted directory (inclusive).
pub fn manifest_delete_subtree(conn: &StdMutex<Connection>, local_path: &str) {
    let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
    let _ = conn.execute(
        "DELETE FROM manifest WHERE local_path = ?1 OR local_path LIKE ?2",
        rusqlite::params![local_path, format!("{local_path}/%")],
    );
}


/// Compare a local file against the manifest row:
/// - `Matches`  — present and unchanged since sync (safe to skip/delete)
/// - `Modified` — present but changed by the user (never overwrite)
/// - `Missing`  — absent locally (row may still exist, or never synced)
pub enum LocalFileState {
    Matches,
    Modified,
    Missing,
}

pub fn local_state(
    conn: &StdMutex<Connection>,
    path: &Path,
    item_key: &str,
) -> LocalFileState {
    let Ok(meta) = std::fs::metadata(path) else {
        return LocalFileState::Missing;
    };
    let mtime = mtime_ms_of(&meta);
    match manifest_by_item_key(conn, item_key) {
        Some(mut row)
            if row.size == meta.len() as i64 && row.local_mtime_ms >= 0 =>
        {
            // Legacy rows (mtime recorded as 0) are re-baselined to the
            // actual file mtime when the size matches — otherwise every
            // file downloaded before the fix would look "modified".
            if row.local_mtime_ms == 0 && mtime.is_some() {
                row.local_mtime_ms = mtime.unwrap();
                let conn = conn.lock().unwrap();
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

pub fn remote_item_changed(
    row: &ManifestRow,
    meta: &serde_json::Value,
) -> bool {
    match row.kind.as_str() {
        "folder" => crate::graph::field_str(meta, "cTag") != row.ctag.as_deref(),
        _ => {
            let etag_match =
                crate::graph::field_str(meta, "eTag") == row.etag.as_deref();
            let size_match =
                meta.get("size").and_then(|v| v.as_i64()) == Some(row.size);
            !(row.etag.is_some() && etag_match || (!row.etag.is_some() && size_match))
        }
    }
}

/// DELETE a remote item (folder deletes its children server-side).
pub async fn delete_remote(
    client: &reqwest::Client,
    token: &str,
    drive_ref: &DriveRef,
    item_id: &str,
) -> Result<(), String> {
    let resp = client
        .delete(&drive_ref.item_url(item_id))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("remote delete failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("remote delete -> {}", resp.status()));
    }
    Ok(())
}
