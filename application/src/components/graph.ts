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

/*
 * Copyright 2026 Alex Degner <alex@ergofox.me>
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

import { invoke } from "@tauri-apps/api/core";
import { debug, warn } from "@tauri-apps/plugin-log";


const GRAPH_BASE = "https://graph.microsoft.com/v1.0";

export interface RemoteItem {
  id: string;
  name: string;
  size?: number;
  webUrl?: string;
  parentReference?: { driveId: string };
  folder?: { childCount?: number };
  file?: Record<string, unknown>;
}

export interface DriveItem {
  id?: string;
  name: string;
  size?: number;
  lastModifiedDateTime?: string;
  webUrl?: string;
  parentReference?: { driveId: string; id?: string; path?: string };
  /** Our own navigation ref for items reachable via /users/{upn}/drive. */
  remotePath?: RemotePathRef;
  /** Present when permissions were expanded (sharedByMe scan). */
  permissions?: unknown[];
  "@microsoft.graph.downloadUrl"?: string;
  folder?: { childCount?: number };
  file?: Record<string, unknown>;
  /** Present when the item lives on another drive (shared with me). */
  remoteItem?: RemoteItem;
}

interface DriveItemsPage {
  value: DriveItem[];
  "@odata.nextLink"?: string;
}

/**
 * A breadcrumb entry. Own-drive folders are addressed by path; shared
 * folders are anchored to their remote drive id + item id, or — for
 * insight entries without drive ids — to a parsed personal-site path.
 */
export type Crumb =
  | { kind: "root"; name: string }
  | { kind: "local"; name: string; path: string[] }
  // A shared folder addressed by its own item id. Deeper folders get
  // their own crumb (their id comes from the parent's children listing) —
  // Graph does not support path syntax below an item id.
  | { kind: "shared"; name: string; driveId: string; itemId: string }
  | { kind: "remote-path"; name: string; user: string; path: string };

export interface RemotePathRef {
  /** UPN of the owner, e.g. "johannes_ergofox_me" from a personal site URL. */
  user: string;
  /** Path below the owner's drive root. */
  path: string;
}

export const ROOT_CRUMB: Crumb = { kind: "root", name: "OneDrive" };

/** Graph resource whose /children lists the folder the crumb points at. */
export function crumbChildrenResource(crumb: Crumb): string {
  switch (crumb.kind) {
    case "root":
      return `${GRAPH_BASE}/me/drive/root/children`;
    case "local":
      // /me/drive/root:/a/b:/children
      return `${GRAPH_BASE}/me/drive/root:/${crumb.path.join("/")}:` +
        "/children";
    case "shared":
      return `${GRAPH_BASE}/drives/${crumb.driveId}/items/${crumb.itemId}/children`;
    case "remote-path": {
      const base = `${GRAPH_BASE}/users/${crumb.user}/drive`;
      return crumb.path
        ? `${base}/root:/${crumb.path}:/children`
        : `${base}/root/children`;
    }
  }
}

export function isFolder(item: DriveItem): boolean {
  return Boolean(item.folder ?? item.remoteItem?.folder ?? item.remotePath);
}

/** Stable identifier of an item across listings and views (used for
 * row keys and for the user's "exclude from sync" selections). */
export function itemKey(item: DriveItem): string {
  return item.remoteItem?.id ?? item.id ?? `name:${item.name}`;
}

/**
 * Parse a OneDrive-for-Business personal site URL into a remote path ref:
 * https://{tenant}-my.sharepoint.com/personal/{upn}/Documents/{path}
 */
export function parsePersonalWebUrl(url: string): RemotePathRef | null {
  try {
    const decoded = decodeURIComponent(url);
    const match = decoded.match(/\/personal\/([^/]+)\/Documents\/?(.*)$/);
    if (!match) return null;
    return { user: match[1], path: match[2].replace(/\/+$/, "") };
  } catch {
    return null;
  }
}

/** Best webUrl for opening an item, also for remote (shared) entries. */
export function itemWebUrl(item: DriveItem): string | undefined {
  return item.webUrl ?? item.remoteItem?.webUrl;
}

