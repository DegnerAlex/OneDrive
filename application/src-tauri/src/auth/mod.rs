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

//! Backend-owned authentication: one place holds the access token,
//! refreshes it proactively and on engine 401s, and persists the
//! refresh token on disk. The webview is a CLIENT of this state —
//! the app runs (and syncs) with no window at all.

pub(crate) mod oauth;
pub(crate) mod store;

use crate::components::graph::{field_str, now_ms};
use log::{info, warn};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use tauri::{AppHandle, Emitter, Runtime, State};

/// Shared auth state (managed + cloned into the engine's state tuple).
#[derive(Clone)]
pub struct AuthState(pub(crate) Arc<AuthInner>);

pub(crate) struct AuthInner {
    client_id: StdMutex<String>,
    redirect_uri: StdMutex<String>,
    /// The sync engine's token slot — refreshed in place, so the engine
    /// code does not change at all.
    token_slot: Arc<StdMutex<String>>,
    access: StdMutex<Option<(String, i64)>>, // token, expires_at_ms
    refresh: StdMutex<Option<String>>,
    account: StdMutex<Option<oauth::Account>>,
    file_path: StdMutex<PathBuf>,
    /// Wakes the refresh loop when a 401 invalidates the token.
    notify: tokio::sync::Notify,
    /// Serializes token-endpoint refreshes: parallel callers (boot
    /// burst: loop + sync_start + auth_access_token) would race on the
    /// ROTATING refresh token — Entra invalidates the old one, so the
    /// loser of a parallel refresh fails with invalid_grant.
    refreshing: tokio::sync::Mutex<()>,
    /// Last signed-in state we EMITTED — events fire on transitions only.
    emitted: StdMutex<Option<bool>>,
}

impl AuthState {
    pub fn new(token_slot: Arc<StdMutex<String>>, file_path: PathBuf) -> Self {
        // Restore the durable session (refresh token + account) at boot.
        let mut inner = AuthInner {
            client_id: StdMutex::new(String::new()),
            redirect_uri: StdMutex::new(String::new()),
            token_slot,
            access: StdMutex::new(None),
            refresh: StdMutex::new(None),
            account: StdMutex::new(None),
            file_path: StdMutex::new(file_path.clone()),
            notify: tokio::sync::Notify::new(),
            refreshing: tokio::sync::Mutex::new(()),
            emitted: StdMutex::new(None),
        };
        if let Some(file) = store::load(&file_path) {
            inner.refresh = StdMutex::new(Some(file.refresh_token));
            *inner.account.lock().unwrap_or_else(|p| p.into_inner()) = Some(oauth::Account {
                id: file.account_id,
                name: file.account_name,
                username: file.account_username,
            });
        }
        Self(Arc::new(inner))
    }

    pub(crate) fn shared(&self) -> Arc<AuthInner> {
        self.0.clone()
    }

    /// Engine-side: a 401 invalidated the current access token.
    pub fn invalidate(&self) {
        self.0.invalidate();
    }

    /// The webview registers the client id once at boot (it comes from
    /// the Vite env — the same source MSAL used).
    pub(crate) fn set_client_id(&self, client_id: &str) {
        *self.0.client_id.lock().unwrap_or_else(|p| p.into_inner()) =
            client_id.trim().to_string();
    }

    pub(crate) fn set_redirect_uri(&self, redirect_uri: &str) {
        *self.0.redirect_uri.lock().unwrap_or_else(|p| p.into_inner()) =
            redirect_uri.trim().to_string();
    }
}

