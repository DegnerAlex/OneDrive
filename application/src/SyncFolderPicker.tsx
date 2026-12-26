import { Component } from "preact";
import { FaDownload, FaFolder, FaShareAlt, FaTimes } from "react-icons/fa";
import { Button, Icon } from "react-bulma-components";
import type { SyncDirs } from "./onedrive/Browser";

export type SyncPickerView = "my-files" | "shared-with-me";

interface SyncFolderPickerProps {
  currentView: SyncPickerView;
  syncDirs: SyncDirs;
  onChoose: () => void;
  onClear: () => void;
}

function baseName(path: string | undefined): string | null {
  if (!path) return null;
  const parts = path.split("/").filter(Boolean);
  return parts.length ? parts[parts.length - 1] : path;
}

/** Label + [choose folder | clear] button pair + absolute path hint for
 * the active sidebar view. Both buttons form one joined Breeze control.
 * When no folder is selected, the whole block is wrapped in a warning. */
export class SyncFolderPicker extends Component<SyncFolderPickerProps> {
  // Measured width of the label: the choose button gets it as its
  // min-width (never narrower than the label), and the hint wraps
  // within it instead of widening the warning block.
  private labelRef: HTMLSpanElement | null = null;
  state = { labelWidth: null as number | null };

  componentDidMount() {
    this.measureLabel();
  }

  componentDidUpdate(prev: SyncFolderPickerProps) {
    if (prev.currentView !== this.props.currentView) {
      window.setTimeout(() => this.measureLabel(), 0);
    }
  }

  private measureLabel(): void {
    const width = this.labelRef?.offsetWidth ?? 0;
    if (width && width !== this.state.labelWidth) {
      this.setState({ labelWidth: width });
    }
  }

  private displayName(): string {
    return this.props.currentView === "my-files"
      ? "Private files"
      : "Shared files";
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
        ref={(el) => {
          this.labelRef = el as HTMLSpanElement | null;
        }}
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
        title={`Local folder: ${baseName(this.props.syncDirs[this.props.currentView]) ?? "not set"}`}
      >
        <Icon style={{ marginRight: "0.35rem" }}>{this.viewIcon()}</Icon>
        {this.displayName()}
      </span>
    );
  }

  private chooseButton() {
    const dir = this.props.syncDirs[this.props.currentView];
    // 5% wider than the label above.
    const width = this.state.labelWidth
      ? this.state.labelWidth * 1.05
      : null;
    return (
      <Button
        style={{
          display: "flex",
          justifyContent: "center",
          height: "2.5em",
          fontSize: "1em",
          padding: "0 1rem",
          minWidth: width ? `${width}px` : undefined,
          maxWidth: width ? `${width}px` : undefined,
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
          {baseName(dir) ?? "not set"}
        </span>
      </Button>
    );
  }

  render() {
    const dir = this.props.syncDirs[this.props.currentView];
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
            {this.chooseButton()}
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
          {this.chooseButton()}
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
            color: "var(--breeze-text, #232629)",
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
