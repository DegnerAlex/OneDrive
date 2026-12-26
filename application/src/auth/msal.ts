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

import {
  InteractionRequiredAuthError,
  type AccountInfo,
  type Configuration,
  type RedirectRequest,
  type SilentRequest,
  PublicClientApplication,
} from "@azure/msal-browser";
import { warn } from "@tauri-apps/plugin-log";

// Create an app registration in Azure (Entra ID) and put its
// "Application (client) ID" into VITE_AZURE_CLIENT_ID (.env.local) before
// using sign-in. Until then the sign-in UI stays disabled.
const clientId = import.meta.env.VITE_AZURE_CLIENT_ID as string | undefined;
const redirectUri = import.meta.env.VITE_AZURE_REDIRECT_URI as string | undefined;

export const msalConfigured = Boolean(clientId);

const msalConfig: Configuration = {
  auth: {
    clientId: clientId ?? "",
    authority: "https://login.microsoftonline.com/common",
    // Redirect URI registered in Azure. Falls back to the webview origin:
    // http://localhost:1420 (dev) / tauri://localhost (production).
    redirectUri: redirectUri || window.location.origin,
    // After a logout the browser MUST come back to the app — without
    // this the webview stays stranded on Microsoft's "You have signed
    // out" page and the sign-in screen never shows.
    postLogoutRedirectUri: redirectUri || window.location.origin,
  },
  // Slow networks must not fail the hidden-iframe flows: the bridge
  // waits for the silent iframe's response this long (default is tight).
  system: { iframeBridgeTimeout: 15000 },
  // Persist the token cache across app restarts (webview reload).
  cache: { cacheLocation: "localStorage" },
};

// Delegated Microsoft Graph scopes for a OneDrive client.
// ReadWrite is required for uploads (creating items in own and
// other users' drives); Sites.ReadWrite.All covers SharePoint-backed
// shared folders. offline_access keeps refresh tokens.
export const GRAPH_SCOPES = [
  "User.Read",
  "Files.ReadWrite",
  "Files.ReadWrite.All",
  "Sites.ReadWrite.All",
  "offline_access",
];

let msalInstance: PublicClientApplication | null = null;
let initialized = false;

/** Serialize all silent token requests: MSAL creates a hidden iframe per
 * acquireTokenSilent call, and parallel iframes contend for the browser's
 * per-authority state — bursts of parallel requests (the app fires
 * several at startup) reliably end in `BrowserAuthError: timed_out`.
 * Serializing makes every call after the first hit the token cache
 * instead. */
let tokenQueue: Promise<unknown> = Promise.resolve();

function serializeTokenRequest<T>(fn: () => Promise<T>): Promise<T> {
  const run = tokenQueue.then(fn, fn);
  tokenQueue = run.then(
    () => undefined,
    () => undefined,
  );
  return run;
}

/** Transient MSAL failures that a retry can fix (hidden-iframe timeouts,
 * network blips) — interaction-required errors are NOT retryable, they
 * mean the user must sign in again. */
function isTransientAuthError(error: unknown): boolean {
  const message = String(error ?? "").toLowerCase();
  return message.includes("timed_out") || message.includes("network");
}

/** Retry a transient-failing async operation with increasing backoff. */
async function withRetries<T>(
  label: string,
  fn: () => Promise<T>,
  delaysMs: number[] = [1000, 3000, 7000],
): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await fn();
    } catch (error) {
      if (attempt >= delaysMs.length || !isTransientAuthError(error)) {
        throw error;
      }
      void warn(
        `[onedrive] ${label} transient failure (${String(error)}) — retrying in ${delaysMs[attempt]} ms`,
      );
      await new Promise((resolve) => setTimeout(resolve, delaysMs[attempt]));
    }
  }
}

function instance(): PublicClientApplication {
  if (!msalConfigured) {
    throw new Error(
      "MSAL is not configured: set VITE_AZURE_CLIENT_ID (see application/.env.local)",
    );
  }
  if (!msalInstance) {
    msalInstance = new PublicClientApplication(msalConfig);
  }
  return msalInstance;
}

/** Initialize MSAL and process a pending redirect (loginRedirect return).
 * Restores the last signed-in account automatically: from the persistent
 * token cache, or via cookie-based SSO (ssoSilent) without interaction. */
export async function initializeMsal(): Promise<AccountInfo | null> {
  if (!msalConfigured) return null;
  const app = instance();
  if (!initialized) {
    await app.initialize();
    await app.handleRedirectPromise();
    initialized = true;
  }
  return app.getAllAccounts()[0] ?? null;
}

/** No cached MSAL account but maybe an Entra ID session cookie — restore
 * the session silently (hidden iframe). Runs in the BACKGROUND so the
 * sign-in button stays clickable; retries are kept short. Returns null
 * when the restore fails — the manual sign-in screen is the fallback. */
export async function restoreSessionSilently(): Promise<AccountInfo | null> {
  if (!msalConfigured) return null;
  const app = instance();
  try {
    const result = await withRetries(
      "session restore",
      () =>
        serializeTokenRequest(() => app.ssoSilent({ scopes: GRAPH_SCOPES })),
      [1000, 4000],
    );
    return result.account ?? app.getAllAccounts()[0] ?? null;
  } catch (error) {
    void warn(`[onedrive] silent session restore failed: ${error}`);
    return null;
  }
}

/** Start the Microsoft sign-in flow (navigates the webview away). */
export async function signIn(): Promise<void> {
  const app = instance();
  const request: RedirectRequest = { scopes: GRAPH_SCOPES };
  await app.loginRedirect(request);
}

/** End the session and return to the app. */
export async function signOut(account: AccountInfo): Promise<void> {
  const app = instance();
  await app.logoutRedirect({ account });
}

/** Get an access token for Microsoft Graph, silently if possible.
 * Serialized (one hidden iframe at a time) and retried on transient
 * failures. */
export async function acquireGraphToken(
  account: AccountInfo,
): Promise<string> {
  const app = instance();
  try {
    const result = await withRetries("token renewal", () =>
      serializeTokenRequest(() =>
        app.acquireTokenSilent({
          scopes: GRAPH_SCOPES,
          account,
        } satisfies SilentRequest),
      ),
    );
    return result.accessToken;
  } catch (error) {
    if (error instanceof InteractionRequiredAuthError) {
      // Silent renewal failed (e.g. token expired) — fall back to a redirect.
      await app.acquireTokenRedirect({
        scopes: GRAPH_SCOPES,
        account,
      });
    }
    throw error;
  }
}
