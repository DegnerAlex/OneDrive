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

import { render } from "preact";
import { debug } from "@tauri-apps/plugin-log";
import "bulma/css/bulma.min.css";
import "./styles/theme.scss";
import App from "./App";

// Frontend logs flow into the Rust log plugin via explicit
// debug()/warn() calls (@tauri-apps/plugin-log) — see src/graph.ts.
// Targets: stdout (docker compose logs -f application), webview
// devtools console, and a persistent log file in the container.


// MSAL's silent token renewal loads OUR OWN origin inside a hidden
// iframe (the redirect URI points here). Tauri injects its internals
// only into the top frame — inside the iframe every invoke/listen call
// crashes on `window.__TAURI_INTERNALS__`, which (a) breaks the MSAL
// response handling in the iframe (the main window then times out) and
// (b) spams unhandled rejections. The iframe needs a quiet page: boot
// the app only in the top frame.
const inTopFrame = window.parent === window;

if (inTopFrame) {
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
} else {
  // Quiet page for MSAL's silent frame: no logging, no Tauri calls.
  document.title = "MSAL silent frame";
}