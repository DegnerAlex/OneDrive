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

import { Component } from "preact";
import type { AccountInfo } from "@azure/msal-browser";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { FaMicrosoft } from "react-icons/fa";
import { debug } from "@tauri-apps/plugin-log";
import { Button, Form, Icon, Notification, Section } from "react-bulma-components";
import {
  acquireGraphToken,
  initializeMsal,
  msalConfigured,
  restoreSessionSilently,
  signIn,
  signOut,
} from "./auth/msal";
import { preloadSharedList } from "./components/graph";
import { getSetting, setSetting } from "./components/storage";
import OneDriveBrowser from "./components/Browser";
import type { SyncDirs } from "./components/graph";
import { ProfileRow } from "./components/ProfileRow";
import {
  StatusBar,
  type SyncCurrent,
  type SyncProgress,
} from "./components/StatusBar";
import { open as openFileDialog, confirm as confirmDialog } from "@tauri-apps/plugin-dialog";

// Tauri store key: whether the background file sync should be running.
const SYNC_RUNNING_SETTING_KEY = "syncRunning";
const SYNC_DIRS_SETTING_KEY = "syncDirs";
const UNCHECKED_SETTING_KEY = "uncheckedSyncIds";

/** A user-facing sync event (conflict copies, restored files). */
interface SyncNotice {
  id: number;
  kind: "warning";
  text: string;
}

interface SyncEngineSettings {
  myFilesDir: string | null;
  sharedWithMeDir: string | null;
  excludedIds: string[];
}

interface AppProps {}

interface AppState {
  user: AccountInfo | null;
  authError: string;
  authBusy: boolean;
  syncRunning: boolean;
  syncError: string;
  avatar: string | null; // data URL of the profile photo
  userName: string | null; // displayName from Graph
  webUrl: string | null; // OneDrive web URL for the "open in browser" button
  syncDirs: SyncDirs; // local target folder per view
  currentView: "my-files" | "shared-with-me"; // active sidebar view
  syncCurrent: SyncCurrent | null; // file the engine transfers right now
  syncProgress: SyncProgress | null; // status-bar progress (null → hidden)
  notices: SyncNotice[]; // conflict / restore notifications (max 5)
}

export default class App extends Component<AppProps, AppState> {
  state: AppState = {
    user: null,
    authError: "",
    authBusy: false,
    syncRunning: false,
    syncError: "",
    avatar: null,
    userName: null,
    webUrl: null,
    syncDirs: {},
    currentView: "my-files",
    syncCurrent: null,
    syncProgress: null,
    notices: [],
  };

  // Timer id lives outside state: it never affects rendering.
  private syncTokenTimer?: number;
  private unlisteners: Promise<() => void>[] = [];
  private noticeId = 0;
  private progressHideTimer?: number;
  private lastProgressApply = 0;

  componentDidMount() {
    this.unlisteners.push(
      listen("sync-error", (event) => {
        this.setState({ syncError: String(event.payload) });
      }),
      // The engine's token expires after ~1h — refresh it on demand and
      // proactively on a timer, without restarting the engine.
      listen("sync-need-token", () => {
        void this.refreshSyncToken();
      }),
      // A clean sync pass resets the visible error state.
      listen("sync-cleared", () => {
        this.setState({ syncError: "" });
      }),
      // The engine idles while sync folders are missing.
      listen("sync-paused", (event) => {
        this.setState({
          syncError: `Sync paused: ${String(event.payload)}`,
          syncProgress: null,
        });
      }),
      // The file currently being transferred (null when idle).
      listen("sync-current", (event) => {
        this.setState({ syncCurrent: event.payload as SyncCurrent | null });
      }),
      // Status-bar progress: percent + units, throttled to ~150 ms apart.
      // An "idle" phase keeps the final state visible for a moment, then
      // the bar hides itself.
      listen("sync-progress-percent", (event) => {
        if (this.progressHideTimer !== undefined) {
          window.clearTimeout(this.progressHideTimer);
          this.progressHideTimer = undefined;
        }
        const progress = event.payload as SyncProgress;
        if (progress.phase === "idle") {
          this.progressHideTimer = window.setTimeout(() => {
            this.progressHideTimer = undefined;
            this.setState({ syncProgress: null });
          }, 1500);
          this.lastProgressApply = 0;
          return;
        }
        // Intermediate per-task events are DROPPED — applying every event
        // would re-render the whole app tree ~7 times per second.
        const now = Date.now();
        if (now - this.lastProgressApply < 300) return;
        this.lastProgressApply = now;
        this.setState({ syncProgress: progress });
      }),
      // Conflict flow: the local copy was kept as a backup, the server
      // version now sits under the original name (req. remote-5).
      listen("sync-conflict", (event) => {
        const p = event.payload as { file: string; backup: string };
        this.pushNotice(
          `Conflict: your local copy of ${p.file} was kept as ${p.backup} — ` +
            `the version from OneDrive is now in place.`,
        );
      }),
      // Restore flow: a deleted local file came back / a modified copy
      // was kept because the server copy changed (req. remote-7).
      listen("sync-conflict-restore", (event) => {
        const p = event.payload as { file: string; reason: string };
        this.pushNotice(`${p.file}: ${p.reason}`);
      }),
    );
    this.syncTokenTimer = window.setInterval(() => {
      if (this.state.syncRunning && this.state.user) {
        void this.refreshSyncToken();
      }
    }, 45 * 60 * 1000);
    void this.initializeAuth();
  }

