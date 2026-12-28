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

import { FaCheckCircle, FaDownload, FaSearch, FaUpload } from "react-icons/fa";
import { Icon } from "react-bulma-components";
import type { JSX } from "preact";
import "./StatusBar.scss";

/** What the engine reports as the file currently being transferred or
 * scanned. */
export interface SyncCurrent {
  dir: "down" | "up" | "scan";
  file: string;
}

/** Synchronization progress for the status bar: `percent === null` means
 * the engine is scanning (nothing measurable yet — indeterminate bar). */
export interface SyncProgress {
  percent: number | null;
  done: number;
  total: number;
  phase: "analyze" | "transfer" | "idle";
}

interface StatusBarProps {
  syncRunning: boolean;
  current: SyncCurrent | null;
  progress: SyncProgress | null;
}

function currentIcon(dir: SyncCurrent["dir"]): JSX.Element {
  return dir === "down" ? (
    <FaDownload />
  ) : dir === "up" ? (
    <FaUpload />
  ) : (
    <FaSearch />
  );
}

function currentText({ dir, file }: SyncCurrent): string {
  return dir === "down"
    ? `Downloading ${file}`
    : dir === "up"
      ? `Uploading ${file}`
      : `Scanning ${file}`;
}

/** The progress overlay: a full-width track pinned to the status bar's
 * bottom edge, with the percent number centered inside the bar. Hidden
 * entirely while idle. */
function renderProgress(progress: SyncProgress): JSX.Element {
  const indeterminate = progress.percent === null;
  return (
    <>
      <div
        className="breeze-progress-track"
        title={
          progress.total > 0
            ? `${progress.done} of ${progress.total}`
            : "Scanning…"
        }
      >
        <div
          className={`breeze-progress-fill${
            indeterminate ? " breeze-progress-fill-indeterminate" : ""
          }`}
          style={
            indeterminate ? undefined : { width: `${progress.percent}%` }
          }
        />
      </div>
      {!indeterminate && (
        <span className="breeze-progress-label">{progress.percent} %</span>
      )}
    </>
  );
}

/** Bottom status bar (Breeze style): shows the file the sync engine is
 * transferring right now (or scanning), plus a full-width progress bar
 * overlaying the text with the percent number centered. */
export function StatusBar({ syncRunning, current, progress }: StatusBarProps) {
  const showProgress = progress !== null && progress.phase !== "idle";
  return (
    <div className="breeze-statusbar">
      <Icon
        size="small"
        className={current ? "breeze-statusbar-active" : undefined}
      >
        {current ? currentIcon(current.dir) : <FaCheckCircle />}
      </Icon>
      <span>
        {current
          ? currentText(current)
          : syncRunning
            ? "Watching for changes…"
            : "Sync stopped"}
      </span>
      {showProgress && renderProgress(progress)}
    </div>
  );
}