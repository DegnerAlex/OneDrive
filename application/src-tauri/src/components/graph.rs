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

//! Shared Graph helpers: HTTP client, DriveRef addressing, paging,
//! file streaming.

use serde_json::Value;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncWriteExt;

pub const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";
pub const CANCELLED: &str = "__cancelled__";

/// Test-only override for the Graph base URL (points at the mock server).
#[cfg(test)]
static GRAPH_BASE_OVERRIDE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub fn set_graph_base(url: &str) {
    *GRAPH_BASE_OVERRIDE
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(url.to_string());
}

#[cfg(test)]
pub fn reset_graph_base() {
    *GRAPH_BASE_OVERRIDE
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
}

/// Test helper: redirect the Graph base URL for the duration of the
/// guard, serialized across tests (the override is process-global).
#[cfg(test)]
pub(crate) static GRAPH_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
#[allow(dead_code)] // the guard holds the mutex by existing
pub struct GraphBaseGuard(std::sync::MutexGuard<'static, ()>);

#[cfg(test)]
impl Drop for GraphBaseGuard {
    fn drop(&mut self) {
        reset_graph_base();
    }
}

#[cfg(test)]
pub fn set_graph_base_for_test(url: &str) -> GraphBaseGuard {
    let guard = GraphBaseGuard(GRAPH_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner()));
    set_graph_base(url);
    guard
}

/// Active base URL: the mock server during tests, Graph otherwise.
pub fn graph_base() -> String {
    #[cfg(test)]
    {
        if let Some(url) = GRAPH_BASE_OVERRIDE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            return url.to_string();
        }
    }
    GRAPH_BASE.to_string()
}

/// One shared client for the whole app (connection pooling).
pub fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    // Timeouts keep a stalled Graph response from hanging a whole sync
    // pass (and freezing the "currently syncing" status) forever.
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Send a request with bounded self-healing:
/// - HTTP 429/503 (throttle / temporary unavailability) → honor
///   `Retry-After` and retry — up to a few attempts. A single retry is
///   not enough under heavy load: the follow-up request lands in the
///   same throttled window and the pass dies on an error the next
///   attempt would have ridden out;
/// - network-level failures (DNS, connect, dropped connection) → one
///   quick retry after 2 s — a transient blip must not fail a whole
///   sync pass and scare the user with an error the next pass would
///   have silently recovered from.
pub(crate) async fn send_with_backoff(
    req: reqwest::RequestBuilder,
) -> Result<reqwest::Response, String> {
    let mut throttled = 0u32;
    let mut retried_network = false;
    loop {
        let result = req
            .try_clone()
            .ok_or("request not replayable")?
            .send()
            .await;
        match result {
            Ok(resp)
                if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || resp.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE =>
            {
                throttled += 1;
                if throttled > MAX_THROTTLE_RETRIES {
                    return Ok(resp); // surfaced to the caller; the next pass retries
                }
                let wait = resp
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(5)
                    .clamp(2, 30);
                log::info!(
                    "graph: throttled ({}) — retry {throttled}/{MAX_THROTTLE_RETRIES} after {wait}s",
                    resp.status()
                );
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            }
            Ok(resp) => return Ok(resp),
            Err(e) if !retried_network => {
                log::info!("graph: transient request failure ({e}) — retrying once");
                retried_network = true;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(e) => return Err(format!("request failed: {e}")),
        }
    }
}

/// True when an error string describes server-side throttling (HTTP
/// 429/503). Throttle errors must NOT trigger the full-walk fallback —
/// a walk multiplies the request volume ~700× and deepens the very
/// throttle that caused it; the delta link stays valid, so deferring to
/// the next pass is strictly better.
pub(crate) fn is_throttle_error(error: &str) -> bool {
    error.contains("429") || error.contains("503")
}

/// How many times a throttled (429/503) request is retried while
/// honoring Retry-After. Total wait is bounded by the per-retry cap.
pub(crate) const MAX_THROTTLE_RETRIES: u32 = 4;

pub fn field_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// GET a paged collection, following @odata.nextLink.
pub async fn graph_paged(url: &str, token: &str) -> Result<Vec<Value>, String> {
    let client = http_client();
    let mut out = Vec::new();
    let mut next = Some(url.to_string());
    while let Some(current) = next {
        let resp = send_with_backoff(client.get(&current).bearer_auth(token)).await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("{current} -> {status} {body}"));
        }
        let body: Value = resp.json().await.map_err(|e| format!("bad json: {e}"))?;
        if let Some(values) = body.get("value").and_then(|v| v.as_array()) {
            out.extend(values.iter().cloned());
        }
        next = body
            .get("@odata.nextLink")
            .and_then(|v| v.as_str())
            .map(str::to_string);
    }
    Ok(out)
}

/// Single-item Graph GET as JSON.
pub async fn graph_request_item(url: &str, token: &str) -> Result<Value, String> {
    let resp = send_with_backoff(http_client().get(url).bearer_auth(token)).await?;
    if !resp.status().is_success() {
        return Err(format!("{url} -> {}", resp.status()));
    }
    resp.json().await.map_err(|e| format!("bad json: {e}"))
}

/// The OneDrive-for-Business content hash of a Graph item
/// (`file.hashes.quickXorHash`, base64). Personal accounts use SHA-256 —
/// the caller treats a missing hash as "verify skipped".
pub fn remote_hash(item: &Value) -> Option<&str> {
    item.pointer("/file/hashes/quickXorHash")
        .and_then(|v| v.as_str())
        .filter(|h| !h.is_empty())
}

