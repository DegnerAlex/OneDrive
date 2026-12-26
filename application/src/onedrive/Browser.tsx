import { Component, type JSX } from "preact";
import type { AccountInfo } from "@azure/msal-browser";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  save as saveFileDialog,
} from "@tauri-apps/plugin-dialog";
import { debug, warn } from "@tauri-apps/plugin-log";
import { acquireGraphToken } from "../auth/msal";
import {
  enterCrumb,
  formatSize,
  isFolder,
  itemKey,
  itemSize,
  itemWebUrl,
  listChildren,
  listView,
  searchDrive,
  ROOT_CRUMB,
  type Crumb,
  type DriveItem,
  type SourceCounts,
  type SourceView,
} from "../graph";
import { getSetting, setSetting } from "../storage";
import {
  FaCheckCircle,
  FaCloud,
  FaCloudDownloadAlt,
  FaDownload,
  FaFile,
  FaFolder,
  FaFolderOpen,
  FaShareAlt,
  FaSortDown,
  FaSortUp,
  FaSync,
} from "react-icons/fa";
import {
  Breadcrumb,
  Button,
  Form,
  Icon,
  Notification,
  Table,
  Tag,
} from "react-bulma-components";

// Open the app with ?debug=1 to see per-source item counts.
const DEBUG_MODE = window.location.search.includes("debug");

// Legacy localStorage key (before settings moved to the Tauri store);
// migrated once on startup.
const LEGACY_UNCHECKED_KEY = "onedrive:unchecked-sync";

// Item keys excluded from the future disk sync (Tauri store key).
const UNCHECKED_SETTING_KEY = "uncheckedSyncIds";

// Local target folder per sidebar view: sync of "my files" and of
// "shared with me" each write into their own directory. Persisted in the
// Tauri store (see storage.ts).
const SYNC_DIR_SETTING_KEY = "syncDirs";

export type SyncDirs = Partial<Record<SourceView, string>>;

type SortKey = "name" | "size" | "modified";
type SortDir = "asc" | "desc";

const FILE_SORT_SETTING_KEY = "fileSort";

const VIEWS: { key: SourceView; label: string; icon: JSX.Element }[] = [
  { key: "my-files", label: "My files", icon: <FaFolder /> },
  { key: "shared-with-me", label: "Shared with me", icon: <FaShareAlt /> },
];

interface LocalStatusProps {
  dir: string | undefined;
  relPath: string;
  tick: number;
}

/** Per-file local presence icon: checks its own path asynchronously and
 * re-checks whenever the row or the global tick changes (a sync pass
 * finished). */
class LocalStatusIcon extends Component<
  LocalStatusProps,
  { exists: boolean | null }
> {
  state = { exists: null as boolean | null };

  componentDidMount() {
    void this.check();
  }

  componentDidUpdate(prev: LocalStatusProps) {
    if (
      prev.tick !== this.props.tick ||
      prev.relPath !== this.props.relPath ||
      prev.dir !== this.props.dir
    ) {
      void this.check();
    }
  }

  private async check(): Promise<void> {
    const { dir, relPath } = this.props;
    if (!dir || !relPath) {
      this.setState({ exists: false });
      return;
    }
    try {
      const [exists] = await invoke<boolean[]>("local_files_exist", {
        dir,
        relPaths: [relPath],
      });
      this.setState({ exists: Boolean(exists) });
    } catch (error) {
      void warn(`[onedrive] presence check for ${relPath} failed: ${error}`);
      this.setState({ exists: false });
    }
  }

  render() {
    if (this.state.exists) {
      return (
        <Icon color="success" title="Present in the local sync folder">
          <FaCheckCircle />
        </Icon>
      );
    }
    return (
      <Icon color="info" title="Not downloaded yet (cloud only)">
        <FaCloudDownloadAlt />
      </Icon>
    );
  }
}


interface BrowserProps {
  user: AccountInfo;
  syncRunning: boolean;
  syncDirs: SyncDirs; // local target folder per view (owned by App)
  currentView: SourceView; // active sidebar view (owned by App)
  onViewChange?: (view: SourceView) => void;
}

interface BrowserState {
  view: SourceView; // which sidebar view is active
  sortBy: SortKey;
  sortDir: SortDir;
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
  downloading: Record<string, boolean>; // itemKey → save in progress
  uncheckedIds: string[]; // item keys excluded from future disk sync
  syncDirs: SyncDirs; // local target folder per view
  tooltip: { text: string; x: number; y: number } | null;
}

export default class OneDriveBrowser extends Component<
  BrowserProps,
  BrowserState
