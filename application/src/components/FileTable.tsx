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

import { type JSX } from "preact";
import type { DriveItem } from "../components/graph";
import { formatSize, isFolder, itemKey, itemSize } from "../components/graph";
import {
  FaCheckCircle,
  FaCloudDownloadAlt,
  FaDownload,
  FaFile,
  FaFolderOpen,
  FaSortDown,
  FaSortUp,
} from "react-icons/fa";
import { Button, Icon, Table, Tag } from "react-bulma-components";

export type SortKey = "name" | "size" | "modified";
export type SortDir = "asc" | "desc";

export interface FileTableProps {
  items: DriveItem[];
  sortBy: SortKey;
  sortDir: SortDir;
  onSort: (key: SortKey) => void;
  uncheckedIds: string[];
  allChecked: boolean;
  onToggleAll: () => void;
  // Body-only props: unused when part="header" (the standalone header
  // table renders no rows).
  searchMode?: boolean;
  localPresence?: Record<string, boolean>;
  getRelPath?: (item: DriveItem) => string;
  displayName?: (item: DriveItem) => string;
  onToggleItem?: (item: DriveItem, checked: boolean) => void;
  onRowClick?: (item: DriveItem) => void;
  onRowHover?: (e: JSX.TargetedMouseEvent<HTMLTableRowElement>, text: string) => void;
  onRowHoverLeave?: () => void;
  downloading?: Record<string, boolean>;
  onDownload?: (item: DriveItem) => void;
  canDownload?: (item: DriveItem) => boolean;
  /** Progressive reveal: render only the first `limit` rows. The list
   * grows in cheap chunks — the sidebar reacts on the FIRST frame even
   * for ~900-row lists (one huge table layout freezes the window in
   * WebKitGTK for seconds). */
  limit?: number;
}

/** The file listing table: sorting, per-row sync checkboxes, local
 * presence icons, truncated names with tooltips and the download action. */
