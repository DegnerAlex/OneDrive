//! Shared Graph helpers: HTTP client, DriveRef addressing, paging,
//! file streaming.

use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use tokio::io::AsyncWriteExt;

pub const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";
pub const CANCELLED: &str = "__cancelled__";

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
        let resp = client
            .get(&current)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;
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
    let resp = http_client()
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("{url} -> {}", resp.status()));
    }
    resp.json().await.map_err(|e| format!("bad json: {e}"))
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
        match self {
            DriveRef::Me => format!("{GRAPH_BASE}/me/drive"),
            DriveRef::Drive(d) => format!("{GRAPH_BASE}/drives/{d}"),
            DriveRef::User(u) => format!("{GRAPH_BASE}/users/{u}/drive"),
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

    pub fn root_url(&self) -> String {
        format!("{}/root", self.base())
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
pub async fn download_to_file(
    url: &str,
    token: &str,
    dest: &Path,
    expected_size: u64,
    running: &AtomicBool,
    force: bool,
) -> Result<bool, String> {
    if !force && expected_size > 0 {
        if let Ok(meta) = tokio::fs::metadata(dest).await {
            if meta.len() == expected_size {
                return Ok(false); // already downloaded
            }
        }
    }
    let resp = http_client()
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download {url} -> {}", resp.status()));
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("create {dest:?} failed: {e}"))?;
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("read failed: {e}"))? {
        if !running.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("write failed: {e}"))?;
    }
    file.flush().await.map_err(|e| format!("flush failed: {e}"))?;
    Ok(true)
}
