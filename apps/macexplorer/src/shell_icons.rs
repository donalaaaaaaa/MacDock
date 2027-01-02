//! Real Windows shell icon extraction (`SHGetFileInfoW`) with bounded LRU caching (<= 256 entries)
//! and strict RAII GDI handle cleanup (`DestroyIcon`, `DeleteObject`, `ReleaseDC`).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use crate::fs_engine::DriveKind;

/// Maximum number of cached shell icons (strictly bounded LRU).
pub const MAX_SHELL_ICONS: usize = 256;
/// Maximum total decoded bytes cached for shell icons per LRU (16 MiB).
pub const MAX_ICON_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Keep decoded BGRA pixels within 18 MiB even on a large, low-DPI desktop.
const DEFAULT_THUMBNAILS: usize = 128;
const THUMB_PIXEL_BUDGET: usize = 18 * 1024 * 1024 / 4;
/// Maximum total decoded BGRA bytes retained in the thumbnail cache (18 MiB).
pub const MAX_THUMB_CACHE_BYTES: usize = THUMB_PIXEL_BUDGET * 4;
const MIN_THUMB_DIM: usize = 32;
const MAX_THUMBNAILS: usize = THUMB_PIXEL_BUDGET / (MIN_THUMB_DIM * MIN_THUMB_DIM);
/// Maximum icon bitmap dimension accepted from Win32 GDI (prevents OOM/overflow on malformed icons).
pub const MAX_ICON_DIM: u32 = 1024;
/// Maximum decoded thumbnail dimension in pixels (`<= 96x96` premultiplied BGRA).
pub const MAX_THUMB_DIM: u32 = 96;
/// Maximum decoded byte size for a single thumbnail (`96 * 96 * 4` bytes).
pub const MAX_THUMB_DECODED_BYTES: usize = (MAX_THUMB_DIM as usize) * (MAX_THUMB_DIM as usize) * 4;
/// Maximum source image file size decoded for thumbnails (20 MB).
pub const MAX_THUMB_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum source image dimension accepted before scaling (prevents decompression bombs).
pub const MAX_THUMB_SRC_DIM: u32 = 32_768;
/// Maximum source image total pixels accepted before scaling (64 MP; prevents `32768x32768` decompression bombs).
pub const MAX_THUMB_SRC_PIXELS: u64 = 64_000_000;

fn grid_cache_limits(visible_items: usize) -> (usize, u32) {
    let slots = visible_items.clamp(DEFAULT_THUMBNAILS, MAX_THUMBNAILS);
    let side = ((THUMB_PIXEL_BUDGET / slots) as f64).sqrt() as u32;
    // Use coarse steps so small resizes do not repeatedly invalidate the cache.
    (slots, (side / 16 * 16).min(MAX_THUMB_DIM))
}

/// Returns `true` for image formats supported by the WIC thumbnail decoder.
pub fn is_supported_thumbnail_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .is_some_and(|ext| matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp"))
}

/// Compute aspect-ratio-preserving thumbnail target dimensions bounded by `max_dim` (never upscaling).
/// Rejects zero dimensions, dimensions exceeding `MAX_THUMB_SRC_DIM`, total pixel counts exceeding
/// `MAX_THUMB_SRC_PIXELS` (decompression bombs), and `max_dim > MAX_THUMB_DIM`.
pub fn compute_thumbnail_fit(src_w: u32, src_h: u32, max_dim: u32) -> Option<(u32, u32)> {
    if src_w == 0
        || src_h == 0
        || max_dim == 0
        || max_dim > MAX_THUMB_DIM
        || src_w > MAX_THUMB_SRC_DIM
        || src_h > MAX_THUMB_SRC_DIM
    {
        return None;
    }
    let src_pixels = (src_w as u64).checked_mul(src_h as u64)?;
    if src_pixels > MAX_THUMB_SRC_PIXELS {
        return None;
    }
    if src_w <= max_dim && src_h <= max_dim {
        return Some((src_w, src_h));
    }
    let scale = (max_dim as f64 / src_w as f64).min(max_dim as f64 / src_h as f64);
    let dst_w = ((src_w as f64 * scale).round() as u32).clamp(1, max_dim);
    let dst_h = ((src_h as f64 * scale).round() as u32).clamp(1, max_dim);
    Some((dst_w, dst_h))
}

/// Validate decoded thumbnail output dimensions and compute `(stride, byte_len)` before allocation.
pub fn checked_thumbnail_buffer_len(dst_w: u32, dst_h: u32) -> Option<(u32, usize)> {
    if dst_w == 0 || dst_h == 0 || dst_w > MAX_THUMB_DIM || dst_h > MAX_THUMB_DIM {
        return None;
    }
    let stride = dst_w.checked_mul(4)?;
    let byte_len = (stride as usize).checked_mul(dst_h as usize)?;
    if byte_len == 0 || byte_len > MAX_THUMB_DECODED_BYTES {
        return None;
    }
    Some((stride, byte_len))
}