/** Authenticated Graph request with automatic token acquisition. */
/** Minimal signed-in identity (the backend auth state provides it). */
export interface AuthUser {
  accountId: string;
  name: string;
  username: string;
}

/** A fresh access token for the webview's own Graph calls, served by
 * the backend auth state (refreshed there, never stored here). */
async function graphAccessToken(): Promise<string> {
  return invoke<string>("auth_access_token");
}

async function graphRequest<T>(url: string): Promise<T> {
  const token = await graphAccessToken();
  // A stalled connection must not hold the file list on "Loading…"
  // forever — abort after 30 s and surface an error instead.
  const response = await fetch(url, {
    headers: { Authorization: `Bearer ${token}` },
    signal: AbortSignal.timeout(30_000),
  });
  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw new Error(`Graph request failed: ${response.status} ${body}`);
  }
  return response.json() as Promise<T>;
}

/** GET a paginated children collection, following @odata.nextLink. */
async function listAll(
  firstUrl: string,
): Promise<DriveItem[]> {
  const items: DriveItem[] = [];
  let url: string | undefined = firstUrl;
  while (url) {
    const page: DriveItemsPage = await graphRequest<DriveItemsPage>(url);
    items.push(...page.value);
    url = page["@odata.nextLink"];
  }
  return items;
}

const SELECT = "$select=id,name,size,lastModifiedDateTime,folder,file,webUrl,remoteItem";

/**
 * List the children of the folder the last crumb points at.
 * At the drive root, items shared with me (sharedWithMe) that do not
 * physically appear in the root are merged into the result.
 */
export async function listSharedWithMe(): Promise<DriveItem[]> {
  // v1.0 first; the beta endpoint is the fallback for accounts where
  // sharedWithMe is not GA yet.
  const attempts = [
    `${GRAPH_BASE}/me/drive/sharedWithMe?${SELECT}`,
    // Some business tenants reject $select with remoteItem — try bare calls.
    `${GRAPH_BASE}/me/drive/sharedWithMe`,
    "https://graph.microsoft.com/beta/me/drive/sharedWithMe",
  ];
  let lastError: unknown;
  for (const url of attempts) {
    try {
      const shared = await listAll(url);
      // DEBUG: inspect what Graph actually returns for shared items
      void debug(
        `[onedrive] sharedWithMe (${url}): ` +
          JSON.stringify(
            shared.map((i) => ({
              name: i.name,
              id: i.id,
              remoteItem: i.remoteItem,
              folder: i.folder,
              file: i.file ? "file" : undefined,
            })),
          ),
      );
      return shared;
    } catch (error) {
      lastError = error;
      void warn(`[onedrive] sharedWithMe attempt failed (${url}): ${error}`);
    }
  }
  throw lastError;
}

/**
 * List the children of the folder the last crumb points at.
 * At the drive root, items shared with me (sharedWithMe) that do not
 * physically appear in the root are merged into the result.
 * Returns a user-facing warning when shared items could not be listed.
 */