  componentWillUnmount() {
    if (this.syncTokenTimer !== undefined) {
      window.clearInterval(this.syncTokenTimer);
    }
    if (this.progressHideTimer !== undefined) {
      window.clearTimeout(this.progressHideTimer);
    }
    for (const promise of this.unlisteners.splice(0)) {
      void promise.then((unlisten) => unlisten());
    }
  }

  /** Hand a fresh access token to the running sync engine. */
  private async refreshSyncToken(): Promise<void> {
    if (!this.state.user || !this.state.syncRunning) return;
    try {
      const accessToken = await acquireGraphToken(this.state.user);
      await invoke("sync_set_token", { accessToken });
      void debug("[onedrive] sync token refreshed");
    } catch (error) {
      void debug(`[onedrive] sync token refresh failed: ${error}`);
    }
  }

  /** Push a sync notice: warning color, dismissable, auto-expire after
   * 30 s, at most 5 visible at once (req. remote-7 UI). */
  private pushNotice(text: string): void {
    const id = ++this.noticeId;
    const notice: SyncNotice = { id, kind: "warning", text };
    this.setState((prev) => ({
      notices: [...prev.notices, notice].slice(-5),
    }));
    window.setTimeout(() => this.removeNotice(id), 30_000);
  }

  private removeNotice(id: number): void {
    this.setState((prev) => ({
      notices: prev.notices.filter((n) => n.id !== id),
    }));
  }

  /** Full re-sync: drop the manifest, task pool, delta links and hash
   * history; the engine rebuilds everything from a two-sided full walk
   * (req. parity-9 / local-storage-2). */
  private handleFullResync = async (): Promise<void> => {
    const ok = await confirmDialog(
      "Full re-sync rebuilds the local sync state from scratch " +
        "(all files are compared again with OneDrive). This can take a " +
        "while and does not delete any files. Continue?",
      { title: "Full re-sync", kind: "warning" },
    );
    if (!ok) return;
    try {
      await invoke("sync_resync");
      void debug("[onedrive] full re-sync requested");
    } catch (error) {
      void debug(`[onedrive] full re-sync failed: ${error}`);
    }
  };

  /** Start/pause the background file sync; persisted across restarts. */
  private handleToggleSync = (): void => {
    const next = !this.state.syncRunning;
    this.setState({ syncRunning: next, syncError: "" });
    void setSetting(SYNC_RUNNING_SETTING_KEY, next);
    void debug(`[onedrive] sync ${next ? "started" : "paused"}`);
    if (next) {
      void this.startSyncEngine();
    } else {
      void this.stopSyncEngine();
    }
  };

  /** Collect the sync context the engine needs from the Tauri store. */
  private async syncEngineSettings(): Promise<SyncEngineSettings> {
    const dirs =
      (await getSetting<Record<string, string>>(SYNC_DIRS_SETTING_KEY)) ?? {};
    return {
      myFilesDir: dirs["my-files"] ?? null,
      sharedWithMeDir: dirs["shared-with-me"] ?? null,
      excludedIds: (await getSetting<string[]>(UNCHECKED_SETTING_KEY)) ?? [],
    };
  }

