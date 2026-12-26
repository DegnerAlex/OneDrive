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

//! Merged "Shared with me" list (sharedWithMe + insights) with a TTL cache.

use crate::graph::{graph_paged, now_ms};
use log::info;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;

pub const CACHE_TTL_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedSharedList {
    pub items: Vec<Value>,
    pub fetched_at_ms: i64,
}

/// TTL cache shared by the preload command and the sync engine.
#[derive(Clone, Default)]
pub struct SharedListCache(pub Arc<Mutex<Option<CachedSharedList>>>);

impl SharedListCache {
    pub async fn get_fresh(&self) -> Option<CachedSharedList> {
        let guard = self.0.lock().await;
        let list = guard.as_ref()?;
        if now_ms() - list.fetched_at_ms < CACHE_TTL_MS {
            Some(list.clone())
        } else {
            None
        }
    }

    /// The cached list regardless of age — stale-while-revalidate basis.
    async fn get_any(&self) -> Option<CachedSharedList> {
        self.0.lock().await.clone()
    }

    pub async fn set(&self, list: CachedSharedList) {
        *self.0.lock().await = Some(list);
    }
}

/// Guards against several background refreshes racing (one in flight at
/// a time; failures just release the flag and the next pass retries).
static REFRESH_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True while a background shared-list refresh is running (test hook).
#[cfg(test)]
pub fn shared_list_refreshing() -> bool {
    REFRESH_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse a OneDrive-for-Business personal site URL into (upn, path).
pub fn personal_path_from_url(url: &str) -> Option<(String, String)> {
    let decoded = percent_decode(url);
    let rest = decoded.split("/personal/").nth(1)?;
    let mut parts = rest.splitn(2, '/');
    let user = parts.next()?.to_string();
    let after = parts.next()?;
    let marker = "/Documents/";
    let idx = after.find(marker)?;
    Some((
        user,
        after[idx + marker.len()..]
            .trim_end_matches('/')
            .to_string(),
    ))
}

pub fn dedupe_key(item: &Value) -> String {
    let remote = item
        .get("remoteItem")
        .and_then(|r| r.get("id"))
        .and_then(|v| v.as_str());
    let id = item.get("id").and_then(|v| v.as_str());
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    match (remote, id) {
        (Some(r), _) => r.to_string(),
        (_, Some(i)) => i.to_string(),
        _ => format!("name:{name}"),
    }
}

pub fn is_folder(item: &Value) -> bool {
    if item.get("folder").is_some() || item.get("remotePath").is_some() {
        return true;
    }
    item.get("remoteItem")
        .map(|r| r.get("folder").is_some())
        .unwrap_or(false)
}

fn name_of(item: &Value) -> String {
    item.get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase()
}

fn try_push(item: Value, items: &mut Vec<Value>, keys: &mut std::collections::HashSet<String>) {
    let key = dedupe_key(&item);
    if !keys.contains(&key) {
        keys.insert(key);
        items.push(item);
    }
}

/// Build the merged list. Uses the shared TTL cache when fresh. When the
/// cache is merely STALE, returns it immediately and refreshes it in the
/// BACKGROUND (stale-while-revalidate): a sync pass must never block ~30s
/// on the insights/sharedWithMe listing — that would stall the reaction
/// to local file changes. Only a completely cold cache builds inline.
pub async fn build_shared_list(token: &str, cache: &SharedListCache) -> Result<Vec<Value>, String> {
    if let Some(cached) = cache.get_fresh().await {
        return Ok(cached.items);
    }

    if let Some(stale) = cache.get_any().await {
        if !REFRESH_IN_FLIGHT.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let token = token.to_string();
            let cache = cache.clone();
            tokio::spawn(async move {
                match fetch_shared_list_uncached(&token).await {
                    Ok(items) => {
                        cache
                            .set(CachedSharedList {
                                items: items.clone(),
                                fetched_at_ms: now_ms(),
                            })
                            .await;
                        info!(
                            "shared list: background refresh done ({} entries)",
                            items.len()
                        );
                    }
                    Err(e) => {
                        log::warn!("shared list: background refresh failed: {e}");
                    }
                }
                REFRESH_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Relaxed);
            });
        }
        return Ok(stale.items);
    }

    // Cold cache (first run): nothing to serve yet — build inline.
    let items = fetch_shared_list_uncached(token).await?;
    cache
        .set(CachedSharedList {
            items: items.clone(),
            fetched_at_ms: now_ms(),
        })
        .await;
    Ok(items)
}

