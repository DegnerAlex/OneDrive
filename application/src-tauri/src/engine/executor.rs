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

//! Executor: drains the task pool (downloads → uploads → removals),
//! upload machinery, transfer verification, stale-task revalidation.

use super::*;
/// One queued file download: everything the executor needs to fetch the
/// content, verify it and record it in the manifest without touching
/// `ctx`.
pub(crate) struct DownloadJob {
    file_key: String,
    url: String,
    target: PathBuf,
    size: u64,
    label: String, // relative path (for failure messages / events)
    /// Overwrite an existing local copy even when the size matches
    /// (used when the SERVER version changed; avoids a delete+recreate
    /// that the fs watcher would mistake for a user deletion).
    force: bool,
    item_id: String,
    drive_tag: String,
    etag: Option<String>,
    ctag: Option<String>,
    remote_hash: Option<String>,
    /// Back the local copy up (conflict flow) before overwriting.
    conflict: bool,
    /// The decision-time local state (req. safety-A): None = no check
    /// (conflict tasks are safe by construction — the backup happens at
    /// execution).
    expected_local: Option<LocalExpect>,
    view: String,
}

impl DownloadJob {
    fn from_task(task: &SyncTask) -> DownloadJob {
        let p = &task.payload;
        DownloadJob {
            file_key: task.file_key.clone(),
            url: p["url"].as_str().unwrap_or_default().to_string(),
            target: PathBuf::from(p["target"].as_str().unwrap_or_default()),
            size: p["size"].as_u64().unwrap_or(0),
            label: p["label"].as_str().unwrap_or_default().to_string(),
            force: p["force"].as_bool().unwrap_or(false),
            item_id: p["item_id"].as_str().unwrap_or_default().to_string(),
            drive_tag: p["drive_tag"].as_str().unwrap_or_default().to_string(),
            etag: p["etag"].as_str().map(str::to_string),
            ctag: p["ctag"].as_str().map(str::to_string),
            remote_hash: p["remote_hash"].as_str().map(str::to_string),
            conflict: p["conflict"].as_bool().unwrap_or(false),
            expected_local: expected_local_from(p),
            view: p["view"].as_str().unwrap_or("").to_string(),
        }
    }
}

/// Parse the decision-time local expectation out of a download payload.
fn expected_local_from(payload: &Value) -> Option<LocalExpect> {
    let v = payload.get("expected_local")?;
    if v.is_null() {
        return None;
    }
    if v["absent"].as_bool() == Some(true) {
        return Some(LocalExpect::Absent);
    }
    Some(LocalExpect::Present {
        size: v["size"].as_i64()?,
        mtime_ms: v["mtime_ms"].as_i64()?,
    })
}

/// Build the DownloadFile task payload for one remote file meta.
/// `conflict` backs the local copy up first; `force` overwrites an
/// existing local copy in place (any case where a local file is
/// present — a same-size remote edit MUST be re-fetched, so the force
/// flag may never be derived from the file size).
// ---------------------------------------------------------------------------
// Upload machinery (session upload, folder resolution)
// ---------------------------------------------------------------------------

/// Resolves relative directory paths to remote folder item ids, creating
/// missing folders along the way. Seeds from a known root id.
pub(crate) struct FolderResolver {
    cache: HashMap<String, String>,
    root_item_id: String,
    rel_root: String,
}

impl FolderResolver {
    fn new(root_item_id: String, rel_root: &str) -> Self {
        let mut cache = HashMap::new();
        if !rel_root.is_empty() {
            cache.insert(rel_root.to_string(), root_item_id.clone());
        }
        Self {
            cache,
            root_item_id,
            rel_root: rel_root.to_string(),
        }
    }