  /** Start the Rust background sync engine (token + settings). */
  private async startSyncEngine(): Promise<void> {
    if (!this.state.user) return;
    try {
      const accessToken = await acquireGraphToken(this.state.user);
      await invoke("sync_start", {
        accessToken,
        settings: await this.syncEngineSettings(),
      });
    } catch (error) {
      void debug(`[onedrive] sync engine start failed: ${error}`);
    }
  }

  private async stopSyncEngine(): Promise<void> {
    try {
      await invoke("sync_stop");
    } catch (error) {
      void debug(`[onedrive] sync engine stop failed: ${error}`);
    }
  }

  private async initializeAuth(): Promise<void> {
    try {
      const user = await initializeMsal();
      this.setState({ user, authBusy: false });
      if (user) {
        this.postSignIn(user);
        return;
      }
      // No cached account: restore the Entra session silently in the
      // BACKGROUND — the sign-in button must stay clickable immediately
      // (blocking the UI on hidden-iframe round-trips left it spinning
      // with invisible text for a minute on slow networks).
      void this.restoreSessionInBackground();
    } catch (error) {
      this.setState({
        authError: error instanceof Error ? error.message : String(error),
        authBusy: false,
      });
    }
  }

  /** Everything that happens once an account is available. */
  private postSignIn(user: AccountInfo): void {
    // Warm the Rust-side shared list right after sign-in so the
    // "Shared with me" view opens instantly later.
    preloadSharedList(user);
    // If sync was running before the restart, restart the engine.
    void (async () => {
      const running = await getSetting<boolean>(SYNC_RUNNING_SETTING_KEY);
      if (running === true) {
        this.setState({ syncRunning: true });
        void this.startSyncEngine();
      }
      void this.restoreSyncDirs();
    })();
    void (async () => {
      try {
        const token = await acquireGraphToken(user);
        await Promise.allSettled([
          this.loadAvatar(token),
          this.loadProfileName(token),
          this.loadWebUrl(token),
        ]);
      } catch (error) {
        void debug(`[onedrive] profile load failed: ${error}`);
      }
    })();
  }

  /** Background silent-SSO restore: upgrades the sign-in screen to the
   * signed-in UI when the session comes back. */
  private async restoreSessionInBackground(): Promise<void> {
    const restored = await restoreSessionSilently();
    if (restored && !this.state.user) {
      this.setState({ user: restored, authError: "" });
      this.postSignIn(restored);
    }
  }

  /** Restore the per-view sync folder targets from the Tauri store. */
  private async restoreSyncDirs(): Promise<void> {
    const stored = await getSetting<SyncDirs>(SYNC_DIRS_SETTING_KEY);
    if (stored) {
      this.setState({ syncDirs: stored });
    }
  }

  /** Native directory picker; stores the target for the active view. */
  private handleChooseSyncDir = async (): Promise<void> => {
    const view = this.state.currentView;
    try {
      const selected = await openFileDialog({
        directory: true,
        multiple: false,
        title: `Choose sync folder — ${
          view === "my-files" ? "My files" : "Shared with me"
        }`,
      });
      if (typeof selected === "string") {
        const next: SyncDirs = { ...this.state.syncDirs, [view]: selected };
        this.setState({ syncDirs: next });
        void setSetting(SYNC_DIRS_SETTING_KEY, next);
        void debug(`[onedrive] sync folder for ${view}: ${selected}`);
      }
    } catch (error) {
      void debug(`[onedrive] folder picker failed: ${error}`);
    }
  };

  /** Clear the sync folder of the active view. The engine keeps running:
   * the cleared view stops syncing (skipped on the next pass), while the
   * other view continues. */
  private handleClearSyncDir = async (): Promise<void> => {
    const view = this.state.currentView;
    const next: SyncDirs = { ...this.state.syncDirs };
    delete next[view];
    this.setState({ syncDirs: next, syncError: "" });
    void setSetting(SYNC_DIRS_SETTING_KEY, next);

    // Hot-update the running engine so the cleared view stops syncing
    // right away; the other view is unaffected.
    if (!this.state.syncRunning) return;
    try {
      const excludedIds =
        (await getSetting<string[]>(UNCHECKED_SETTING_KEY)) ?? [];
      await invoke("sync_update_settings", {
        settings: {
          myFilesDir: next["my-files"] ?? null,
          sharedWithMeDir: next["shared-with-me"] ?? null,
          excludedIds,
        },
      });
      void debug(`[onedrive] sync folder cleared for ${view}; engine updated`);
    } catch (error) {
      void debug(`[onedrive] sync settings update failed: ${error}`);
    }
  };

