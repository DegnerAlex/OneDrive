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

import { load, type Store } from "@tauri-apps/plugin-store";
import { warn } from "@tauri-apps/plugin-log";

// Persistent settings in the Tauri store plugin (JSON file on disk,
// survives app restarts and webview reloads — unlike localStorage).
let storePromise: Promise<Store> | null = null;

function settingsStore(): Promise<Store> {
  if (!storePromise) {
    storePromise = load("onedrive.json", { autoSave: true });
  }
  return storePromise;
}

export async function getSetting<T>(key: string): Promise<T | null> {
  try {
    const value = await (await settingsStore()).get<T>(key);
    return value ?? null;
  } catch (error) {
    void warn(`[onedrive] store get "${key}" failed: ${error}`);
    return null;
  }
}

export async function setSetting(key: string, value: unknown): Promise<void> {
  try {
    await (await settingsStore()).set(key, value);
  } catch (error) {
    void warn(`[onedrive] store set "${key}" failed: ${error}`);
  }
}