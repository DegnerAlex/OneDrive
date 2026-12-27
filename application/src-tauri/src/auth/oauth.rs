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

//! Minimal OAuth 2.0 Authorization Code + PKCE client for Microsoft
//! Entra ID (v2.0 endpoints). The BACKEND owns the whole token
//! lifecycle: the system browser handles the one interactive step, and
//! every renewal afterwards is a plain HTTP refresh-token request —
//! the sync engine never depends on a live webview.

use super::*;
use crate::components::graph::field_str;
use sha2::{Digest, Sha256};

const AUTH_BASE: &str = "https://login.microsoftonline.com";

#[cfg(test)]
static AUTH_BASE_OVERRIDE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub fn set_auth_base_for_test(url: &str) -> std::sync::MutexGuard<'static, Option<String>> {
    let mut guard = AUTH_BASE_OVERRIDE.lock().unwrap_or_else(|p| p.into_inner());
    *guard = Some(url.to_string());
    guard
}

#[cfg(test)]
pub(crate) fn auth_base() -> String {
    if let Some(url) = AUTH_BASE_OVERRIDE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        return url.to_string();
    }
    AUTH_BASE.to_string()
}

#[cfg(not(test))]
pub(crate) fn auth_base() -> String {
    AUTH_BASE.to_string()
}

pub(crate) fn token_url() -> String {
    format!("{}/common/oauth2/v2.0/token", auth_base())
}

/// The delegated Graph scopes (kept in one place with the frontend's
/// former list): uploads need ReadWrite, SharePoint-backed shares need
/// Sites.ReadWrite.All, offline_access keeps the refresh token.
pub(crate) const SCOPES: &str =
    "User.Read Files.ReadWrite Files.ReadWrite.All Sites.ReadWrite.All offline_access";

/// The authorize request additionally asks for identity scopes so the
/// token response ALWAYS carries an id_token (account identity without
/// extra round-trips).
pub(crate) fn authorize_scopes() -> String {
    format!("openid profile {SCOPES}")
}

/// base64url without padding (PKCE / JWT alphabet).
fn b64url_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0x3) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b1 & 0xF) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0x3F) as usize] as char);
        }
    }
    out
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut table = [255u8; 256];
    for (i, &c) in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
        .iter()
        .enumerate()
    {
        table[c as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &c in s.as_bytes() {
        if c == b'=' {
            break;
        }
        let v = table[c as usize];
        if v == 255 {
            return None;
        }
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// 64 random bytes from the OS entropy source → base64url string.
fn random_b64() -> String {
    let mut bytes = vec![0u8; 64];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut bytes)
        })
        .expect("entropy source unavailable");
    b64url_encode(&bytes)
}

/// PKCE pair: the verifier is random base64url, the challenge its
/// SHA-256 (S256 method).
pub(crate) fn pkce_pair() -> (String, String) {
    let verifier = random_b64();
    let digest = Sha256::digest(verifier.as_bytes());
    (verifier, b64url_encode(&digest))
}

/// The anti-forgery `state` of the authorize request.
pub(crate) fn random_state() -> String {
    random_b64()
}

/// The interactive sign-in URL the system browser opens.
pub(crate) fn authorize_url(
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
) -> String {
    format!(
        "{}/common/oauth2/v2.0/authorize?response_type=code&client_id={}&redirect_uri={}&response_mode=query&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
        auth_base(),
        urlencode(client_id),
        urlencode(redirect_uri),
        urlencode(&authorize_scopes()),
        challenge,
        state
    )
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Tokens from one token-endpoint response.
#[derive(Debug, Clone)]
pub(crate) struct TokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
    pub id_token: Option<String>,
}

async fn token_request(params: &[(&str, &str)]) -> Result<TokenSet, String> {
    let resp = crate::graph::send_with_backoff(
        crate::graph::http_client()
            .post(token_url())
            .form(params),
    )
    .await
    .map_err(|e| format!("token request failed: {e}"))?;
    let status = resp.status();
    let body: Value = resp.json().await.map_err(|e| format!("token bad json: {e}"))?;
    if !status.is_success() {
        // Surface the full Entra diagnostics (error code + description,
        // e.g. AADSTS9002326) — they pinpoint the exact parameter issue.
        let error = field_str(&body, "error").unwrap_or("unknown");
        let description = field_str(&body, "error_description").unwrap_or("");
        let trace = field_str(&body, "trace_id").unwrap_or("");
        return Err(format!(
            "token {status}: {error}{}{}",
            if description.is_empty() { String::new() } else { format!(" — {description}") },
            if trace.is_empty() { String::new() } else { format!(" (trace {trace})") },
        ));
    }
    Ok(TokenSet {
        access_token: field_str(&body, "access_token")
            .ok_or("token response has no access_token")?
            .to_string(),
        refresh_token: field_str(&body, "refresh_token").map(str::to_string),
        expires_in: body.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600),
        id_token: field_str(&body, "id_token").map(str::to_string),
    })
}

/// Exchange an authorization code (PKCE verifier proves possession).
pub(crate) async fn token_exchange(
    client_id: &str,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
) -> Result<TokenSet, String> {
    token_request(&[
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
    ])
    .await
}

/// Silent renewal — a plain HTTP request, no browser involved.
pub(crate) async fn token_refresh(client_id: &str, refresh_token: &str) -> Result<TokenSet, String> {
    token_request(&[
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
        ("scope", SCOPES),
    ])
    .await
}

#[derive(Debug, Clone)]
pub(crate) struct Account {
    pub id: String,
    pub name: String,
    pub username: String,
}

/// Identity claims from the id_token JWT payload (oid/sub, name,
/// preferred_username) — no signature check needed: the payload comes
/// straight from the TLS-protected token endpoint.
pub(crate) fn account_from_id_token(id_token: &str) -> Option<Account> {
    let payload = id_token.split('.').nth(1)?;
    let bytes = b64url_decode(payload)?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    let id = claims
        .get("oid")
        .or_else(|| claims.get("sub"))
        .and_then(|v| v.as_str())?;
    Some(Account {
        id: id.to_string(),
        name: claims
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        username: claims
            .get("preferred_username")
            .or_else(|| claims.get("upn"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}