  private static readonly AVATAR_CACHE_KEY = "onedrive:avatar";
  private static readonly USER_NAME_CACHE_KEY = "onedrive:user-name";
  private static readonly WEB_URL_CACHE_KEY = "onedrive:web-url";

  /** OneDrive home screen URL (drive webUrl from Graph), cached for
   * instant availability after restarts. */
  private async loadWebUrl(token: string): Promise<void> {
    try {
      const cached = window.localStorage.getItem(App.WEB_URL_CACHE_KEY);
      if (cached) this.setState({ webUrl: cached });
      const res = await fetch(
        "https://graph.microsoft.com/v1.0/me/drive?$select=webUrl",
        { headers: { Authorization: `Bearer ${token}` } },
      );
      if (!res.ok) throw new Error(`drive -> ${res.status}`);
      const drive = await res.json();
      const webUrl = (drive.webUrl as string | undefined) ?? null;
      if (webUrl) {
        window.localStorage.setItem(App.WEB_URL_CACHE_KEY, webUrl);
        this.setState({ webUrl });
      }
    } catch (error) {
      void debug(`[onedrive] web url load failed: ${error}`);
    }
  }

  /** Open the OneDrive home screen in the HOST's browser via the
   * system call (portal through the mounted D-Bus session). */
  private handleOpenInBrowser = async (): Promise<void> => {
    const url = this.state.webUrl ?? "https://onedrive.live.com/";
    try {
      await invoke("open_url_externally", { url });
      void debug(`[onedrive] opened OneDrive home: ${url}`);
    } catch (error) {
      void debug(`[onedrive] open in browser failed: ${error}`);
    }
  };

