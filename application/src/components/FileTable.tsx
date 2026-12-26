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
  searchMode: boolean;
  sortBy: SortKey;
  sortDir: SortDir;
  onSort: (key: SortKey) => void;
  localPresence: Record<string, boolean>;
  getRelPath: (item: DriveItem) => string;
  displayName: (item: DriveItem) => string;
  uncheckedIds: string[];
  allChecked: boolean;
  onToggleAll: () => void;
  onToggleItem: (item: DriveItem, checked: boolean) => void;
  onRowClick: (item: DriveItem) => void;
  onRowHover: (e: JSX.TargetedMouseEvent<HTMLTableRowElement>, text: string) => void;
  onRowHoverLeave: () => void;
  downloading: Record<string, boolean>;
  onDownload: (item: DriveItem) => void;
  canDownload: (item: DriveItem) => boolean;
}

/** The file listing table: sorting, per-row sync checkboxes, local
 * presence icons, truncated names with tooltips and the download action. */
export function FileTable(props: FileTableProps) {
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
  const allChecked =
    sorted.length > 0 &&
    sorted.every((item) => !props.uncheckedIds.includes(itemKey(item)));

  const th = (key: SortKey, label: string) => (
    <th style={{ cursor: "pointer", userSelect: "none" }} onClick={() => props.onSort(key)}>
      {label}{" "}
      {props.sortBy === key &&
        (props.sortDir === "asc" ? <FaSortUp /> : <FaSortDown />)}
    </th>
  );

  return (
    <Table size="narrow" striped hoverable>
      <thead>
        <tr>
          <th style={{ width: "48px" }}>
            <input
              type="checkbox"
              title="Include all listed items in sync"
              checked={allChecked}
              onChange={() => props.onToggleAll()}
            />
          </th>
          <th style={{ width: "48px" }} title="Present in the local sync folder">
            Local
          </th>
          {th("name", "Name")}
          {th("size", "Size")}
          {th("modified", "Modified")}
        </tr>
      </thead>
      <tbody>
        {sorted.map((item) => {
          const key = itemKey(item);
          const unchecked = props.uncheckedIds.includes(key);
          const relPath = props.getRelPath(item);
          const local = props.localPresence[relPath] ?? false;
          const canDownload =
            !props.searchMode && !isFolder(item) && props.canDownload(item);
          return (
            <tr
              key={key}
              onClick={() => props.onRowClick(item)}
              onMouseEnter={(e) => props.onRowHover(e, item.name ?? "")}
              onMouseLeave={() => props.onRowHoverLeave()}
              style={{ cursor: "pointer", opacity: unchecked ? 0.45 : 1 }}
            >
              <td onClick={(e) => e.stopPropagation()}>
                <input
                  type="checkbox"
                  checked={!unchecked}
                  title={unchecked ? "Excluded from sync" : "Included in sync"}
                  onChange={(e) => props.onToggleItem(item, e.currentTarget.checked)}
                />
              </td>
              <td>
                {props.searchMode ? (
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
                  {props.displayName(item)}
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
                    loading={Boolean(props.downloading[key])}
                    title="Save a copy to disk"
                    aria-label="Save a copy to disk"
                    onClick={(e: JSX.TargetedMouseEvent<HTMLButtonElement>) => {
                      e.stopPropagation();
                      props.onDownload(item);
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
  );
}
