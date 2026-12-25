//! Versioned bounded disk icon cache (`%APPDATA%\MacDock-Preview-V2\icon-cache\`).
//!
//! Caches final processed Dock icons (`tile::make` / `tile::native` / overrides) on disk keyed by
//! `(format_version, source_spec, exe, override_path, source_mtime, source_size, px, icon_tiles)` so
//! cold starts load premultiplied BGRA icons in <1 ms instead of invoking Shell/UWP icon extraction.
//! Automatically prunes oldest entries whenever total disk usage exceeds 32 MB.

use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tiny_skia::{IntSize, Pixmap};

const MAGIC: [u8; 4] = *b"MDIC";
const FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 16;
const MAX_DISK_BYTES: u64 = 32 * 1024 * 1024;
const PRUNE_TARGET_BYTES: u64 = 24 * 1024 * 1024;

static WRITES_SINCE_PRUNE: AtomicU32 = AtomicU32::new(0);

fn cache_dir() -> PathBuf {
    PathBuf::from(crate::config::dir()).join("icon-cache")
}

fn file_sig(path: Option<&str>) -> (u64, u64) {
    let Some(p) = path.filter(|s| !s.is_empty() && !s.to_ascii_lowercase().starts_with("shell:")) else {
        return (0, 0);
    };
    let Ok(meta) = fs::metadata(p) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    (mtime, meta.len())
}

fn entry_hash(
    spec: &str,
    exe: Option<&str>,
    override_path: Option<&str>,
    px: u32,
    icon_tiles: bool,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    FORMAT_VERSION.hash(&mut h);
    spec.to_ascii_lowercase().hash(&mut h);
    exe.map(str::to_ascii_lowercase).hash(&mut h);
    override_path.map(str::to_ascii_lowercase).hash(&mut h);
    file_sig(override_path).hash(&mut h);
    file_sig(exe).hash(&mut h);
    file_sig(Some(spec)).hash(&mut h);
    px.hash(&mut h);
    icon_tiles.hash(&mut h);
    h.finish()
}

fn entry_path_in(dir: &Path, hash: u64) -> PathBuf {
    dir.join(format!("{hash:016x}.mdic"))
}

fn encode(pm: &Pixmap) -> Vec<u8> {
    let raw = pm.data();
    let mut out = Vec::with_capacity(HEADER_LEN + raw.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&pm.width().to_le_bytes());
    out.extend_from_slice(&pm.height().to_le_bytes());
    out.extend_from_slice(raw);
    out
}

fn decode(bytes: &[u8]) -> Option<Pixmap> {
    if bytes.len() < HEADER_LEN || bytes[0..4] != MAGIC {
        return None;
    }
    let ver = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if ver != FORMAT_VERSION {
        return None;
    }
    let w = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let h = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    if w == 0 || h == 0 || w > 1024 || h > 1024 {
        return None;
    }
    let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if bytes.len() != HEADER_LEN + expected {
        return None;
    }
    Pixmap::from_vec(bytes[HEADER_LEN..].to_vec(), IntSize::from_wh(w, h)?)
}

fn prune_dir(dir: &Path, max_bytes: u64, target_bytes: u64) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0u64;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("mdic") {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        let len = m.len();
        let mtime = m.modified().unwrap_or(UNIX_EPOCH);
        total = total.saturating_add(len);
        entries.push((p, len, mtime));
    }
    if total <= max_bytes {
        return;
    }
    // Delete oldest files first until below target_bytes
    entries.sort_by_key(|(_, _, t)| *t);
    for (p, len, _) in entries {
        if total <= target_bytes {
            break;
        }
        if fs::remove_file(p).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Load a cached icon pixmap from disk if its key and source file `(mtime, size)` still match.
pub fn load(spec: &str, exe: Option<&str>, override_path: Option<&str>, px: u32, icon_tiles: bool) -> Option<Pixmap> {
    let dir = cache_dir();
    let hash = entry_hash(spec, exe, override_path, px, icon_tiles);
    let path = entry_path_in(&dir, hash);
    let bytes = fs::read(path).ok()?;
    decode(&bytes)
}

/// Persist a processed icon pixmap to disk (atomic write via temp file) and lazily enforce the 32 MB cap.
pub fn save(spec: &str, exe: Option<&str>, override_path: Option<&str>, px: u32, icon_tiles: bool, pm: &Pixmap) {
    if pm.width() == 0 || pm.height() == 0 || pm.width() > 512 || pm.height() > 512 {
        return;
    }
    let dir = cache_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let hash = entry_hash(spec, exe, override_path, px, icon_tiles);
    let final_path = entry_path_in(&dir, hash);
    let tmp_path = dir.join(format!("{hash:016x}.{}.tmp", std::process::id()));
    let encoded = encode(pm);
    if fs::write(&tmp_path, &encoded).is_ok() {
        let _ = fs::rename(&tmp_path, &final_path).or_else(|_| {
            let _ = fs::remove_file(&final_path);
            fs::rename(&tmp_path, &final_path)
        });
        let _ = fs::remove_file(&tmp_path);
    }
    if WRITES_SINCE_PRUNE.fetch_add(1, Ordering::Relaxed) % 32 == 0 {
        prune_dir(&dir, MAX_DISK_BYTES, PRUNE_TARGET_BYTES);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Color;

    #[test]
    fn encode_decode_roundtrip_and_invalid_rejection() {
        let mut pm = Pixmap::new(32, 32).unwrap();
        pm.fill(Color::from_rgba8(10, 80, 220, 255));
        let mut buf = encode(&pm);
        let back = decode(&buf).expect("valid decode");
        assert_eq!((back.width(), back.height()), (32, 32));
        assert_eq!(back.data(), pm.data());

        // Corrupted version rejected
        buf[4] = 99;
        assert!(decode(&buf).is_none());
        // Truncated payload rejected
        assert!(decode(&encode(&pm)[..HEADER_LEN + 8]).is_none());
    }

    #[test]
    fn prune_dir_enforces_byte_budget() {
        let dir = std::env::temp_dir().join(format!("macdock_icon_cache_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut pm = Pixmap::new(32, 32).unwrap();
        pm.fill(Color::from_rgba8(40, 120, 200, 255));
        let bytes = encode(&pm);
        for i in 0..8u64 {
            fs::write(entry_path_in(&dir, i), &bytes).unwrap();
        }
        // Budget allows ~3 files
        prune_dir(&dir, bytes.len() as u64 * 4, bytes.len() as u64 * 3);
        let remaining = fs::read_dir(&dir).unwrap().count();
        assert!(remaining <= 3, "expected <=3 files after prune, got {remaining}");
        let _ = fs::remove_dir_all(&dir);
    }
}