/// Fetch sharedWithMe + insights and merge/dedupe/sort. No cache logic.
async fn fetch_shared_list_uncached(token: &str) -> Result<Vec<Value>, String> {
    let mut items: Vec<Value> = Vec::new();
    let mut keys: std::collections::HashSet<String> = std::collections::HashSet::new();

    info!("shared list: fetching direct grants…");
    // Direct sharing grants.
    let direct_url = format!(
        "{}/me/drive/sharedWithMe?$select=id,name,size,lastModifiedDateTime,folder,file,webUrl,remoteItem,eTag",
        crate::graph::graph_base()
    );
    for item in graph_paged(&direct_url, token).await? {
        try_push(item, &mut items, &mut keys);
    }
    info!("shared list: direct grants done ({} so far)", items.len());

    info!("shared list: fetching insights…");
    // Teams/SharePoint insights.
    let insights_url = format!("{}/me/insights/shared?$top=50", crate::graph::graph_base());
    for insight in graph_paged(&insights_url, token).await? {
        let r = insight.get("resourceReference");
        let viz = insight.get("resourceVisualization");
        let title = viz
            .and_then(|v| v.get("title"))
            .and_then(|t| t.as_str())
            .unwrap_or("Shared file");
        let kind = viz
            .and_then(|v| v.get("type"))
            .and_then(|t| t.as_str())
            .unwrap_or("");
        let last = insight
            .pointer("/lastShared/sharedDateTime")
            .and_then(|v| v.as_str());
        let web_url = r.and_then(|v| v.get("webUrl")).and_then(|v| v.as_str());
        let composite = r
            .and_then(|v| v.get("id"))
            .and_then(|v| v.as_str())
            .and_then(|id| {
                id.strip_prefix("drives/").and_then(|rest| {
                    let (drive, item) = rest.split_once("/items/")?;
                    Some((drive.to_string(), item.to_string()))
                })
            });

        if let Some((drive_id, item_id)) = composite {
            let mut remote = serde_json::json!({
                "id": item_id,
                "name": title,
                "parentReference": { "driveId": drive_id },
            });
            if kind == "Folder" {
                remote["folder"] = serde_json::json!({});
            } else {
                remote["file"] = serde_json::json!({});
            }
            let mut item = serde_json::json!({ "name": title, "remoteItem": remote });
            if let Some(w) = web_url {
                item["webUrl"] = serde_json::json!(w);
            }
            if let Some(dt) = last {
                item["lastModifiedDateTime"] = serde_json::json!(dt);
            }
            try_push(item, &mut items, &mut keys);
        } else if let Some(w) = web_url {
            let mut item = serde_json::json!({ "name": title, "webUrl": w });
            if let Some(dt) = last {
                item["lastModifiedDateTime"] = serde_json::json!(dt);
            }
            if kind == "Folder" {
                if let Some((user, path)) = personal_path_from_url(w) {
                    item["remotePath"] = serde_json::json!({ "user": user, "path": path });
                }
            }
            try_push(item, &mut items, &mut keys);
        }
    }

    info!("shared list: insights done ({} total)", items.len());
    items.sort_by(|a, b| {
        is_folder(a)
            .cmp(&is_folder(b))
            .then_with(|| name_of(a).cmp(&name_of(b)))
    });

    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::set_graph_base_for_test;
    use std::sync::Arc;

    /// A stale cache is served IMMEDIATELY (no Graph round-trip), and the
    /// background refresh runs without blocking the caller.
    #[tokio::test]
    async fn stale_shared_list_is_served_without_blocking() {
        let _guard = set_graph_base_for_test("http://127.0.0.1:1");
        let cache = SharedListCache(Arc::new(Mutex::new(Some(CachedSharedList {
            items: vec![serde_json::json!({ "name": "stale entry" })],
            fetched_at_ms: now_ms() - 10 * CACHE_TTL_MS, // long expired
        }))));

        let items = build_shared_list("token", &cache).await.unwrap();
        assert_eq!(items.len(), 1, "the stale list is returned right away");
        assert_eq!(items[0]["name"], "stale entry");

        // The spawned background refresh fails fast against the dead
        // Graph base and releases the flag.
        for _ in 0..250 {
            if !shared_list_refreshing() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !shared_list_refreshing(),
            "the background refresh released its flag"
        );
    }

    /// A cold cache (nothing cached yet) builds inline; against a dead
    /// Graph base that surfaces as an error rather than hanging.
    #[tokio::test]
    async fn cold_cache_builds_inline_and_fails_without_graph() {
        let _guard = set_graph_base_for_test("http://127.0.0.1:1");
        let cache = SharedListCache(Arc::new(Mutex::new(None)));
        assert!(build_shared_list("token", &cache).await.is_err());
        assert!(!shared_list_refreshing());
    }
}
