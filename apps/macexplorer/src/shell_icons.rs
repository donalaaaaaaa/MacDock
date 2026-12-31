//! Real Windows shell icon extraction (`SHGetFileInfoW`) with bounded LRU caching (<= 256 entries)
//! and strict RAII GDI handle cleanup (`DestroyIcon`, `DeleteObject`, `ReleaseDC`).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use crate::fs_engine::DriveKind;

/// Maximum number of cached shell icons (strictly bounded LRU).
pub const MAX_SHELL_ICONS: usize = 256;

/// Cache key for authentic Windows shell icons.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ShellIconKey {
    Folder,
    Drive(DriveKind),
    /// Lowercased file extension without leading dot (or empty string for extensionless files).
    Extension(String),
    /// Lowercased full path for per-file icons (`.exe`, `.ico`, `.lnk`, `.cur`, `.ani`).
    UniquePath(String),
}

/// Derive the canonical cache key for a file or folder entry.
pub fn icon_key_for_entry(is_dir: bool, path: &Path) -> ShellIconKey {
    if is_dir {
        return ShellIconKey::Folder;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "exe" | "ico" | "lnk" | "cur" | "ani" => {
            ShellIconKey::UniquePath(path.to_string_lossy().to_ascii_lowercase())
        }
        _ => ShellIconKey::Extension(ext),
    }
}

/// Bounded LRU map with deterministic recency eviction (`len() <= capacity`).
pub struct BoundedLruCache<K, V> {
    capacity: usize,
    tick: u64,
    map: HashMap<K, (u64, V)>,
}

impl<K: Eq + Hash, V> BoundedLruCache<K, V> {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            tick: 0,
            map: HashMap::with_capacity(cap.min(256)),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if let Some((last_used, val)) = self.map.get_mut(key) {
            *last_used = now;
            Some(val)
        } else {
            None
        }
    }

    pub fn insert(&mut self, key: K, value: V) {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if let Some(entry) = self.map.get_mut(&key) {
            *entry = (now, value);
            return;
        }
        if self.map.len() >= self.capacity {
            let min_tick = self.map.values().map(|(used, _)| *used).min().unwrap_or(0);
            let mut removed = false;
            self.map.retain(|_, (used, _)| {
                if !removed && *used == min_tick {
                    removed = true;
                    false
                } else {
                    true
                }
            });
        }
        self.map.insert(key, (now, value));
    }

    #[allow(dead_code)]
    pub fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }
}

/// Convert raw top-down 32bpp BGRA DIB bytes (plus optional 32bpp mask bytes when alpha is absent)
/// into premultiplied BGRA bytes suitable for `tiny_skia::Pixmap` + `DXGI_FORMAT_B8G8R8A8_UNORM`.
pub fn finalize_icon_bgra(bgra: &mut [u8], mask_bgra: Option<&[u8]>) {
    let has_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
    if !has_alpha {
        if let Some(mask) = mask_bgra.filter(|m| m.len() == bgra.len()) {
            for (p, m) in bgra.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                // In Win32 AND mask, white (255) = transparent, black (0) = opaque
                let a = if m[0] > 127 && m[1] > 127 && m[2] > 127 { 0u8 } else { 255u8 };
                p[3] = a;
                if a == 0 {
                    p[0] = 0;
                    p[1] = 0;
                    p[2] = 0;
                }
            }
        } else {
            for p in bgra.chunks_exact_mut(4) {
                p[3] = 255;
            }
        }
    } else {
        for p in bgra.chunks_exact_mut(4) {
            let a = p[3] as u32;
            p[0] = ((p[0] as u32 * a + 127) / 255) as u8;
            p[1] = ((p[1] as u32 * a + 127) / 255) as u8;
            p[2] = ((p[2] as u32 * a + 127) / 255) as u8;
        }
    }
}

fn key_hash(key: &ShellIconKey) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

// =============================================================================
// Windows Shell Icon Extraction + RAII GDI Cleanup
// =============================================================================

