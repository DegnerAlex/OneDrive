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

import { Component, type JSX } from "preact";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { debug, warn } from "@tauri-apps/plugin-log";
import {
  save as saveFileDialog,
} from "@tauri-apps/plugin-dialog";
import {
  enterCrumb,
  isFolder,
  itemKey,
  itemWebUrl,
  listChildren,
  listView,
  searchDrive,
  ROOT_CRUMB,
  type AuthUser,
  type Crumb,
  type DriveItem,
  type SourceCounts,
  type SourceView,
} from "../components/graph";
import { getSetting, setSetting } from "./storage";
import { FaCloud, FaFolder, FaShareAlt, FaSync } from "react-icons/fa";
import { Breadcrumb, Button, Form, Icon, Notification } from "react-bulma-components";
import {
  FileTable,
  type SortDir,
  type SortKey,
} from "./FileTable";

// Open the app with ?debug=1 to see per-source item counts.
const DEBUG_MODE = window.location.search.includes("debug");

// Item keys excluded from the future disk sync (Tauri store key).
const UNCHECKED_SETTING_KEY = "uncheckedSyncIds";

// Local target folder per sidebar view (Tauri store key).
const SYNC_DIR_SETTING_KEY = "syncDirs";

const VIEWS: { key: SourceView; label: string; icon: JSX.Element }[] = [
  { key: "my-files", label: "My files", icon: <FaFolder /> },
  { key: "shared-with-me", label: "Shared with me", icon: <FaShareAlt /> },
];

interface BrowserState {
  view: SourceView; // which sidebar view is active
  crumbs: Crumb[]; // last crumb = current folder (root = view listing)
  items: DriveItem[];
  loading: boolean;
  error: string;
  sharedWarning: string;
  counts: SourceCounts;
  searchInput: string;
  searching: boolean;
  searchResults: DriveItem[] | null; // null = normal listing
  searchLabel: string;
  statusTick: number; // bumped to re-check per-file statuses
  sortBy: SortKey;
  sortDir: SortDir;
  downloading: Record<string, boolean>; // itemKey → save in progress
  uncheckedIds: string[]; // item keys excluded from future disk sync
  localPresence: Record<string, boolean>; // rel path → file on disk?
  tooltip: { text: string; x: number; y: number } | null;
  // Progressive body reveal: number of rows currently rendered (null =
  // everything). Lets the sidebar react on a cheap first frame even for
  // ~900-row lists, whose single-pass table layout freezes the window.
  visibleRows: number | null;
}

export default class OneDriveBrowser extends Component<
  {
    user: AuthUser;
    syncRunning: boolean;
    syncDirs: Record<string, string>;
    onViewChange?: (view: SourceView) => void;
  },
  BrowserState
