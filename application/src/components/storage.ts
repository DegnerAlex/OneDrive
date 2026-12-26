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
