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
  },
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
  const cached = app.getAllAccounts()[0] ?? null;
  if (cached) return cached;
  // No cached session — try silent SSO with the Entra ID session cookie.
  try {
    const result = await app.ssoSilent({ scopes: GRAPH_SCOPES });
    return result.account ?? app.getAllAccounts()[0] ?? null;
  } catch (error) {
    void warn(`[onedrive] silent SSO failed: ${error}`);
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

/** Get an access token for Microsoft Graph, silently if possible. */
export async function acquireGraphToken(
  account: AccountInfo,
): Promise<string> {
  const app = instance();
  try {
    const result = await app.acquireTokenSilent({
      scopes: GRAPH_SCOPES,
      account,
    } satisfies SilentRequest);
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