#[cfg(target_os = "windows")]
mod win_extract {
    use super::*;
    use std::sync::Arc;
    use macdock_glass::draw::hash_key;
    use tiny_skia::{IntSize, Pixmap};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, HDC, HGDIOBJ,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    };
    use windows::Win32::UI::Shell::{
        SHGetFileInfoW, SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

    struct IconGuard(HICON);
    impl Drop for IconGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = DestroyIcon(self.0);
                }
            }
        }
    }

    struct GdiObjGuard(HGDIOBJ);
    impl Drop for GdiObjGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = DeleteObject(self.0);
                }
            }
        }
    }

    struct ScreenDcGuard(HDC);
    impl Drop for ScreenDcGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = ReleaseDC(HWND::default(), self.0);
                }
            }
        }
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn hicon_to_pixmap(hicon: HICON) -> Option<(u32, u32, Pixmap)> {
        let _icon_guard = IconGuard(hicon);
        unsafe {
            let mut ii = ICONINFO::default();
            if GetIconInfo(hicon, &mut ii).is_err() {
                return None;
            }
            let _color_guard = GdiObjGuard(HGDIOBJ(ii.hbmColor.0));
            let _mask_guard = GdiObjGuard(HGDIOBJ(ii.hbmMask.0));

            if ii.hbmColor.0.is_null() {
                return None;
            }

            let mut bm = BITMAP::default();
            let got = GetObjectW(
                HGDIOBJ(ii.hbmColor.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            );
            if got <= 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
                return None;
            }

            let w = bm.bmWidth as u32;
            let h = bm.bmHeight as u32;
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let hdc = GetDC(HWND::default());
            if hdc.0.is_null() {
                return None;
            }
            let _dc_guard = ScreenDcGuard(hdc);

            let mut bgra = vec![0u8; (w * h * 4) as usize];
            let lines = GetDIBits(
                hdc,
                ii.hbmColor,
                0,
                h,
                Some(bgra.as_mut_ptr().cast()),
                &mut bi,
                DIB_RGB_COLORS,
            );
            if lines <= 0 {
                return None;
            }

            let has_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
            let mask_bytes = if !has_alpha && !ii.hbmMask.0.is_null() {
                let mut m_buf = vec![0u8; (w * h * 4) as usize];
                let m_lines = GetDIBits(
                    hdc,
                    ii.hbmMask,
                    0,
                    h,
                    Some(m_buf.as_mut_ptr().cast()),
                    &mut bi,
                    DIB_RGB_COLORS,
                );
                if m_lines > 0 { Some(m_buf) } else { None }
            } else {
                None
            };

            finalize_icon_bgra(&mut bgra, mask_bytes.as_deref());
            let sz = IntSize::from_wh(w, h)?;
            let pm = Pixmap::from_vec(bgra, sz)?;
            Some((w, h, pm))
        }
    }

    fn query_shgfi_icon(
        target: &str,
        attrs: FILE_FLAGS_AND_ATTRIBUTES,
        flags: SHGFI_FLAGS,
    ) -> Option<(u32, u32, Pixmap)> {
        let wtarget = wide_z(target);
        unsafe {
            let mut shfi = SHFILEINFOW::default();
            let rc = SHGetFileInfoW(
                PCWSTR(wtarget.as_ptr()),
                attrs,
                Some(&mut shfi),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                flags,
            );
            if rc == 0 || shfi.hIcon.0.is_null() {
                return None;
            }
            hicon_to_pixmap(shfi.hIcon)
        }
    }

    pub struct ShellIconCache {
        lru: BoundedLruCache<ShellIconKey, Option<(u64, Arc<Pixmap>)>>,
    }

    impl ShellIconCache {
        pub fn new() -> Self {
            Self {
                lru: BoundedLruCache::new(MAX_SHELL_ICONS),
            }
        }

        pub fn get_for_entry(&mut self, is_dir: bool, path: &Path) -> Option<(u64, Arc<Pixmap>)> {
            let key = icon_key_for_entry(is_dir, path);
            if let Some(cached) = self.lru.get(&key) {
                return cached.clone();
            }
            let extracted = match &key {
                ShellIconKey::Folder => query_shgfi_icon(
                    "folder",
                    FILE_ATTRIBUTE_DIRECTORY,
                    SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
                ),
                ShellIconKey::Extension(ext) => {
                    let probe = if ext.is_empty() {
                        "file".to_string()
                    } else {
                        format!("file.{ext}")
                    };
                    query_shgfi_icon(
                        &probe,
                        FILE_ATTRIBUTE_NORMAL,
                        SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
                    )
                }
                ShellIconKey::UniquePath(_) => {
                    let path_s = path.to_string_lossy();
                    query_shgfi_icon(&path_s, FILE_FLAGS_AND_ATTRIBUTES(0), SHGFI_ICON | SHGFI_SMALLICON).or_else(
                        || {
                            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("exe");
                            query_shgfi_icon(
                                &format!("file.{ext}"),
                                FILE_ATTRIBUTE_NORMAL,
                                SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
                            )
                        },
                    )
                }
                ShellIconKey::Drive(_) => None,
            }
            .map(|(w, h, pm)| {
                let hkey = hash_key("me_ico", &[key_hash(&key), w as u64, h as u64]);
                (hkey, Arc::new(pm))
            });
            self.lru.insert(key, extracted.clone());
            extracted
        }

        pub fn get_for_drive(&mut self, kind: DriveKind, root: &str) -> Option<(u64, Arc<Pixmap>)> {
            let key = ShellIconKey::Drive(kind);
            if let Some(cached) = self.lru.get(&key) {
                return cached.clone();
            }
            let extracted = query_shgfi_icon(root, FILE_FLAGS_AND_ATTRIBUTES(0), SHGFI_ICON | SHGFI_SMALLICON)
                .or_else(|| {
                    query_shgfi_icon(
                        "drive",
                        FILE_ATTRIBUTE_DIRECTORY,
                        SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
                    )
                })
                .map(|(w, h, pm)| {
                    let hkey = hash_key("me_ico", &[key_hash(&key), w as u64, h as u64]);
                    (hkey, Arc::new(pm))
                });
            self.lru.insert(key, extracted.clone());
            extracted
        }

        pub fn get_for_folder(&mut self) -> Option<(u64, Arc<Pixmap>)> {
            self.get_for_entry(true, Path::new("folder"))
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_extract::ShellIconCache;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_icon_key_classifies_folders_extensions_and_unique_executables() {
        assert_eq!(icon_key_for_entry(true, Path::new(r"C:\Users\Demo")), ShellIconKey::Folder);
        assert_eq!(
            icon_key_for_entry(false, Path::new(r"C:\Docs\Report.PDF")),
            ShellIconKey::Extension("pdf".to_string())
        );
        assert_eq!(
            icon_key_for_entry(false, Path::new(r"C:\Docs\Makefile")),
            ShellIconKey::Extension(String::new())
        );
        assert_eq!(
            icon_key_for_entry(false, Path::new(r"C:\Tools\App.EXE")),
            ShellIconKey::UniquePath(r"c:\tools\app.exe".to_string())
        );
        assert_eq!(
            icon_key_for_entry(false, Path::new(r"C:\Desktop\Shortcut.LNK")),
            ShellIconKey::UniquePath(r"c:\desktop\shortcut.lnk".to_string())
        );
    }

    #[test]
    fn bounded_lru_cache_evicts_least_recently_used_and_respects_256_cap() {
        let mut cache: BoundedLruCache<ShellIconKey, usize> = BoundedLruCache::new(3);
        let k1 = ShellIconKey::Folder;
        let k2 = ShellIconKey::Extension("rs".into());
        let k3 = ShellIconKey::Drive(DriveKind::Fixed);
        let k4 = ShellIconKey::Extension("png".into());

        cache.insert(k1.clone(), 1);
        cache.insert(k2.clone(), 2);
        cache.insert(k3.clone(), 3);
        assert_eq!(cache.len(), 3);

        // Touch k1 so k2 becomes the least recently used
        assert_eq!(cache.get(&k1), Some(&1));
        cache.insert(k4.clone(), 4);

        assert_eq!(cache.len(), 3);
        assert!(cache.contains_key(&k1));
        assert!(!cache.contains_key(&k2), "least recently used key should be evicted");
        assert!(cache.contains_key(&k3));
        assert!(cache.contains_key(&k4));

        // Stress test default 256-entry cap
        let mut big: BoundedLruCache<ShellIconKey, u32> = BoundedLruCache::new(MAX_SHELL_ICONS);
        for i in 0..400u32 {
            big.insert(ShellIconKey::Extension(format!("ext{i}")), i);
        }
        assert_eq!(big.len(), MAX_SHELL_ICONS);
        assert_eq!(big.capacity(), 256);
        assert!(!big.contains_key(&ShellIconKey::Extension("ext0".into())));
        assert!(big.contains_key(&ShellIconKey::Extension("ext399".into())));
    }

    #[test]
    fn finalize_icon_bgra_premultiplies_alpha_and_applies_mask_fallback() {
        // Straight BGRA with 50% alpha
        let mut straight = vec![200u8, 100, 50, 128];
        finalize_icon_bgra(&mut straight, None);
        assert_eq!(straight, vec![100, 50, 25, 128]);

        // Zero-alpha legacy icon with 2 pixels: pixel 0 transparent (white mask), pixel 1 opaque (black mask)
        let mut legacy = vec![10, 20, 30, 0, 40, 50, 60, 0];
        let mask = vec![255, 255, 255, 0, 0, 0, 0, 0];
        finalize_icon_bgra(&mut legacy, Some(&mask));
        assert_eq!(legacy, vec![0, 0, 0, 0, 40, 50, 60, 255]);
    }
}