#[cfg(target_os = "windows")]
fn try_alloc_zeroed(byte_len: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(byte_len).ok()?;
    buf.resize(byte_len, 0);
    Some(buf)
}

/// Validate Win32 icon bitmap dimensions and optional row stride, returning `(width, height, bgra_byte_len)`.
pub fn checked_icon_buffer_len(
    width: i32,
    height: i32,
    width_bytes: Option<i32>,
    bits_pixel: Option<u16>,
) -> Option<(u32, u32, usize)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let w = width as u32;
    let h = height as u32;
    if w > MAX_ICON_DIM || h > MAX_ICON_DIM {
        return None;
    }
    if let (Some(stride), Some(bpp)) = (width_bytes, bits_pixel) {
        if stride <= 0 || bpp == 0 {
            return None;
        }
        let min_row_bits = (w as u64).checked_mul(bpp as u64)?;
        let min_row_bytes = min_row_bits.div_ceil(8);
        if (stride as u64) < min_row_bytes {
            return None;
        }
    }
    let byte_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    Some((w, h, byte_len))
}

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
/// Remote UNC and Win32/NT device paths never use `UniquePath` so they always resolve via
/// local extension attributes without triggering outbound SMB/NTLM connections.
pub fn icon_key_for_entry(is_dir: bool, path: &Path) -> ShellIconKey {
    if is_dir {
        return ShellIconKey::Folder;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if crate::fs_engine::is_unc_or_device_path(path) {
        return ShellIconKey::Extension(ext);
    }
    match ext.as_str() {
        "exe" | "ico" | "lnk" | "cur" | "ani" => {
            ShellIconKey::UniquePath(path.to_string_lossy().to_ascii_lowercase())
        }
        _ => ShellIconKey::Extension(ext),
    }
}

/// Returns `true` only if `path` is safe to pass directly to `SHGetFileInfoW` without
/// `SHGFI_USEFILEATTRIBUTES` (rejecting UNC/device paths, reparse points, and `.lnk` shortcuts
/// whose payload references remote/UNC/network paths that could leak NTLM credentials).
pub fn can_extract_direct_icon(path: &Path) -> bool {
    if crate::fs_engine::is_unc_or_device_path(path) || crate::fs_engine::has_control_chars(path) {
        return false;
    }
    if crate::fs_engine::is_reparse_point(path) {
        return false;
    }
    let is_lnk = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
    if is_lnk {
        return crate::fs_engine::is_safe_local_lnk(path);
    }
    true
}

/// Bounded LRU map with deterministic recency eviction (`len() <= capacity` and optional `total_bytes <= max_bytes`).
pub struct BoundedLruCache<K, V> {
    capacity: usize,
    max_bytes: usize,
    total_bytes: usize,
    tick: u64,
    frame_start: u64,
    frame_slots: usize,
    map: HashMap<K, (u64, usize, V)>,
}

impl<K: Eq + Hash + Clone, V> BoundedLruCache<K, V> {
    pub fn new(capacity: usize) -> Self {
        Self::with_byte_budget(capacity, usize::MAX)
    }

    pub fn with_byte_budget(capacity: usize, max_bytes: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            tick: 0,
            frame_start: 0,
            frame_slots: cap,
            map: HashMap::with_capacity(cap.min(256)),
        }
    }

    // Count each key only once per paint. Once all slots are in use by this frame,
    // a miss must use the fallback instead of evicting another visible item and retrying.
    fn begin_frame(&mut self, capacity: usize) {
        self.capacity = capacity.max(1);
        if self.map.len() > self.capacity {
            let mut ages: Vec<_> = self.map.values().map(|(tick, _, _)| *tick).collect();
            let discard = ages.len() - self.capacity;
            let cutoff = *ages.select_nth_unstable(discard).1;
            self.map.retain(|_, (tick, _, _)| *tick >= cutoff);
            self.total_bytes = self
                .map
                .values()
                .fold(0usize, |acc, (_, b, _)| acc.saturating_add(*b));
        }
        self.frame_start = self.tick;
        self.frame_slots = self.capacity;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[cfg(test)]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if let Some((last_used, _, val)) = self.map.get_mut(key) {
            if *last_used <= self.frame_start {
                self.frame_slots = self.frame_slots.saturating_sub(1);
            }
            *last_used = now;
            Some(val)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn insert(&mut self, key: K, value: V) {
        self.insert_sized(key, value, 0);
    }

    pub fn insert_sized(&mut self, key: K, value: V, entry_bytes: usize) {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if let Some(entry) = self.map.get_mut(&key) {
            if entry.0 <= self.frame_start {
                self.frame_slots = self.frame_slots.saturating_sub(1);
            }
            self.total_bytes = self.total_bytes.saturating_sub(entry.1);
            *entry = (now, entry_bytes, value);
            self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
            self.evict_over_budget(Some(&key));
            return;
        }
        while !self.map.is_empty()
            && (self.map.len() >= self.capacity
                || (self.max_bytes < usize::MAX
                    && self.total_bytes.saturating_add(entry_bytes) > self.max_bytes))
        {
            if !self.evict_oldest(None) {
                break;
            }
        }
        self.map.insert(key, (now, entry_bytes, value));
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.frame_slots = self.frame_slots.saturating_sub(1);
    }

    fn evict_over_budget(&mut self, keep_key: Option<&K>) {
        if self.max_bytes == usize::MAX {
            return;
        }
        while self.total_bytes > self.max_bytes && self.map.len() > 1 {
            if !self.evict_oldest(keep_key) {
                break;
            }
        }
    }

    fn evict_oldest(&mut self, keep_key: Option<&K>) -> bool {
        let evict_key = self
            .map
            .iter()
            .filter(|(k, _)| keep_key.is_none_or(|keep| *k != keep))
            .min_by_key(|(_, (used, _, _))| *used)
            .map(|(k, _)| k.clone());
        if let Some(k) = evict_key {
            if let Some((_, b, _)) = self.map.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(b);
                return true;
            }
        }
        false
    }

    pub fn clear_and_shrink(&mut self) {
        self.map.clear();
        self.map.shrink_to_fit();
        self.total_bytes = 0;
        self.frame_start = self.tick;
        self.frame_slots = self.capacity;
    }

    pub fn reset_capacity(&mut self, capacity: usize) {
        self.capacity = capacity.max(1);
        self.clear_and_shrink();
    }

    #[cfg(test)]
    pub fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }
}