    async fn resolve(
        &mut self,
        token: &str,
        drive_ref: &DriveRef,
        rel_dir: &str,
    ) -> Result<String, String> {
        if rel_dir == self.rel_root {
            return Ok(self.root_item_id.clone());
        }
        if let Some(id) = self.cache.get(rel_dir) {
            return Ok(id.clone());
        }
        let segments: Vec<&str> = rel_dir.split('/').collect();
        let mut parent_id = self.root_item_id.clone();
        for i in 0..segments.len() {
            let rel_so_far = segments[..=i].join("/");
            let seg = segments[i];
            parent_id = match self.cache.get(&rel_so_far) {
                Some(id) => id.clone(),
                None => {
                    let url = drive_ref.children_post_url(&parent_id);
                    let children = graph_paged(&url, token).await.unwrap_or_default();
                    let existing = children
                        .iter()
                        .find(|c| field_str(c, "name") == Some(seg))
                        .and_then(|c| field_str(c, "id").map(str::to_string));
                    match existing {
                        Some(id) => id,
                        None => create_child_folder(token, drive_ref, &parent_id, seg).await?,
                    }
                }
            };
            self.cache.insert(rel_so_far.clone(), parent_id.clone());
        }
        Ok(self.cache.get(rel_dir).cloned().unwrap_or(parent_id))
    }
}

