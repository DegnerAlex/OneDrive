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
import "./SyncFolderPicker.scss";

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
        className="sync-picker-label"
        title={this.displayName()}
      >
        <Icon>{this.viewIcon()}</Icon>
        {this.displayName()}
      </span>
    );
  }

  private chooseButton(dir: string | undefined, name: string) {
    return (
      <Button
        className="sync-picker-choose"
        onClick={this.props.onChoose}
        title={dir ?? "not set"}
      >
        <Icon>
          <FaDownload />
        </Icon>
        <span className="sync-picker-choose-text">{name}</span>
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
        <div className="notification is-warning sync-picker-warning">
          <div className="sync-picker-inner">
            {this.label()}
            {this.chooseButton(dir, name)}
            <div className="sync-picker-hint">
              No sync folder selected — choose one to enable synchronization.
            </div>
          </div>
        </div>
      );
    }

    return (
      <div className="sync-picker">
        {this.label()}
        <div className="sync-folder-pair">
          {this.chooseButton(dir, name)}
          <Button
            className="sync-folder-clear"
            type="button"
            title="Clear sync folder & stop sync"
            aria-label="Clear sync folder & stop sync"
            onClick={this.props.onClear}
          >
            <Icon>
              <FaTimes />
            </Icon>
          </Button>
        </div>
        <div className="sync-picker-path" title={fullPath}>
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