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

//! QuickXorHash — the OneDrive for Business content identity (Graph
//! `file.hashes.quickXorHash`, base64). Local files are hashed with the
//! identical algorithm so local/remote hashes are directly comparable
//! and every transfer can be verified byte-for-byte.
//!
//! Personal OneDrive uses SHA-256 instead; if that ever matters, only
//! [`local_hash`] needs to grow a drive-type switch.

use quickxorhash::QuickXorHash;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Digest length of the Microsoft reference implementation: 160 bits
/// with the data length folded into the last 8 bytes.
const DIGEST_LEN: usize = 20;

/// Streaming chunk size — no full-file buffering.
const READ_CHUNK: usize = 1024 * 1024;

fn cache() -> &'static Mutex<HashMap<(String, u64, i64), String>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, u64, i64), String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mtime_ns_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Minimal standard base64 (with padding) for the 20-byte digest —
/// keeps the dependency list to just `quickxorhash`.
pub fn b64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Compute the QuickXorHash (base64) of a byte buffer — also the core
/// the streaming file hash goes through (test-only outside the crate's
/// hashing path).
#[cfg(test)]
pub fn quickxor_b64(data: &[u8]) -> String {
    let mut hasher = QuickXorHash::new();
    hasher.update(data);
    b64_encode(&hasher.finalize())
}

/// QuickXorHash (base64) of a local file, streaming. Results are cached
/// per (path, size, mtime_ns): repeated scans skip unchanged files
/// entirely, and any size/mtime change invalidates the cached value.
pub fn local_hash(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.is_dir() {
        return Err(format!("{} is a directory", path.display()));
    }
    let size = meta.len();
    let mtime_ns = mtime_ns_of(&meta);
    let key = (path.to_string_lossy().to_string(), size, mtime_ns);

    if let Some(cached) = cache().lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return Ok(cached.clone());
    }

    let mut file =
        std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = QuickXorHash::new();
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    debug_assert_eq!(digest.len(), DIGEST_LEN);
    let hash = b64_encode(&digest);

    {
        let mut cache = cache().lock().unwrap_or_else(|p| p.into_inner());
        // Bound the cache: entries are small, but an unbounded map over a
        // 10k-file drive still adds up. A crude cap is enough — the next
        // scan repopulates the hot entries.
        if cache.len() > 50_000 {
            cache.clear();
        }
        cache.insert(key, hash.clone());
    }
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known vector from the Microsoft reference implementation chain —
    /// `quickxorhash` crate doc example ("hello world").
    #[test]
    fn quickxor_known_vector() {
        assert_eq!(quickxor_b64(b"hello world"), "aCgDG9jwBhDc4Q1yawMZAAAAAAA=");
    }

    /// Empty content hashes to the all-zero digest (length fold is 0).
    #[test]
    fn quickxor_empty_vector() {
        assert_eq!(quickxor_b64(b""), "AAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    }

    #[test]
    fn local_hash_streams_large_files() {
        let dir = temp_dir("hash-large");
        let path = dir.join("blob.bin");
        // 3 MiB: larger than the 1 MiB read chunk, exercises streaming.
        let data: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let streamed = local_hash(&path).unwrap();
        assert_eq!(
            streamed,
            quickxor_b64(&data),
            "streamed hash must equal the buffered one"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The cache must invalidate when content changes (mtime bump) and
    /// when size changes without a fresh mtime resolution.
    #[test]
    fn cache_invalidates_on_change() {
        let dir = temp_dir("hash-cache");
        let path = dir.join("file.txt");
        std::fs::write(&path, b"first").unwrap();
        let first = local_hash(&path).unwrap();
        assert_eq!(
            local_hash(&path).unwrap(),
            first,
            "cached repeat must be stable"
        );

        std::fs::write(&path, b"second, different").unwrap();
        let second = local_hash(&path).unwrap();
        assert_ne!(
            first, second,
            "changed content must not reuse the cached hash"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "onedrive-hash-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

/// Standard base64 WITH padding over the URL-safe alphabet — used by
/// the auth module's PKCE test to rebuild the expected challenge.
#[cfg(test)]
pub fn b64_encode_pad_url(data: &[u8]) -> String {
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
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