> {
  /** Progress/status events re-render App several times per second; this
   * heavy file table must not re-render from PARENT-driven updates unless
   * its actual inputs change. The component's OWN state updates (loaded
   * items, presence, search, sort…) always render — Preact consults this
   * hook for setState updates too, so the state identity is checked
   * first. */
  shouldComponentUpdate(
    nextProps: Readonly<{
      user: AuthUser;
      syncRunning: boolean;
      syncDirs: Record<string, string>;
    }>,
    nextState: Readonly<BrowserState>,
  ): boolean {
    if (this.state !== nextState) return true;
    return (
      this.props.user !== nextProps.user ||
      this.props.syncRunning !== nextProps.syncRunning ||
      this.props.syncDirs !== nextProps.syncDirs
    );
  }

  state: BrowserState = {
    view: "my-files",
    crumbs: [ROOT_CRUMB],
    items: [],
    loading: true,
    error: "",
    sharedWarning: "",
    counts: { root: 0, direct: 0, insights: 0 },
    searchInput: "",
    searching: false,
    searchResults: null,
    searchLabel: "",
    statusTick: 0,
    sortBy: "name",
    sortDir: "asc",
    downloading: {},
    uncheckedIds: [],
    localPresence: {},
    tooltip: null,
    visibleRows: null, // progressive body reveal: null = all rows
  };

  // Listeners are cleaned up on unmount (they return promises).
  private unlisteners: Promise<() => void>[] = [];
  private renderedView: SourceView | null = null;
  private loadingScheduled = false;
  private revealTimer: number | undefined;

  /** Row chunk for the progressive reveal (see FileTable.limit). */
  private static readonly ROW_CHUNK = 120;
  private presenceTimer?: number;
  private pendingRefresh = false; // sync-updated arrived mid-load

  componentDidMount() {
    this.unlisteners.push(
      // The Rust backend finished the background preload — refresh the
      // shared view if the user is already looking at it.
      listen("shared-list-updated", () => {
        if (
          this.state.view === "shared-with-me" &&
          this.state.crumbs.length === 1
        ) {
          // SILENT refresh (no spinner): the stale list is already on
          // screen — the freshly built one replaces it in place.
          void this.silentRefresh(true);
        }
      }),
      // After every sync pass: refresh the listing SILENTLY (no spinner,
      // no flicker) so deleted/added files and local-presence icons stay
      // current even while a folder is open. A refresh arriving while a
      // load is in flight is DEFERRED, not dropped — otherwise a pass
      // finishing during navigation would leave stale presence icons.
      listen("sync-updated", () => {
        if (this.state.loading) {
          this.pendingRefresh = true;
          return;
        }
        void this.silentRefresh();
      }),
    );
    void this.load();
    void this.restoreUncheckedIds();
  }

  componentWillUnmount() {
    if (this.presenceTimer !== undefined) {
      window.clearTimeout(this.presenceTimer);
    }
    this.stopReveal();
    for (const promise of this.unlisteners.splice(0)) {
      void promise.then((unlisten) => unlisten());
    }
  }

  private async restoreUncheckedIds(): Promise<void> {
    let stored = await getSetting<string[]>(UNCHECKED_SETTING_KEY);
    if (!stored) {
      // One-time migration from the legacy localStorage persistence.
      try {
        const legacy = window.localStorage.getItem("onedrive:unchecked-sync");
        if (legacy) {
          stored = JSON.parse(legacy) as string[];
          window.localStorage.removeItem("onedrive:unchecked-sync");
          if (stored.length) {
            void setSetting(UNCHECKED_SETTING_KEY, stored);
          }
          void debug(
            `[onedrive] migrated ${stored.length} unchecked ids from localStorage`,
          );
        }
      } catch {
        // no legacy data / storage unavailable — nothing to migrate
      }
    }
    if (stored) {
      this.setState({ uncheckedIds: stored });
    }
  }

  private load = async (
    crumbs: Crumb[] = this.state.crumbs,
    view: SourceView = this.state.view,
    force = false,
  ): Promise<void> => {
    // PHASE 1 — switch the sidebar highlight and breadcrumbs FIRST, in
    // their own paint: the button reacts before any spinner appears.
    void debug(`[onedrive] load: applying immediate switch to "${view}" (highlight first)`);
    this.stopReveal();
    this.setState({
      crumbs,
      view,
      error: "",
      sharedWarning: "",
    });
    // PHASE 2 — show the Loading state on the NEXT frame, after the
    // highlight has painted. If the data already arrived by then (fast
    // cache), the spinner is skipped entirely.
    this.loadingScheduled = true;
    requestAnimationFrame(() => {
      if (this.loadingScheduled) {
        this.setState({ loading: true });
      }
    });
    if (this.props.onViewChange) this.props.onViewChange(view);
    try {
      const result =
        crumbs.length === 1
          ? await listView(this.props.user, view, force)
          : await listChildren(crumbs);
      void debug(
        `[onedrive] load done: "${view}" → ${result.items.length} items`,
      );
      this.loadingScheduled = false;
      // Progressive reveal: first paint with a small row chunk so the
      // sidebar/loading switch on a CHEAP frame; the rest of the rows
      // materializes over the following frames.
      this.stopReveal();
      this.setState({
        items: result.items,
        sharedWarning: result.sharedWarning,
        counts: result.counts,
        loading: false,
        statusTick: this.state.statusTick + 1,
        visibleRows:
          result.items.length > OneDriveBrowser.ROW_CHUNK ? OneDriveBrowser.ROW_CHUNK : null,
      });
      this.schedulePresenceCheck();
      this.revealRest();
      this.flushPendingRefresh();
    } catch (error) {
      void warn(
        `[onedrive] load failed (${view}, depth ${crumbs.length}): ${error}`,
      );
      this.loadingScheduled = false;
      this.setState({
        loading: false,
        error: error instanceof Error ? error.message : String(error),
      });
      this.flushPendingRefresh();
    }
  };

  /** Grow the visible row chunk until the whole body is rendered. Each
   * step paints quickly (layout of one chunk), so the UI stays alive. */
  private revealRest = (): void => {
    const total = (this.state.searchResults ?? this.state.items).length;
    if (this.state.visibleRows == null || this.state.visibleRows >= total) {
      return;
    }
    this.revealTimer = window.setTimeout(() => {
      const next = Math.min(
        total,
        (this.state.visibleRows ?? 0) + OneDriveBrowser.ROW_CHUNK,
      );
      this.setState({ visibleRows: next });
      this.revealRest();
    }, 40);
  };

  private stopReveal = (): void => {
    if (this.revealTimer !== undefined) {
      window.clearTimeout(this.revealTimer);
      this.revealTimer = undefined;
    }
  };

  /** Run a deferred silent refresh once the current load is done. */
  private flushPendingRefresh = (): void => {
    if (!this.pendingRefresh || this.state.loading) return;
    this.pendingRefresh = false;
    void this.silentRefresh();
  };

  private switchView = (view: SourceView) => {
    void debug(`[onedrive] switchView: click on "${view}" (current "${this.state.view}")`);
    if (view !== this.state.view || this.state.crumbs.length > 1) {
      this.setState({ searchResults: null, searchLabel: "", searchInput: "" });
      void this.load([ROOT_CRUMB], view);
    }
  };

  /** Background refresh without the loading spinner: re-lists the current
   * view/folder and bumps the status tick so local-presence icons update.
   * Root views go through their cache (cheap); folder listings are always
   * fetched fresh (a single request). */
  private silentRefresh = async (force = false): Promise<void> => {
    const crumbs = this.state.crumbs;
    const view = this.state.view;
    try {
      const result =
        crumbs.length === 1
          ? await listView(this.props.user, view, force)
          : await listChildren(crumbs);
      // User navigated or switched views while we were fetching — drop it.
      if (this.state.crumbs !== crumbs || this.state.view !== view) {
        return;
      }
      this.setState((state) => {
        // Keep an active search filter in sync with the refreshed list.
        const searchResults = state.searchLabel
          ? state.items.filter((item) =>
              (item.name ?? "")
                .toLowerCase()
                .includes(state.searchLabel.toLowerCase()),
            )
          : state.searchResults;
        return {
          items: result.items,
          counts: result.counts,
          sharedWarning: result.sharedWarning,
          statusTick: state.statusTick + 1,
          searchResults: state.searchResults ? searchResults : null,
          visibleRows:
            result.items.length > OneDriveBrowser.ROW_CHUNK
              ? (state.visibleRows ?? OneDriveBrowser.ROW_CHUNK)
              : null,
        };
      });
      this.stopReveal();
      this.revealRest();
      this.schedulePresenceCheck();
      this.flushPendingRefresh();
    } catch (error) {
      void debug(`[onedrive] silent refresh failed: ${error}`);
    }
  };

  /** Debounced batched local-presence check: one IPC call for the whole
   * listing instead of one per row. */
  private schedulePresenceCheck = (): void => {
    if (this.presenceTimer !== undefined) {
      window.clearTimeout(this.presenceTimer);
    }
    this.presenceTimer = window.setTimeout(() => {
      this.presenceTimer = undefined;
      void this.refreshLocalPresence();
    }, 200);
  };

  private refreshLocalPresence = async (): Promise<void> => {
    const dir = this.props.syncDirs[this.state.view];
    const items = this.state.searchResults ?? this.state.items;
    if (!dir || !items.length || this.state.searchResults) {
      if (Object.keys(this.state.localPresence).length) {
        this.setState({ localPresence: {} });
      }
      return;
    }
    const relPaths = items.map((item) => this.relPathFor(item));
    try {
      const flags = await invoke<boolean[]>("local_files_exist", {
        dir,
        relPaths,
      });
      const map: Record<string, boolean> = {};
      relPaths.forEach((rel, i) => {
        map[rel] = flags[i] ?? false;
      });
      this.setState({ localPresence: map });
    } catch (error) {
      void warn(`[onedrive] local presence check failed: ${error}`);
    }
  };

  private openFolder = (item: DriveItem) => {
    void debug(
      `[onedrive] enter: ${JSON.stringify({
        name: item.name,
        id: item.id,
        folder: item.folder,
        remoteFolder: item.remoteItem?.folder,
        remotePath: item.remotePath,
      })}`,
    );
    void this.load([
      ...this.state.crumbs,
      enterCrumb(this.state.crumbs[this.state.crumbs.length - 1], item),
    ]);
  };

  private navigateTo = (depth: number) => {
    // depth = index of the crumb to show
    void this.load(this.state.crumbs.slice(0, depth + 1));
  };

  private openFile = async (item: DriveItem): Promise<void> => {
    // A file that exists in the sync folder opens LOCALLY — the host's
    // default application (its default editor) instead of the web
    // redirect. The manifest is the source of truth (queried by the
    // drive item id; shared entries pass their REMOTE id): it covers
    // search results — where the folder-relative presence map does not
    // apply — and the race before a fresh presence check completes.
    if (!isFolder(item)) {
      const itemId = item.remoteItem?.id ?? item.id;
      if (itemId) {
        try {
          const localPath = await invoke<string | null>("local_path_for_item", {
            itemId,
          });
          if (localPath) {
            await invoke("open_local_file", { path: localPath });
            return;
          }
        } catch (error) {
          void warn(`[onedrive] open local file failed: ${error}`);
          // fall through to the web URL
        }
      }
    }
    const url = itemWebUrl(item);
    if (!url) {
      this.setState({ error: `No URL to open for "${item.name}".` });
      return;
    }
    try {
      // Opens the file in the HOST's default browser — routed through the
      // host xdg-desktop-portal via the mounted D-Bus session (the opener
      // plugin's `gio open` fails inside the container: no gvfs).
      await invoke("open_url_externally", { url });
    } catch (error) {
      this.setState({
        error: error instanceof Error ? error.message : String(error),
      });
    }
  };

  private handleClick = (item: DriveItem) => {
    void debug(
      `[onedrive] row click: ${JSON.stringify({
        name: item.name,
        id: item.id,
        folder: item.folder ?? item.remoteItem?.folder ?? item.remotePath,
        searchMode: Boolean(this.state.searchResults),
        view: this.state.view,
      })}`,
    );
    if (this.state.searchResults) {
      // Search-result navigation: folders jump to their containing folder.
      if (isFolder(item)) {
        void this.load(
          this.state.view === "my-files"
            ? this.crumbsFromParentPath(item)
            : [
                ...this.state.crumbs,
                enterCrumb(
                  this.state.crumbs[this.state.crumbs.length - 1],
                  item,
                ),
              ],
        );
      } else {
        void this.openFile(item);
      }
      return;
    }
    if (isFolder(item)) {
      this.openFolder(item);
    } else {
      void this.openFile(item);
    }
  };

  private handleRefresh = (e: JSX.TargetedEvent<HTMLButtonElement>) => {
    e.preventDefault();
    // Bypass the view cache — this is the explicit "update" action.
    void this.load(undefined, undefined, true);
  };

  private handleSearchInput = (e: JSX.TargetedEvent<HTMLInputElement>) => {
    this.setState({ searchInput: e.currentTarget.value });
  };

  /** my-files: full-drive search via Graph; shared-with-me: client-side
   * filter over the loaded list. */
  private handleSearchSubmit = async (): Promise<void> => {
    const query = this.state.searchInput.trim();
    if (!query) {
      this.setState({ searchResults: null, searchLabel: "" });
      return;
    }
    if (this.state.view === "my-files") {
      this.setState({ searching: true, error: "", sharedWarning: "" });
      try {
        const results = await searchDrive(query);
        this.setState({
          searchResults: results,
          searchLabel: query,
          searching: false,
        });
        this.schedulePresenceCheck();
      } catch (error) {
        this.setState({
          error: error instanceof Error ? error.message : String(error),
          searching: false,
        });
      }
    } else {
      const needle = query.toLowerCase();
      const filtered = this.state.items.filter((item) =>
        (item.name ?? "").toLowerCase().includes(needle),
      );
      this.setState({
        searchResults: filtered,
        searchLabel: query,
      });
    }
  };

  private clearSearch = (): void => {
    this.setState({ searchResults: null, searchLabel: "", searchInput: "" });
    this.schedulePresenceCheck();
  };

  /** Crumb stack leading to the folder that contains a search result. */
  private crumbsFromParentPath = (item: DriveItem): Crumb[] => {
    const path = item.parentReference?.path ?? "";
    const marker = "root:";
    const idx = path.indexOf(marker);
    const segments = (idx >= 0 ? path.slice(idx + marker.length) : "")
      .split("/")
      .filter(Boolean);
    const crumbs: Crumb[] = [ROOT_CRUMB];
    segments.forEach((_, i) =>
      crumbs.push({
        kind: "local",
        name: segments[i],
        path: segments.slice(0, i + 1),
      }),
    );
    return crumbs;
  };

  private isUncheckedKey = (key: string): boolean =>
    this.state.uncheckedIds.includes(key);

  /** While the sync engine is running, push the new selection to it so a
   * freshly checked resource is picked up without restarting sync. */
  private async pushSyncSettings(): Promise<void> {
    if (!this.props.syncRunning) return;
    try {
      const dirs =
        (await getSetting<Record<string, string>>(SYNC_DIR_SETTING_KEY)) ?? {};
      await invoke("sync_update_settings", {
        settings: {
          myFilesDir: dirs["my-files"] ?? null,
          sharedWithMeDir: dirs["shared-with-me"] ?? null,
          excludedIds: this.state.uncheckedIds,
        },
      });
      void debug("[onedrive] sync settings pushed to engine");
    } catch (error) {
      void warn(`[onedrive] sync settings push failed: ${error}`);
    }
  }

  private handleToggleItem = (item: DriveItem, checked: boolean): void => {
    const key = itemKey(item);
    const next = checked
      ? this.state.uncheckedIds.filter((id) => id !== key)
      : [...this.state.uncheckedIds, key];
    this.setState({ uncheckedIds: next });
    void setSetting(UNCHECKED_SETTING_KEY, next);
    this.schedulePresenceCheck();
    void this.pushSyncSettings();
  };

  /** Header checkbox: uncheck all visible items / re-check them all. */
  private handleToggleAll = (): void => {
    const visible = (this.state.searchResults ?? this.state.items).map(itemKey);
    const allChecked = visible.every((key) => !this.isUncheckedKey(key));
    const next = allChecked
      ? [...new Set([...this.state.uncheckedIds, ...visible])]
      : this.state.uncheckedIds.filter((id) => !visible.includes(id));
    this.setState({ uncheckedIds: next });
    void setSetting(UNCHECKED_SETTING_KEY, next);
    this.schedulePresenceCheck();
    void this.pushSyncSettings();
  };

  /** Relative path of an item within the view's sync folder (matches the
   * Rust manifest's rel_path). */
  private relPathFor = (item: DriveItem): string => {
    const segments = this.state.crumbs.slice(1).map((c) => c.name);
    return [...segments, item.name ?? ""].join("/");
  };

  /** Graph drive reference for direct item operations (download). Null
   * when the item cannot be addressed (search results, web-only entries). */
  private driveRefTagFor = (item: DriveItem): string | null => {
    if (this.state.searchResults) return null;
    if (this.state.crumbs.length > 1) {
      const parent = this.state.crumbs[this.state.crumbs.length - 1];
      if (parent.kind === "shared") return `drives:${parent.driveId}`;
      if (parent.kind === "remote-path") return `users:${parent.user}`;
      if (parent.kind === "local") return item.id ? "me" : null;
      return null;
    }
    if (this.state.view === "my-files") {
      return item.id ? "me" : null;
    }
    const ri = item.remoteItem;
    if (ri?.id && ri.parentReference?.driveId) {
      return `drives:${ri.parentReference.driveId}`;
    }
    return null;
  };

  /** Save-as: native dialog, then stream the file to the chosen path. */
  private handleDownload = async (item: DriveItem): Promise<void> => {
    const driveRefTag = this.driveRefTagFor(item);
    if (!driveRefTag || !item.id) return;
    const dest = await saveFileDialog({
      defaultPath: item.name,
      title: "Save file",
    });
    if (!dest) return; // dialog cancelled
    const key = itemKey(item);
    this.setState((s) => ({
      downloading: { ...s.downloading, [key]: true },
    }));
    try {
      const accessToken = await invoke<string>("auth_access_token");
      await invoke("download_drive_file", {
        driveRefTag,
        itemId: item.id,
        destPath: dest,
        accessToken,
      });
      void debug(`[onedrive] downloaded ${item.name} -> ${dest}`);
    } catch (error) {
      void warn(`[onedrive] download ${item.name} failed: ${error}`);
      this.setState({
        error: error instanceof Error ? error.message : String(error),
      });
    } finally {
      this.setState((s) => {
        const next = { ...s.downloading };
        delete next[key];
        return { downloading: next };
      });
    }
  };

  renderSidebar() {
    if (this.renderedView !== this.state.view) {
      this.renderedView = this.state.view;
      void debug(`[onedrive] sidebar: REPAINT with active view "${this.state.view}"`);
    }
    return (
      <div className="breeze-sidebar" style={{ width: "43px", flexShrink: 0 }}>
        {VIEWS.map(({ key, label, icon }) => (
          <Button
            key={key}
            fullwidth
            color={this.state.view === key ? "primary" : "white"}
            onClick={() => this.switchView(key)}
            style={{
              /* Height follows the label length: ~9.3px per character
                 (15px vertical text) + paddings/gap/icon (~64px). The
                 content then always sits at the BOTTOM of the button —
                 the text ends just above the icon with a fixed gap. */
              height: Math.round(label.length * 9.3) + 64,
              marginBottom: "0.5rem",
              padding: "12px 0 14px",
            }}
            title={label}
            aria-label={label}
          >
            <span className="breeze-sidebar-label">{label}</span>
            <Icon className="breeze-sidebar-icon" aria-hidden="true">
              {icon}
            </Icon>
          </Button>
        ))}
      </div>
    );
  }

  renderHeaderRow() {
    return (
      <div
        className="breeze-toolbar"
        style={{
          display: "flex",
          alignItems: "center",
          gap: "0.25rem",
          marginBottom: "0.5rem",
        }}
      >
        <Button
          type="button"
          className="breeze-refresh"
          onClick={this.handleRefresh}
          title="Refresh"
          aria-label="Refresh"
        >
          <Icon>
            <FaSync />
          </Icon>
        </Button>
        {this.renderBreadcrumb()}
      </div>
    );
  }

  renderBreadcrumb() {
    const { crumbs, view } = this.state;
    const rootLabel = VIEWS.find((v) => v.key === view)?.label ?? view;
    return (
      <Breadcrumb className="breeze-breadcrumb">
        {crumbs.map((crumb, depth) => {
          const name = depth === 0 ? rootLabel : crumb.name;
          return (
            <Breadcrumb.Item
              key={`${crumb.kind}-${name}-${depth}`}
              active={depth === crumbs.length - 1}
            >
              <a href="#" onClick={() => this.navigateTo(depth)}>
                {crumb.kind === "root" ? (
                  <Icon style={{ marginRight: "0.35rem" }}>
                    <FaCloud />
                  </Icon>
                ) : null}
                {name}
              </a>
            </Breadcrumb.Item>
          );
        })}
      </Breadcrumb>
    );
  }

  /** List display name: names longer than 20 chars are shortened to
   * first-8 + "..." + last-8. Only for rendering — sorting, paths and
   * the tooltip use the real name. */
  private displayName = (item: DriveItem): string => {
    const name = item.name ?? "";
    return name.length > 20
      ? `${name.slice(0, 8)}...${name.slice(-8)}`
      : name;
  };

  /** Non-scrolling header of the file list (a table with thead only). */
  renderItemsHeader() {
    const { error, searchResults, items, uncheckedIds } = this.state;
    if (error || searchResults) {
      // No sortable header for error/search-result views — the columns
      // would not line up with the free-form content below.
      return null;
    }
    // The header switch reflects the CURRENT listing (same check-all
    // semantics as the body table's header did before the split).
    const allChecked =
      items.length > 0 &&
      items.every((item) => !uncheckedIds.includes(itemKey(item)));
    return (
      <FileTable
        part="header"
        items={[]}
        sortBy={this.state.sortBy}
        sortDir={this.state.sortDir}
        onSort={(key) => this.handleSort(key)}
        uncheckedIds={uncheckedIds}
        allChecked={allChecked}
        onToggleAll={() => this.handleToggleAll()}
      />
    );
  }

  /** Scrolling body of the file list (a table with tbody only). */
  renderItemsBody() {
    const { loading, error, sharedWarning, searchResults, searchLabel } =
      this.state;
    const displayItems = searchResults ?? this.state.items;

    if (error) {
      return <Notification color="danger">{error}</Notification>;
    }
    if (loading) {
      return (
        <div
          style={{
            padding: "0.5rem 0.75rem",
            color: "var(--breeze-text-dim, #6e7479)",
            fontSize: 13,
          }}
        >
          Loading…
        </div>
      );
    }
    return (
      <>
        {sharedWarning && (
          <Notification color="warning">{sharedWarning}</Notification>
        )}
        {DEBUG_MODE && (
          <Notification color="light">
            Sources — root: {this.state.counts.root} · sharedWithMe:{" "}
            {this.state.counts.direct} · insights: {this.state.counts.insights}
          </Notification>
        )}
        {!displayItems.length ? (
          <Notification color="light">
            {searchResults
              ? `No results for "${searchLabel}".`
              : this.state.view === "my-files"
                ? "This folder is empty."
                : "Nothing here yet."}
          </Notification>
        ) : (
          <FileTable
            part="body"
            items={displayItems}
            limit={this.state.visibleRows ?? undefined}
            searchMode={Boolean(searchResults)}
            sortBy={this.state.sortBy}
            sortDir={this.state.sortDir}
            onSort={(key) => this.handleSort(key)}
            localPresence={this.state.localPresence}
            getRelPath={(item) => this.relPathFor(item)}
            displayName={(item) => this.displayName(item)}
            uncheckedIds={this.state.uncheckedIds}
            allChecked={false}
            onToggleAll={() => this.handleToggleAll()}
            onToggleItem={this.handleToggleItem}
            onRowClick={(item) => this.handleClick(item)}
            onRowHover={(e, text) => this.showTooltip(e, text)}
            onRowHoverLeave={() => this.hideTooltip()}
            downloading={this.state.downloading}
            onDownload={(item) => void this.handleDownload(item)}
            canDownload={(item) => Boolean(this.driveRefTagFor(item))}
          />
        )}
      </>
    );
  }

  private handleSort = (key: SortKey): void => {
    const { sortBy, sortDir } = this.state;
    const next = {
      sortBy: key,
      sortDir: sortBy === key ? (sortDir === "asc" ? "desc" : "asc") : "asc",
    } as { sortBy: SortKey; sortDir: SortDir };
    this.setState(next);
    void setSetting("fileSort", next);
  };

  /** Instant row tooltip: native `title` has an unavoidable ~1s browser
   * delay, so the full file name is shown via a custom floating box that
   * appears the moment the pointer enters the row. */
  private showTooltip = (
    e: JSX.TargetedMouseEvent<HTMLTableRowElement>,
    text: string,
  ): void => {
    const offset = 14;
    const maxW = 480;
    const x = Math.min(e.clientX + offset, window.innerWidth - maxW - 8);
    const y = e.clientY + offset;
    this.setState({ tooltip: { text, x, y } });
  };

  private hideTooltip = (): void => {
    if (this.state.tooltip) this.setState({ tooltip: null });
  };

  render() {
    // Fixed-height layout: the breadcrumbs toolbar spans the full width
    // on top; the sidebar starts BELOW it, next to the file list. Only
    // the file list area scrolls.
    return (
      <div
        style={{
          padding: "0.5rem 0.5rem",
          display: "flex",
          flexDirection: "column",
          flex: 1,
          minHeight: 0,
        }}
      >
        <div
          style={{
            // Align the breadcrumbs panel with the LEFT edge of the file
            // list block: places sidebar (43px) + the row's gap (0.75rem).
            marginLeft: "calc(43px + 0.75rem)",
            flexShrink: 0,
            flexGrow: 0,
          }}
        >
          {this.renderHeaderRow()}
        </div>
        <div
          style={{
            display: "flex",
            gap: "0.75rem",
            alignItems: "stretch",
            flex: 1,
            minHeight: 0,
          }}
        >
          {this.renderSidebar()}
          <div
            style={{
              flex: 1,
              minWidth: 0,
              display: "flex",
              flexDirection: "column",
              minHeight: 0,
            }}
          >
            <form
              onSubmit={(e) => {
                e.preventDefault();
                void this.handleSearchSubmit();
              }}
              style={{
                display: "flex",
                gap: "8px",
                alignItems: "center",
                marginBottom: "0.5rem",
                flexShrink: 0,
              }}
            >
              <div style={{ flex: 1 }}>
                <Form.Input
                  type="text"
                  placeholder={
                    this.state.view === "my-files"
                      ? "Search in My files…"
                      : "Filter Shared with me…"
                  }
                  value={this.state.searchInput}
                  onInput={this.handleSearchInput}
                  disabled={this.state.searching}
                />
              </div>
              <Button color="link" type="submit" loading={this.state.searching}>
                Search
              </Button>
              {this.state.searchResults && (
                <Button
                  color="light"
                  type="button"
                  onClick={this.clearSearch}
                >
                  Clear
                </Button>
              )}
            </form>
            {/* The only scrollable area of the app. The inner panel has a
                constant full height so the field never collapses with the
                content. */}
            <div
              className="breeze-filelist"
              style={{
                flex: 1,
                minHeight: 0,
                display: "flex",
                flexDirection: "column",
                /* The border lives on the fixed FRAME, not on the
                   scrolling content: it never scrolls away. */
                background: "var(--breeze-bg-alt, #fcfcfc)",
                border: "1px solid var(--breeze-border, #bdc3c7)",
                borderRadius: 3,
                boxSizing: "border-box",
                overflow: "hidden",
              }}
            >
              {/* Header: a separate table OUTSIDE the scroll container —
                  the scrollbar physically cannot reach it. The wrapper's
                  background matches the header cells so the 10px
                  scrollbar-gutter strip does not show a white gap. */}
              <div
                style={{
                  flexShrink: 0,
                  paddingRight: 10,
                  background: "#f3f4f5",
                }}
              >
                {this.renderItemsHeader()}
              </div>
              {/* Body: the only scrolling area. Its classic scrollbar
                  already takes 10px of the content width — exactly the
                  header's paddingRight — so the columns align. */}
              <div
                style={{
                  flex: 1,
                  minHeight: 0,
                  overflowY: "auto",
                  overflowX: "hidden",
                }}
              >
                {this.renderItemsBody()}
              </div>
            </div>
          </div>
        </div>
        {this.state.tooltip && (
          <div
            style={{
              position: "fixed",
              left: this.state.tooltip.x,
              top: this.state.tooltip.y,
              maxWidth: 480,
              background: "var(--breeze-bg-alt, #fcfcfc)",
              border: "1px solid var(--breeze-border, #bdc3c7)",
              borderRadius: 3,
              boxShadow: "0 1px 4px rgba(0, 0, 0, 0.25)",
              padding: "0.25rem 0.5rem",
              fontSize: 12,
              color: "var(--breeze-text, #232629)",
              pointerEvents: "none",
              zIndex: 1000,
              overflowWrap: "anywhere",
            }}
          >
            {this.state.tooltip.text}
          </div>
        )}
      </div>
    );
  }
}