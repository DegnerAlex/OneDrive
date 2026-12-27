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

//! Durable backend-side auth state: the refresh token and the account
//! identity live in `auth.json` (0600) next to the sync manifest, so
//! the app starts syncing without any user interaction.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct AuthFile {
    pub refresh_token: String,
    pub account_id: String,
    pub account_name: String,
    pub account_username: String,
}

/// Load the stored auth state; a missing or corrupted file means
/// "signed out" (no crash).
pub(crate) fn load(path: &Path) -> Option<AuthFile> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<AuthFile>(&text) {
        Ok(f) if !f.refresh_token.is_empty() => Some(f),
        _ => None,
    }
}

/// Persist with owner-only permissions (the file holds the refresh
/// token — the same trade-off every native desktop client makes).
pub(crate) fn save(path: &Path, file: &AuthFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("auth dir: {e}"))?;
    }
    let json = serde_json::to_string_pretty(file).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| format!("auth write: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub(crate) fn clear(path: &Path) {
    let _ = std::fs::remove_file(path);
}
