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

//! Background sync engine: analyze (local + remote) → task pool →
//! executor, plus fs watcher, tombstones and the pass loop.

pub(crate) use crate::delta::{
    DeltaError, delta_start_url, fetch_delta, rel_path_from_delta_item, root_path_prefix,
};
pub(crate) use crate::graph::{
    CANCELLED, DriveRef, download_to_file, field_str, graph_base, graph_paged, graph_request_item,
    is_throttle_error, join_rel, now_ms, remote_hash,
};
pub(crate) use crate::manifest::{
    self, LocalFileState, ManifestRow, drive_root_id, history_insert, manifest_by_item_key,
    manifest_by_local_path, manifest_delete, manifest_delete_subtree, manifest_rows_for_view,
    manifest_update_local_meta, manifest_upsert_file, mtime_ms_of, open_manifest_db,
    remote_item_changed, state_clear_delta_links, state_delete, state_get, state_set,
};
pub(crate) use crate::shared_list::{SharedListCache, build_shared_list, percent_decode};
pub(crate) use crate::task::{
    MAX_ATTEMPTS, SyncTask, TaskKind, pool_all, pool_bump_attempts, pool_get, pool_put, pool_remove,
};
use log::{info, warn};
use notify::{RecursiveMode, Watcher};
use serde::Deserialize;
pub(crate) use serde_json::{Value, json};
pub(crate) use std::collections::HashMap;
pub(crate) use std::path::{Path, PathBuf};
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
pub(crate) use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
pub(crate) use tauri::{AppHandle, Emitter};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SyncSettings {
    pub my_files_dir: Option<String>,
    pub shared_with_me_dir: Option<String>,
    pub excluded_ids: Vec<String>,
}

/// Live sync configuration, hot-swappable while the engine runs.
#[derive(Clone, Default)]
pub struct SyncDirsConfig {
    pub my_files_dir: Option<String>,
    pub shared_with_me_dir: Option<String>,
}

#[derive(Default)]
pub struct SyncEngine {
    pub running: Arc<AtomicBool>,
    pub handle: Arc<StdMutex<Option<JoinHandle<()>>>>,
    pub excluded: Arc<StdMutex<Vec<String>>>,
    pub dirs: Arc<StdMutex<SyncDirsConfig>>,
    /// Bumped on settings change / fs events: starts a new pass at once.
    pub epoch: Arc<AtomicU64>,
    /// Access token, refreshed by the frontend without engine restart.
    pub token: Arc<StdMutex<String>>,
    /// Locally deleted paths awaiting remote deletion (tombstones).
    pub tombstones: Arc<StdMutex<HashMap<String, i64>>>,
    /// Rename pairs recorded by the fs watcher: old path → new path.
    pub renames: Arc<StdMutex<HashMap<String, String>>>,
    pub shared_cache: SharedListCache,
}

impl SyncEngine {
    pub fn shared_cache_clone(&self) -> SharedListCache {
        SharedListCache(self.shared_cache.0.clone())
    }

    pub fn shared_cache_arc(
        &self,
    ) -> Arc<AsyncMutex<Option<crate::shared_list::CachedSharedList>>> {
        self.shared_cache.0.clone()
    }

    pub async fn shared_cache_get_fresh(&self) -> Option<crate::shared_list::CachedSharedList> {
        SharedListCache(self.shared_cache.0.clone())
            .get_fresh()
            .await
    }
}