/// Convert raw top-down 32bpp BGRA DIB bytes (plus optional 32bpp mask bytes when alpha is absent)
/// into premultiplied BGRA bytes suitable for `tiny_skia::Pixmap` + `DXGI_FORMAT_B8G8R8A8_UNORM`.
pub fn finalize_icon_bgra(bgra: &mut [u8], mask_bgra: Option<&[u8]>) {
    let has_alpha = bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    if !has_alpha {
        if let Some(mask) = mask_bgra.filter(|m| m.len() == bgra.len()) {
            for (p, m) in bgra
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(mask.as_chunks::<4>().0)
            {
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
            for p in bgra.as_chunks_mut::<4>().0 {
                p[3] = 255;
            }
        }
    } else {
        for p in bgra.as_chunks_mut::<4>().0 {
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
    use std::os::windows::fs::MetadataExt;
    use std::sync::Arc;
    use macdock_glass::draw::hash_key;
    use tiny_skia::{IntSize, Pixmap};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GENERIC_READ, HWND};
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, HDC, HGDIOBJ,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
        WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{
        SHGetFileInfoW, SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SMALLICON,
        SHGFI_USEFILEATTRIBUTES,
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

    use crate::fs_engine::wide_z;

    fn make_topdown_bgra_bmi(w: u32, h: u32) -> BITMAPINFO {
        BITMAPINFO {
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
        }
    }

    fn hicon_to_pixmap(hicon: HICON) -> Option<(u32, u32, Pixmap)> {
        if hicon.0.is_null() {
            return None;
        }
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
            if got < std::mem::size_of::<BITMAP>() as i32 {
                return None;
            }
            let (w, h, byte_len) =
                checked_icon_buffer_len(bm.bmWidth, bm.bmHeight, Some(bm.bmWidthBytes), Some(bm.bmBitsPixel))?;

            let hdc = GetDC(HWND::default());
            if hdc.0.is_null() {
                return None;
            }
            let _dc_guard = ScreenDcGuard(hdc);

            let mut bgra = try_alloc_zeroed(byte_len)?;
            let mut color_bi = make_topdown_bgra_bmi(w, h);
            let lines = GetDIBits(
                hdc,
                ii.hbmColor,
                0,
                h,
                Some(bgra.as_mut_ptr().cast()),
                &mut color_bi,
                DIB_RGB_COLORS,
            );
            if lines as u32 != h {
                return None;
            }

            let has_alpha = bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
            let mask_bytes = if !has_alpha && !ii.hbmMask.0.is_null() {
                let mut mbm = BITMAP::default();
                let mgot = GetObjectW(
                    HGDIOBJ(ii.hbmMask.0),
                    std::mem::size_of::<BITMAP>() as i32,
                    Some(&mut mbm as *mut _ as *mut _),
                );
                let mask_ok = mgot >= std::mem::size_of::<BITMAP>() as i32
                    && mbm.bmWidth == bm.bmWidth
                    && mbm.bmHeight >= bm.bmHeight
                    && checked_icon_buffer_len(
                        mbm.bmWidth,
                        bm.bmHeight,
                        Some(mbm.bmWidthBytes),
                        Some(mbm.bmBitsPixel),
                    )
                    .is_some();
                if mask_ok {
                    if let Some(mut m_buf) = try_alloc_zeroed(byte_len) {
                        // Always construct a fresh BITMAPINFO header; never reuse `color_bi` mutated by GetDIBits.
                        let mut mask_bi = make_topdown_bgra_bmi(w, h);
                        let m_lines = GetDIBits(
                            hdc,
                            ii.hbmMask,
                            0,
                            h,
                            Some(m_buf.as_mut_ptr().cast()),
                            &mut mask_bi,
                            DIB_RGB_COLORS,
                        );
                        if m_lines as u32 == h { Some(m_buf) } else { None }
                    } else {
                        None
                    }
                } else {
                    None
                }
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
                if !shfi.hIcon.0.is_null() {
                    let _ = DestroyIcon(shfi.hIcon);
                }
                return None;
            }
            hicon_to_pixmap(shfi.hIcon)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct ThumbKey {
        path_lc: String,
        modified_filetime: u64,
        size: u64,
    }

    fn thumb_key_hash(key: &ThumbKey) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        h.finish()
    }

    fn decode_wic_thumbnail(
        factory: &IWICImagingFactory,
        path: &Path,
        max_dim: u32,
    ) -> Option<(u32, u32, Pixmap)> {
        if crate::fs_engine::is_unc_or_device_path(path) {
            return None;
        }
        let meta = std::fs::symlink_metadata(path).ok()?;
        // Reject directories, empty/oversized files (>20 MB), and reparse points (0x0400)
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_THUMB_FILE_BYTES {
            return None;
        }
        if (meta.file_attributes() & 0x0400) != 0 {
            return None;
        }

        let wpath = wide_z(&path.to_string_lossy());
        unsafe {
            let decoder = factory
                .CreateDecoderFromFilename(
                    PCWSTR(wpath.as_ptr()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .ok()?;
            let frame = decoder.GetFrame(0).ok()?;
            let mut src_w = 0u32;
            let mut src_h = 0u32;
            frame.GetSize(&mut src_w, &mut src_h).ok()?;
            let (dst_w, dst_h) = compute_thumbnail_fit(src_w, src_h, max_dim)?;

            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(&frame, dst_w, dst_h, WICBitmapInterpolationModeFant)
                .ok()?;

            let converter = factory.CreateFormatConverter().ok()?;
            converter
                .Initialize(
                    &scaler,
                    &GUID_WICPixelFormat32bppPBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .ok()?;

            let (stride, byte_len) = checked_thumbnail_buffer_len(dst_w, dst_h)?;
            let mut bgra = try_alloc_zeroed(byte_len)?;
            converter.CopyPixels(std::ptr::null(), stride, &mut bgra).ok()?;

            let sz = IntSize::from_wh(dst_w, dst_h)?;
            let pm = Pixmap::from_vec(bgra, sz)?;
            Some((dst_w, dst_h, pm))
        }
    }

    pub struct ShellIconCache {
        lru: BoundedLruCache<ShellIconKey, Option<(u64, Arc<Pixmap>)>>,
        lru_large: BoundedLruCache<ShellIconKey, Option<(u64, Arc<Pixmap>)>>,
        thumb_lru: BoundedLruCache<ThumbKey, Option<(u64, Arc<Pixmap>)>>,
        thumb_dim: u32,
        wic_factory: Option<IWICImagingFactory>,
        wic_init_attempted: bool,
    }

    impl ShellIconCache {
        pub fn new() -> Self {
            Self {
                lru: BoundedLruCache::with_byte_budget(MAX_SHELL_ICONS, MAX_ICON_CACHE_BYTES),
                lru_large: BoundedLruCache::with_byte_budget(MAX_SHELL_ICONS, MAX_ICON_CACHE_BYTES),
                thumb_lru: BoundedLruCache::with_byte_budget(DEFAULT_THUMBNAILS, MAX_THUMB_CACHE_BYTES),
                thumb_dim: MAX_THUMB_DIM,
                wic_factory: None,
                wic_init_attempted: false,
            }
        }

        pub fn begin_frame(&mut self) {
            self.lru.begin_frame(MAX_SHELL_ICONS);
            self.lru_large.begin_frame(MAX_SHELL_ICONS);
        }

        pub fn begin_grid(&mut self, visible_items: usize) {
            let (slots, dim) = grid_cache_limits(visible_items);
            if dim != self.thumb_dim {
                self.thumb_lru.clear_and_shrink();
                self.thumb_dim = dim;
            }
            self.thumb_lru.begin_frame(slots);
        }

        /// Release cached icons, decoded WIC thumbnails, and the COM WIC factory on standby entry.
        pub fn clear_for_standby(&mut self) {
            self.lru.clear_and_shrink();
            self.lru_large.clear_and_shrink();
            self.thumb_lru.reset_capacity(DEFAULT_THUMBNAILS);
            self.thumb_dim = MAX_THUMB_DIM;
            self.wic_factory = None;
            self.wic_init_attempted = false;
        }

        #[cfg(test)]
        pub fn standby_stats(&self) -> (usize, usize, usize, usize, u32, bool, bool) {
            (
                self.lru.len(),
                self.lru_large.len(),
                self.thumb_lru.len(),
                self.thumb_lru.capacity(),
                self.thumb_dim,
                self.wic_factory.is_some(),
                self.wic_init_attempted,
            )
        }

        fn ensure_wic_factory(&mut self) -> Option<&IWICImagingFactory> {
            if !self.wic_init_attempted {
                self.wic_init_attempted = true;
                self.wic_factory = unsafe {
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
                };
            }
            self.wic_factory.as_ref()
        }

        pub fn get_for_entry_budgeted(
            &mut self,
            is_dir: bool,
            path: &Path,
            remaining_budget: &mut usize,
        ) -> (Option<(u64, Arc<Pixmap>)>, bool) {
            let key = icon_key_for_entry(is_dir, path);
            if let Some(cached) = self.lru.get(&key) {
                return (cached.clone(), false);
            }
            if self.lru.frame_slots == 0 {
                return (None, false);
            }
            if *remaining_budget == 0 {
                return (None, true);
            }
            *remaining_budget -= 1;
            (self.get_for_entry_with_size(is_dir, path, false), false)
        }

        pub fn get_for_entry_large_budgeted(
            &mut self,
            is_dir: bool,
            path: &Path,
            remaining_budget: &mut usize,
        ) -> (Option<(u64, Arc<Pixmap>)>, bool) {
            let key = icon_key_for_entry(is_dir, path);
            if let Some(cached) = self.lru_large.get(&key) {
                return (cached.clone(), false);
            }
            if self.lru_large.frame_slots == 0 {
                return (None, false);
            }
            if *remaining_budget == 0 {
                return (None, true);
            }
            *remaining_budget -= 1;
            (self.get_for_entry_with_size(is_dir, path, true), false)
        }

        pub fn get_thumbnail_budgeted(
            &mut self,
            path: &Path,
            modified_filetime: u64,
            size: u64,
            remaining_budget: &mut usize,
        ) -> (Option<(u64, Arc<Pixmap>)>, bool) {
            if !is_supported_thumbnail_ext(path) || size == 0 || size > MAX_THUMB_FILE_BYTES {
                return (None, false);
            }
            let key = ThumbKey {
                path_lc: path.to_string_lossy().to_ascii_lowercase(),
                modified_filetime,
                size,
            };
            if let Some(cached) = self.thumb_lru.get(&key) {
                return (cached.clone(), false);
            }
            if self.thumb_lru.frame_slots == 0 {
                return (None, false);
            }
            if *remaining_budget == 0 {
                return (None, true);
            }
            *remaining_budget -= 1;

            let dim = self.thumb_dim;
            let decoded = self
                .ensure_wic_factory()
                .and_then(|fac| decode_wic_thumbnail(fac, path, dim))
                .map(|(w, h, pm)| {
                    let hkey = hash_key("me_thm", &[thumb_key_hash(&key), w as u64, h as u64]);
                    (hkey, Arc::new(pm))
                });
            let entry_bytes = decoded.as_ref().map_or(0, |(_, pm)| pm.data().len());
            self.thumb_lru.insert_sized(key, decoded.clone(), entry_bytes);
            (decoded, false)
        }

        fn get_for_entry_with_size(
            &mut self,
            is_dir: bool,
            path: &Path,
            large: bool,
        ) -> Option<(u64, Arc<Pixmap>)> {
            let key = icon_key_for_entry(is_dir, path);
            if large {
                if let Some(cached) = self.lru_large.get(&key) {
                    return cached.clone();
                }
            } else if let Some(cached) = self.lru.get(&key) {
                return cached.clone();
            }
            let size_flag = if large { SHGFI_LARGEICON } else { SHGFI_SMALLICON };
            let extracted = match &key {
                ShellIconKey::Folder => query_shgfi_icon(
                    "folder",
                    FILE_ATTRIBUTE_DIRECTORY,
                    SHGFI_ICON | size_flag | SHGFI_USEFILEATTRIBUTES,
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
                        SHGFI_ICON | size_flag | SHGFI_USEFILEATTRIBUTES,
                    )
                }
                ShellIconKey::UniquePath(_) => {
                    let direct = if can_extract_direct_icon(path) {
                        let path_s = path.to_string_lossy();
                        query_shgfi_icon(&path_s, FILE_FLAGS_AND_ATTRIBUTES(0), SHGFI_ICON | size_flag)
                    } else {
                        None
                    };
                    direct.or_else(|| {
                        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("exe");
                        query_shgfi_icon(
                            &format!("file.{ext}"),
                            FILE_ATTRIBUTE_NORMAL,
                            SHGFI_ICON | size_flag | SHGFI_USEFILEATTRIBUTES,
                        )
                    })
                }
                ShellIconKey::Drive(_) => None,
            }
            .map(|(w, h, pm)| {
                let tag = if large { "me_ico_lg" } else { "me_ico" };
                let hkey = hash_key(tag, &[key_hash(&key), w as u64, h as u64]);
                (hkey, Arc::new(pm))
            });
            let entry_bytes = extracted.as_ref().map_or(0, |(_, pm)| pm.data().len());
            if large {
                self.lru_large.insert_sized(key, extracted.clone(), entry_bytes);
            } else {
                self.lru.insert_sized(key, extracted.clone(), entry_bytes);
            }
            extracted
        }

        pub fn get_for_drive(&mut self, kind: DriveKind, root: &str) -> Option<(u64, Arc<Pixmap>)> {
            let key = ShellIconKey::Drive(kind);
            if let Some(cached) = self.lru.get(&key) {
                return cached.clone();
            }
            let direct = if kind != DriveKind::Network && !crate::fs_engine::is_unc_or_device_str(root) {
                query_shgfi_icon(root, FILE_FLAGS_AND_ATTRIBUTES(0), SHGFI_ICON | SHGFI_LARGEICON)
            } else {
                None
            };
            let extracted = direct
                .or_else(|| {
                    query_shgfi_icon(
                        "drive",
                        FILE_ATTRIBUTE_DIRECTORY,
                        SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
                    )
                })
                .map(|(w, h, pm)| {
                    let hkey = hash_key("me_ico_drv", &[key_hash(&key), w as u64, h as u64]);
                    (hkey, Arc::new(pm))
                });
            let entry_bytes = extracted.as_ref().map_or(0, |(_, pm)| pm.data().len());
            self.lru.insert_sized(key, extracted.clone(), entry_bytes);
            extracted
        }

        pub fn get_for_folder(&mut self) -> Option<(u64, Arc<Pixmap>)> {
            self.get_for_entry_with_size(true, Path::new("folder"), false)
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_extract::ShellIconCache;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_keeps_decoded_pixels_bounded_for_large_views() {
        for count in [1, 128, 512, 560, 2100, MAX_THUMBNAILS, usize::MAX] {
            let (capacity, side) = grid_cache_limits(count);
            assert!(capacity >= count.min(MAX_THUMBNAILS));
            assert!((MIN_THUMB_DIM as u32..=MAX_THUMB_DIM).contains(&side));
            assert!(capacity * (side as usize).pow(2) <= THUMB_PIXEL_BUDGET);
        }
    }

    #[test]
    fn static_thumbnail_grid_stops_requesting_more_frames_even_past_capacity() {
        // A failed decode is cached too. Vary the key without requiring actual images or COM.
        let path = std::env::temp_dir().join("macexplorer-thumbnail-cache-test").join("absent.jpg");
        for items in [96, 187, 200, 560, MAX_THUMBNAILS + 100] {
            let mut icons = ShellIconCache::new();
            let per_frame = if items > MAX_THUMBNAILS { MAX_THUMBNAILS } else { 6 };
            let mut attempts = 0;
            for _ in 0..=items.div_ceil(per_frame) {
                icons.begin_frame();
                icons.begin_grid(items);
                let mut remaining = per_frame;
                let mut deferred = false;
                for key in 0..items {
                    deferred |= icons.get_thumbnail_budgeted(&path, key as u64, 1, &mut remaining).1;
                }
                attempts += per_frame - remaining;
                if !deferred {
                    break;
                }
            }
            assert_eq!(attempts, items.min(MAX_THUMBNAILS));
            icons.begin_grid(items);
            let mut budget = 6;
            for key in 0..items {
                assert!(!icons.get_thumbnail_budgeted(&path, key as u64, 1, &mut budget).1);
            }
            assert_eq!(budget, 6);
        }
    }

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
        assert!(cache.is_empty());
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

    #[test]
    fn checked_icon_buffer_len_rejects_negative_oversized_and_bad_stride() {
        assert_eq!(checked_icon_buffer_len(16, 16, Some(64), Some(32)), Some((16, 16, 1024)));
        assert_eq!(checked_icon_buffer_len(32, 32, Some(4), Some(1)), Some((32, 32, 4096)));
        assert_eq!(checked_icon_buffer_len(0, 16, Some(64), Some(32)), None);
        assert_eq!(checked_icon_buffer_len(-16, 16, Some(64), Some(32)), None);
        assert_eq!(checked_icon_buffer_len(16, -1, Some(64), Some(32)), None);
        assert_eq!(checked_icon_buffer_len(2048, 32, Some(8192), Some(32)), None);
        assert_eq!(checked_icon_buffer_len(i32::MAX, i32::MAX, Some(4), Some(32)), None);
        // Insufficient stride for 32px * 32bpp (needs >= 128 bytes)
        assert_eq!(checked_icon_buffer_len(32, 32, Some(64), Some(32)), None);
        assert_eq!(checked_icon_buffer_len(32, 32, Some(0), Some(32)), None);
        assert_eq!(checked_icon_buffer_len(32, 32, Some(128), Some(0)), None);
    }

    #[test]
    fn thumbnail_ext_filter_and_aspect_ratio_fit_work() {
        for ok in ["a.png", "b.JPG", "c.jpeg", "d.bmp", "e.Gif", "f.webp"] {
            assert!(is_supported_thumbnail_ext(Path::new(ok)), "expected supported: {ok}");
        }
        for no in ["a.txt", "b.pdf", "c.svg", "d.ico", "README"] {
            assert!(!is_supported_thumbnail_ext(Path::new(no)), "expected unsupported: {no}");
        }

        // Preserve aspect ratio without upscaling
        assert_eq!(compute_thumbnail_fit(64, 48, 96), Some((64, 48)));
        assert_eq!(compute_thumbnail_fit(1920, 1080, 96), Some((96, 54)));
        assert_eq!(compute_thumbnail_fit(1080, 1920, 96), Some((54, 96)));
        assert_eq!(compute_thumbnail_fit(4000, 10, 96), Some((96, 1)));
        // Reject degenerate/oversized dimensions
        assert_eq!(compute_thumbnail_fit(0, 100, 96), None);
        assert_eq!(compute_thumbnail_fit(100, 0, 96), None);
        assert_eq!(compute_thumbnail_fit(MAX_THUMB_SRC_DIM + 1, 100, 96), None);
    }

    #[test]
    fn bounded_lru_clear_and_shrink_resets_entries_and_frame_slots() {
        let mut cache: BoundedLruCache<ShellIconKey, u32> = BoundedLruCache::new(4);
        cache.insert(ShellIconKey::Folder, 1);
        cache.insert(ShellIconKey::Extension("rs".into()), 2);
        assert_eq!(cache.len(), 2);
        cache.clear_and_shrink();
        assert!(cache.is_empty());
        assert_eq!(cache.frame_slots, 4);
        cache.insert(ShellIconKey::Drive(DriveKind::Fixed), 3);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn standby_cache_eviction_resets_inflated_grid_capacity_and_restores_cleanly_on_wake() {
        let mut icons = ShellIconCache::new();
        // Inflate grid thumbnail cache capacity as if viewing a large 600-item folder
        icons.begin_frame();
        icons.begin_grid(600);
        let (_, _, _, cap_before, dim_before, _, _) = icons.standby_stats();
        assert!(cap_before >= 600);
        assert!(dim_before < MAX_THUMB_DIM);

        let path = std::env::temp_dir().join("macexplorer-standby-test").join("missing.png");
        let mut budget = 4;
        for i in 0..4u64 {
            let _ = icons.get_thumbnail_budgeted(&path, i, 1024, &mut budget);
        }
        assert_eq!(icons.standby_stats().2, 4);

        // Entering standby must evict all cached entries, reset thumb_dim and capacity, and drop WIC state
        icons.clear_for_standby();
        let (lru_len, large_len, thumb_len, thumb_cap, thumb_dim, has_wic, wic_tried) = icons.standby_stats();
        assert_eq!(lru_len, 0);
        assert_eq!(large_len, 0);
        assert_eq!(thumb_len, 0);
        assert_eq!(thumb_cap, DEFAULT_THUMBNAILS);
        assert_eq!(thumb_dim, MAX_THUMB_DIM);
        assert!(!has_wic);
        assert!(!wic_tried);

        // Waking up and populating again works cleanly with full frame budget
        icons.begin_frame();
        icons.begin_grid(32);
        assert_eq!(icons.standby_stats().3, DEFAULT_THUMBNAILS);
        let mut wake_budget = 2;
        let _ = icons.get_thumbnail_budgeted(&path, 1, 1024, &mut wake_budget);
        assert_eq!(wake_budget, 1);
        assert_eq!(icons.standby_stats().2, 1);
    }

    #[test]
    fn unc_and_remote_lnk_paths_are_rejected_for_direct_icon_extraction() {
        // UNC / device paths must never produce UniquePath keys or pass direct icon extraction.
        for bad in [
            r"\\attacker\share\app.exe",
            r"\\10.0.0.5\c$\shortcut.lnk",
            "//server/share/icon.ico",
            r"\\?\C:\Windows\notepad.exe",
            r"\??\C:\Windows\notepad.exe",
        ] {
            let p = Path::new(bad);
            assert!(
                matches!(icon_key_for_entry(false, p), ShellIconKey::Extension(_)),
                "UNC/device path {bad} must downgrade to Extension key"
            );
            assert!(
                !can_extract_direct_icon(p),
                "UNC/device path {bad} must be rejected for direct icon extraction"
            );
        }

        // Local .lnk pointing to UNC icon must be rejected; clean local .lnk is allowed.
        let dir = std::env::temp_dir().join(format!("macexplorer_lnk_icon_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut base = vec![0u8; 76];
        base[0..4].copy_from_slice(&76u32.to_le_bytes());
        base[4..20].copy_from_slice(&[
            0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
        ]);

        let mut evil_lnk = base.clone();
        for u in r"\\evil-smb\share\leak.ico".encode_utf16() {
            evil_lnk.extend_from_slice(&u.to_le_bytes());
        }
        let evil_path = dir.join("evil.lnk");
        std::fs::write(&evil_path, &evil_lnk).unwrap();
        assert!(!can_extract_direct_icon(&evil_path));

        let mut safe_lnk = base;
        for u in r"C:\Windows\System32\notepad.exe".encode_utf16() {
            safe_lnk.extend_from_slice(&u.to_le_bytes());
        }
        let safe_path = dir.join("safe.lnk");
        std::fs::write(&safe_path, &safe_lnk).unwrap();
        assert!(can_extract_direct_icon(&safe_path));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_decompression_bombs_and_oversized_buffers_are_rejected() {
        // Huge square images within MAX_THUMB_SRC_DIM but exceeding MAX_THUMB_SRC_PIXELS (64 MP)
        assert_eq!(compute_thumbnail_fit(32_768, 32_768, 96), None);
        assert_eq!(compute_thumbnail_fit(16_384, 16_384, 96), None);
        assert_eq!(compute_thumbnail_fit(10_000, 10_000, 96), None);
        // Overflowing u32*u32 dimensions
        assert_eq!(compute_thumbnail_fit(u32::MAX, 2, 96), None);
        // Target max_dim exceeding MAX_THUMB_DIM is rejected
        assert_eq!(compute_thumbnail_fit(512, 512, MAX_THUMB_DIM + 1), None);
        // Realistic 8K photo (7680x4320 = 33.1 MP <= 64 MP) is still accepted
        assert_eq!(compute_thumbnail_fit(7680, 4320, 96), Some((96, 54)));

        // Output buffer validation
        assert_eq!(checked_thumbnail_buffer_len(96, 96), Some((384, MAX_THUMB_DECODED_BYTES)));
        assert_eq!(checked_thumbnail_buffer_len(0, 96), None);
        assert_eq!(checked_thumbnail_buffer_len(96, 0), None);
        assert_eq!(checked_thumbnail_buffer_len(MAX_THUMB_DIM + 1, 96), None);
        assert_eq!(checked_thumbnail_buffer_len(96, MAX_THUMB_DIM + 1), None);
    }

    #[test]
    fn bounded_lru_byte_budget_caps_memory_across_10000_images() {
        let thumb_bytes = MAX_THUMB_DECODED_BYTES; // 36,864 bytes (96x96 BGRA)
        let mut cache: BoundedLruCache<u32, usize> =
            BoundedLruCache::with_byte_budget(MAX_THUMBNAILS, MAX_THUMB_CACHE_BYTES);

        for i in 0..10_000u32 {
            cache.insert_sized(i, i as usize, thumb_bytes);
            assert!(cache.len() <= MAX_THUMBNAILS);
            assert!(
                cache.total_bytes() <= MAX_THUMB_CACHE_BYTES,
                "cache exceeded byte cap at item {i}: {} > {}",
                cache.total_bytes(),
                MAX_THUMB_CACHE_BYTES
            );
        }

        // Oldest entries must have been evicted while newest entries survive
        assert!(!cache.contains_key(&0));
        assert!(cache.contains_key(&9_999));
        assert!(cache.total_bytes() <= MAX_THUMB_CACHE_BYTES);

        // Clearing releases tracked bytes back to zero
        cache.clear_and_shrink();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }
}