pub(crate) async fn create_child_folder(
    token: &str,
    drive_ref: &DriveRef,
    parent_id: &str,
    name: &str,
) -> Result<String, String> {
    let url = drive_ref.children_post_url(parent_id);
    let resp = crate::graph::send_with_backoff(
        crate::graph::http_client()
            .post(&url)
            .bearer_auth(token)
            .json(&json!({ "name": name, "folder": {} })),
    )
    .await
    .map_err(|e| format!("create folder failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("create folder {name} -> {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    field_str(&body, "id")
        .map(str::to_string)
        .ok_or_else(|| "created folder has no id".into())
}

/// Create an empty placeholder drive item (also obtains the item id for an
/// upload session). Falls back to adopting an existing item on 409.
pub(crate) async fn create_placeholder(
    token: &str,
    drive_ref: &DriveRef,
    parent_id: &str,
    name: &str,
) -> Result<(String, Option<String>, Option<String>), String> {
    let url = drive_ref.children_post_url(parent_id);
    let resp = crate::graph::send_with_backoff(
        crate::graph::http_client()
            .post(&url)
            .bearer_auth(token)
            .json(&json!({ "name": name, "file": {} })),
    )
    .await
    .map_err(|e| format!("create placeholder failed: {e}"))?;
    if resp.status() == reqwest::StatusCode::CONFLICT {
        // Item already exists remotely — adopt it.
        let children = graph_paged(&url, token).await.unwrap_or_default();
        if let Some(existing) = children.iter().find(|c| field_str(c, "name") == Some(name)) {
            let id = field_str(existing, "id").unwrap_or_default().to_string();
            return Ok((
                id,
                field_str(existing, "eTag").map(str::to_string),
                field_str(existing, "cTag").map(str::to_string),
            ));
        }
        return Err(format!("placeholder {name} -> 409, not found in parent"));
    }
    if !resp.status().is_success() {
        return Err(format!("placeholder {name} -> {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok((
        field_str(&body, "id").unwrap_or_default().to_string(),
        field_str(&body, "eTag").map(str::to_string),
        field_str(&body, "cTag").map(str::to_string),
    ))
}

/// Upload local file content to an existing drive item via an upload
/// session (chunked, 5 MiB). Returns (eTag, cTag, quickXorHash) of the
/// final item — the hash enables the post-transfer verification.
pub(crate) async fn upload_via_session(
    running: &AtomicBool,
    token: &str,
    drive_ref: &DriveRef,
    item_id: &str,
    local: &Path,
    size: u64,
) -> Result<(Option<String>, Option<String>, Option<String>), String> {
    let session_url = drive_ref.create_upload_session_url(item_id);
    let resp = crate::graph::send_with_backoff(
        crate::graph::http_client()
            .post(&session_url)
            .bearer_auth(token)
            .json(&json!({
                "item": { "@microsoft.graph.conflictBehavior": "replace" }
            })),
    )
    .await
    .map_err(|e| format!("upload session failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("upload session -> {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let upload_url = field_str(&body, "uploadUrl")
        .ok_or("upload session has no uploadUrl")?
        .to_string();

    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|e| format!("open {local:?} failed: {e}"))?;
    const CHUNK: usize = 5 * 1024 * 1024;
    let mut offset: u64 = 0;
    loop {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let mut buf = vec![0u8; CHUNK];
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let end = offset + n as u64 - 1;
        let range = format!("bytes {offset}-{end}/{size}");
        let resp = crate::graph::http_client()
            .put(&upload_url)
            .bearer_auth(token)
            .header("Content-Range", range)
            .header("Content-Length", n.to_string())
            .body(buf[..n].to_vec())
            .send()
            .await
            .map_err(|e| format!("chunk upload failed: {e}"))?;
        let status = resp.status();
        if status != reqwest::StatusCode::CREATED
            && status != reqwest::StatusCode::OK
            && status != reqwest::StatusCode::ACCEPTED
        {
            return Err(format!("chunk upload -> {status}"));
        }
        let is_final = offset + n as u64 >= size;
        if is_final {
            let body: Value = resp.json().await.unwrap_or_default();
            return Ok((
                field_str(&body, "eTag").map(str::to_string),
                field_str(&body, "cTag").map(str::to_string),
                remote_hash(&body).map(str::to_string),
            ));
        }
        offset += n as u64;
    }
    Ok((None, None, None))
}

/// Execute one UploadFile task (spawned; owns clones of shared state).
pub(crate) async fn run_upload_task<R: tauri::Runtime>(
    token: String,
    conn: Arc<StdMutex<rusqlite::Connection>>,
    running: Arc<AtomicBool>,
    app: AppHandle<R>,
    task: SyncTask,
) -> Result<(), String> {
    let p = &task.payload;
    let view = p["view"].as_str().unwrap_or("").to_string();
    let drive_tag = p["drive_tag"].as_str().unwrap_or("me").to_string();
    let drive_ref = DriveRef::from_tag(&drive_tag).ok_or("unknown drive reference")?;
    let rel_path = p["rel_path"].as_str().unwrap_or("").to_string();
    let local_path = PathBuf::from(p["local_path"].as_str().unwrap_or_default());
    let file_name = p["file_name"].as_str().unwrap_or("").to_string();

    let Ok(meta) = tokio::fs::metadata(&local_path).await else {
        // The file vanished between analyze and execute — nothing to
        // upload; the sweep will reconcile the (now missing) local copy.
        pool_remove(&conn, &task.file_key);
        return Ok(());
    };

    // Race guard for re-checked items: a brand-new file's upload was
    // queued while a DownloadFile task for the same path was still
    // pending. The executor runs downloads first, so if the download
    // landed it already created the manifest row and the local copy now
    // IS the server version — drop the redundant upload.
    if p["item_id"].as_str().map_or(true, |s| s.is_empty())
        && manifest_by_local_path(&conn, &local_path).is_some()
    {
        pool_remove(&conn, &task.file_key);
        return Ok(());
    }
    // One baseline lookup reused by the revalidation and the conflict
    // preflight below.
    let baseline_row = manifest_by_item_key(&conn, &task.file_key);
    // Task revalidation BY HASH: the row may have reached the
    // verified-synced state since this task was queued — e.g. the upload
    // already completed in an earlier run that was killed before it
    // could drop the task from the pool. If the CURRENT content hash
    // still equals the verified baseline, the task is obsolete —
    // re-running it would push identical content again (100 MB+ files).
    // The hash cache makes this free for unchanged files.
    if let Some(row) = &baseline_row {
        if row.is_verified_synced() {
            if let Ok(local_now) = crate::hash::local_hash(&local_path) {
                if row.prev_hash.as_deref() == Some(local_now.as_str()) {
                    pool_remove(&conn, &task.file_key);
                    return Ok(());
                }
            }
        }
    }
    let size_now = meta.len();
    // ALWAYS hash the content at upload time — the payload hash was
    // computed during analyze and may be stale if the file changed in
    // between. The recorded baseline must describe what was actually
    // uploaded, never a snapshot from an earlier pass. The hash cache
    // makes this free when the file is unchanged.
    let local_hash = crate::hash::local_hash(&local_path)?;

    let _ = app.emit("sync-current", json!({ "dir": "up", "file": rel_path }));

    let (item_id, mut etag, mut ctag) = match p["item_id"].as_str() {
        Some(id) if !id.is_empty() => (id.to_string(), None, None),
        _ => {
            let root_item_id = p["root_item_id"].as_str().unwrap_or("").to_string();
            let rel_root = p["rel_root"].as_str().unwrap_or("").to_string();
            let parent_rel = p["parent_rel"].as_str().unwrap_or("").to_string();
            let mut resolver = FolderResolver::new(root_item_id, &rel_root);
            let parent_id = resolver.resolve(&token, &drive_ref, &parent_rel).await?;
            create_placeholder(&token, &drive_ref, &parent_id, &file_name).await?
        }
    };

    // Conflict revalidation (req. safety-2): snapshot the CURRENT
    // server version to a marked backup when it diverged from the
    // baseline since the upload was decided — never overwrite
    // unverified server content.
    snapshot_diverged_server_copy(
        &token,
        &drive_ref,
        &item_id,
        &local_path,
        &file_name,
        &rel_path,
        baseline_row.as_ref(),
        &running,
        &app,
    )
    .await?;

    let (up_etag, up_ctag, remote_hash) = if size_now > 0 {
        let (e, c, h) = upload_via_session(
            &running,
            &token,
            &drive_ref,
            &item_id,
            &local_path,
            size_now,
        )
        .await
        .map_err(|e| {
            if e == CANCELLED {
                e
            } else {
                format!("upload {file_name}: {e}")
            }
        })?;
        (e, c, h)
    } else {
        (None, None, None)
    };
    if up_etag.is_some() {
        etag = up_etag;
    }
    if up_ctag.is_some() {
        ctag = up_ctag;
    }

    // Post-transfer verification (req. parity-4): a mismatched file is
    // never marked synced — the task retries on the next pass.
    if let Some(server_hash) = &remote_hash {
        if server_hash != &local_hash {
            return Err(format!(
                "upload verification failed for {file_name}: local {local_hash} != remote {server_hash}"
            ));
        }
    }

    let item_key = task
        .file_key
        .strip_prefix("path:")
        .map(|_| item_id.clone())
        .unwrap_or_else(|| task.file_key.clone());
    let mtime = tokio::fs::metadata(&local_path)
        .await
        .ok()
        .and_then(|m| mtime_ms_of(&m))
        .unwrap_or(0);
    manifest_upsert_file(
        &conn,
        &ManifestRow {
            item_key: item_key.clone(),
            view: view.clone(),
            rel_path: rel_path.clone(),
            item_id: item_id.clone(),
            drive_ref: drive_tag.clone(),
            kind: "file".into(),
            etag,
            ctag,
            size: size_now as i64,
            local_mtime_ms: mtime,
            local_path: local_path.to_string_lossy().to_string(),
            local_hash: Some(local_hash.clone()),
            remote_hash: remote_hash.clone(),
            prev_hash: Some(local_hash.clone()),
        },
    );
    // Success hook: append the new hashes to the file's history
    // (req. remote-8) in the same step as the manifest update.
    history_insert(&conn, &item_key, &local_hash, "local", "upload");
    if let Some(h) = &remote_hash {
        history_insert(&conn, &item_key, h, "remote", "upload");
    }
    // The task lifecycle is closed HERE, not in the executor's result
    // loop — a crash/restart between this point and the loop must not
    // leave a stale task behind (it would re-upload the same content
    // after a restart).
    pool_remove(&conn, &task.file_key);
    let _ = app.emit("sync-progress", format!("{view}: uploaded {rel_path}"));
    Ok(())
}

/// Conflict preflight for a replace upload (req. safety-2): when the
/// server copy diverged from the manifest baseline since the upload was
/// decided, its CURRENT content is snapshotted to a marked local backup
/// (`<name>.server.<ts>.<ext>`, matched by `is_modified_copy` — never
/// re-uploaded) before the local version overwrites the item. Meta
/// fetch failures FAIL CLOSED: the task stays queued and the server is
/// untouched; 404 means there is nothing on the server to protect.
#[allow(clippy::too_many_arguments)]
async fn snapshot_diverged_server_copy<R: tauri::Runtime>(
    token: &str,
    drive_ref: &DriveRef,
    item_id: &str,
    local_path: &Path,
    file_name: &str,
    rel_path: &str,
    baseline: Option<&ManifestRow>,
    running: &AtomicBool,
    app: &AppHandle<R>,
) -> Result<(), String> {
    let server_meta =
        match crate::graph::graph_request_item(&drive_ref.item_url(item_id), token).await {
            Ok(meta) => meta,
            Err(e) if e.contains("404") => return Ok(()), // item gone — nothing to protect
            Err(e) => return Err(format!("upload preflight {file_name}: {e}")),
        };
    let server_hash = remote_hash(&server_meta).map(str::to_string);
    let server_size = server_meta
        .get("size")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    // A brand-new placeholder (empty, no hash) has no content to
    // protect — snapshotting it would create a bogus empty backup.
    if server_size == 0 && server_hash.is_none() {
        return Ok(());
    }
    let diverged = match baseline {
        Some(row) => crate::manifest::remote_item_changed(row, &server_meta),
        None => true, // adopted placeholder — content is unknown to us
    };
    if !diverged {
        return Ok(());
    }
    let ts = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let base = conflict_backup_name(file_name, SNAPSHOT_HOST, &ts);
    let backup = unique_sibling_path(local_path, &base).await;
    download_to_file(
        &drive_ref.content_url(item_id),
        token,
        &backup,
        server_size,
        running,
        true,
        server_hash.as_deref(),
    )
    .await
    .map_err(|e| format!("conflict snapshot {file_name}: {e}"))?;
    warn!(
        "upload: server copy of {rel_path} changed since baseline — snapshot: {}",
        backup.display()
    );
    let _ = app.emit(
        "sync-conflict",
        json!({
            "file": rel_path,
            "backup": backup.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default(),
        }),
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Executor — drains the task pool (downloads first, then uploads, then
// removals; the original OneDrive client order, req. parity-3)
// ---------------------------------------------------------------------------

/// How many files are downloaded / uploaded concurrently, and how many
/// download tasks one pass processes at most (the rest stay queued for
/// the next pass — failures are then handled promptly instead of
/// accumulating for a 15-minute mega-batch). The cap must stay WELL
/// above the size of a realistically shared folder: at 250/pass a
/// shared tree with a few thousand files took 25+ passes (~2 hours)
/// and the folder tree sat visibly empty the whole time.
pub(crate) const DOWNLOAD_CONCURRENCY: usize = 4;
pub(crate) const UPLOAD_CONCURRENCY: usize = 2;
pub(crate) const DOWNLOAD_BATCH_CAP: usize = 2000;

/// Drain the task pool. Returns how many tasks were processed — the
/// caller uses it to decide whether the UI needs a refresh event.
pub(crate) async fn execute_task_pool<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
) -> Result<usize, String> {
    let tasks = pool_all(ctx.conn);
    if tasks.is_empty() {
        return Ok(0);
    }
    let downloads = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::DownloadFile)
        .count();
    let uploads = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::UploadFile)
        .count();
    let removals = tasks.len() - downloads - uploads;
    info!(
        "executor: {} tasks ({} downloads, {} uploads, {} removals)",
        tasks.len(),
        downloads,
        uploads,
        removals
    );
    // Status-bar progress: every queued task becomes a progress unit.
    ctx.pass_progress.set_total(tasks.len() as u64);
    ctx.pass_progress.emit(&ctx.app, "transfer", Some(0));

    // The original OneDrive client order: fetch fresh content first,
    // then push local edits, then reconcile deletions (req. parity-3).
    execute_downloads(ctx, &tasks).await?;
    execute_uploads(ctx, &tasks).await?;
    execute_removals(ctx, &tasks).await?;
    Ok(tasks.len())
}

/// Guard shared by the pool phases: a task for an excluded item — or
/// one targeting a path inside an excluded subtree (the item id alone
/// does not reveal subtree membership) — must never run.
fn task_is_excluded(
    file_key: &str,
    excluded: &[String],
    local_guards: &[String],
    target: &str,
) -> bool {
    excluded.iter().any(|e| e == file_key) || path_inside(target, local_guards)
}

/// Download phase: 4-parallel; conflict renames happen first.
async fn execute_downloads<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    tasks: &[SyncTask],
) -> Result<(), String> {
    let download_tasks: Vec<SyncTask> = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::DownloadFile)
        .cloned()
        .collect();
    if download_tasks.is_empty() {
        return Ok(());
    }
    let excluded = ctx.excluded_ids();
    let (_, local_guards) = excluded_subtree_guards(ctx.conn, &excluded);
    let mut jobs = Vec::with_capacity(download_tasks.len());
    for task in &download_tasks {
        // Defense-in-depth: exclusion transitions or pool pollution
        // must never make an excluded item run.
        if task_is_excluded(
            &task.file_key,
            &excluded,
            &local_guards,
            task.payload["target"].as_str().unwrap_or_default(),
        ) {
            pool_remove(ctx.conn, &task.file_key);
            ctx.pass_progress.finish_one();
            continue;
        }
        let job = DownloadJob::from_task(task);
        // Obsolete download, validated BY HASH: the row's verified
        // baseline is exactly the queued remote version AND the local
        // content hash still equals it — the download completed in an
        // earlier run that died before it could drop the task.
        // Re-downloading would fetch identical content.
        if let Some(row) = manifest_by_item_key(ctx.conn, &task.file_key) {
            let baseline_is_queued_remote = row.is_verified_synced()
                && row.remote_hash == job.remote_hash
                && row.prev_hash == row.remote_hash;
            if baseline_is_queued_remote {
                if let Ok(local_now) = crate::hash::local_hash(&job.target) {
                    if row.prev_hash.as_deref() == Some(local_now.as_str()) {
                        pool_remove(ctx.conn, &task.file_key);
                        ctx.pass_progress.finish_one();
                        continue;
                    }
                }
            }
        }
        // Download-time local revalidation (req. safety-A): the
        // decision was made during analyze — the local copy may have
        // changed since (a user edit, or a new file where the copy was
        // expected absent). Never overwrite blind: drop the task and
        // let the next pass re-decide with fresh facts.
        if !job.conflict {
            if let Some(expect) = &job.expected_local {
                let stat = tokio::fs::metadata(&job.target).await.ok();
                let stale = match (expect, stat.as_ref()) {
                    (LocalExpect::Absent, Some(_)) => true,
                    (LocalExpect::Present { .. }, None) => true,
                    (LocalExpect::Present { size, mtime_ms }, Some(m)) => {
                        m.len() as i64 != *size || mtime_ms_of(m) != Some(*mtime_ms)
                    }
                    (LocalExpect::Absent, None) => false, // absent as decided — proceed
                };
                if stale {
                    info!(
                        "download revalidation: {} changed since the decision — re-deciding next pass",
                        job.label
                    );
                    pool_remove(ctx.conn, &task.file_key);
                    ctx.pass_progress.finish_one();
                    continue;
                }
            }
        }
        if job.conflict {
            if tokio::fs::metadata(&job.target).await.is_ok() {
                match rename_to_conflict_backup(&job.target).await {
                    Some(backup) => {
                        let backup_name = backup
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_default();
                        info!(
                            "conflict: local copy of {} kept as {}",
                            job.label, backup_name
                        );
                        let _ = ctx.app.emit(
                            "sync-conflict",
                            json!({ "file": job.label, "backup": backup_name }),
                        );
                    }
                    None => {
                        return Err(format!(
                            "conflict backup rename failed for {}",
                            job.label
                        ));
                    }
                }
            }
        }
        jobs.push(job);
        if jobs.len() >= DOWNLOAD_BATCH_CAP {
            info!(
                "executor: deferring {} queued downloads to the next pass",
                download_tasks.len() - jobs.len()
            );
            break;
        }
    }
    let results = run_download_batch(ctx, jobs).await?;
    for (file_key, result) in results {
        match result {
            Ok(()) => pool_remove(ctx.conn, &file_key),
            Err(e) => handle_task_failure(ctx, &file_key, &e),
        }
    }
    Ok(())
}

/// Upload phase: 2-parallel spawned tasks.
async fn execute_uploads<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    tasks: &[SyncTask],
) -> Result<(), String> {
    let upload_tasks: Vec<SyncTask> = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::UploadFile)
        .cloned()
        .collect();
    if upload_tasks.is_empty() {
        return Ok(());
    }
    let excluded = ctx.excluded_ids();
    let (_, local_guards) = excluded_subtree_guards(ctx.conn, &excluded);
    let sem = Arc::new(tokio::sync::Semaphore::new(UPLOAD_CONCURRENCY));
    let conn = ctx.conn.clone();
    let running = ctx.running.clone();
    let app = ctx.app.clone();
    let token = ctx.token.to_string();
    let mut handles = Vec::with_capacity(upload_tasks.len());
    for task in upload_tasks {
        let target = task.payload["local_path"].as_str().unwrap_or_default();
        if task_is_excluded(&task.file_key, &excluded, &local_guards, target) {
            pool_remove(ctx.conn, &task.file_key);
            ctx.pass_progress.finish_one();
            continue;
        }
        let permit = sem
            .clone()
            .acquire_owned()
            .await
            .expect("upload semaphore is never closed");
        let conn = conn.clone();
        let running = running.clone();
        let app = app.clone();
        let token = token.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let key = task.file_key.clone();
            let result = run_upload_task(token, conn.clone(), running, app, task).await;
            (key, result)
        }));
    }
    let mut cancelled = false;
    for handle in handles {
        match handle.await {
            Ok((key, Ok(()))) => pool_remove(ctx.conn, &key),
            Ok((_, Err(e))) if e == CANCELLED => cancelled = true,
            Ok((key, Err(e))) => handle_task_failure(ctx, &key, &e),
            Err(join_err) => ctx.report("upload task", &format!("{join_err}")),
        }
        ctx.pass_progress.finish_one();
        ctx.pass_progress.emit_throttled(&ctx.app);
    }
    if cancelled {
        return Err(CANCELLED.to_string());
    }
    Ok(())
}