/// Shared per-pass state threaded through every engine function.
/// Generic over the Tauri runtime so tests can drive it with a mock
/// runtime (production uses the default `Wry`).
pub struct SyncContext<'a, R: tauri::Runtime = tauri::Wry> {
    pub token: &'a str,
    pub conn: &'a Arc<StdMutex<rusqlite::Connection>>,
    pub excluded: &'a Arc<StdMutex<Vec<String>>>,
    pub tombstones: &'a Arc<StdMutex<HashMap<String, i64>>>,
    /// Watcher-recorded rename pairs (old path → new path).
    pub renames: &'a Arc<StdMutex<HashMap<String, String>>>,
    pub shared_cache: &'a SharedListCache,
    pub running: &'a Arc<AtomicBool>,
    pub app: &'a AppHandle<R>,
    pub last_checked: &'a mut HashMap<String, i64>,
    /// Files downloaded during the current pass (drives progress events).
    /// Shared with download tasks, so they can count in parallel.
    pub progress: &'a Arc<AtomicU64>,
    /// Transfer progress for the status bar: pool tasks total/done.
    pub pass_progress: &'a PassProgress,
}

/// Per-pass transfer progress (status bar): how many pool tasks were
/// queued at executor start and how many have been processed. Cloneable
/// so spawned download/upload tasks can report from any thread.
#[derive(Clone, Default)]
pub(crate) struct PassProgress {
    inner: Arc<PassProgressInner>,
}

#[derive(Default)]
struct PassProgressInner {
    total: AtomicU64,
    done: AtomicU64,
    last_emit_ms: AtomicU64,
    /// Active scan (analyze phase): total items in the enumeration and
    /// items processed. Zero total = no scan running.
    scan_total: AtomicU64,
    scan_done: AtomicU64,
}

impl PassProgress {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The executor queues `total` tasks for this pass.
    pub(crate) fn set_total(&self, total: u64) {
        self.inner.total.store(total, Ordering::Relaxed);
    }

    /// One task processed (completed, stale-revalidated or dropped).
    pub(crate) fn finish_one(&self) {
        self.inner.done.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> (u64, u64) {
        (
            self.inner.done.load(Ordering::Relaxed),
            self.inner.total.load(Ordering::Relaxed),
        )
    }

    /// A scan begins: the enumeration size is known (delta listing,
    /// collected local entries, shared list).
    pub(crate) fn begin_scan(&self, total: u64) {
        self.inner.scan_total.store(total, Ordering::Relaxed);
        self.inner.scan_done.store(0, Ordering::Relaxed);
        self.inner.last_emit_ms.store(0, Ordering::Relaxed);
    }

    /// One enumerated item processed (skipped items count too).
    pub(crate) fn scan_finish_one(&self) {
        self.inner.scan_done.fetch_add(1, Ordering::Relaxed);
    }

    /// The scan is over — back to executor counters.
    pub(crate) fn end_scan(&self) {
        self.inner.scan_total.store(0, Ordering::Relaxed);
        self.inner.scan_done.store(0, Ordering::Relaxed);
    }

    fn scan_active(&self) -> bool {
        self.inner.scan_total.load(Ordering::Relaxed) > 0
    }

    /// The percent for the status bar — `None` when nothing is measurable
    /// (no tasks and no active scan → the frontend hides the bar).
    /// An active scan takes precedence (analyze phase).
    pub(crate) fn percent(&self) -> Option<u64> {
        if self.scan_active() {
            let scan_done = self.inner.scan_done.load(Ordering::Relaxed);
            let scan_total = self.inner.scan_total.load(Ordering::Relaxed);
            return Some((scan_done * 100 / scan_total).min(100));
        }
        let (done, total) = self.snapshot();
        if total == 0 {
            None
        } else {
            Some((done * 100 / total).min(100))
        }
    }

    /// Emit a progress event (unthrottled — pass-start/end markers and
    /// scan-completion moments).
    pub(crate) fn emit<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        phase: &str,
        percent: Option<u64>,
    ) {
        // The payload's done/total must describe the ACTIVE phase: during
        // a scan the executor counters are 0/0, which would render a
        // "0 of 0" tooltip in the status bar.
        let (done, total) = if self.scan_active() {
            (
                self.inner.scan_done.load(Ordering::Relaxed),
                self.inner.scan_total.load(Ordering::Relaxed),
            )
        } else {
            self.snapshot()
        };
        let percent_value = match percent.or_else(|| self.percent()) {
            Some(p) => json!(p),
            None => Value::Null,
        };
        let _ = app.emit(
            "sync-progress-percent",
            json!({ "percent": percent_value, "done": done, "total": total, "phase": phase }),
        );
    }

