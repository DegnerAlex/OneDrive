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

//! Graph delta endpoints — the dedicated remote-change monitoring API
//! (req. remote-1..3). A stored `@odata.deltaLink` per root turns every
//! pass after the first into a cheap "what changed since last time"
//! listing; expired links (HTTP 410) and any transient failure make the
//! caller fall back to a full walk.

use crate::components::graph::{
    DriveRef, field_str, graph_request_item, http_client, send_with_backoff,
};
use crate::shared_list::percent_decode;
use serde_json::Value;

/// How many delta pages are tolerated before giving up (safety bound).
const MAX_PAGES: usize = 500;

pub enum DeltaError {
    /// HTTP 410 — the stored deltaLink expired; the caller must clear it
    /// and do a full walk.
    Gone,
    /// Anything else (network, auth, malformed response).
    Other(String),
}

/// Start URL for a fresh (link-less) delta enumeration.
pub fn delta_start_url(drive_ref: &DriveRef, root_item_id: Option<&str>) -> String {
    match drive_ref {
        DriveRef::Me => format!("{}/me/drive/root/delta", crate::graph::graph_base()),
        _ => {
            let base = drive_ref.base();
            match root_item_id {
                Some(id) => format!("{base}/items/{id}/delta"),
                None => format!("{base}/root/delta"),
            }
        }
    }
}

/// Fetch a full delta listing: follows `@odata.nextLink` pages and
/// returns (items, deltaLink). `link` is the stored deltaLink from the
/// previous run (None = initial listing).
pub async fn fetch_delta(
    token: &str,
    link: Option<&str>,
    start_url: &str,
) -> Result<(Vec<Value>, String), DeltaError> {
    let client = http_client();
    let mut url = link
        .map(str::to_string)
        .unwrap_or_else(|| start_url.to_string());
    let mut items = Vec::new();
    let mut delta_link: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let resp = send_with_backoff(client.get(&url).bearer_auth(token))
            .await
            .map_err(|e| DeltaError::Other(format!("delta request failed: {e}")))?;
        if resp.status() == reqwest::StatusCode::GONE {
            return Err(DeltaError::Gone);
        }
        if !resp.status().is_success() {
            return Err(DeltaError::Other(format!("delta -> {}", resp.status())));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| DeltaError::Other(format!("delta bad json: {e}")))?;
        if let Some(values) = body.get("value").and_then(|v| v.as_array()) {
            items.extend(values.iter().cloned());
        }
        if let Some(next) = body.get("@odata.nextLink").and_then(|v| v.as_str()) {
            url = next.to_string();
            continue;
        }
        delta_link = body
            .get("@odata.deltaLink")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        break;
    }
    let delta_link = delta_link
        .ok_or_else(|| DeltaError::Other("delta listing never produced a deltaLink".to_string()))?;
    Ok((items, delta_link))
}

/// The absolute drive path of a root item — delta children carry
/// `parentReference.path` in the same format, so this prefix is what we
/// strip to recover paths relative to the synced root.
///
/// `/me/drive` is special-cased (`/drive/root:`); for everything else
/// the root item's own metadata is consulted.
pub async fn root_path_prefix(
    token: &str,
    drive_ref: &DriveRef,
    root_item_id: Option<&str>,
) -> Result<String, String> {
    if matches!(drive_ref, DriveRef::Me) {
        return Ok("/drive/root:".to_string());
    }
    let id = root_item_id.ok_or("delta root has no item id")?;
    let meta = graph_request_item(&drive_ref.item_url(id), token).await?;
    let parent_path = meta
        .get("parentReference")
        .and_then(|p| p.get("path"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = field_str(&meta, "name").unwrap_or("");
    let raw = if name == "root" && parent_path.ends_with("root:") {
        parent_path.to_string()
    } else {
        format!("{parent_path}/{name}")
    };
    // Paths arrive URL-encoded ("My%20Folder"); local names are plain.
    Ok(percent_decode(&raw))
}

/// Recover the path of a delta item relative to the synced root:
/// strip the root prefix from `parentReference.path` (percent-decoded),
/// append the item name. `Err` when the prefix does not match — the
/// caller falls back to a full walk rather than guessing.
pub fn rel_path_from_delta_item(item: &Value, root_prefix: &str) -> Result<String, String> {
    let parent_path = item
        .get("parentReference")
        .and_then(|p| p.get("path"))
        .and_then(|v| v.as_str())
        .ok_or("delta item has no parentReference.path")?;
    let decoded = percent_decode(parent_path);
    let sub = decoded
        .strip_prefix(root_prefix)
        .ok_or_else(|| format!("delta path {decoded:?} is outside root {root_prefix:?}"))?;
    let sub = sub.trim_start_matches('/');
    let name = field_str(item, "name").unwrap_or("unnamed");
    Ok(crate::graph::join_rel(sub, name))
}
