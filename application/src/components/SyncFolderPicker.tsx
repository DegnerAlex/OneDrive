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
import { FaDownload, FaFolder, FaShareAlt, FaTimes } from "react-icons/fa";
import { Button, Icon } from "react-bulma-components";
import type { SourceView, SyncDirs } from "./graph";

function baseName(path: string): string {
  const parts = path.split("/").filter(Boolean);
  return parts.length ? parts[parts.length - 1] : path;
}

interface SyncFolderPickerProps {
  currentView: SourceView;
  syncDirs: SyncDirs;
  onChoose: () => void;
  onClear: () => void;
}

/** Label + [choose folder | clear] button pair + absolute path hint for
 * the active sidebar view. Both buttons form one joined Breeze control.
 * When no folder is selected, the whole block is wrapped in a warning.
 *
 * ALL parts derive from ONE value (`dir`) computed in render() — the
 * button text is always the base name of the same path the hint shows,
 * so the two can never disagree (an empty-string dir counts as
 * "not set" everywhere). */
export class SyncFolderPicker extends Component<SyncFolderPickerProps> {
  private displayName(): string {
    return this.props.currentView === "my-files"
      ? "My files"
      : "Shared with me";
  }

  private viewIcon() {
    return this.props.currentView === "my-files" ? (
      <FaFolder />
    ) : (
      <FaShareAlt />
    );
  }

  private label() {
    return (
      <span
        style={{
          fontSize: "1.25em",
          color: "var(--breeze-text, #232629)",
          whiteSpace: "nowrap",
          overflow: "hidden",
          textOverflow: "ellipsis",
          maxWidth: 300,
          display: "flex",
          alignItems: "center",
        }}
        title={this.displayName()}
      >
        <Icon style={{ marginRight: "0.35rem" }}>{this.viewIcon()}</Icon>
        {this.displayName()}
      </span>
    );
  }

  private chooseButton(dir: string | undefined, name: string) {
    return (
      <Button
        style={{
          display: "flex",
          justifyContent: "center",
          height: "2.5em",
          fontSize: "1em",
          padding: "0 1rem",
          maxWidth: 300,
        }}
        onClick={this.props.onChoose}
        title={dir ?? "not set"}
      >
        <Icon>
          <FaDownload />
        </Icon>
        <span
          style={{
            overflow: "hidden",
            textOverflow: "ellipsis",
            whiteSpace: "nowrap",
          }}
        >
          {name}
        </span>
      </Button>
    );
  }

  render() {
    // An empty-string value counts as "not set" (?? alone would let ""
    // slip through and render an invisible hint below a "not set"
    // button).
    const dir = this.props.syncDirs[this.props.currentView] || undefined;
    const name = dir ? baseName(dir) : "not set";
    const fullPath = dir ?? "not set";

    // No folder selected: label + choose button + hint, all inside a
    // warning notification.
    if (!dir) {
      return (
        <div
          className="notification is-warning"
          style={{
            padding: "0.5rem 0.75rem",
            marginBottom: 0,
            borderRadius: 3,
            marginLeft: "auto",
            marginRight: "auto",
            // Stay inside the sync-folder column: shrink instead of
            // overlapping the avatar block.
            maxWidth: 300,
            minWidth: 0,
            boxSizing: "border-box",
          }}
        >
          <div
            style={{
              display: "inline-flex",
              flexDirection: "column",
              alignItems: "center",
              gap: "0.25rem",
            }}
          >
            {this.label()}
            {this.chooseButton(dir, name)}
            <div
              style={{
                fontSize: 12,
                textAlign: "center",
              }}
            >
              No sync folder selected — choose one to enable synchronization.
            </div>
          </div>
        </div>
      );
    }

    return (
      <div
        style={{
          display: "inline-flex",
          flexDirection: "column",
          alignItems: "flex-start",
          gap: "0.25rem",
          marginLeft: "auto",
          marginRight: "auto",
          minWidth: 0,
        }}
      >
        {this.label()}
        <div
          className="sync-folder-pair"
          style={{
            display: "flex",
            alignItems: "center",
            gap: 0,
            maxWidth: 300,
          }}
        >
          {this.chooseButton(dir, name)}
          <Button
            className="sync-folder-clear"
            type="button"
            title="Clear sync folder & stop sync"
            aria-label="Clear sync folder & stop sync"
            onClick={this.props.onClear}
            style={{
              background: "var(--breeze-border, #bdc3c7)",
              color: "var(--breeze-danger, #da4453)",
              flexShrink: 0,
              height: "2.5em",
              fontSize: "1em",
              padding: "0 0.5rem",
              borderTopLeftRadius: 0,
              borderBottomLeftRadius: 0,
            }}
          >
            <Icon
              style={{
                width: "1.33rem",
                height: "1.33rem",
                fontSize: "1.33rem",
                marginLeft: "0.125rem",
                marginRight: "0.125rem",
              }}
            >
              <FaTimes />
            </Icon>
          </Button>
        </div>
        <div
          style={{
            fontSize: 11,
            color: "var(--breeze-text-dim, #6e7479)",
            maxWidth: 300,
            whiteSpace: "nowrap",
            overflow: "hidden",
          }}
          title={fullPath}
        >
          {(() => {
            // Absolute path, middle-truncated for display only.
            return fullPath.length > 50
              ? `${fullPath.slice(0, 24)}...${fullPath.slice(-24)}`
              : fullPath;
          })()}
        </div>
      </div>
    );
  }
}