export async function listChildren(
  crumbs: Crumb[],
): Promise<{
  items: DriveItem[];
  sharedWarning: string;
  counts: SourceCounts;
}> {
  const current = crumbs[crumbs.length - 1];
  void debug(
    `[onedrive] listing children of ${JSON.stringify(current)} -> ` +
      crumbChildrenResource(current),
  );
  let items = await listAll(`${crumbChildrenResource(current)}?${SELECT}`);
  if (current.kind === "root") {
    // DEBUG: root listing, to check for mirrored shared entries
    void debug(
      "[onedrive] root children: " +
        JSON.stringify(
          items.map((i) => ({
            name: i.name,
            remoteItem: i.remoteItem
              ? {
                  id: i.remoteItem.id,
                  driveId: i.remoteItem.parentReference?.driveId,
                  folder: i.remoteItem.folder,
                }
              : undefined,
            folder: i.folder,
          })),
        ),
    );
  }

  const warnings: string[] = [];
  const counts: SourceCounts = { root: items.length, direct: 0, insights: 0 };
  if (current.kind === "root") {
    // Direct sharing grants (sharedWithMe).
    try {
      const direct = await listSharedWithMe();
      counts.direct = direct.length;
      mergeUnique(items, direct);
    } catch (error) {
      void warn(`[onedrive] sharedWithMe failed: ${error}`);
      warnings.push(
        "Could not list shared items: " +
          (error instanceof Error ? error.message : String(error)),
      );
    }
    // Files shared in Teams/SharePoint (Office Graph insights).
    try {
      const insightItems = await listSharedInsights();
      counts.insights = insightItems.length;
      void debug(`[onedrive] insights constructed items: ${insightItems.length}`);
      mergeUnique(items, insightItems);
    } catch (error) {
      void warn(`[onedrive] insights failed: ${error}`);
      warnings.push(
        "Could not list shared insights: " +
          (error instanceof Error ? error.message : String(error)),
      );
    }
  }

  sortItems(items);
  if (current.kind === "root") {
    // DEBUG: final merged list — verify shared entries reach the UI
    void debug(
      `[onedrive] final list: ${items.length} items ` +
        `(root ${counts.root}, direct ${counts.direct}, insights ${counts.insights}); folders: ` +
        items
          .filter(isFolder)
          .map((i) => i.name)
          .slice(0, 50)
          .join(", "),
    );
  }
  return { items, sharedWarning: warnings.join(" "), counts };
}

export interface SourceCounts {
  root: number;
  direct: number;
  insights: number;
}

export interface ListViewResult {
  items: DriveItem[];
  sharedWarning: string;
  counts: SourceCounts;
}

export type SourceView = "my-files" | "shared-with-me";
export type SyncDirs = Partial<Record<SourceView, string>>;

// Short-lived cache so switching views feels instant; the Refresh button
// bypasses it (force=true).
const VIEW_CACHE_TTL_MS = 5 * 60 * 1000;
let viewCache: { key: string; at: number; result: ListViewResult } | null =
  null;

interface CachedSharedList {
  items: DriveItem[];
  fetchedAtMs: number;
}

/** Ask the Rust backend to (re)build the shared list in the background. */
export function preloadSharedList(): void {
  void (async () => {
    try {
      const token = await graphAccessToken();
      await invoke("graph_preload_shared_list", { accessToken: token });
      void debug("[onedrive] rust preload triggered");
    } catch (error) {
      void warn(`[onedrive] rust preload trigger failed: ${error}`);
    }
  })();
}

/** Try to serve the shared-with-me view from the Rust cache. The list
 * is returned EVEN WHEN OLDER THAN THE REFRESH TTL: switching views must
 * never wait on a full Graph re-listing — a stale list renders instantly
 * and the cache rebuild happens in the background (preloadSharedList +
 * the "shared-list-updated" forced refresh). `fresh` tells the caller
 * whether a background rebuild is advisable. */
async function sharedListFromRustCache(): Promise<{
  items: DriveItem[];
  fresh: boolean;
} | null> {
  try {
    const cached = await invoke<CachedSharedList | null>("graph_shared_list");
    if (cached && cached.items.length) {
      const ageMs = Date.now() - cached.fetchedAtMs;
      const fresh = ageMs < VIEW_CACHE_TTL_MS;
      void debug(
        `[onedrive] rust cache: ${cached.items.length} items, ` +
          `age ${Math.round(ageMs / 1000)}s (${fresh ? "fresh" : "stale — serving instantly, rebuilding in background"})`,
      );
      return { items: cached.items, fresh };
    }
  } catch (error) {
    void debug(`[onedrive] rust cache unavailable: ${error}`);
  }
  return null;
}

/**
 * List the content of one of the sidebar views.
 * - my-files: the user's own drive root.
 * - shared-with-me: direct grants (sharedWithMe) + Teams/SharePoint
 *   insights, merged and deduplicated.
 */