  /** Profile photo (96×96) from Microsoft Graph, cached as a data URL so
   * it shows instantly on restart. Falls back to an initial-letter avatar. */
  private async loadAvatar(token: string): Promise<void> {
    try {
      const cached = window.localStorage.getItem(App.AVATAR_CACHE_KEY);
      if (cached) this.setState({ avatar: cached });
      const res = await fetch(
        "https://graph.microsoft.com/v1.0/me/photos/96x96/$value",
        { headers: { Authorization: `Bearer ${token}` } },
      );
      if (!res.ok) throw new Error(`photo -> ${res.status}`);
      const blob = await res.blob();
      const dataUrl = await new Promise<string>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result as string);
        reader.onerror = () => reject(new Error("photo decode failed"));
        reader.readAsDataURL(blob);
      });
      window.localStorage.setItem(App.AVATAR_CACHE_KEY, dataUrl);
      this.setState({ avatar: dataUrl });
    } catch (error) {
      void debug(`[onedrive] avatar load failed: ${error}`);
    }
  }

  /** Human-readable name (displayName) from Graph, cached for instant
   * display on restart. Falls back to the email/UPN. */
  private async loadProfileName(token: string): Promise<void> {
    try {
      const cached = window.localStorage.getItem(App.USER_NAME_CACHE_KEY);
      if (cached) this.setState({ userName: cached });
      const res = await fetch(
        "https://graph.microsoft.com/v1.0/me?$select=displayName",
        { headers: { Authorization: `Bearer ${token}` } },
      );
      if (!res.ok) throw new Error(`me -> ${res.status}`);
      const profile = await res.json();
      const name = (profile.displayName as string | undefined) ?? null;
      if (name) {
        window.localStorage.setItem(App.USER_NAME_CACHE_KEY, name);
        this.setState({ userName: name });
      }
    } catch (error) {
      void debug(`[onedrive] profile name load failed: ${error}`);
    }
  }

  private handleSignIn = async () => {
    this.setState({ authBusy: true, authError: "" });
    try {
      // loginRedirect navigates the webview away; on return,
      // componentDidMount -> initializeMsal picks up the session.
      await signIn();
    } catch (error) {
      this.setState({
        authError: error instanceof Error ? error.message : String(error),
        authBusy: false,
      });
    }
  };

  private handleSignOut = async () => {
    if (!this.state.user) return;
    this.setState({ authBusy: true, authError: "" });
    await this.stopSyncEngine();
    // Drop the previous account's cached profile data.
    window.localStorage.removeItem(App.AVATAR_CACHE_KEY);
    window.localStorage.removeItem(App.USER_NAME_CACHE_KEY);
    window.localStorage.removeItem(App.WEB_URL_CACHE_KEY);
    this.setState({ avatar: null, userName: null, webUrl: null });
    try {
      await signOut(this.state.user);
    } catch (error) {
      this.setState({
        authError: error instanceof Error ? error.message : String(error),
        authBusy: false,
      });
    }
  };

  renderMicrosoftAuth() {
    if (this.state.user) {
      return (
        <>
          <ProfileRow
            user={this.state.user}
            userName={this.state.userName}
            avatar={this.state.avatar}
            authBusy={this.state.authBusy}
            syncRunning={this.state.syncRunning}
            syncDirs={this.state.syncDirs}
            currentView={this.state.currentView}
            onToggleSync={this.handleToggleSync}
            onSignOut={this.handleSignOut}
            onOpenInBrowser={() => void this.handleOpenInBrowser()}
            onChooseSyncDir={() => void this.handleChooseSyncDir()}
            onClearSyncDir={() => void this.handleClearSyncDir()}
            onResync={() => void this.handleFullResync()}
          />
          <OneDriveBrowser
            user={this.state.user}
            syncRunning={this.state.syncRunning}
            syncDirs={this.state.syncDirs}
            onViewChange={(view) => this.setState({ currentView: view })}
          />
          {this.state.syncError && (
            <Notification color="danger">
              Sync error: {this.state.syncError}
            </Notification>
          )}
        </>
      );
    }

    return (
      <>
        <Form.Field style={{ display: "flex", justifyContent: "center" }}>
          <Button
            color="primary"
            size="large"
            onClick={this.handleSignIn}
            loading={this.state.authBusy}
            disabled={!msalConfigured}
          >
            <Icon>
              <FaMicrosoft />
            </Icon>
            <span>Sign in with Microsoft</span>
          </Button>
        </Form.Field>
        {!msalConfigured && (
          <Notification color="warning">
            Sign-in is disabled: set VITE_AZURE_CLIENT_ID in .env.local
            (see src/auth/msal.ts).
          </Notification>
        )}
      </>
    );
  }

  render() {
    const frameStyle = {
      padding: "0.5rem 0.5rem",
      height: "100vh",
      boxSizing: "border-box" as const,
      display: "flex",
      flexDirection: "column",
      overflow: "hidden",
    };

    // Signed in: left-aligned, fixed-height app layout — only the file
    // list scrolls.
    if (this.state.user) {
      return (
        <Section style={frameStyle}>
          <div
            style={{
              display: "flex",
              flexDirection: "column",
              flex: 1,
              minHeight: 0,
              width: "100%",
            }}
          >
            {this.renderMicrosoftAuth()}
            {this.state.syncError && (
              <Notification
                color="danger"
                style={{ flexShrink: 0, marginBottom: 0 }}
              >
                Sync error: {this.state.syncError}
              </Notification>
            )}
          </div>
          {/* Sync notices (conflict / restore): warning stack above the
              status bar, newest last, dismissable, auto-expiring. */}
          {this.state.notices.length > 0 && (
            <div className="breeze-notices">
              {this.state.notices.map((notice) => (
                <Notification
                  key={notice.id}
                  color={notice.kind}
                  className="breeze-notice"
                >
                  <span className="breeze-notice-text">{notice.text}</span>
                  <button
                    type="button"
                    className="breeze-notice-close"
                    aria-label="Dismiss"
                    onClick={() => this.removeNotice(notice.id)}
                  >
                    ×
                  </button>
                </Notification>
              ))}
            </div>
          )}
          <StatusBar
            syncRunning={this.state.syncRunning}
            current={this.state.syncCurrent}
            progress={this.state.syncProgress}
          />
        </Section>
      );
    }

    // Signed out: the sign-in screen, centered in the window on BOTH
    // axes (a plain flex wrapper — no Bulma Section padding/interference).
    return (
      <div
        style={{
          height: "100vh",
          boxSizing: "border-box",
          display: "flex",
          flexDirection: "column",
          alignItems: "center",
          justifyContent: "center",
          background: "var(--breeze-bg)",
        }}
      >
        <div
          style={{
            display: "flex",
            flexDirection: "column",
            alignItems: "center",
            gap: "1rem",
          }}
        >
          {this.renderMicrosoftAuth()}
          {this.state.authError && (
            <Notification color="danger">{this.state.authError}</Notification>
          )}
        </div>
      </div>
    );
  }
}
