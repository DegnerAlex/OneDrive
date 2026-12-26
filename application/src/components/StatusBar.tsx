import { FaCheckCircle, FaDownload, FaUpload } from "react-icons/fa";
import { Icon } from "react-bulma-components";
import type { JSX } from "preact";

/** What the engine reports as the file currently being transferred. */
export interface SyncCurrent {
  dir: "down" | "up";
  file: string;
}

interface StatusBarProps {
  syncRunning: boolean;
  current: SyncCurrent | null;
}

function currentIcon(dir: SyncCurrent["dir"]): JSX.Element {
  return dir === "down" ? <FaDownload /> : <FaUpload />;
}

function currentText({ dir, file }: SyncCurrent): string {
  return dir === "down" ? `Downloading ${file}` : `Uploading ${file}`;
}

/** Bottom status bar (Breeze style): shows the file the sync engine is
 * transferring right now, or an idle state when nothing is in flight. */
export function StatusBar({ syncRunning, current }: StatusBarProps) {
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
    </div>
  );
}