export async function listView(
  user: AuthUser,
  view: SourceView,
  force = false,
): Promise<ListViewResult> {
  const cacheKey = `${user.accountId || user.username}:${view}`;
  if (
    !force &&
    viewCache &&
    viewCache.key === cacheKey &&
    Date.now() - viewCache.at < VIEW_CACHE_TTL_MS
  ) {
    void debug(
      `[onedrive] view ${view}: cache hit, age ` +
        `${Math.round((Date.now() - viewCache.at) / 1000)}s`,
    );
    return viewCache.result;
  }

  const counts: SourceCounts = { root: 0, direct: 0, insights: 0 };
  const warnings: string[] = [];
  const items: DriveItem[] = [];

  if (view === "my-files") {
    items.push(
      ...(await listAll(`${crumbChildrenResource(ROOT_CRUMB)}?${SELECT}`)),
    );
    counts.root = items.length;
  } else if (view === "shared-with-me") {
    // Fast path: the Rust backend prefetched the list after sign-in.
    // Even a STALE cache is served instantly (never wait on Graph);
    // a background rebuild then refreshes the view via the
    // "shared-list-updated" event.
    const cached = await sharedListFromRustCache();
    if (cached) {
      counts.insights = cached.items.length;
      mergeUnique(items, cached.items);
      if (!cached.fresh) preloadSharedList();
    } else {
      // Slow path (also warms the Rust cache for next time).
      try {
        const direct = await listSharedWithMe();
        counts.direct = direct.length;
        mergeUnique(items, direct);
      } catch (error) {
        void warn(`[onedrive] sharedWithMe failed: ${error}`);
        warnings.push(
          "Could not list shared items: " +
            (error instanceof Error ? error.message : String(error)),
        );
      }
      try {
        const insightItems = await listSharedInsights();
        counts.insights = insightItems.length;
        void debug(`[onedrive] insights constructed items: ${insightItems.length}`);
        mergeUnique(items, insightItems);
      } catch (error) {
        void warn(`[onedrive] insights failed: ${error}`);
        warnings.push(
          "Could not list shared insights: " +
            (error instanceof Error ? error.message : String(error)),
        );
      }
      preloadSharedList();
    }
  }

  sortItems(items);
  const result: ListViewResult = {
    items,
    sharedWarning: warnings.join(" "),
    counts,
  };
  viewCache = { key: cacheKey, at: Date.now(), result };
  void debug(
    `[onedrive] view ${view}: ${items.length} items ` +
      `(root ${counts.root}, direct ${counts.direct}, insights ${counts.insights})`,
  );
  return result;
}

/**
 * Office Graph insights: files shared with the user across Teams and
 * SharePoint (sharedWithMe only covers direct sharing grants).
 */
async function listSharedInsights(): Promise<DriveItem[]> {
  interface SharedInsight {
    resourceReference?: {
      id?: string;
      driveId?: string;
      driveItemId?: string;
      webUrl?: string;
    };
    resourceVisualization?: { title?: string; type?: string };
    lastShared?: { sharedDateTime?: string };
  }
  const insights: SharedInsight[] = [];
  let url: string | undefined = `${GRAPH_BASE}/me/insights/shared?$top=50`;
  while (url) {
    const page: { value: SharedInsight[]; "@odata.nextLink"?: string } =
      await graphRequest(url);
    insights.push(...page.value);
    url = page["@odata.nextLink"];
  }
  // DEBUG: summary only — dumping the full list (MBs of JSON) stalls the log pipeline
  const byType: Record<string, number> = {};
  for (const i of insights) {
    const t = i.resourceVisualization?.type ?? "Unknown";
    byType[t] = (byType[t] ?? 0) + 1;
  }
  void debug(
    `[onedrive] insights: ${insights.length} entries, by type: ` +
      JSON.stringify(byType),
  );

  // Build items from insight metadata alone — no per-item fetches.
  // Display: title + last-shared date; navigation: composite id for
  // drive-backed entries, parsed personal-site path for folder stubs,
  // webUrl for the rest. Sizes are unknown ("—") until items are opened.
  const items: DriveItem[] = [];
  for (const insight of insights) {
    const ref = insight.resourceReference;
    const title = insight.resourceVisualization?.title ?? "Shared file";
    const type = insight.resourceVisualization?.type;
    const composite = ref?.id?.match(/^drives\/([^/]+)\/items\/([^/]+)$/);
    const lastShared = insight.lastShared?.sharedDateTime;
    if (composite) {
      items.push({
        name: title,
        webUrl: ref?.webUrl,
        lastModifiedDateTime: lastShared,
        remoteItem: {
          id: composite[2],
          name: title,
          parentReference: { driveId: composite[1] },
          folder: type === "Folder" ? {} : undefined,
          file: type === "Folder" ? undefined : {},
        },
      });
    } else if (ref?.webUrl) {
      if (type === "Folder") {
        const parsed = parsePersonalWebUrl(ref.webUrl);
        items.push(
          parsed
            ? { name: title, remotePath: parsed, lastModifiedDateTime: lastShared }
            : { name: title, webUrl: ref.webUrl, lastModifiedDateTime: lastShared },
        );
      } else {
        items.push({ name: title, webUrl: ref.webUrl, lastModifiedDateTime: lastShared });
      }
    }
  }
  return items;
}