    /// Emit a per-task progress event, throttled to ≥150 ms apart across
    /// ALL threads (parallel downloads share this gate). Silent during
    /// uncounted phases (the fallback walk stays indeterminate).
    pub(crate) fn emit_throttled<R: tauri::Runtime>(&self, app: &AppHandle<R>) {
        if !self.scan_active() && self.inner.total.load(Ordering::Relaxed) == 0 {
            return;
        }
        let now = crate::graph::now_ms() as u64;
        let last = self.inner.last_emit_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 300 {
            return;
        }
        self.inner.last_emit_ms.store(now, Ordering::Relaxed);
        let phase = if self.scan_active() {
            "analyze"
        } else {
            "transfer"
        };
        self.emit(app, phase, None);
    }
}

impl<R: tauri::Runtime> SyncContext<'_, R> {
    fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn cancelled(&self) -> bool {
        !self.running()
    }

    /// Uniform error reporting: "401" raises "sync-need-token" so the
    /// frontend can refresh the token without restarting the engine.
    fn report(&self, scope: &str, error: &str) {
        if error.contains("401") {
            let _ = self.app.emit("sync-need-token", ());
        }
        let _ = self.app.emit("sync-error", format!("{scope}: {error}"));
    }

    fn excluded_ids(&self) -> Vec<String> {
        self.excluded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// Weekly integrity full walk (state counter): self-heals any drift the
/// incremental delta listing may have accumulated.
const WEEKLY_WALK_MS: i64 = 7 * 24 * 3600 * 1000;

// ---------------------------------------------------------------------------
// Remote analysis — fills the task pool (delta with full-walk fallback)
// ---------------------------------------------------------------------------

/// Reconcile the excluded set with the one recorded during the previous
/// pass, and ENFORCE it against the manifest:
///
/// 1. An item that left the excluded list must be re-considered — but
///    the delta listing only reports server-side changes, so the delta
///    links are dropped and this pass does a FULL walk, which
///    reconsiders every item and re-downloads the ones whose manifest
///    row was dropped by the uncheck flow.
/// 2. An item that ENTERED the excluded list must not keep any sync
///    state: delta would never report an unchanged item, so its row
///    (and local copy) would survive forever. Every pass, any manifest
///    row whose item is currently excluded is cleaned up: the local
///    copy is deleted (user-modified copies are kept under a marked
///    backup name), the row — together with its hash history and
///    pending tasks — is dropped. The server copy is untouched.
/// Returns true when the reconciliation changed LOCAL state (rows or
/// files removed) — the caller uses it to refresh the UI immediately.
async fn reconcile_exclusions<R: tauri::Runtime>(ctx: &mut SyncContext<'_, R>) -> bool {
    let stored: Vec<String> = state_get(ctx.conn, "excluded_ids")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let current = ctx.excluded_ids();
    let excluded: std::collections::HashSet<&String> = current.iter().collect();

    // 1) re-checked → full walk this pass (the link clearing below covers
    //    both transition directions).
    let rechecked: Vec<&String> = stored.iter().filter(|id| !current.contains(*id)).collect();
    if !rechecked.is_empty() {
        info!(
            "exclusions: {} item(s) re-checked — full walk to re-sync them",
            rechecked.len()
        );
    }

    // 2) newly excluded → tell the log; the cleanup below removes their
    //    local state immediately.
    let newly: Vec<&String> = current.iter().filter(|id| !stored.contains(*id)).collect();
    if !newly.is_empty() {
        info!(
            "exclusions: {} item(s) newly excluded — dropping their local sync state",
            newly.len()
        );
    }

    // ANY exclusion transition (either direction) needs a full walk: a
    // re-checked item must be re-considered (delta never reports it), and
    // a newly excluded FOLDER must be met by the walk's cleanup with full
    // subtree context (delta is a flat listing).
    if !rechecked.is_empty() || !newly.is_empty() {
        state_clear_delta_links(ctx.conn);
        ctx.last_checked.clear();
    }

    // Subtree guards recorded by full walks let the cleanup recognize
    // children of excluded folders (their own ids are NOT excluded) and
    // leftover directories of excluded folders whose rows are already
    // gone (e.g. a cleanup that was interrupted between dropping the
    // rows and deleting the files).
    let (_, local_guards) = excluded_subtree_guards(ctx.conn, &current);

    let mut changed = !rechecked.is_empty() || !newly.is_empty();

    // 3) enforce: no sync state may survive for an excluded item.
    for view in ["my-files", "shared-with-me"] {
        // Snapshot: the cleanup deletes rows while we iterate.
        for row in manifest_rows_for_view(ctx.conn, view) {
            if !excluded.contains(&row.item_id) && !path_inside(&row.local_path, &local_guards) {
                continue;
            }
            if row.kind == "folder" {
                let _ = remove_local_tree(ctx.conn, Path::new(&row.local_path)).await;
            } else {
                let _ = remove_unchecked_file(
                    ctx.conn,
                    Path::new(&row.local_path),
                    Some(&row.item_id),
                    None,
                )
                .await;
                // `remove_unchecked_file` keeps the row when the local
                // copy is already gone — the row must go regardless.
                manifest_delete(ctx.conn, &row.item_key);
            }
            changed = true;
        }
    }

    // 4) excluded folders whose local directory still exists but whose
    // manifest rows are already gone (interrupted cleanup): the copies
    // are row-less, so `remove_local_tree` would keep them all. Classify
    // against the SERVER instead (delete_synced): names+sizes that match
    // the server children are engine copies → deleted; local-only files
    // (user content, backups) are untouched. The leftover item is looked
    // up on the main drive; shared-drive leftovers fail the listing and
    // stay (a duplicate upload is preferable to deleting user content).
    for id in &current {
        let Some(raw) = state_get(ctx.conn, &format!("exclpath:{id}")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(local) = v["local"].as_str() else {
            continue;
        };
        let leftover = PathBuf::from(local);
        if tokio::fs::metadata(&leftover).await.is_ok() {
            info!("exclusions: cleaning leftover local copies of an excluded folder: {local}");
            if let Err(e) = delete_synced(
                ctx,
                &DriveRef::Me,
                Some(id),
                None,
                true,
                &leftover,
            )
            .await
            {
                warn!("exclusions: leftover cleanup failed for {local}: {e}");
            }
        }
    }

    if let Ok(json) = serde_json::to_string(&current) {
        state_set(ctx.conn, "excluded_ids", &json);
    }
    changed
}
const PASS_BUDGET: Duration = Duration::from_secs(15 * 60);

/// One full pass: analyze (remote + local) → execute pool → sweep
/// tombstones-driven deletions. Errors propagate to the caller (401
/// handling / UI reporting happen there).
async fn run_pass<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    dirs_snapshot: &SyncDirsConfig,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    // Stale download temporaries first: a killed previous run left
    // `*.part` files that nothing else would ever delete.
    let sync_dirs: Vec<String> = [
        dirs_snapshot.my_files_dir.clone(),
        dirs_snapshot.shared_with_me_dir.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    cleanup_part_files(&sync_dirs).await;
    // Renames FIRST: a watcher Remove event for the old path is part of
    // a rename pair — it must be claimed before tombstone resolution
    // would treat it as a user deletion.
    process_renames(ctx).await?;
    info!("pass: renames processed");
    if reconcile_exclusions(ctx).await {
        // Exclusion cleanup just removed rows/files from disk — refresh
        // the UI's listings and presence icons NOW, not after the whole
        // pass (a shared delta-seed can take minutes).
        let _ = ctx.app.emit("sync-updated", ());
    }
    process_tombstones(ctx).await?;
    info!("pass: tombstones processed");

    // --- my-files ---
    if let Some(dir) = dirs_snapshot.my_files_dir.clone() {
        analyze_view(ctx, "my-files", &dir).await?;
        if ctx.cancelled() {
            return Err(CANCELLED.to_string());
        }
        info!("pass: my-files remote analyze done");
        let root_id = drive_root_id(ctx.token, &DriveRef::Me).await?;
        analyze_local_tree(
            ctx,
            &DriveRef::Me,
            &root_id,
            Path::new(&dir),
            "",
            "my-files",
        )
        .await?;
        info!("pass: my-files local analyze done");
    } else {
        let _ = ctx.app.emit(
            "sync-progress",
            "my-files: no sync folder selected — skipped",
        );
    }
    if ctx.cancelled() {
        return Err(CANCELLED.to_string());
    }

    // --- shared-with-me ---
    if let Some(dir) = dirs_snapshot.shared_with_me_dir.clone() {
        let entries = analyze_view(ctx, "shared-with-me", &dir).await?;
        for entry in entries {
            if ctx.cancelled() {
                return Err(CANCELLED.to_string());
            }
            analyze_local_tree(
                ctx,
                &entry.drive_ref,
                &entry.root_item_id,
                &entry.local_root,
                &entry.name,
                "shared-with-me",
            )
            .await?;
        }
        // Top-level files of the shared root: synced ones upload local
        // edits (req. safety-C); unsynced ones get a notice.
        analyze_shared_root_files(ctx, Path::new(dir.as_str())).await?;
        info!("pass: shared-with-me local analyze done");
    } else {
        let _ = ctx.app.emit(
            "sync-progress",
            "shared-with-me: no sync folder selected — skipped",
        );
    }

    // --- execute the pool: downloads → uploads → removals ---
    let executed = execute_task_pool(ctx).await?;
    info!("pass: task pool executed ({executed} tasks)");
    // Local state JUST changed (files created/removed/overwritten) — let
    // the UI refresh its listings and local-presence icons immediately
    // instead of waiting for the sweeps to finish the pass. Only emit
    // when something actually ran — idle passes would otherwise make the
    // frontend re-list its view twice per cycle for nothing.
    if executed > 0 {
        let _ = ctx.app.emit("sync-updated", ());
    }

    // --- reconcile local deletions with the server ---
    if let Some(dir) = dirs_snapshot.my_files_dir.as_deref() {
        sweep_remote_deletions(ctx, "my-files", Some(dir)).await?;
        info!("pass: my-files sweep done");
    }
    if let Some(dir) = dirs_snapshot.shared_with_me_dir.as_deref() {
        sweep_remote_deletions(ctx, "shared-with-me", Some(dir)).await?;
        info!("pass: shared-with-me sweep done");
    }

    let elapsed = started.elapsed();
    if elapsed > PASS_BUDGET {
        warn!("pass watchdog: pass exceeded the budget ({elapsed:?})");
    }
    Ok(())
}

/// Download a batch of files with bounded parallelism. Each finished
/// file is verified (QuickXorHash), recorded in the manifest (with its
/// real mtime) and appended to its hash history. Returns per-job
/// results; the overall Err is only for cancellation.
#[allow(unused_assignments)] // the watcher is only kept alive, never read
pub async fn run_engine(
    token_slot: Arc<StdMutex<String>>,
    engine_state: (
        Arc<StdMutex<Vec<String>>>,
        Arc<StdMutex<SyncDirsConfig>>,
        Arc<AtomicU64>,
        Arc<StdMutex<HashMap<String, i64>>>,
        Arc<AsyncMutex<Option<crate::shared_list::CachedSharedList>>>,
        Arc<StdMutex<HashMap<String, String>>>,
    ),
    app: AppHandle,
    running: Arc<AtomicBool>,
) {
    let (excluded, dirs, epoch, tombstones, shared_cache_arc, renames) = engine_state;
    let shared_cache = SharedListCache(shared_cache_arc);
    let conn = match open_manifest_db(&app) {
        Ok(c) => Arc::new(StdMutex::new(c)),
        Err(e) => {
            let _ = app.emit("sync-error", format!("manifest db: {e}"));
            return;
        }
    };
    // The watcher must stay alive for the whole loop: dropping it stops
    // watching. It is recreated whenever the target dirs change.
    #[allow(unused_variables, unused_assignments)]
    let mut watcher: Option<Box<dyn Watcher + Send>> = None;
    let mut watch_targets: Vec<String> = Vec::new();
    let mut last_checked: HashMap<String, i64> = HashMap::new();
    let mut pass_no: u64 = 0;
    loop {
        if !running.load(Ordering::Relaxed) {
            // Engine stopped — make sure the status bar's progress bar
            // is hidden.
            PassProgress::default().emit(&app, "idle", None);
            return;
        }
        let token = token_slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let dirs_snapshot = dirs.lock().unwrap_or_else(|p| p.into_inner()).clone();

        // Sync needs a target folder for BOTH views. While any is missing
        // the engine idles (emitting "sync-paused") and wakes as soon as
        // the user picks the missing folders (settings change).
        let mut missing: Vec<&str> = Vec::new();
        if dirs_snapshot.my_files_dir.is_none() {
            missing.push("My files");
        }
        if dirs_snapshot.shared_with_me_dir.is_none() {
            missing.push("Shared with me");
        }
        if !missing.is_empty() {
            let _ = app.emit(
                "sync-paused",
                format!("choose sync folders: {}", missing.join(", ")),
            );
            let start_epoch = epoch.load(Ordering::Relaxed);
            for _ in 0..60 {
                if !running.load(Ordering::Relaxed) {
                    return;
                }
                if epoch.load(Ordering::Relaxed) != start_epoch {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            continue;
        }

        // Recursive fs watcher on the sync dirs: file events (create,
        // write, delete) wake the engine immediately.
        let want_watch: Vec<String> = [
            dirs_snapshot.my_files_dir.clone(),
            dirs_snapshot.shared_with_me_dir.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if want_watch != watch_targets {
            watcher = None; // dropping the old watcher stops it
            watch_targets = want_watch.clone();
            match spawn_watcher(&watch_targets, &tombstones, &renames, &epoch, &running) {
                Ok(w) => watcher = Some(w),
                Err(e) => {
                    let _ = app.emit("sync-error", format!("fs watcher: {e}"));
                }
            }
        }

        pass_no += 1;
        info!(
            "sync pass {pass_no}: starting (my_files={:?}, shared={:?})",
            dirs_snapshot.my_files_dir, dirs_snapshot.shared_with_me_dir
        );
        let progress = Arc::new(AtomicU64::new(0));
        let pass_progress = PassProgress::new();
        // Pass start: the bar goes indeterminate (scanning, no percent).
        pass_progress.emit(&app, "analyze", None);
        let mut ctx = SyncContext::<tauri::Wry> {
            token: &token,
            conn: &conn,
            excluded: &excluded,
            tombstones: &tombstones,
            renames: &renames,
            shared_cache: &shared_cache,
            running: &running,
            app: &app,
            last_checked: &mut last_checked,
            progress: &progress,
            pass_progress: &pass_progress,
        };
        let pass_result = run_pass(&mut ctx, &dirs_snapshot).await;
        // Pass end: 100 % when tasks ran, idle-hint otherwise (the
        // frontend keeps the final state visible ~1.5 s, then hides).
        pass_progress.emit(&app, "idle", None);
        match pass_result {
            Ok(()) => {
                info!("sync pass {pass_no}: completed cleanly");
                // A clean pass resets the visible error state.
                let _ = app.emit("sync-cleared", ());
                let _ = app.emit("sync-updated", ());
            }
            Err(e) if e == CANCELLED => {
                // The pass was cancelled — hide the progress bar.
                pass_progress.emit(&app, "idle", None);
                return;
            }
            Err(e) if e.contains("401") => {
                // Token expired — ask the frontend for a fresh one and
                // retry the pass as soon as it arrives (within ~12s).
                let _ = app.emit("sync-need-token", ());
                let stale = token.clone();
                let mut refreshed = false;
                for _ in 0..12 {
                    if !running.load(Ordering::Relaxed) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if *token_slot.lock().unwrap_or_else(|p| p.into_inner()) != stale {
                        refreshed = true;
                        break;
                    }
                }
                let _ = app.emit("sync-updated", ());
                if refreshed {
                    continue; // immediate new pass with the fresh token
                }
                let _ = app.emit(
                    "sync-error",
                    format!("token expired and no refresh arrived: {e}"),
                );
            }
            Err(e) => {
                info!("sync pass {pass_no}: failed: {e}");
                // The pass may have partially changed state — refresh the UI.
                let _ = app.emit("sync-updated", ());
                let _ = app.emit("sync-error", e);
            }
        }

        // The pass is over — clear the "currently syncing file" indicator.
        let _ = app.emit("sync-current", Value::Null);

        // Sleep between passes; wake early on settings change / fs events.
        let start_epoch = epoch.load(Ordering::Relaxed);
        for _ in 0..60 {
            if !running.load(Ordering::Relaxed) {
                return;
            }
            if epoch.load(Ordering::Relaxed) != start_epoch {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Build the recursive fs watcher over the sync dirs: Remove events
/// become tombstones, rename pairs go to the rename map, everything
/// wakes the pass loop via the epoch counter.
fn spawn_watcher(
    targets: &[String],
    tombstones: &Arc<StdMutex<HashMap<String, i64>>>,
    renames: &Arc<StdMutex<HashMap<String, String>>>,
    epoch: &Arc<AtomicU64>,
    running: &Arc<AtomicBool>,
) -> notify::Result<Box<dyn Watcher + Send>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut watcher = notify::recommended_watcher(tx)?;
    for dir in targets {
        watcher.watch(Path::new(dir), RecursiveMode::Recursive)?;
    }
    let wake_epoch = epoch.clone();
    let wake_running = running.clone();
    let wake_tomb = tombstones.clone();
    let wake_renames = renames.clone();
    std::thread::spawn(move || {
        // The channel closes when the watcher is dropped.
        for res in rx {
            if let Ok(event) = res {
                // In-flight download temporaries (req. safety-3) are
                // engine noise: no rename pairs, no tombstones.
                let is_temp = event
                    .paths
                    .iter()
                    .any(|p| p.to_string_lossy().ends_with(".part"));
                if !is_temp {
                    match event.kind {
                        notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                            if event.paths.len() == 2 =>
                        {
                            // A rename pair: old → new. The engine turns
                            // it into a server-side rename instead of
                            // the delete+re-upload flows.
                            let mut rn =
                                wake_renames.lock().unwrap_or_else(|p| p.into_inner());
                            rn.insert(
                                event.paths[0].to_string_lossy().to_string(),
                                event.paths[1].to_string_lossy().to_string(),
                            );
                        }
                        notify::EventKind::Remove(_) => {
                            let mut tombs =
                                wake_tomb.lock().unwrap_or_else(|p| p.into_inner());
                            for p in &event.paths {
                                tombs.insert(p.to_string_lossy().to_string(), now_ms());
                            }
                        }
                        _ => {}
                    }
                }
                wake_epoch.fetch_add(1, Ordering::Relaxed);
            }
            if !wake_running.load(Ordering::Relaxed) {
                break;
            }
        }
    });
    Ok(Box::new(watcher))
}

mod analyze;
mod cleanup;
mod conflict;
mod executor;
#[cfg(test)]
mod mock_graph;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;
mod tombstones;

pub(crate) use analyze::*;
pub(crate) use cleanup::*;
pub(crate) use conflict::*;
pub(crate) use executor::*;
pub(crate) use tombstones::*;
