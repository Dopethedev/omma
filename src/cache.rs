//! Opt-in SHA-256 content-hash disk cache for deterministic local analyses.
//!
//! Caches only deterministic local results (never vision responses, and never
//! redacted runs so hidden PII metadata is never persisted to disk). Uses a
//! zero-dependency pure-Rust FIPS 180-4 SHA-256 implementation and atomic
//! rename writes with mtime-based LRU pruning.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::analysis::Options;
use crate::config::Config;
use crate::report::{Report, SCHEMA_VERSION};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedOutput {
    pub json: serde_json::Value,
    pub text: String,
    pub has_ocr: bool,
    pub has_vision: bool,
}

/// Default cache directory: `$XDG_CACHE_HOME/omma`, else `$HOME/.cache/omma`.
pub fn default_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir).join("omma"));
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".cache").join("omma"))
}

/// Resolve the active cache directory, or `None` when caching is disabled or
/// ineligible for this request.
pub fn active_dir(config: &Config, options: &Options) -> Option<PathBuf> {
    if !config.cache.enabled {
        return None;
    }
    // Never cache vision calls (non-deterministic / remote) or redacted runs
    // (avoid persisting PII box locations or partially redacted previews).
    if options.ask.is_some()
        || !options.redact.is_empty()
        || options.redact_auto
        || options.save_annotated.is_some()
    {
        return None;
    }
    config.cache.dir.clone().or_else(default_dir)
}

/// Compute a deterministic SHA-256 cache key over the raw bytes and every
/// analysis parameter that affects the report.
pub fn compute_key(bytes: &[u8], config: &Config, options: &Options, source_label: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"omma-cache-v1\0");
    hasher.update(SCHEMA_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\0");
    hasher.update(source_label.as_bytes());
    hasher.update(b"\0");

    let params = format!(
        "c={} o={} l={} lo={} d={:?} r={:?} f={:?} p={:?} dm={:?} \
         ol={} oc={} ou={} osh={} ouf={} oi={} \
         cm={} cgw={} cgh={} cqb={}",
        options.colors,
        options.ocr,
        options.layout,
        options.layout_ocr,
        options.detail,
        options.region,
        options.frame,
        options.page,
        options.declared_mime,
        config.ocr_languages(),
        config.ocr.min_confidence.to_bits(),
        config.ocr.upscale_small_crops,
        config.ocr.small_crop_height,
        config.ocr.upscale_factor,
        config.ocr.auto_invert_dark,
        config.colors.max_colors,
        config.colors.grid_width,
        config.colors.grid_height,
        config.colors.quantization_bits,
    );
    hasher.update(params.as_bytes());
    hasher.update(b"\0");
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
    hasher.finalize_hex()
}

pub fn load(dir: &Path, key: &str) -> Option<CachedOutput> {
    let path = dir.join(format!("{key}.json"));
    let data = std::fs::read_to_string(&path).ok()?;
    let entry: CachedOutput = serde_json::from_str(&data).ok()?;
    Some(entry)
}

pub fn store(dir: &Path, key: &str, report: &Report, max_entries: usize) {
    let Ok(json) = serde_json::to_value(report) else {
        return;
    };
    let text = crate::output::text::render(report);
    let entry = CachedOutput {
        json,
        text,
        has_ocr: report.ocr.is_some(),
        has_vision: report.vision.is_some(),
    };
    let Ok(encoded) = serde_json::to_vec(&entry) else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let tmp = dir.join(format!(".{key}.{}.tmp", std::process::id()));
    let target = dir.join(format!("{key}.json"));
    if std::fs::write(&tmp, encoded).is_ok() {
        if std::fs::rename(&tmp, &target).is_err() {
            let _ = std::fs::remove_file(&tmp);
        } else {
            prune(dir, max_entries);
        }
    }
}

fn prune(dir: &Path, max_entries: usize) {
    if max_entries == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((path, modified))
        })
        .collect();
    if files.len() <= max_entries {
        return;
    }
    files.sort_by_key(|&(_, modified)| modified);
    let remove = files.len() - max_entries;
    for (path, _) in files.into_iter().take(remove) {
        let _ = std::fs::remove_file(path);
    }
}

/// Pure-Rust FIPS 180-4 SHA-256.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bits: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Sha256 {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if data.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + data.len()].copy_from_slice(data);
                self.buffer_len += data.len();
                return;
            }
            self.buffer[self.buffer_len..64].copy_from_slice(&data[..need]);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bits = self.total_bits;
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            for b in &mut self.buffer[self.buffer_len..64] {
                *b = 0;
            }
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }
        for b in &mut self.buffer[self.buffer_len..56] {
            *b = 0;
        }
        self.buffer[56..64].copy_from_slice(&bits.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(out, "{word:08x}");
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }
}