/// Removal phase (sequential): the row-drop-before-delete invariant —
/// a local file is deleted only after its manifest row is gone.
async fn execute_removals<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    tasks: &[SyncTask],
) -> Result<(), String> {
    let removal_tasks: Vec<SyncTask> = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::RemoveLocal)
        .cloned()
        .collect();
    for task in removal_tasks {
        let target = PathBuf::from(task.payload["target"].as_str().unwrap_or_default());
        let result = if task.payload["folder"].as_bool().unwrap_or(false) {
            remove_local_tree(ctx.conn, &target).await
        } else {
            let item_id = task.payload["item_id"].as_str();
            remove_unchecked_file(ctx.conn, &target, item_id, None).await
        };
        match result {
            Ok(()) => pool_remove(ctx.conn, &task.file_key),
            Err(e) => handle_task_failure(ctx, &task.file_key, &e),
        }
        ctx.pass_progress.finish_one();
        ctx.pass_progress.emit_throttled(&ctx.app);
    }
    Ok(())
}

pub(crate) fn handle_task_failure<R: tauri::Runtime>(
    ctx: &SyncContext<'_, R>,
    file_key: &str,
    error: &str,
) {
    let attempts = pool_bump_attempts(ctx.conn, file_key);
    // The failure reason must be visible in the LOGS (events only reach
    // the UI) — otherwise a systematically failing download is invisible
    // to anyone reading `docker compose logs`.
    warn!("task {file_key} failed (attempt {attempts}): {error}");
    if attempts >= MAX_ATTEMPTS {
        ctx.report(
            "sync",
            &format!("task {file_key} failed {attempts} times, giving up: {error}"),
        );
        pool_remove(ctx.conn, file_key);
    }
}

