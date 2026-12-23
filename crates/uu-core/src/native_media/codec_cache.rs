//! Persistent cache for local video decoder capability probes.
//!
//! Avoids repeating expensive Media Foundation / VA-API codec probes on every
//! new stream window while automatically invalidating when the binary, GPU,
//! driver, decoder mode, or TTL changes, or when a cached codec fails to open.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uu_media::DecoderKind;

const CACHE_VERSION: u32 = 1;
const CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const MAX_CACHE_BYTES: usize = 16 * 1024;
const CACHE_FILE: &str = "decoder-capabilities-v1.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CachedCodecs {
    pub hevc: bool,
    pub av1: bool,
    #[serde(default)]
    pub d3d11va_av1_validated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    fingerprint: String,
    hevc: bool,
    av1: bool,
    #[serde(default)]
    d3d11va_av1_validated: bool,
    cached_at: u64,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::Config::from_env()
        .ok()
        .map(|cfg| cfg.state_dir.join(CACHE_FILE))
}

fn kind_label(kind: DecoderKind) -> &'static str {
    match kind {
        DecoderKind::Auto => "auto",
        DecoderKind::Hardware => "hardware",
        DecoderKind::Software => "software",
    }
}

fn exe_signature() -> String {
    let Ok(path) = std::env::current_exe() else {
        return "exe:unknown".into();
    };
    let Ok(meta) = fs::metadata(&path) else {
        return "exe:unreadable".into();
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("exe:{}:{}", meta.len(), modified)
}

fn env_signature() -> String {
    let mut parts = Vec::new();
    for key in ["UU_DECODER", "LIBVA_DRIVER_NAME", "VK_ICD_FILENAMES"] {
        if let Ok(value) = std::env::var(key) {
            parts.push(format!("{key}={value}"));
        }
    }
    parts.join(";")
}

#[cfg(windows)]
fn hardware_signature() -> String {
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};

    let mut adapters = Vec::new();
    for index in 0..32u32 {
        let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        dev.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut dev, 0) } == 0 {
            break;
        }
        let decode = |buf: &[u16]| {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        };
        let id = decode(&dev.DeviceID);
        let key = decode(&dev.DeviceKey);
        let desc = decode(&dev.DeviceString);
        if !id.is_empty() || !key.is_empty() {
            adapters.push(format!("{id}|{desc}|{key}"));
        }
    }
    adapters.sort();
    adapters.dedup();
    adapters.join(",")
}

#[cfg(target_os = "linux")]
fn hardware_signature() -> String {
    let mut parts = Vec::new();
    if let Ok(version) = fs::read_to_string("/proc/version") {
        if let Some(line) = version.lines().next() {
            parts.push(line.chars().take(160).collect::<String>());
        }
    }
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        let mut cards = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("card") || name.contains('-') {
                continue;
            }
            let dev = entry.path().join("device");
            let vendor = fs::read_to_string(dev.join("vendor")).unwrap_or_default();
            let device = fs::read_to_string(dev.join("device")).unwrap_or_default();
            cards.push(format!("{name}:{}:{}", vendor.trim(), device.trim()));
        }
        cards.sort();
        parts.extend(cards);
    }
    parts.join("|")
}

#[cfg(not(any(windows, target_os = "linux")))]
fn hardware_signature() -> String {
    std::env::consts::OS.into()
}

pub(crate) fn fingerprint(kind: DecoderKind) -> String {
    use ring::digest::{digest, SHA256};

    let raw = format!(
        "v={}|arch={}|kind={}|{}|env={}|hw={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        kind_label(kind),
        exe_signature(),
        env_signature(),
        hardware_signature(),
    );
    hex::encode(digest(&SHA256, raw.as_bytes()).as_ref())
}

pub(crate) fn load_default(kind: DecoderKind) -> Option<CachedCodecs> {
    let path = default_path()?;
    load_at(&path, &fingerprint(kind), now_unix())
}

pub(crate) fn save_default(kind: DecoderKind, entry: &CachedCodecs) {
    let Some(path) = default_path() else {
        return;
    };
    let _ = save_at(&path, &fingerprint(kind), entry, now_unix());
}

pub(crate) fn invalidate_default() {
    uu_media::mark_d3d11va_av1_validated(false);
    if let Some(path) = default_path() {
        let _ = fs::remove_file(path);
    }
}

fn load_at(path: &Path, expected_fingerprint: &str, now: u64) -> Option<CachedCodecs> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() > MAX_CACHE_BYTES {
        return None;
    }
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    if record.version != CACHE_VERSION || record.fingerprint != expected_fingerprint {
        return None;
    }
    if now < record.cached_at || now.saturating_sub(record.cached_at) > CACHE_TTL_SECS {
        return None;
    }
    Some(CachedCodecs {
        hevc: record.hevc,
        av1: record.av1,
        d3d11va_av1_validated: record.d3d11va_av1_validated,
    })
}

fn save_at(path: &Path, fingerprint: &str, entry: &CachedCodecs, now: u64) -> anyhow::Result<()> {
    let record = Record {
        version: CACHE_VERSION,
        fingerprint: fingerprint.to_owned(),
        hevc: entry.hevc,
        av1: entry.av1,
        d3d11va_av1_validated: entry.d3d11va_av1_validated,
        cached_at: now,
    };
    let bytes = serde_json::to_vec(&record)?;
    crate::private_file::write_atomic(path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_roundtrip_respects_fingerprint_and_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        let entry = CachedCodecs {
            hevc: true,
            av1: true,
            d3d11va_av1_validated: true,
        };
        save_at(&path, "fp-1", &entry, 1_000).unwrap();
        assert_eq!(load_at(&path, "fp-1", 1_000), Some(entry.clone()));
        assert_eq!(load_at(&path, "fp-1", 1_000 + CACHE_TTL_SECS), Some(entry));
        assert_eq!(load_at(&path, "fp-1", 1_000 + CACHE_TTL_SECS + 1), None);
        assert_eq!(load_at(&path, "fp-2", 1_000), None);
        assert_eq!(load_at(&path, "fp-1", 999), None);
    }

    #[test]
    fn corrupt_cache_is_ignored_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        fs::write(&path, b"{not json").unwrap();
        assert_eq!(load_at(&path, "fp-1", 1_000), None);
    }
}