export function FileTable(props: FileTableProps & {
  part: "header" | "body";
}) {
  const dir = props.sortDir === "asc" ? 1 : -1;
  const sorted = [...props.items].sort((a, b) => {
    // Folders always come first (file-manager convention).
    const fa = isFolder(a) ? 0 : 1;
    const fb = isFolder(b) ? 0 : 1;
    if (fa !== fb) return fa - fb;
    let cmp = 0;
    if (props.sortBy === "size") {
      cmp = itemSize(a) - itemSize(b);
    } else if (props.sortBy === "modified") {
      cmp =
        (Date.parse(a.lastModifiedDateTime ?? "") || 0) -
        (Date.parse(b.lastModifiedDateTime ?? "") || 0);
    } else {
      cmp = (a.name ?? "").localeCompare(b.name ?? "", undefined, {
        sensitivity: "base",
      });
    }
    return cmp * dir;
  });
  // The header table carries no rows (items=[]) — its check-all state
  // comes from the parent, computed against the REAL listing. The
  // fallback (for a hypothetical combined render) derives it from the
  // rows themselves.
  const allChecked =
    props.allChecked ||
    (sorted.length > 0 &&
      sorted.every((item) => !props.uncheckedIds.includes(itemKey(item))));

  // Body-only props with safe defaults (the header table renders no
  // rows, so these are never used there).
  const {
    searchMode = false,
    localPresence = {},
    getRelPath = (item) => item.id ?? "",
    displayName = (item) => item.name ?? "",
    downloading = {},
    canDownload: canDownloadFn = () => false,
    onToggleItem = () => {},
    onRowClick = () => {},
    onRowHover = () => {},
    onRowHoverLeave = () => {},
    onDownload = () => {},
    limit,
  } = props;

  const th = (key: SortKey, label: string, className?: string) => (
    <th
      className={className}
      style={{ cursor: "pointer", userSelect: "none" }}
      onClick={() => props.onSort(key)}
    >
      {label}{" "}
      {props.sortBy === key &&
        (props.sortDir === "asc" ? <FaSortUp /> : <FaSortDown />)}
    </th>
  );

  // part="header" | "body" | "full": the header renders OUTSIDE the
  // scroll container (the scrollbar then never reaches it), so the table
  // is split into two tables sharing a fixed column layout.
  const colgroup = (
    <colgroup>
      <col style={{ width: "48px" }} />
      <col style={{ width: "48px" }} />
      <col />
      <col style={{ width: "110px" }} />
      <col style={{ width: "170px" }} />
    </colgroup>
  );
  const tableClass = "table breeze-filetable is-fullwidth";
  const headerTable = (
    <Table size="narrow" className={tableClass}>
      {colgroup}
      <thead>
        <tr>
          <th>
            <label
              className="breeze-switch"
              title="Include all listed items in sync"
            >
              <input
                type="checkbox"
                checked={allChecked}
                onChange={() => props.onToggleAll()}
              />
              <span className="breeze-switch-track" aria-hidden="true" />
            </label>
          </th>
          <th title="Present in the local sync folder">Local</th>
          {th("name", "Name")}
          {th("size", "Size")}
          {/* Hidden together with the body cells (hide-narrow) so the
              header never shows a column the rows dropped. */}
          {th("modified", "Modified", "hide-narrow")}
        </tr>
      </thead>
    </Table>
  );
  const bodyTable = (
    <Table size="narrow" striped hoverable className={tableClass}>
      {colgroup}
      <tbody>
        {sorted.slice(0, limit ?? sorted.length).map((item) => {
          const key = itemKey(item);
          const unchecked = props.uncheckedIds.includes(key);
          const relPath = getRelPath(item);
          const local = localPresence[relPath] ?? false;
          const canDownload =
            !searchMode && !isFolder(item) && canDownloadFn(item);
          return (
            <tr
              key={key}
              onClick={() => onRowClick(item)}
              onMouseEnter={(e) => onRowHover(e, item.name ?? "")}
              onMouseLeave={() => onRowHoverLeave()}
              style={{ cursor: "pointer", opacity: unchecked ? 0.45 : 1 }}
            >
              <td onClick={(e) => e.stopPropagation()}>
                <label
                  className="breeze-switch"
                  title={
                    unchecked ? "Excluded from sync" : "Included in sync"
                  }
                >
                  <input
                    type="checkbox"
                    checked={!unchecked}
                    onChange={(e) =>
                      onToggleItem(item, e.currentTarget.checked)
                    }
                  />
                  <span className="breeze-switch-track" aria-hidden="true" />
                </label>
              </td>
              <td>
                {searchMode ? (
                  <Icon
                    color="info"
                    title="Search result (location-independent)"
                  >
                    <FaCloudDownloadAlt />
                  </Icon>
                ) : local ? (
                  <Icon color="success" title="Present in the local sync folder">
                    <FaCheckCircle />
                  </Icon>
                ) : (
                  <Icon color="info" title="Not downloaded yet (cloud only)">
                    <FaCloudDownloadAlt />
                  </Icon>
                )}
              </td>
              <td className="breeze-name-cell">
                <Icon style={{ marginRight: "0.5rem" }}>
                  {isFolder(item) ? <FaFolderOpen /> : <FaFile />}
                </Icon>
                <span className="breeze-name-text" title={item.name}>
                  {displayName(item)}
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
                {canDownload && (
                  <Button
                    size="small"
                    type="button"
                    loading={Boolean(downloading[key])}
                    title="Save a copy to disk"
                    aria-label="Save a copy to disk"
                    onClick={(e: JSX.TargetedMouseEvent<HTMLButtonElement>) => {
                      e.stopPropagation();
                      onDownload(item);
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
              <td>
                {isFolder(item)
                  ? item.folder?.childCount != null
                    ? `${item.folder.childCount} items`
                    : "—"
                  : formatSize(itemSize(item))}
              </td>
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
  );

  return props.part === "header" ? headerTable : bodyTable;
}