> {
  state: BrowserState = {
    view: "my-files",
    sortBy: "name",
    sortDir: "asc",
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
    downloading: {},
    uncheckedIds: [],
    syncDirs: {},
    tooltip: null,
  };

  // Listeners are cleaned up on unmount (they return promises).
  private unlisteners: Promise<() => void>[] = [];

  componentDidMount() {
    this.unlisteners.push(
      // The Rust backend finished the background preload — refresh the
      // shared view if the user is already looking at it.
      listen("shared-list-updated", () => {
        if (
          this.state.view === "shared-with-me" &&
          this.state.crumbs.length === 1
        ) {
          void this.load(undefined, undefined, true);
        }
      }),
      // After every sync pass: refresh the listing SILENTLY (no spinner,
      // no flicker) so deleted/added files and local-presence icons stay
      // current even while a folder is open.
      listen("sync-updated", () => {
        if (this.state.loading) return;
        void this.silentRefresh();
      }),
    );
    void this.load();
    void this.restoreUncheckedIds();
    void this.restoreSort();
  }

  private async restoreSort(): Promise<void> {
    const stored = await getSetting<{ sortBy: SortKey; sortDir: SortDir }>(
      FILE_SORT_SETTING_KEY,
    );
    if (stored?.sortBy) {
      this.setState({
        sortBy: stored.sortBy,
        sortDir: stored.sortDir ?? "asc",
      });
    }
  }

  /** Column-header click: new column → ascending; same column → flip. */
  private handleSort = (key: SortKey): void => {
    const { sortBy, sortDir } = this.state;
    const next = {
      sortBy: key,
      sortDir: sortBy === key ? (sortDir === "asc" ? "desc" : "asc") : "asc",
    } as { sortBy: SortKey; sortDir: SortDir };
    this.setState(next);
    void setSetting(FILE_SORT_SETTING_KEY, next);
  };

  componentWillUnmount() {
    for (const promise of this.unlisteners.splice(0)) {
      void promise.then((unlisten) => unlisten());
    }
  }

  private async restoreUncheckedIds(): Promise<void> {
    let stored = await getSetting<string[]>(UNCHECKED_SETTING_KEY);
    if (!stored) {
      // One-time migration from the legacy localStorage persistence.
      try {
        const legacy = window.localStorage.getItem(LEGACY_UNCHECKED_KEY);
        if (legacy) {
          stored = JSON.parse(legacy) as string[];
          window.localStorage.removeItem(LEGACY_UNCHECKED_KEY);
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
    // Switch the sidebar highlight, breadcrumbs and the loading state
    // IMMEDIATELY — before the data arrives (no waiting for the fetch).
    this.setState({
      crumbs,
      view,
      loading: true,
      error: "",
      sharedWarning: "",
    });
    if (this.props.onViewChange) this.props.onViewChange(view);
    try {
      const result =
        crumbs.length === 1
          ? await listView(this.props.user, view, force)
          : await listChildren(this.props.user, crumbs);
      this.setState({
        crumbs,
        view,
        items: result.items,
        sharedWarning: result.sharedWarning,
        counts: result.counts,
        loading: false,
        statusTick: this.state.statusTick + 1,
      });
    } catch (error) {
      void warn(
        `[onedrive] load failed (${view}, depth ${crumbs.length}): ${error}`,
      );
      this.setState({
        loading: false,
        error: error instanceof Error ? error.message : String(error),
      });
    }
  };

  private switchView = (view: SourceView) => {
    if (view !== this.state.view || this.state.crumbs.length > 1) {
      this.setState({ searchResults: null, searchLabel: "", searchInput: "" });
      void this.load([ROOT_CRUMB], view);
    }
  };

  /** Background refresh without the loading spinner: re-lists the current
   * view/folder and bumps the status tick so local-presence icons update.
   * Root views go through their cache (cheap); folder listings are always
   * fetched fresh (a single request). */
  private silentRefresh = async (): Promise<void> => {
    const crumbs = this.state.crumbs;
    const view = this.state.view;
    try {
      const result =
        crumbs.length === 1
          ? await listView(this.props.user, view, false)
          : await listChildren(this.props.user, crumbs);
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
        };
      });
    } catch (error) {
      void debug(`[onedrive] silent refresh failed: ${error}`);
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
      enterCrumb(
        this.state.crumbs[this.state.crumbs.length - 1],
        item,
      ),
    ]);
  };

  private navigateTo = (depth: number) => {
    // depth = index of the crumb to show
    void this.load(this.state.crumbs.slice(0, depth + 1));
  };

  private openFile = async (item: DriveItem): Promise<void> => {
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
        const results = await searchDrive(this.props.user, query);
        this.setState({
          searchResults: results,
          searchLabel: query,
          searching: false,
        });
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

  private isUnchecked = (item: DriveItem): boolean =>
    this.state.uncheckedIds.includes(itemKey(item));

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

  private handleToggleItem = (
    item: DriveItem,
    e: JSX.TargetedEvent<HTMLInputElement>,
  ) => {
    const key = itemKey(item);
    const checked = e.currentTarget.checked;
    const next = checked
      ? this.state.uncheckedIds.filter((id) => id !== key)
      : [...this.state.uncheckedIds, key];
    this.setState({ uncheckedIds: next });
    void setSetting(UNCHECKED_SETTING_KEY, next);
    void this.pushSyncSettings();
  };

  /** Header checkbox: uncheck all visible items / re-check them all. */
  private handleToggleAll = (): void => {
    const visible = this.state.items.map(itemKey);
    const allChecked = visible.every((key) => !this.isUncheckedKey(key));
    const next = allChecked
      ? [...new Set([...this.state.uncheckedIds, ...visible])]
      : this.state.uncheckedIds.filter((id) => !visible.includes(id));
    this.setState({ uncheckedIds: next });
    void setSetting(UNCHECKED_SETTING_KEY, next);
    void this.pushSyncSettings();
  };

  /** Relative path of an item within the view's sync folder (matches the
   * Rust manifest's rel_path). */
  private relPathFor = (item: DriveItem): string => {
    const segments = this.state.crumbs.slice(1).map((c) => c.name);
    return [...segments, item.name ?? ""].join("/");
  };

  /** List display name: names longer than 20 chars are shortened to
   * first-8 + "..." + last-8. Only for rendering — sorting, paths and
   * the tooltip use the real name. */
  private displayName = (item: DriveItem): string => {
    const name = item.name ?? "";
    return name.length > 20
      ? `${name.slice(0, 8)}...${name.slice(-8)}`
      : name;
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
      const accessToken = await acquireGraphToken(this.props.user);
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

  renderSidebar() {
    return (
      <div className="breeze-sidebar" style={{ width: "64px", flexShrink: 0 }}>
        {VIEWS.map(({ key, label, icon }) => (
          <Button
            key={key}
            fullwidth
            color={this.state.view === key ? "primary" : "white"}
            onClick={() => this.switchView(key)}
            style={{
              marginBottom: "0.25rem",
              padding: "1.17rem 0",
              height: "5rem",
            }}
            title={label}
            aria-label={label}
          >
            <Icon
              style={{
                width: "2.66rem",
                height: "2.66rem",
                fontSize: "2.66rem",
              }}
            >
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
        }}
      >
        <Button
          type="button"
          onClick={this.handleRefresh}
          title="Refresh"
          aria-label="Refresh"
          style={{ border: "none", background: "transparent" }}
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

  renderItems() {
    const { loading, error, sharedWarning, searchResults, searchLabel } =
      this.state;
    const displayItems = searchResults ?? this.state.items;

    // Folders always come first (file-manager convention); files and
    // folders are each sorted by the active column.
    const dir = this.state.sortDir === "asc" ? 1 : -1;
    const sorted = [...displayItems].sort((a, b) => {
      const fa = isFolder(a) ? 0 : 1;
      const fb = isFolder(b) ? 0 : 1;
      if (fa !== fb) return fa - fb;
      let cmp = 0;
      if (this.state.sortBy === "size") {
        cmp = itemSize(a) - itemSize(b);
      } else if (this.state.sortBy === "modified") {
        const da = Date.parse(a.lastModifiedDateTime ?? "") || 0;
        const db = Date.parse(b.lastModifiedDateTime ?? "") || 0;
        cmp = da - db;
      } else {
        cmp = (a.name ?? "").localeCompare(b.name ?? "", undefined, {
          sensitivity: "base",
        });
      }
      return cmp * dir;
    });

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
          <Table size="narrow" striped hoverable>
            <thead>
              <tr>
                <th style={{ width: "48px" }}>
                  <input
                    type="checkbox"
                    title="Include all listed items in sync"
                    checked={
                      this.state.items.length > 0 &&
                      this.state.items.every((item) => !this.isUnchecked(item))
                    }
                    onChange={this.handleToggleAll}
                  />
                </th>
                <th
                  style={{ width: "48px" }}
                  title="Present in the local sync folder"
                >
                  Local
                </th>
                <th
                  style={{ cursor: "pointer", userSelect: "none" }}
                  onClick={() => this.handleSort("name")}
                >
                  Name{" "}
                  {this.state.sortBy === "name" &&
                    (this.state.sortDir === "asc" ? (
                      <FaSortUp />
                    ) : (
                      <FaSortDown />
                    ))}
                </th>
                <th
                  style={{ cursor: "pointer", userSelect: "none" }}
                  onClick={() => this.handleSort("size")}
                >
                  Size{" "}
                  {this.state.sortBy === "size" &&
                    (this.state.sortDir === "asc" ? (
                      <FaSortUp />
                    ) : (
                      <FaSortDown />
                    ))}
                </th>
                <th
                  className="hide-narrow"
                  style={{ cursor: "pointer", userSelect: "none" }}
                  onClick={() => this.handleSort("modified")}
                >
                  Modified{" "}
                  {this.state.sortBy === "modified" &&
                    (this.state.sortDir === "asc" ? (
                      <FaSortUp />
                    ) : (
                      <FaSortDown />
                    ))}
                </th>
              </tr>
            </thead>
            <tbody>
              {sorted.map((item) => {
                const unchecked = this.isUnchecked(item);
                const relPath = this.relPathFor(item);
                return (
                  <tr
                    key={itemKey(item)}
                    onClick={() => this.handleClick(item)}
                    onMouseEnter={(e) => this.showTooltip(e, item.name ?? "")}
                    onMouseLeave={() => this.hideTooltip()}
                    style={{
                      cursor: "pointer",
                      opacity: unchecked ? 0.45 : 1,
                    }}
                  >
                    <td onClick={(e) => e.stopPropagation()}>
                      <input
                        type="checkbox"
                        checked={!unchecked}
                        title={
                          unchecked ? "Excluded from sync" : "Included in sync"
                        }
                        onChange={(e) => this.handleToggleItem(item, e)}
                      />
                    </td>
                    <td>
                      {this.state.searchResults ? (
                        <Icon
                          color="info"
                          title="Search result (location-independent)"
                        >
                          <FaCloudDownloadAlt />
                        </Icon>
                      ) : (
                        <LocalStatusIcon
                          dir={this.props.syncDirs[this.state.view]}
                          relPath={relPath}
                          tick={this.state.statusTick}
                        />
                      )}
                    </td>
                    <td
                      style={{ display: "flex", alignItems: "center" }}
                    >
                      <Icon style={{ marginRight: "0.5rem" }}>
                        {isFolder(item) ? <FaFolderOpen /> : <FaFile />}
                      </Icon>
                      <span
                        style={{
                          overflow: "hidden",
                          textOverflow: "ellipsis",
                          whiteSpace: "nowrap",
                        }}
                      >
                        {this.displayName(item)}
                      </span>
                      {(item.remoteItem || item.remotePath) && (
                        <Tag
                          color="info"
                          size="small"
                          style={{ marginLeft: "0.5rem", flexShrink: 0 }}
                        >
                          Shared
                        </Tag>
                      )}
                      {!isFolder(item) && this.driveRefTagFor(item) && (
                        <Button
                          size="small"
                          type="button"
                          loading={Boolean(
                            this.state.downloading[itemKey(item)],
                          )}
                          title="Save a copy to disk"
                          aria-label="Save a copy to disk"
                          onClick={(
                            e: JSX.TargetedMouseEvent<HTMLButtonElement>,
                          ) => {
                            e.stopPropagation();
                            void this.handleDownload(item);
                          }}
                          style={{
                            marginLeft: "auto",
                            border: "none",
                            background: "transparent",
                            flexShrink: 0,
                          }}
                        >
                          <Icon color="info">
                            <FaDownload />
                          </Icon>
                        </Button>
                      )}
                    </td>
                    <td>{isFolder(item) ? "—" : formatSize(itemSize(item))}</td>
                    <td className="hide-narrow">
                      {item.lastModifiedDateTime
                        ? new Date(item.lastModifiedDateTime).toLocaleString()
                        : "—"}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </Table>
        )}
      </>
    );
  }

  render() {
    // Fixed-height layout grid:
    //   - the breadcrumbs toolbar is indented by the sidebar width, so it
    //     starts where the file list interface starts;
    //   - the sidebar's visual top aligns with the search row (it lives
    //     in the row below the toolbar);
    //   - only the file list area scrolls.
    const contentIndent = "calc(64px + 0.75rem)";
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
            marginLeft: contentIndent,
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
                marginTop: "0.5rem",
                marginBottom: "0.5rem",
                flexShrink: 0,
              }}
            >
              <div style={{ flex: 1 }}>
                <Form.Input
                  type="text"
                  placeholder={
                    this.state.view === "my-files"
                      ? "Search in My files\u2026"
                      : "Filter Shared with me\u2026"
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
              style={{
                flex: 1,
                minHeight: 0,
                overflowY: "auto",
                overflowX: "hidden",
                display: "flex",
                flexDirection: "column",
              }}
            >
              <div
                style={{
                  minHeight: "100%",
                  display: "flex",
                  flexDirection: "column",
                  background: "var(--breeze-bg-alt, #fcfcfc)",
                  border: "1px solid var(--breeze-border, #bdc3c7)",
                  borderRadius: 3,
                }}
              >
                {this.renderItems()}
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