impl AuthInner {
    fn client_id(&self) -> String {
        self.client_id.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn redirect_uri(&self) -> String {
        self.redirect_uri.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Force the next `ensure_fresh` to renew (engine 401 handling).
    pub(crate) fn invalidate(&self) {
        *self.access.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.notify.notify_one();
    }

    fn signed_in(&self) -> bool {
        self.refresh.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }

    /// Emit `auth-ready` / `auth-required` on TRANSITIONS only.
    async fn emit_state<R: Runtime>(&self, app: &AppHandle<R>) {
        let signed_in = self.signed_in();
        let account = self.account.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let ready = signed_in && account.is_some();
        let changed = *self.emitted.lock().unwrap_or_else(|p| p.into_inner()) != Some(ready);
        if !changed {
            return;
        }
        *self.emitted.lock().unwrap_or_else(|p| p.into_inner()) = Some(ready);
        if ready {
            let a = account.as_ref().unwrap();
            let _ = app.emit(
                "auth-ready",
                json!({ "account_id": a.id, "name": a.name, "username": a.username }),
            );
        } else {
            let _ = app.emit("auth-required", ());
        }
    }

    /// A valid access token, refreshing when missing/expired/invalidated.
    pub(crate) async fn ensure_fresh<R: Runtime>(&self, app: &AppHandle<R>) -> Result<String, String> {
        // Scope the lock: no guard may cross an await (the whole future
        // must stay Send — it runs on the multi-threaded runtime).
        let cached = self
            .access
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|(token, expires_at)| {
                (*expires_at > now_ms() + 60_000).then(|| token.clone())
            });
        if let Some(token) = cached {
            self.emit_state(app).await;
            return Ok(token);
        }
        // Serialize refreshes and re-check: another caller may have
        // renewed while we waited on the lock.
        let _refresh_guard = self.refreshing.lock().await;
        let cached = self
            .access
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|(token, expires_at)| {
                (*expires_at > now_ms() + 60_000).then(|| token.clone())
            });
        if let Some(token) = cached {
            return Ok(token);
        }
        let refresh_token = self
            .refresh
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or("not signed in")?;
        let client_id = self.client_id();
        if client_id.is_empty() {
            return Err("auth not configured: no client id".into());
        }
        match oauth::token_refresh(&client_id, &refresh_token).await {
            Ok(tokens) => {
                self.apply_tokens(&tokens, app).await?;
                self.access
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .map(|(t, _)| t.clone())
                    .ok_or_else(|| "token vanished after refresh".to_string())
            }
            Err(e) => {
                if e.contains("invalid_grant") {
                    // The refresh token is dead (revoked/expired) — the
                    // user must sign in again.
                    *self.refresh.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    store::clear(&self.file_path.lock().unwrap_or_else(|p| p.into_inner()));
                    warn!("auth: refresh token rejected — signed out ({e})");
                }
                self.emit_state(app).await;
                Err(e)
            }
        }
    }

