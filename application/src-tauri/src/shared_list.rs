//! Merged "Shared with me" list (sharedWithMe + insights) with a TTL cache.

use crate::graph::{graph_paged, now_ms, GRAPH_BASE};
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
#[derive(Default)]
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

    pub async fn set(&self, list: CachedSharedList) {
        *self.0.lock().await = Some(list);
    }
}

fn percent_decode(input: &str) -> String {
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
        after[idx + marker.len()..].trim_end_matches('/').to_string(),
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

fn try_push(
    item: Value,
    items: &mut Vec<Value>,
    keys: &mut std::collections::HashSet<String>,
) {
    let key = dedupe_key(&item);
    if !keys.contains(&key) {
        keys.insert(key);
        items.push(item);
    }
}

/// Build the merged list. Uses the shared TTL cache when fresh; rebuilds
/// and refreshes the cache otherwise.
pub async fn build_shared_list(
    token: &str,
    cache: &SharedListCache,
) -> Result<Vec<Value>, String> {
    if let Some(cached) = cache.get_fresh().await {
        return Ok(cached.items);
    }

    let mut items: Vec<Value> = Vec::new();
    let mut keys: std::collections::HashSet<String> = std::collections::HashSet::new();

    info!("shared list: fetching direct grants…");
    // Direct sharing grants.
    let direct_url = format!(
        "{GRAPH_BASE}/me/drive/sharedWithMe?$select=id,name,size,lastModifiedDateTime,folder,file,webUrl,remoteItem,eTag"
    );
    for item in graph_paged(&direct_url, token).await? {
        try_push(item, &mut items, &mut keys);
    }
    info!("shared list: direct grants done ({} so far)", items.len());

    info!("shared list: fetching insights…");
    // Teams/SharePoint insights.
    let insights_url = format!("{GRAPH_BASE}/me/insights/shared?$top=50");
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
                    item["remotePath"] =
                        serde_json::json!({ "user": user, "path": path });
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

    cache.set(CachedSharedList {
        items: items.clone(),
        fetched_at_ms: now_ms(),
    })
    .await;
    Ok(items)
}