pub(crate) async fn run_download_batch<R: tauri::Runtime>(
    ctx: &mut SyncContext<'_, R>,
    jobs: Vec<DownloadJob>,
) -> Result<Vec<(String, Result<(), String>)>, String> {
    let mut results = Vec::with_capacity(jobs.len());
    if jobs.is_empty() {
        return Ok(results);
    }
    info!(
        "download batch: {} files, {} parallel",
        jobs.len(),
        DOWNLOAD_CONCURRENCY
    );
    let sem = Arc::new(tokio::sync::Semaphore::new(DOWNLOAD_CONCURRENCY));
    let conn = ctx.conn.clone();
    let running = ctx.running.clone();
    let progress = ctx.progress.clone();
    let pass_progress = ctx.pass_progress.clone();
    let token = ctx.token.to_string();
    let app = ctx.app.clone();

    let mut handles = Vec::with_capacity(jobs.len());
    for job in jobs {
        let permit = sem
            .clone()
            .acquire_owned()
            .await
            .expect("download semaphore is never closed");
        // Each task gets its own clone of the shared state.
        let conn = conn.clone();
        let running = running.clone();
        let progress = progress.clone();
        let pass_progress = pass_progress.clone();
        let token = token.clone();
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let _ = app.emit(
                "sync-current",
                json!({ "dir": "down", "file": job.label }),
            );
            let outcome = (|| async {
                // download_to_file verifies the content AGAINST THE
                // SERVER HASH before the target is touched (req. safety-
                // 3) and returns the verified hash for the manifest.
                let (_downloaded, local_hash) = download_to_file(
                    &job.url, &token, &job.target, job.size, &running, job.force,
                    job.remote_hash.as_deref(),
                )
                .await?;
                let mtime = tokio::fs::metadata(&job.target)
                    .await
                    .ok()
                    .and_then(|m| mtime_ms_of(&m))
                    .unwrap_or(0);
                manifest_upsert_file(
                    &conn,
                    &ManifestRow {
                        item_key: job.file_key.clone(),
                        view: job.view.clone(),
                        rel_path: job.label.clone(),
                        item_id: job.item_id.clone(),
                        drive_ref: job.drive_tag.clone(),
                        kind: "file".into(),
                        etag: job.etag.clone(),
                        ctag: job.ctag.clone(),
                        size: job.size as i64,
                        local_mtime_ms: mtime,
                        local_path: job.target.to_string_lossy().to_string(),
                        local_hash: Some(local_hash.clone()),
                        remote_hash: job.remote_hash.clone(),
                        prev_hash: Some(local_hash.clone()),
                    },
                );
                // Success hook: append the new hashes to the file's
                // history (req. remote-8) together with the row update.
                history_insert(&conn, &job.file_key, &local_hash, "local", "download");
                if let Some(h) = &job.remote_hash {
                    history_insert(&conn, &job.file_key, h, "remote", "download");
                }
                // Close the task lifecycle HERE — a crash/restart before
                // the executor's result loop must not leave a stale task
                // behind (it would re-download identical content).
                pool_remove(&conn, &job.file_key);
                let done = progress.fetch_add(1, Ordering::Relaxed) + 1;
                if done % 25 == 0 {
                    let _ = app.emit("sync-progress", format!("{} files downloaded", done));
                }
                Ok(())
            })()
            .await;
            // Status-bar progress counts every finished download from
            // INSIDE the task — the results loop only runs after the
            // whole batch joined.
            pass_progress.finish_one();
            pass_progress.emit_throttled(&app);
            (job.file_key, outcome)
        }));
    }

    let mut cancelled = false;
    info!("download batch: all {} tasks joined", handles.len());
    for handle in handles {
        match handle.await {
            Ok((key, Ok(()))) => results.push((key, Ok(()))),
            Ok((key, Err(e))) if e == CANCELLED => {
                cancelled = true;
                results.push((key, Err(e)));
            }
            Ok((key, Err(e))) => results.push((key, Err(e))),
            Err(join_err) => results.push((
                "unknown".to_string(),
                Err(format!("download task: {join_err}")),
            )),
        }
    }
    if cancelled {
        return Err(CANCELLED.to_string());
    }
    Ok(results)
}