function mergeUnique(items: DriveItem[], extra: DriveItem[]): void {
  const known = new Set(
    items.map((i) => i.remoteItem?.id ?? i.id ?? `name:${i.name}`),
  );
  for (const entry of extra) {
    const key = entry.remoteItem?.id ?? entry.id ?? `name:${entry.name}`;
    if (key && !known.has(key)) {
      items.push(entry);
      known.add(key);
    }
  }
}

/** Folders first (shared folders count as folders), then by name. */
function sortItems(items: DriveItem[]): void {
  items.sort((a, b) => {
    const fa = isFolder(a) ? 0 : 1;
    const fb = isFolder(b) ? 0 : 1;
    if (fa !== fb) return fa - fb;
    return (a.name ?? "").localeCompare(b.name ?? "", undefined, {
      sensitivity: "base",
    });
  });
}

/** Crumb for navigating one level deeper into `item` inside `parent`. */
export function enterCrumb(parent: Crumb, item: DriveItem): Crumb {
  if (item.remoteItem) {
    return {
      kind: "shared",
      name: item.name,
      driveId: item.remoteItem.parentReference?.driveId ?? "",
      itemId: item.remoteItem.id,
    };
  }
  if (item.remotePath) {
    return {
      kind: "remote-path",
      name: item.name,
      user: item.remotePath.user,
      path: item.remotePath.path,
    };
  }
  switch (parent.kind) {
    case "root":
      return { kind: "local", name: item.name, path: [item.name] };
    case "local":
      return {
        kind: "local",
        name: item.name,
        path: [...parent.path, item.name],
      };
    case "shared":
      // Items listed inside a remote drive carry plain ids of that drive.
      return {
        kind: "shared",
        name: item.name,
        driveId: item.parentReference?.driveId ?? parent.driveId,
        itemId: item.id ?? "",
      };
    case "remote-path":
      return {
        kind: "remote-path",
        name: item.name,
        user: parent.user,
        path: parent.path ? `${parent.path}/${item.name}` : item.name,
      };
  }
}

/** Effective size, falling back to the remote facet for shared entries. */
export function itemSize(item: DriveItem): number {
  return item.size ?? item.remoteItem?.size ?? 0;
}

/** Full-drive search (my files). Returns items across all folders; each
 * result carries parentReference.path for navigation. */
export async function searchDrive(
  query: string,
): Promise<DriveItem[]> {
  const escaped = query.replace(/'/g, "''");
  return listAll(
    `${GRAPH_BASE}/me/drive/root/search(q='${encodeURIComponent(escaped)}')?$select=id,name,size,lastModifiedDateTime,folder,file,webUrl,parentReference`,
  );
}

/** Human-readable file size. */
export function formatSize(bytes: number): string {
  if (!bytes) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.min(
    Math.floor(Math.log(bytes) / Math.log(1024)),
    units.length - 1,
  );
  const value = bytes / 1024 ** i;
  return `${value >= 10 || i === 0 ? Math.round(value) : value.toFixed(1)} ${units[i]}`;
}