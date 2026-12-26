import { render } from "preact";
import { debug } from "@tauri-apps/plugin-log";
import "bulma/css/bulma.min.css";
import "./theme.css";
import App from "./App";

// Frontend logs flow into the Rust log plugin via explicit
// debug()/warn() calls (@tauri-apps/plugin-log) — see src/graph.ts.
// Targets: stdout (docker compose logs -f application), webview
// devtools console, and a persistent log file in the container.

// Uncaught frontend errors are invisible without devtools — forward
// them into the log pipeline so they show in `docker compose logs`.
window.addEventListener("error", (event) => {
  void debug(
    `[onedrive] window error: ${event.message} @ ${event.filename}:${event.lineno}`,
  );
});
window.addEventListener("unhandledrejection", (event) => {
  void debug(`[onedrive] unhandled rejection: ${event.reason}`);
});

render(<App />, document.getElementById("root")!);
