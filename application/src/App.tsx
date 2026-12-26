import { Component } from "preact";
import type { AccountInfo } from "@azure/msal-browser";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { FaGlobe, FaMicrosoft, FaPause, FaPlay } from "react-icons/fa";
import { debug } from "@tauri-apps/plugin-log";
import {
  Button,
  Container,
  Form,
  Icon,
  Notification,
  Section,
} from "react-bulma-components";
import {
  acquireGraphToken,
  initializeMsal,
  msalConfigured,
  signIn,
  signOut,
} from "./auth/msal";
import { preloadSharedList } from "./graph";
import { getSetting, setSetting } from "./storage";
import OneDriveBrowser, { type SyncDirs } from "./onedrive/Browser";
import { SyncFolderPicker } from "./SyncFolderPicker";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";

// Tauri store key: whether the background file sync should be running.
const SYNC_RUNNING_SETTING_KEY = "syncRunning";
const SYNC_DIRS_SETTING_KEY = "syncDirs";
const UNCHECKED_SETTING_KEY = "uncheckedSyncIds";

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
}

export default class App extends Component<AppProps, AppState> {
  state: AppState = {
    user: null,
    authError: "",
    authBusy: msalConfigured,
    syncRunning: false,
    syncError: "",
    avatar: null,
    userName: null,
    webUrl: null,
    syncDirs: {},
    currentView: "my-files",
  };

  // Timer id lives outside state: it never affects rendering.
  private syncTokenTimer?: number;
  private unlisteners: Promise<() => void>[] = [];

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
      // Warm the Rust-side shared list right after sign-in so the
      // "Shared with me" view opens instantly later.
      if (user) {
        preloadSharedList(user);
        // If sync was running before the restart, restart the engine.
        const running = await getSetting<boolean>(SYNC_RUNNING_SETTING_KEY);
        if (running === true) {
          this.setState({ syncRunning: true });
          void this.startSyncEngine();
        }
        void this.loadAvatar(user);
        void this.loadProfileName(user);
        void this.loadWebUrl(user);
        void this.restoreSyncDirs();
      }
    } catch (error) {
      this.setState({
        authError: error instanceof Error ? error.message : String(error),
        authBusy: false,
      });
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
          view === "my-files" ? "Private files" : "Shared files"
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
  private async loadWebUrl(user: AccountInfo): Promise<void> {
    try {
      const cached = window.localStorage.getItem(App.WEB_URL_CACHE_KEY);
      if (cached) this.setState({ webUrl: cached });
      const token = await acquireGraphToken(user);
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

  /** Small globe button in the profile row. */
  private renderOpenInBrowser() {
    return (
      <Button
        color="light"
        onClick={() => void this.handleOpenInBrowser()}
        title="Open OneDrive home in browser"
      >
        <Icon>
          <FaGlobe />
        </Icon>
        <span>Open in browser</span>
      </Button>
    );
  }

  /** Profile photo (96×96) from Microsoft Graph, cached as a data URL so
   * it shows instantly on restart. Falls back to an initial-letter avatar. */
  private async loadAvatar(user: AccountInfo): Promise<void> {
    try {
      const cached = window.localStorage.getItem(App.AVATAR_CACHE_KEY);
      if (cached) this.setState({ avatar: cached });
      const token = await acquireGraphToken(user);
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
  private async loadProfileName(user: AccountInfo): Promise<void> {
    try {
      const cached = window.localStorage.getItem(App.USER_NAME_CACHE_KEY);
      if (cached) this.setState({ userName: cached });
      const token = await acquireGraphToken(user);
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
    try {
      await signOut(this.state.user);
    } catch (error) {
      this.setState({
        authError: error instanceof Error ? error.message : String(error),
        authBusy: false,
      });
    }
  };

  /** Avatar: profile photo or an initial-letter fallback. */
  private renderAvatar() {
    const initial = (
      this.state.userName ?? this.state.user?.username ?? "?"
    ).charAt(0).toUpperCase();
    if (this.state.avatar) {
      return (
        <img
          src={this.state.avatar}
          alt="avatar"
          className="breeze-avatar"
          referrerPolicy="no-referrer"
        />
      );
    }
    return (
      <div className="breeze-avatar breeze-avatar-fallback" aria-label="avatar">
        {initial}
      </div>
    );
  }

  renderMicrosoftAuth() {
    if (this.state.user) {
      return (
        <>
          {/* Indent the profile row by the sidebar width so it lines up
              with the file list column instead of hovering over the sidebar. */}
          <Form.Field
            style={{ paddingLeft: "calc(64px + 0.75rem)" }}
          >
            <div
              style={{
                display: "flex",
                alignItems: "center",
                justifyContent: "flex-start",
                gap: "1.25rem",
                width: "100%",
              }}
            >
              {this.renderAvatar()}
              <div
                style={{
                  display: "flex",
                  flexDirection: "column",
                  alignItems: "flex-start",
                  gap: "0.5rem",
                  minWidth: 0,
                }}
              >
                <div
                  title={this.state.userName ?? this.state.user.username}
                  style={{
                    fontWeight: 600,
                    fontSize: "1.5em",
                    color: "var(--breeze-text, #232629)",
                    maxWidth: "420px",
                    whiteSpace: "nowrap",
                    overflow: "hidden",
                    textOverflow: "ellipsis",
                  }}
                >
                  {this.state.userName ?? this.state.user.username}
                </div>
                <Button
                  color={this.state.syncRunning ? "danger" : "primary"}
                  onClick={this.handleToggleSync}
                >
                  <Icon>
                    {this.state.syncRunning ? <FaPause /> : <FaPlay />}
                  </Icon>
                  <span>{this.state.syncRunning ? "Pause" : "Start"}</span>
                </Button>
                {this.renderOpenInBrowser()}
                <Button
                  color="light"
                  onClick={this.handleSignOut}
                  loading={this.state.authBusy}
                >
                  <Icon>
                    <FaMicrosoft />
                  </Icon>
                  <span>Sign out</span>
                </Button>
              </div>
              <SyncFolderPicker
                  currentView={this.state.currentView}
                  syncDirs={this.state.syncDirs}
                  onChoose={() => void this.handleChooseSyncDir()}
                  onClear={() => void this.handleClearSyncDir()}
                />
            </div>
          </Form.Field>
          <OneDriveBrowser
            user={this.state.user}
            syncRunning={this.state.syncRunning}
            syncDirs={this.state.syncDirs}
            currentView={this.state.currentView}
            onViewChange={(view) => this.setState({ currentView: view })}
          />
        </>
      );
    }

    return (
      <>
        <Form.Field>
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
        </Section>
      );
    }

    // Signed out: centered sign-in screen.
    return (
      <Section
        style={{
          ...frameStyle,
          height: "100vh",
          justifyContent: "center",
        }}
      >
        <Container textAlign="centered">
          {this.renderMicrosoftAuth()}
          {this.state.authError && (
            <Notification color="danger">{this.state.authError}</Notification>
          )}
        </Container>
      </Section>
    );
  }
}