/// How to address a drive: own (/me/drive), another user's
/// (/drives/{id}), or a drive found via a personal-site URL
/// (/users/{upn}/drive). All expose the same id-based endpoints.
#[derive(Clone)]
pub enum DriveRef {
    Me,
    Drive(String),
    User(String),
}

impl DriveRef {
    /// Root of the drive; every endpoint hangs off this.
    pub fn base(&self) -> String {
        let graph = graph_base();
        match self {
            DriveRef::Me => format!("{graph}/me/drive"),
            DriveRef::Drive(d) => format!("{graph}/drives/{d}"),
            DriveRef::User(u) => format!("{graph}/users/{u}/drive"),
        }
    }

    pub fn tag(&self) -> String {
        match self {
            DriveRef::Me => "me".to_string(),
            DriveRef::Drive(d) => format!("drives:{d}"),
            DriveRef::User(u) => format!("users:{u}"),
        }
    }

    pub fn from_tag(tag: &str) -> Option<DriveRef> {
        if tag == "me" {
            return Some(DriveRef::Me);
        }
        tag.strip_prefix("drives:")
            .map(|d| DriveRef::Drive(d.to_string()))
            .or_else(|| {
                tag.strip_prefix("users:")
                    .map(|u| DriveRef::User(u.to_string()))
            })
    }

    pub fn item_url(&self, item_id: &str) -> String {
        format!("{}/items/{item_id}", self.base())
    }

    pub fn children_url(&self, item_id: &str) -> String {
        format!("{}/items/{item_id}/children", self.base())
    }

    pub fn content_url(&self, item_id: &str) -> String {
        format!("{}/items/{item_id}/content", self.base())
    }

    pub fn create_upload_session_url(&self, item_id: &str) -> String {
        format!("{}/items/{item_id}/createUploadSession", self.base())
    }

    pub fn children_post_url(&self, parent_id: &str) -> String {
        format!("{}/items/{parent_id}/children", self.base())
    }
}

pub fn join_rel(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}

/// Stream a drive item to disk. Returns Ok(true) when content was
/// written, Ok(false) when the local copy already matches (skip).
///
/// No total request timeout: a multi-GB file must be allowed to take
/// minutes. Instead a per-chunk idle guard (60 s without data) fails a
/// stalled transfer, and throttling (429/503) honors `Retry-After` once.
pub async fn download_to_file(
    url: &str,
    token: &str,
    dest: &Path,
    expected_size: u64,
    running: &AtomicBool,
    force: bool,
    expected_hash: Option<&str>,
) -> Result<(bool, String), String> {
    if !force && expected_size > 0 {
        if let Ok(meta) = tokio::fs::metadata(dest).await {
            if meta.len() == expected_size {
                // Same size as the remote item — but only trust it as
                // "already downloaded" when the content hash matches
                // too (the hash cache makes this free). A same-size
                // mismatch falls through to a real download.
                let hash = crate::hash::local_hash(dest)?;
                let verified = match expected_hash {
                    Some(expected) => expected == hash.as_str(),
                    None => true,
                };
                if verified {
                    return Ok((false, hash));
                }
            }
        }
    }
    // Disable the client's total timeout for this request; liveness is
    // enforced per chunk below.
    let resp = send_with_backoff(
        http_client()
            .get(url)
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(u64::MAX / 2)),
    )
    .await?;
    if !resp.status().is_success() {
        return Err(format!("download {url} -> {}", resp.status()));
    }
    // ATOMIC download (req. safety-3): stream into a sibling temp file
    // and only touch the target after the content is verified. A cancel
    // or crash mid-download can therefore never leave a partial copy in
    // the sync folder (it would later masquerade as a user edit and be
    // "preserved" as a bogus backup).
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let file_name = dest
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let temp = dest.with_file_name(format!(
        "{file_name}.download-{}-{}.part",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = async {
        let mut file = tokio::fs::File::create(&temp)
            .await
            .map_err(|e| format!("create {temp:?} failed: {e}"))?;
        let mut resp = resp;
        let idle = std::time::Duration::from_secs(60);
        loop {
            let chunk = match tokio::time::timeout(idle, resp.chunk()).await {
                Ok(chunk) => chunk.map_err(|e| format!("read failed: {e}"))?,
                Err(_) => {
                    return Err(format!("download stalled: no data for 60s ({dest:?})"));
                }
            };
            let Some(chunk) = chunk else {
                break; // EOF — complete
            };
            if !running.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_string());
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("write failed: {e}"))?;
        }
        file.flush()
            .await
            .map_err(|e| format!("flush failed: {e}"))?;
        drop(file);
        // Verify BEFORE the target is touched: a mismatched download is
        // deleted with the temp — the old local copy (if any) survives.
        let hash = crate::hash::local_hash(&temp)?;
        if let Some(expected) = expected_hash {
            if expected != hash.as_str() {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(format!(
                    "download verification failed for {}: local {hash} != remote {expected}",
                    dest.display()
                ));
            }
        }
        tokio::fs::rename(&temp, dest)
            .await
            .map_err(|e| format!("rename {temp:?} -> {dest:?} failed: {e}"))?;
        Ok(hash)
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    let hash = result?;
    Ok((true, hash))
}
