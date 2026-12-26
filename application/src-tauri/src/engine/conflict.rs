//! Conflict-copy naming: `<name>.<host>.<date><ext>` normalization,
//! marked modified-copy names, backup renames.

use super::*;
// ---------------------------------------------------------------------------
// Conflict-copy naming (req. remote-5.2/5.3)
// ---------------------------------------------------------------------------

/// True for a `YYYY-MM-DD_HH-MM-SS` timestamp segment used by the
/// engine's modified-copy names.
pub(crate) fn is_ts_segment(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 19
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'_'
        || b[13] != b'-'
        || b[16] != b'-'
    {
        return false;
    }
    s.chars()
        .enumerate()
        .all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16) || c.is_ascii_digit())
}

/// The host segment of engine-created backup names. Server-snapshot
/// backups (uploads that overwrote a diverged server copy) use the
/// reserved pseudo-host "server".
pub(crate) fn current_host() -> String {
    std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown-host".into())
}

pub(crate) const SNAPSHOT_HOST: &str = "server";

/// True for the local "modified copy" names the engine itself creates
/// when it keeps user-edited files instead of overwriting/deleting them
/// — the EXACT pattern `<name>.<host>.<ts>[.N].<ext>` (also without an
/// extension), where `<host>` is THIS machine's hostname or the
/// reserved `server` pseudo-host. A user file that merely contains a
/// timestamp segment (`report.2025-01-01_10-00-00.pdf`) is NOT a backup
/// and must sync normally.
pub(crate) fn is_modified_copy(file_name: &str) -> bool {
    let segs: Vec<&str> = file_name.split('.').collect();
    if segs.len() < 3 {
        return false;
    }
    let digits =
        |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let ts_at = |segs: &[&str], ts: usize, host: usize| -> bool {
        let is_ts = |s: &str| is_ts_segment(s) || s == "unknown-date";
        ts < segs.len()
            && host < ts
            && is_ts(segs[ts])
            && (segs[host] == current_host() || segs[host] == SNAPSHOT_HOST)
    };
    let n = segs.len();
    // With an extension:  <name>.<host>.<ts>.<ext>
    //                      <name>.<host>.<ts>.<N>.<ext>
    if ts_at(&segs, n - 2, n - 3) {
        return true;
    }
    if digits(segs[n - 2]) && ts_at(&segs, n - 3, n - 4) {
        return true;
    }
    // Without an extension: <name>.<host>.<ts>
    //                       <name>.<host>.<ts>.<N>
    if ts_at(&segs, n - 1, n - 2) {
        return true;
    }
    if digits(segs[n - 1]) && ts_at(&segs, n - 2, n - 3) {
        return true;
    }
    false
}

/// Recover the original file name from an engine-produced modified-copy
/// name: `<stem>.<host>.<ts>[.<host>.<ts>...].<ext>` -> `<stem>.<ext>`.
pub(crate) fn strip_copy_suffixes(file_name: &str) -> String {
    let mut segs: Vec<&str> = file_name.split('.').collect();
    if segs.len() < 2 {
        return file_name.to_string();
    }
    let ext = segs.pop().unwrap_or("");
    loop {
        // Drop trailing `(<host>, <ts>)` pairs (plus any old `.N` counter).
        if segs.len() >= 2 && is_ts_segment(segs[segs.len() - 1]) {
            segs.pop();
            segs.pop();
        } else if segs.len() >= 3
            && is_ts_segment(segs[segs.len() - 2])
            && segs[segs.len() - 1].bytes().all(|b| b.is_ascii_digit())
        {
            segs.pop();
            segs.pop();
            segs.pop();
        } else {
            break;
        }
    }
    if segs.is_empty() {
        file_name.to_string()
    } else {
        format!("{}.{}", segs.join("."), ext)
    }
}

/// Conflict backup name for `file_name`: strips ALL previous
/// `<host>.<ts>` pairs so host+date appear exactly once, then appends
/// the current `<HOSTNAME>.<YYYY-MM-DD_HH-MM-SS>` — a repeated conflict
/// yields the same pattern with a newer date (req. remote-5.2/5.3).
/// Pure so the normalization rules are unit-testable.
pub(crate) fn conflict_backup_name(file_name: &str, host: &str, ts: &str) -> String {
    let original = strip_copy_suffixes(file_name);
    let (stem, ext) = match original.rsplit_once('.') {
        // Only treat the dot as an extension separator when something
        // remains on both sides ("dotfile" names keep their name whole).
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, format!(".{e}")),
        _ => (original.as_str(), String::new()),
    };
    format!("{stem}.{host}.{ts}{ext}")
}

/// Rename a locally modified/kept file to its conflict backup name.
/// Returns the backup path on success.
pub(crate) async fn rename_to_conflict_backup(path: &Path) -> Option<PathBuf> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    let host = current_host();
    let ts = meta
        .modified()
        .ok()
        .map(|t| chrono::DateTime::<chrono::Local>::from(t))
        .map(|dt| dt.format("%Y-%m-%d_%H-%M-%S").to_string())
        .unwrap_or_else(|| "unknown-date".into());
    let file_name = path
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();

    let base = conflict_backup_name(&file_name, &host, &ts);
    let mut candidate = path.with_file_name(&base);
    if tokio::fs::metadata(&candidate).await.is_err() {
        if tokio::fs::rename(path, &candidate).await.is_ok() {
            return Some(candidate);
        }
        return None;
    }
    // Collision → `.{n}` before the extension.
    let (stem, ext) = match base.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (base.clone(), String::new()),
    };
    let mut counter = 1u32;
    loop {
        candidate = path.with_file_name(format!("{stem}.{counter}{ext}"));
        if tokio::fs::metadata(&candidate).await.is_err() {
            if tokio::fs::rename(path, &candidate).await.is_ok() {
                return Some(candidate);
            }
            return None;
        }
        counter += 1;
    }
}