    /// Apply one token-endpoint response: refresh token persisted,
    /// access token + engine slot updated, state event emitted.
    pub(crate) async fn apply_tokens<R: Runtime>(
        &self,
        tokens: &oauth::TokenSet,
        app: &AppHandle<R>,
    ) -> Result<(), String> {
        {
            let mut access = self.access.lock().unwrap_or_else(|p| p.into_inner());
            *access = Some((
                tokens.access_token.clone(),
                now_ms() + tokens.expires_in * 1000,
            ));
        }
        *self.token_slot.lock().unwrap_or_else(|p| p.into_inner()) = tokens.access_token.clone();
        // The refresh token is authoritative from here on: update the
        // in-memory copy (the loop depends on it) AND persist it.
        if let Some(rt) = &tokens.refresh_token {
            *self.refresh.lock().unwrap_or_else(|p| p.into_inner()) = Some(rt.clone());
        }
        // Account identity: from the id_token when present, otherwise
        // one Graph /me call with the fresh access token.
        let mut account = self.account.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if account.is_none() {
            if let Some(id_token) = &tokens.id_token {
                if let Some(a) = oauth::account_from_id_token(id_token) {
                    account = Some(a);
                }
            }
        }
        if account.is_none() {
            match crate::graph::http_client()
                .get("https://graph.microsoft.com/v1.0/me?$select=id,displayName,mail,userPrincipalName")
                .bearer_auth(&tokens.access_token)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(me) = resp.json::<Value>().await {
                        account = Some(oauth::Account {
                            id: field_str(&me, "id").unwrap_or_default().to_string(),
                            name: field_str(&me, "displayName").unwrap_or_default().to_string(),
                            username: field_str(&me, "userPrincipalName")
                                .or(field_str(&me, "mail"))
                                .unwrap_or_default()
                                .to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
        let file_path = self.file_path.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(rt) = self.refresh.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            store::save(
                &file_path,
                &store::AuthFile {
                    refresh_token: rt,
                    account_id: account.as_ref().map(|a| a.id.clone()).unwrap_or_default(),
                    account_name: account.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
                    account_username: account
                        .as_ref()
                        .map(|a| a.username.clone())
                        .unwrap_or_default(),
                },
            )?;
            *self.account.lock().unwrap_or_else(|p| p.into_inner()) = account;
        }
        info!("auth: access token refreshed (expires in {}s)", tokens.expires_in);
        self.emit_state(app).await;
        Ok(())
    }

    /// Milliseconds until the proactive renewal tick (80 % of the
    /// remaining lifetime, bounded to [1 min, 30 min]).
    fn proactive_wait_ms(&self) -> u64 {
        let remaining = self
            .access
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|(_, exp)| exp - now_ms())
            .unwrap_or(0);
        (remaining * 4 / 5).clamp(60_000, 30 * 60_000) as u64
    }
}

/// The background refresh loop: proactive ticks, reactive invalidation
/// (engine 401s) via the notify channel, and signed-out waiting.
pub(crate) async fn run(auth: Arc<AuthInner>, app: AppHandle<tauri::Wry>) {
    loop {
        let outcome = auth.ensure_fresh(&app).await;
        if outcome.is_ok() {
            info!("auth: token ready (proactive refresh loop)");
        }
        let wait = match &outcome {
            Ok(_) => auth.proactive_wait_ms(),
            Err(_) => 30_000, // retry the refresh after a backoff
        };
        tokio::select! {
            _ = auth.notify.notified() => {}
            _ = tokio::time::sleep(std::time::Duration::from_millis(wait)) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// The webview registers the Azure client id + redirect URI once at
/// boot.
#[tauri::command]
pub async fn auth_configure(
    client_id: String,
    redirect_uri: String,
    auth: State<'_, AuthState>,
) -> Result<(), String> {
    auth.set_client_id(&client_id);
    auth.set_redirect_uri(&redirect_uri);
    Ok(())
}

/// Interactive sign-in: open the authorize page in the app's OWN
/// webview window and intercept the redirect navigation — no external
/// browser, no loopback server, no portal/launcher dependencies
/// (req. safety of the login flow inside the container).
#[tauri::command]
pub async fn auth_login<R: Runtime>(
    app: AppHandle<R>,
    auth: State<'_, AuthState>,
) -> Result<(), String> {
    use tauri::WebviewUrl;

    let inner = auth.shared();
    let client_id = inner.client_id();
    if client_id.is_empty() {
        return Err("auth not configured: no client id".into());
    }
    let (verifier, challenge) = oauth::pkce_pair();
    let state = oauth::random_state();
    let redirect_uri = inner.redirect_uri();
    if redirect_uri.is_empty() {
        return Err("auth not configured: no redirect uri".into());
    }
    let url = oauth::authorize_url(&client_id, &redirect_uri, &challenge, &state);

    // The login window reports the authorization code through a
    // channel from the navigation-interception closure.
    let (code_tx, code_rx) = std::sync::mpsc::channel::<String>();

    // A stale login window from a previous attempt must not linger.
    use tauri::Manager;
    if let Some(existing) = app.get_webview_window("signin") {
        let _ = existing.close();
    }

    let redirect_prefix = redirect_uri.clone();
    let login_window = tauri::WebviewWindowBuilder::new(
        &app,
        "signin",
        WebviewUrl::External(
            url.parse()
                .map_err(|e| format!("authorize url: {e}"))?,
        ),
    )
    .title("Sign in with Microsoft")
    .inner_size(420.0, 580.0)
    .resizable(true)
    .on_navigation(move |url| {
        // The redirect lands on the registered URI with ?code=...&state=...
        // (response_mode=query): capture the code and CANCEL the
        // navigation — the URL points nowhere and would 404.
        if url.as_str().starts_with(&redirect_prefix) && url.query().is_some() {
            let mut code = None;
            let mut state_ok = false;
            if let Some(query) = url.query() {
                for pair in query.split('&') {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    match k {
                        "code" => code = Some(v.to_string()),
                        "state" => state_ok = v == state,
                        _ => {}
                    }
                }
            }
            if let (Some(c), true) = (code, state_ok) {
                let _ = code_tx.send(c);
                return false; // do not load the redirect page
            }
        }
        true // every other navigation (Entra login pages) proceeds
    })
    .build()
    .map_err(|e| format!("login window: {e}"))?;

    // Window-closed signal: the Destroyed event feeds a channel.
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
    login_window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            let _ = closed_tx.send(());
        }
    });

    // Wait for the code, the user closing the window, or a timeout —
    // a simple poll (the code arrives via the navigation hook).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let code = loop {
        match code_rx.try_recv() {
            Ok(code) => break code,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err("sign-in cancelled".into());
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if closed_rx.try_recv().is_ok() {
            return Err("sign-in cancelled".into());
        }
        if std::time::Instant::now() >= deadline {
            let _ = login_window.close();
            return Err("sign-in timed out (5 min)".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };

    let tokens = oauth::token_exchange(&client_id, &redirect_uri, &code, &verifier).await?;
    inner.apply_tokens(&tokens, &app).await?;
    let _ = login_window.close();
    info!("auth: signed in");
    Ok(())
}

/// End the session: backend tokens cleared, the browser completes the
/// Entra logout.
#[tauri::command]
pub async fn auth_logout<R: Runtime>(
    app: AppHandle<R>,
    auth: State<'_, AuthState>,
) -> Result<(), String> {
    let inner = auth.shared();
    *inner.refresh.lock().unwrap_or_else(|p| p.into_inner()) = None;
    *inner.access.lock().unwrap_or_else(|p| p.into_inner()) = None;
    *inner.account.lock().unwrap_or_else(|p| p.into_inner()) = None;
    store::clear(&inner.file_path.lock().unwrap_or_else(|p| p.into_inner()));
    inner.emit_state(&app).await;
    info!("auth: signed out");
    Ok(())
}

/// A fresh access token for the webview's own Graph calls.
#[tauri::command]
pub async fn auth_access_token<R: Runtime>(
    app: AppHandle<R>,
    auth: State<'_, AuthState>,
) -> Result<String, String> {
    auth.shared().ensure_fresh(&app).await
}

/// Signed-in status for the boot screen.
#[tauri::command]
pub async fn auth_status(auth: State<'_, AuthState>) -> Result<Value, String> {
    let inner = auth.shared();
    let account = inner.account.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let signed_in = inner.signed_in();
    Ok(json!({
        "signed_in": signed_in,
        "account_id": account.as_ref().map(|a| a.id.clone()),
        "name": account.as_ref().map(|a| a.name.clone()),
        "username": account.as_ref().map(|a| a.username.clone()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_state(dir: &std::path::Path, refresh_token: &str) -> (AuthState, PathBuf) {
        let path = dir.join("auth.json");
        store::save(
            &path,
            &store::AuthFile {
                refresh_token: refresh_token.to_string(),
                account_id: "acc-1".into(),
                account_name: "Test User".into(),
                account_username: "test@example.com".into(),
            },
        )
        .unwrap();
        (
            AuthState::new(
                Arc::new(StdMutex::new(String::new())),
                path.clone(),
            ),
            path,
        )
    }

    /// PKCE: the challenge is the base64url SHA-256 of the verifier.
    #[test]
    fn pkce_challenge_is_sha256_of_verifier() {
        let (verifier, challenge) = oauth::pkce_pair();
        let digest = Sha256::digest(verifier.as_bytes());
        assert_eq!(challenge.len() % 4, 0, "base64url, no padding");
        assert_eq!(challenge, crate::hash::b64_encode_pad_url(&digest));
        assert!(verifier.len() >= 43, "RFC 7636 verifier minimum");
    }

    /// The authorize URL carries client id, redirect, PKCE challenge,
    /// scopes and state.
    #[test]
    fn authorize_url_contains_pkce_and_state() {
        let url = oauth::authorize_url(
            "client-1",
            "http://127.0.0.1:99/callback",
            "challenge-xyz",
            "state-abc",
        );
        assert!(url.contains("/common/oauth2/v2.0/authorize"));
        assert!(url.contains("client_id=client-1"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A99%2Fcallback"));
        assert!(url.contains("code_challenge=challenge-xyz"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=state-abc"));
        assert!(url.contains("scope=User.Read"));
        assert!(url.contains("offline_access"));
    }

    /// A refresh success renews the access token, updates the engine's
    /// token slot and persists the (possibly rotated) refresh token.
    #[tokio::test]
    async fn refresh_roundtrip_updates_slot_and_file() {
        let server = MockServer::start().await;
        let _guard = oauth::set_auth_base_for_test(&server.uri());
        let new_hash_marker = "fresh-rt";
        Mock::given(method("POST"))
            .and(path("/common/oauth2/v2.0/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "at-2",
                "refresh_token": new_hash_marker,
                "expires_in": 3600,
                "id_token": ""
            })))
            .mount(&server)
            .await;

        let app = tauri::test::mock_app();
        let dir = temp_dir_auth();
        let (state, path) = test_state(&dir, "old-rt");
        state.set_client_id("client-1");

        let token = state.0.ensure_fresh(&app.handle()).await.unwrap();
        assert_eq!(token, "at-2");
        assert_eq!(
            *state.0.token_slot.lock().unwrap_or_else(|p| p.into_inner()),
            "at-2",
            "the engine's token slot got the fresh token"
        );
        let file = store::load(&path).unwrap();
        assert_eq!(file.refresh_token, new_hash_marker);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// invalid_grant: the refresh token is dead — the session is
    /// cleared on disk and in memory (re-login required).
    #[tokio::test]
    async fn invalid_grant_clears_the_session() {
        let server = MockServer::start().await;
        let _guard = oauth::set_auth_base_for_test(&server.uri());
        Mock::given(method("POST"))
            .and(path("/common/oauth2/v2.0/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant"
            })))
            .mount(&server)
            .await;

        let app = tauri::test::mock_app();
        let dir = temp_dir_auth();
        let (state, path) = test_state(&dir, "dead-rt");
        state.set_client_id("client-1");

        let err = state.0.ensure_fresh(&app.handle()).await.unwrap_err();
        assert!(err.contains("invalid_grant"));
        assert!(store::load(&path).is_none(), "the durable session is cleared");
        assert!(!state.0.signed_in());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The durable store: round-trip, owner-only permissions, corrupt
    /// file = signed out.
    #[test]
    fn auth_store_roundtrip_and_permissions() {
        let dir = temp_dir_auth();
        let path = dir.join("auth.json");
        store::save(
            &path,
            &store::AuthFile {
                refresh_token: "rt".into(),
                account_id: "a".into(),
                account_name: "n".into(),
                account_username: "u".into(),
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let loaded = store::load(&path).unwrap();
        assert_eq!(loaded.refresh_token, "rt");
        std::fs::write(&path, "not json at all").unwrap();
        assert!(store::load(&path).is_none(), "corrupt file = signed out");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn temp_dir_auth() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "auth-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
