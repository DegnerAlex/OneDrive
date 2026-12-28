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

import { Component } from "preact";
import type { AuthUser } from "./graph";
import { FaGlobe, FaMicrosoft, FaPause, FaPlay, FaSyncAlt } from "react-icons/fa";
import { Button, Form, Icon } from "react-bulma-components";
import { SyncFolderPicker } from "./SyncFolderPicker";
import type { SourceView, SyncDirs } from "./graph";

interface ProfileRowProps {
  user: AuthUser;
  userName: string | null; // displayName from Graph
  avatar: string | null; // data URL of the profile photo
  authBusy: boolean;
  syncRunning: boolean;
  syncDirs: SyncDirs;
  currentView: SourceView;
  onToggleSync: () => void;
  onSignOut: () => void;
  onOpenInBrowser: () => void;
  onChooseSyncDir: () => void;
  onClearSyncDir: () => void;
  onResync: () => void;
}

/** Profile row: avatar, user name, sync/sign-out/open-in-browser buttons
 * and the sync-folder picker — indented by the sidebar width so it lines
 * up with the file list column. */
export class ProfileRow extends Component<ProfileRowProps> {
  private renderAvatar() {
    const initial = (
      this.props.userName ?? this.props.user.username ?? "?"
    ).charAt(0).toUpperCase();
    if (this.props.avatar) {
      return (
        <img
          src={this.props.avatar}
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

  private renderOpenInBrowser() {
    return (
      <Button
        color="light"
        onClick={this.props.onOpenInBrowser}
        title="Open OneDrive home in browser"
      >
        <Icon>
          <FaGlobe />
        </Icon>
        <span>Open in browser</span>
      </Button>
    );
  }

  render() {
    return (
      /* Indent the profile row by the sidebar width so it lines up with
         the file list column instead of hovering over the sidebar. */
      <Form.Field style={{ paddingLeft: "calc(43px + 0.75rem)" }}>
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
              title={this.props.userName ?? this.props.user.username}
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
              {this.props.userName ?? this.props.user.username}
            </div>
            <Button
              color={this.props.syncRunning ? "danger" : "primary"}
              onClick={this.props.onToggleSync}
            >
              <Icon>
                {this.props.syncRunning ? <FaPause /> : <FaPlay />}
              </Icon>
              <span>{this.props.syncRunning ? "Pause" : "Start"}</span>
            </Button>
            {this.renderOpenInBrowser()}
            <Button
              color="light"
              onClick={this.props.onResync}
              title="Rebuild the local sync state from scratch (compare every file with OneDrive again)"
            >
              <Icon>
                <FaSyncAlt />
              </Icon>
              <span>Full re-sync</span>
            </Button>
            <Button
              color="light"
              onClick={this.props.onSignOut}
              loading={this.props.authBusy}
            >
              <Icon>
                <FaMicrosoft />
              </Icon>
              <span>Sign out</span>
            </Button>
          </div>
          <SyncFolderPicker
            currentView={this.props.currentView}
            syncDirs={this.props.syncDirs}
            onChoose={this.props.onChooseSyncDir}
            onClear={this.props.onClearSyncDir}
          />
        </div>
      </Form.Field>
    );
  }
}