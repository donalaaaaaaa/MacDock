//! 1:1 native desktop wallpaper strip capture + luminance evaluation for adaptive Liquid Glass.

use std::ffi::c_void;

use tiny_skia::{IntSize, Pixmap};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{BOOL, GENERIC_READ, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, GetSysColor, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, COLOR_BACKGROUND, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapInterpolationModeHighQualityCubic,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowRect, IsHungAppWindow, IsWindowVisible, SystemParametersInfoW,
    SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

const MAX_WALLPAPER_DIM: u32 = 16384;
const MAX_WALLPAPER_PIXELS: usize = 64 * 1024 * 1024; // 256 MiB max BGRA

fn checked_bgra_len(w: u32, h: u32) -> Option<usize> {
    if w == 0 || h == 0 || w > MAX_WALLPAPER_DIM || h > MAX_WALLPAPER_DIM {
        return None;
    }
    let pixels = (w as usize).checked_mul(h as usize)?;
    if pixels > MAX_WALLPAPER_PIXELS {
        return None;
    }
    pixels.checked_mul(4)
}

fn compute_wallpaper_scale(src_w: u32, src_h: u32, mw: u32, mh: u32) -> Option<(u32, u32)> {
    if src_w == 0
        || src_h == 0
        || mw == 0
        || mh == 0
        || src_w > MAX_WALLPAPER_DIM
        || src_h > MAX_WALLPAPER_DIM
        || mw > MAX_WALLPAPER_DIM
        || mh > MAX_WALLPAPER_DIM
    {
        return None;
    }
    let s = (mw as f64 / src_w as f64).max(mh as f64 / src_h as f64);
    if !s.is_finite() || s <= 0.0 {
        return None;
    }
    let dw_f = (src_w as f64 * s).ceil();
    let dh_f = (src_h as f64 * s).ceil();
    if !dw_f.is_finite() || !dh_f.is_finite() || dw_f > MAX_WALLPAPER_DIM as f64 || dh_f > MAX_WALLPAPER_DIM as f64 {
        return None;
    }
    let dw = (dw_f as u32).max(mw);
    let dh = (dh_f as u32).max(mh);
    checked_bgra_len(dw, dh)?;
    Some((dw, dh))
}

pub struct WallpaperStrip {
    pub pixmap: Pixmap,
    pub origin_x: i32,
    pub origin_y: i32,
    pub screen_w: u32,
    pub screen_h: u32,
    pub avg_luma: f32,
}

impl WallpaperStrip {
    /// True if the wallpaper behind the bottom strip is dark enough that light ink looks crispest.
    pub fn is_dark(&self) -> bool {
        self.avg_luma < 0.48
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn has_rgb(data: &[u8]) -> bool {
    data.as_chunks::<4>()
        .0
        .iter()
        .step_by(29)
        .any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
}

fn average_luma(pm: &Pixmap) -> f32 {
    let data = pm.data();
    let mut sum = 0.0f64;
    let mut cnt = 0u64;
    // Pixmap stores premultiplied BGRA
    for p in data.as_chunks::<4>().0.iter().step_by(17) {
        let b = p[0] as f64 / 255.0;
        let g = p[1] as f64 / 255.0;
        let r = p[2] as f64 / 255.0;
        sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
        cnt += 1;
    }
    if cnt == 0 {
        0.5
    } else {
        (sum / cnt as f64) as f32
    }
}

/// Capture the bottom `band_px` of `mon` at crisp 1:1 native pixels (for both dock/tray & flyout glass).
pub fn capture_bottom_band(mon: RECT, band_px: u32) -> WallpaperStrip {
    let mw = (mon.right.saturating_sub(mon.left).max(1) as u32).min(MAX_WALLPAPER_DIM);
    let mh = (mon.bottom.saturating_sub(mon.top).max(1) as u32).min(MAX_WALLPAPER_DIM);
    let sh = band_px.clamp(1, mh);
    let oy = mh - sh;
    let strip_rect = RECT {
        left: mon.left,
        top: mon.top.saturating_add(oy as i32),
        right: mon.left.saturating_add(mw as i32),
        bottom: mon.top.saturating_add(mh as i32),
    };

    let pm = capture_via_progman(strip_rect)
        .or_else(|| capture_via_file(mw, mh, 0, oy as i32, mw, sh))
        .unwrap_or_else(|| solid_background(mw, sh));

    let avg_luma = average_luma(&pm);
    WallpaperStrip {
        pixmap: pm,
        origin_x: strip_rect.left,
        origin_y: strip_rect.top,
        screen_w: mw,
        screen_h: sh,
        avg_luma,
    }
}

const FROSTED_CACHE_MAGIC: &[u8; 8] = b"MDBD0001";
const FROSTED_CACHE_HEADER_LEN: usize = 20;
const FROSTED_CACHE_MAX_FILES: usize = 8;
/// Max valid frosted cache file size: 640*480*4 (1,228,800) + 20-byte header, rounded to 2 MiB.
const MAX_FROSTED_CACHE_BYTES: u64 = 2 * 1024 * 1024;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

static FROSTED_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Target downsampled texture dimensions for a full-monitor frosted-glass backdrop.
/// Because frosted backdrops are heavily blurred (9..39dp), 1/4 linear scale (16x fewer pixels)
/// sampled via D3D11 hardware bilinear filtering is visually identical while slashing startup
/// capture, blur, and VRAM upload costs by >16x.
pub(crate) fn frosted_target_dims(mw: u32, mh: u32) -> (u32, u32) {
    let mw = mw.clamp(1, MAX_WALLPAPER_DIM);
    let mh = mh.clamp(1, MAX_WALLPAPER_DIM);
    let tw = (mw / 4).clamp(64, 640).min(mw);
    let th = (mh / 4).clamp(64, 480).min(mh);
    (tw.max(1), th.max(1))
}

/// Prefer per-user ACL-protected `%LOCALAPPDATA%\MacDock\BackdropCache` over shared `%TEMP%`
/// to prevent cross-user symlink/TOCTOU/cache-poisoning attacks.
fn frosted_cache_dir_from(local_appdata: Option<std::path::PathBuf>, temp_dir: std::path::PathBuf) -> std::path::PathBuf {
    if let Some(base) = local_appdata.filter(|p| !p.as_os_str().is_empty()) {
        return base.join("MacDock").join("BackdropCache");
    }
    temp_dir.join("MacDock-BackdropCache")
}

fn frosted_cache_dir() -> std::path::PathBuf {
    let local = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    frosted_cache_dir_from(local, std::env::temp_dir())
}

fn is_symlink_or_reparse(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Deterministic FNV-1a 64-bit hash for frosted cache keys including monitor origin `(origin_x, origin_y)`.
#[allow(clippy::too_many_arguments)]
fn frosted_cache_key_with_fp(
    fp: u64,
    origin_x: i32,
    origin_y: i32,
    mw: u32,
    mh: u32,
    tw: u32,
    th: u32,
    blur_radius_px: usize,
    desaturate: f32,
) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x00000100000001B3);
        }
    };
    mix(&mut h, &fp.to_le_bytes());
    mix(&mut h, &origin_x.to_le_bytes());
    mix(&mut h, &origin_y.to_le_bytes());
    mix(&mut h, &mw.to_le_bytes());
    mix(&mut h, &mh.to_le_bytes());
    mix(&mut h, &tw.to_le_bytes());
    mix(&mut h, &th.to_le_bytes());
    mix(&mut h, &(blur_radius_px as u64).to_le_bytes());
    mix(&mut h, &((desaturate.clamp(0.0, 1.0) * 100.0).round() as u32).to_le_bytes());
    h
}

#[allow(clippy::too_many_arguments)]
fn frosted_cache_key(
    origin_x: i32,
    origin_y: i32,
    mw: u32,
    mh: u32,
    tw: u32,
    th: u32,
    blur_radius_px: usize,
    desaturate: f32,
) -> u64 {
    frosted_cache_key_with_fp(
        wallpaper_fingerprint(),
        origin_x,
        origin_y,
        mw,
        mh,
        tw,
        th,
        blur_radius_px,
        desaturate,
    )
}

fn read_frosted_cache_bounded(path: &std::path::Path) -> Option<Vec<u8>> {
    use std::io::Read;
    if let Some(dir) = path.parent() {
        if is_symlink_or_reparse(dir) {
            return None;
        }
    }
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || is_symlink_or_reparse(path) || meta.len() > MAX_FROSTED_CACHE_BYTES {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_FROSTED_CACHE_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_FROSTED_CACHE_BYTES {
        return None;
    }
    Some(buf)
}

fn parse_frosted_cache_bytes(bytes: &[u8], expected_tw: u32, expected_th: u32) -> Option<(Pixmap, f32)> {
    if bytes.len() < FROSTED_CACHE_HEADER_LEN || &bytes[0..8] != FROSTED_CACHE_MAGIC {
        return None;
    }
    let tw = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let th = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    if tw != expected_tw || th != expected_th {
        return None;
    }
    let expected_pixels = checked_bgra_len(tw, th)?;
    if bytes.len() != FROSTED_CACHE_HEADER_LEN.checked_add(expected_pixels)? {
        return None;
    }
    let avg_luma = f32::from_le_bytes(bytes[16..20].try_into().ok()?);
    if !avg_luma.is_finite() || !(0.0..=1.0).contains(&avg_luma) {
        return None;
    }
    let pm = Pixmap::from_vec(bytes[FROSTED_CACHE_HEADER_LEN..].to_vec(), IntSize::from_wh(tw, th)?)?;
    Some((pm, avg_luma))
}

fn serialize_frosted_cache(pm: &Pixmap, avg_luma: f32) -> Vec<u8> {
    let data = pm.data();
    let mut buf = Vec::with_capacity(FROSTED_CACHE_HEADER_LEN + data.len());
    buf.extend_from_slice(FROSTED_CACHE_MAGIC);
    buf.extend_from_slice(&pm.width().to_le_bytes());
    buf.extend_from_slice(&pm.height().to_le_bytes());
    buf.extend_from_slice(&avg_luma.clamp(0.0, 1.0).to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

fn replace_file_atomic(src: &std::path::Path, dst: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(lp_existing_file_name: *const u16, lp_new_file_name: *const u16, dw_flags: u32) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        let w_src = wide(&src.to_string_lossy());
        let w_dst = wide(&dst.to_string_lossy());
        if unsafe { MoveFileExW(w_src.as_ptr(), w_dst.as_ptr(), MOVEFILE_REPLACE_EXISTING) } != 0 {
            return true;
        }
    }
    std::fs::rename(src, dst).is_ok()
}

fn save_frosted_cache(path: &std::path::Path, pm: &Pixmap, avg_luma: f32) {
    use std::io::Write;
    let Some(dir) = path.parent() else { return };
    if is_symlink_or_reparse(dir) {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() || is_symlink_or_reparse(dir) {
        return;
    }
    if is_symlink_or_reparse(path) {
        return;
    }
    let seq = FROSTED_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("tmp_{}_{seq}.bin", std::process::id()));
    let bytes = serialize_frosted_cache(pm, avg_luma);
    let wrote = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&bytes))
        .is_ok();
    if wrote {
        if !replace_file_atomic(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    // Bound cache directory to at most FROSTED_CACHE_MAX_FILES entries.
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut files: Vec<_> = rd
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("bd_"))
            .filter_map(|e| {
                let p = e.path();
                if is_symlink_or_reparse(&p) {
                    return None;
                }
                let mtime = e.metadata().ok()?.modified().ok()?;
                Some((mtime, p))
            })
            .collect();
        if files.len() > FROSTED_CACHE_MAX_FILES {
            files.sort_by_key(|(t, _)| *t);
            let remove_n = files.len() - FROSTED_CACHE_MAX_FILES;
            for (_, p) in files.into_iter().take(remove_n) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// Fast (<1 ms) lookup for a pre-blurred 1/4-res frosted monitor backdrop in `%LOCALAPPDATA%\MacDock\BackdropCache`.
/// Returns `None` on first launch or after the desktop wallpaper / resolution / monitor layout changes.
pub fn try_load_cached_frosted_monitor(mon: RECT, blur_radius_px: usize, desaturate: f32) -> Option<WallpaperStrip> {
    let mw = (mon.right.saturating_sub(mon.left).max(1) as u32).min(MAX_WALLPAPER_DIM);
    let mh = (mon.bottom.saturating_sub(mon.top).max(1) as u32).min(MAX_WALLPAPER_DIM);
    let (tw, th) = frosted_target_dims(mw, mh);
    let key = frosted_cache_key(mon.left, mon.top, mw, mh, tw, th, blur_radius_px, desaturate);
    let path = frosted_cache_dir().join(format!("bd_{key:016x}.bin"));
    let bytes = read_frosted_cache_bounded(&path)?;
    let (pixmap, avg_luma) = parse_frosted_cache_bytes(&bytes, tw, th)?;
    Some(WallpaperStrip {
        pixmap,
        origin_x: mon.left,
        origin_y: mon.top,
        screen_w: mw,
        screen_h: mh,
        avg_luma,
    })
}

/// Capture, blur, desaturate, and cache a 1/4-res frosted full-monitor wallpaper backdrop.
/// Cache hits return in <1 ms; cache misses decode directly into ~640x400 via WIC Fant (~15-35 ms)
/// instead of a 2560x1600 cross-process PrintWindow + 4.1M-pixel CPU blur (~270 ms).
pub fn capture_frosted_monitor(mon: RECT, blur_radius_px: usize, desaturate: f32) -> WallpaperStrip {
    let mw = (mon.right.saturating_sub(mon.left).max(1) as u32).min(MAX_WALLPAPER_DIM);
    let mh = (mon.bottom.saturating_sub(mon.top).max(1) as u32).min(MAX_WALLPAPER_DIM);
    let (tw, th) = frosted_target_dims(mw, mh);
    let key = frosted_cache_key(mon.left, mon.top, mw, mh, tw, th, blur_radius_px, desaturate);
    let cache_path = frosted_cache_dir().join(format!("bd_{key:016x}.bin"));

    if let Some(bytes) = read_frosted_cache_bounded(&cache_path) {
        if let Some((pixmap, avg_luma)) = parse_frosted_cache_bytes(&bytes, tw, th) {
            return WallpaperStrip {
                pixmap,
                origin_x: mon.left,
                origin_y: mon.top,
                screen_w: mw,
                screen_h: mh,
                avg_luma,
            };
        }
    }

    let mut pm = capture_via_file_scaled(tw, th)
        .or_else(|| capture_via_progman(mon).and_then(|full| downsample_pixmap_box(&full, tw, th)))
        .unwrap_or_else(|| solid_background(tw, th));

    let avg_luma = average_luma(&pm);
    if blur_radius_px > 0 {
        let scaled_r = ((blur_radius_px as f32 * tw as f32 / mw.max(1) as f32).round() as usize).max(2);
        blur_pixmap_separable(&mut pm, scaled_r);
    }
    if desaturate > 0.0 {
        desaturate_pixmap(&mut pm, desaturate);
    }
    save_frosted_cache(&cache_path, &pm, avg_luma);

    WallpaperStrip {
        pixmap: pm,
        origin_x: mon.left,
        origin_y: mon.top,
        screen_w: mw,
        screen_h: mh,
        avg_luma,
    }
}

fn downsample_pixmap_box(src: &Pixmap, tw: u32, th: u32) -> Option<Pixmap> {
    let sw = src.width() as usize;
    let sh = src.height() as usize;
    let dw = tw as usize;
    let dh = th as usize;
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return None;
    }
    let out_len = checked_bgra_len(tw, th)?;
    let sdata = src.data();
    let mut dst = vec![0u8; out_len];
    for y in 0..dh {
        let y0 = y * sh / dh;
        let y1 = ((y + 1) * sh / dh).max(y0 + 1).min(sh);
        for x in 0..dw {
            let x0 = x * sw / dw;
            let x1 = ((x + 1) * sw / dw).max(x0 + 1).min(sw);
            let mut sb = 0u32;
            let mut sg = 0u32;
            let mut sr = 0u32;
            let mut cnt = 0u32;
            for sy in y0..y1 {
                let row = sy * sw * 4;
                for sx in x0..x1 {
                    let i = row + sx * 4;
                    sb += sdata[i] as u32;
                    sg += sdata[i + 1] as u32;
                    sr += sdata[i + 2] as u32;
                    cnt += 1;
                }
            }
            let di = (y * dw + x) * 4;
            let c = cnt.max(1);
            dst[di] = (sb / c) as u8;
            dst[di + 1] = (sg / c) as u8;
            dst[di + 2] = (sr / c) as u8;
            dst[di + 3] = 255;
        }
    }
    Pixmap::from_vec(dst, IntSize::from_wh(tw, th)?)
}

/// Fast O(1)-per-pixel 3-pass separable box blur (approximates true Gaussian blur cleanly)
/// so sharp behind-window text refracts smoothly through Liquid Glass with zero ghosting or banding.
fn blur_pixmap_separable(pm: &mut Pixmap, radius: usize) {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    if radius == 0 || w < 2 || h < 2 {
        return;
    }
    let r = radius.min(w.min(h) / 2).max(1);
    let data = pm.data_mut();
    let mut tmp = vec![0u8; data.len()];
    let div = (2 * r + 1) as u32;

    for _pass in 0..3 {
        // Horizontal pass: data -> tmp
        for y in 0..h {
            let row = y * w * 4;
            let mut sb = data[row] as u32 * (r as u32 + 1);
            let mut sg = data[row + 1] as u32 * (r as u32 + 1);
            let mut sr = data[row + 2] as u32 * (r as u32 + 1);
            for k in 1..=r {
                let idx = row + k.min(w - 1) * 4;
                sb += data[idx] as u32;
                sg += data[idx + 1] as u32;
                sr += data[idx + 2] as u32;
            }
            for x in 0..w {
                let dst = row + x * 4;
                tmp[dst] = (sb / div) as u8;
                tmp[dst + 1] = (sg / div) as u8;
                tmp[dst + 2] = (sr / div) as u8;
                tmp[dst + 3] = 255;
                let add_x = (x + r + 1).min(w - 1);
                let sub_x = x.saturating_sub(r);
                let a = row + add_x * 4;
                let s = row + sub_x * 4;
                sb = sb + data[a] as u32 - data[s] as u32;
                sg = sg + data[a + 1] as u32 - data[s + 1] as u32;
                sr = sr + data[a + 2] as u32 - data[s + 2] as u32;
            }
        }

        // Vertical pass: tmp -> data
        for x in 0..w {
            let col = x * 4;
            let mut sb = tmp[col] as u32 * (r as u32 + 1);
            let mut sg = tmp[col + 1] as u32 * (r as u32 + 1);
            let mut sr = tmp[col + 2] as u32 * (r as u32 + 1);
            for k in 1..=r {
                let idx = k.min(h - 1) * w * 4 + col;
                sb += tmp[idx] as u32;
                sg += tmp[idx + 1] as u32;
                sr += tmp[idx + 2] as u32;
            }
            for y in 0..h {
                let dst = y * w * 4 + col;
                data[dst] = (sb / div) as u8;
                data[dst + 1] = (sg / div) as u8;
                data[dst + 2] = (sr / div) as u8;
                data[dst + 3] = 255;
                let add_y = (y + r + 1).min(h - 1);
                let sub_y = y.saturating_sub(r);
                let a = add_y * w * 4 + col;
                let s = sub_y * w * 4 + col;
                sb = sb + tmp[a] as u32 - tmp[s] as u32;
                sg = sg + tmp[a + 1] as u32 - tmp[s + 1] as u32;
                sr = sr + tmp[a + 2] as u32 - tmp[s + 2] as u32;
            }
        }
    }
}

/// Desaturate a `Pixmap` toward neutral Rec.709 luminance by `amount` (`0.0` = unchanged, `1.0` = grayscale).
/// Preserves alpha and luminance so large frosted-glass windows stay visually clean over colorful wallpapers.
fn desaturate_pixmap(pm: &mut Pixmap, amount: f32) {
    let amt = amount.clamp(0.0, 1.0);
    if amt <= 0.0 {
        return;
    }
    let keep = 1.0 - amt;
    for p in pm.data_mut().as_chunks_mut::<4>().0 {
        let b = p[0] as f32;
        let g = p[1] as f32;
        let r = p[2] as f32;
        let luma = 0.0722 * b + 0.7152 * g + 0.2126 * r;
        p[0] = (b * keep + luma * amt).round().clamp(0.0, 255.0) as u8;
        p[1] = (g * keep + luma * amt).round().clamp(0.0, 255.0) as u8;
        p[2] = (r * keep + luma * amt).round().clamp(0.0, 255.0) as u8;
    }
}

/// Capture the real-time live desktop pixels under `rect` (including open app windows & text)
/// right before a Liquid Glass flyout appears, pre-smoothed with true separable Gaussian-approx blur.
pub fn capture_live_rect(rect: RECT, blur_radius: usize) -> Option<WallpaperStrip> {
    let w = rect.right.saturating_sub(rect.left).max(0) as u32;
    let h = rect.bottom.saturating_sub(rect.top).max(0) as u32;
    let byte_len = checked_bgra_len(w, h)?;
    unsafe {
        let sdc = GetDC(None);
        if sdc.0.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(sdc);
        if dc.0.is_null() {
            ReleaseDC(None, sdc);
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let out = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok().and_then(|bm| {
            let old = SelectObject(dc, bm);
            let ok = BitBlt(dc, 0, 0, w as i32, h as i32, sdc, rect.left, rect.top, SRCCOPY).is_ok();
            let _ = GdiFlush();
            let res = if ok && !bits.is_null() {
                let mut v = std::slice::from_raw_parts(bits as *const u8, byte_len).to_vec();
                for p in v.as_chunks_mut::<4>().0 {
                    p[3] = 255;
                }
                IntSize::from_wh(w, h)
                    .and_then(|sz| Pixmap::from_vec(v, sz))
                    .map(|mut pm| {
                        let avg_luma = average_luma(&pm);
                        if blur_radius > 0 {
                            blur_pixmap_separable(&mut pm, blur_radius);
                        }
                        WallpaperStrip {
                            pixmap: pm,
                            origin_x: rect.left,
                            origin_y: rect.top,
                            screen_w: w,
                            screen_h: h,
                            avg_luma,
                        }
                    })
            } else {
                None
            };
            SelectObject(dc, old);
            let _ = DeleteObject(bm);
            res
        });
        let _ = DeleteDC(dc);
        ReleaseDC(None, sdc);
        out
    }
}

pub fn wallpaper_fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let spi = spi_wallpaper();
    spi.hash(&mut h);
    if let Some(ref p) = spi {
        if let Ok(meta) = std::fs::metadata(p) {
            meta.len().hash(&mut h);
            if let Ok(m) = meta.modified() {
                m.hash(&mut h);
            }
        }
    }
    unsafe { GetSysColor(COLOR_BACKGROUND) }.hash(&mut h);
    if let Some(dir) = std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join(r"Microsoft\Windows\Themes")) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut v: Vec<_> = rd
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("Transcoded"))
                .filter_map(|e| {
                    let meta = e.metadata().ok()?;
                    Some((e.file_name(), meta.len(), meta.modified().ok()?))
                })
                .collect();
            v.sort();
            v.hash(&mut h);
        }
    }
    h.finish()
}

fn desktop_host() -> Option<(HWND, RECT)> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if l.0 == 0 {
                return;
            }
            let v = &mut *(l.0 as *mut Vec<HWND>);
            let mut c = [0u16; 16];
            let n = (GetClassNameW(h, &mut c) as usize).min(c.len());
            let name = String::from_utf16_lossy(&c[..n]);
            if (name == "Progman" || name == "WorkerW") && IsWindowVisible(h).as_bool() {
                v.push(h);
            }
        }));
        true.into()
    }
    let mut v = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    v.into_iter().rev().find_map(|h| {
        let mut r = RECT::default();
        unsafe { GetWindowRect(h, &mut r).ok()? };
        (r.right - r.left > 100 && r.bottom - r.top > 100).then_some((h, r))
    })
}

fn capture_via_progman(strip: RECT) -> Option<Pixmap> {
    let (host, r) = desktop_host()?;
    if unsafe { IsHungAppWindow(host) }.as_bool() {
        return None;
    }
    let w = r.right.saturating_sub(r.left);
    let h = r.bottom.saturating_sub(r.top);
    if w <= 0 || h <= 0 {
        return None;
    }
    let src_byte_len = checked_bgra_len(w as u32, h as u32)?;
    let x0 = strip.left.saturating_sub(r.left).clamp(0, w);
    let y0 = strip.top.saturating_sub(r.top).clamp(0, h);
    let x1 = strip.right.saturating_sub(r.left).clamp(x0, w);
    let y1 = strip.bottom.saturating_sub(r.top).clamp(y0, h);
    let (cw, ch) = ((x1 - x0) as u32, (y1 - y0) as u32);
    let dst_byte_len = checked_bgra_len(cw, ch)?;
    unsafe {
        let sdc = GetDC(None);
        if sdc.0.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(sdc);
        if dc.0.is_null() {
            ReleaseDC(None, sdc);
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let out = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok().and_then(|bm| {
            let old = SelectObject(dc, bm);
            let ok = PrintWindow(host, dc, PRINT_WINDOW_FLAGS(2)).as_bool();
            let _ = GdiFlush();
            let res = if ok && !bits.is_null() {
                let src = std::slice::from_raw_parts(bits as *const u8, src_byte_len);
                let mut v = vec![0u8; dst_byte_len];
                let src_stride = w as usize * 4;
                let dst_stride = cw as usize * 4;
                for row in 0..ch as usize {
                    let s_off = (y0 as usize + row) * src_stride + x0 as usize * 4;
                    let d_off = row * dst_stride;
                    v[d_off..d_off + dst_stride].copy_from_slice(&src[s_off..s_off + dst_stride]);
                }
                for p in v.as_chunks_mut::<4>().0 {
                    p[3] = 255;
                }
                has_rgb(&v).then(|| Pixmap::from_vec(v, IntSize::from_wh(cw, ch)?)).flatten()
            } else {
                None
            };
            SelectObject(dc, old);
            let _ = DeleteObject(bm);
            res
        });
        let _ = DeleteDC(dc);
        ReleaseDC(None, sdc);
        out
    }
}

fn spi_wallpaper() -> Option<String> {
    unsafe {
        let mut buf = [0u16; 520];
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

fn capture_via_file_scaled(tw: u32, th: u32) -> Option<Pixmap> {
    let mut path = spi_wallpaper()?;
    if path.is_empty() || !std::path::Path::new(&path).is_file() {
        let fallback = format!(
            r"{}\Microsoft\Windows\Themes\TranscodedWallpaper",
            std::env::var("APPDATA").ok()?
        );
        if std::path::Path::new(&fallback).is_file() {
            path = fallback;
        } else {
            return None;
        }
    }
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(&path);
        let dec = f
            .CreateDecoderFromFilename(
                PCWSTR(wp.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame: IWICBitmapSource = dec.GetFrame(0).ok()?.cast().ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        let (dw, dh) = compute_wallpaper_scale(w, h, tw, th)?;
        let out_bytes = checked_bgra_len(tw, th)?;
        let stride = tw.checked_mul(4)?;
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, dw, dh, WICBitmapInterpolationModeFant).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(
            &sc,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let rx = ((dw.saturating_sub(tw)) / 2) as i32;
        let ry = ((dh.saturating_sub(th)) / 2) as i32;
        let rc = WICRect {
            X: rx,
            Y: ry,
            Width: tw as i32,
            Height: th as i32,
        };
        let mut v = vec![0u8; out_bytes];
        cv.CopyPixels(&rc, stride, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(tw, th)?)
    }
}

fn capture_via_file(mw: u32, mh: u32, sx: i32, sy: i32, sw: u32, sh: u32) -> Option<Pixmap> {
    let mut path = spi_wallpaper()?;
    if path.is_empty() || !std::path::Path::new(&path).is_file() {
        let fallback = format!(
            r"{}\Microsoft\Windows\Themes\TranscodedWallpaper",
            std::env::var("APPDATA").ok()?
        );
        if std::path::Path::new(&fallback).is_file() {
            path = fallback;
        } else {
            return None;
        }
    }
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(&path);
        let dec = f
            .CreateDecoderFromFilename(
                PCWSTR(wp.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame: IWICBitmapSource = dec.GetFrame(0).ok()?.cast().ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        let (dw, dh) = compute_wallpaper_scale(w, h, mw, mh)?;
        if sw > dw || sh > dh {
            return None;
        }
        let out_bytes = checked_bgra_len(sw, sh)?;
        let stride = sw.checked_mul(4)?;
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, dw, dh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(
            &sc,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let rx = (((dw - mw) / 2) as i32 + sx).clamp(0, dw.saturating_sub(sw) as i32);
        let ry = (((dh - mh) / 2) as i32 + sy).clamp(0, dh.saturating_sub(sh) as i32);
        let rc = WICRect {
            X: rx,
            Y: ry,
            Width: sw as i32,
            Height: sh as i32,
        };
        let mut v = vec![0u8; out_bytes];
        cv.CopyPixels(&rc, stride, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(sw, sh)?)
    }
}

fn solid_background(w: u32, h: u32) -> Pixmap {
    let c = unsafe { GetSysColor(COLOR_BACKGROUND) };
    let w = w.clamp(1, MAX_WALLPAPER_DIM);
    let h = h.clamp(1, MAX_WALLPAPER_DIM);
    let mut pm = checked_bgra_len(w, h)
        .and_then(|_| Pixmap::new(w, h))
        .unwrap_or_else(|| Pixmap::new(1, 1).expect("1x1 fallback pixmap"));
    let (r, g, b) = ((c & 0xFF) as u8, ((c >> 8) & 0xFF) as u8, ((c >> 16) & 0xFF) as u8);
    // BGRA buffer layout
    for px in pm.data_mut().as_chunks_mut::<4>().0 {
        px[0] = b;
        px[1] = g;
        px[2] = r;
        px[3] = 255;
    }
    pm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separable_blur_preserves_uniform_color_and_softens_sharp_edge() {
        let mut pm = Pixmap::new(32, 32).unwrap();
        for p in pm.data_mut().as_chunks_mut::<4>().0 {
            p.copy_from_slice(&[200, 150, 100, 255]);
        }
        blur_pixmap_separable(&mut pm, 4);
        assert_eq!(&pm.data()[0..4], &[200, 150, 100, 255]);

        // Sharp vertical black/white step should smooth smoothly without overshoot
        let mut step = Pixmap::new(32, 16).unwrap();
        for y in 0..16 {
            for x in 0..32 {
                let v = if x < 16 { 0u8 } else { 255u8 };
                let idx = (y * 32 + x) * 4;
                step.data_mut()[idx..idx + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        blur_pixmap_separable(&mut step, 4);
        let mid_l = step.data()[(8 * 32 + 15) * 4];
        let mid_r = step.data()[(8 * 32 + 16) * 4];
        assert!(mid_l > 40 && mid_l < 215 && mid_r > 40 && mid_r < 215);
    }

    #[test]
    fn checked_bgra_len_and_wallpaper_scale_prevent_overflow_and_oom() {
        // Overflow / zero / oversized dimensions rejected
        assert!(checked_bgra_len(0, 100).is_none());
        assert!(checked_bgra_len(100, 0).is_none());
        assert!(checked_bgra_len(u32::MAX, 2).is_none());
        assert!(checked_bgra_len(20000, 20000).is_none());
        assert_eq!(checked_bgra_len(1920, 1080), Some(1920 * 1080 * 4));

        // Extreme aspect-ratio wallpaper (1x16000 scaled to 3840x2160 -> would OOM at 61M px tall) rejected
        assert!(compute_wallpaper_scale(1, 16000, 3840, 2160).is_none());
        assert!(compute_wallpaper_scale(32768, 32768, 1920, 1080).is_none());

        // Normal 4K wallpaper on 1080p monitor scales cleanly
        assert_eq!(compute_wallpaper_scale(3840, 2160, 1920, 1080), Some((1920, 1080)));
    }

    #[test]
    fn degenerate_dimensions_are_handled_without_panics_or_oom() {
        assert_eq!(frosted_target_dims(0, 0), (1, 1));
        assert_eq!(frosted_target_dims(1, 1), (1, 1));
        assert_eq!(frosted_target_dims(u32::MAX, u32::MAX), (640, 480));

        // 1x1 blur is a safe no-op
        let mut tiny = Pixmap::new(1, 1).unwrap();
        tiny.data_mut().copy_from_slice(&[10, 20, 30, 255]);
        blur_pixmap_separable(&mut tiny, 8);
        assert_eq!(tiny.data(), &[10, 20, 30, 255]);

        // Downsampling rejects 0x0 and >16384 targets, and handles 1x1 cleanly
        assert!(downsample_pixmap_box(&tiny, 0, 1).is_none());
        assert!(downsample_pixmap_box(&tiny, MAX_WALLPAPER_DIM + 1, 1).is_none());
        let up = downsample_pixmap_box(&tiny, 2, 2).expect("1x1 -> 2x2 box");
        assert_eq!((up.width(), up.height()), (2, 2));

        // Oversized solid_background (> MAX_WALLPAPER_PIXELS) falls back to 1x1 instead of OOM
        let safe_fb = solid_background(MAX_WALLPAPER_DIM, MAX_WALLPAPER_DIM);
        assert_eq!((safe_fb.width(), safe_fb.height()), (1, 1));
    }

    #[test]
    fn desaturate_pixmap_moves_chroma_toward_neutral_luminance() {
        let mut pm = Pixmap::new(4, 4).unwrap();
        // Warm saturated orange-brown BGRA pixel (B=40, G=110, R=210, A=255)
        for p in pm.data_mut().as_chunks_mut::<4>().0 {
            p.copy_from_slice(&[40, 110, 210, 255]);
        }
        let orig_luma = average_luma(&pm);
        desaturate_pixmap(&mut pm, 0.65);
        let p = &pm.data()[0..4];
        assert_eq!(p[3], 255);
        // Channel spread (R - B) reduced significantly from 170 to ~60
        let spread = (p[2] as i32 - p[0] as i32).abs();
        assert!(spread < 70 && spread > 45, "unexpected spread: {spread}");
        assert!((average_luma(&pm) - orig_luma).abs() < 0.02);

        // Full desaturation yields neutral grayscale
        desaturate_pixmap(&mut pm, 1.0);
        let g = &pm.data()[0..4];
        assert_eq!(g[0], g[1]);
        assert_eq!(g[1], g[2]);
    }

    #[test]
    fn frosted_cache_roundtrips_and_rejects_corrupt_buffers() {
        assert_eq!(frosted_target_dims(2560, 1600), (640, 400));
        assert_eq!(frosted_target_dims(3840, 2160), (640, 480));
        assert_eq!(frosted_target_dims(100, 100), (64, 64));

        let mut pm = Pixmap::new(8, 6).unwrap();
        for (i, p) in pm.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.copy_from_slice(&[(i * 3) as u8, (i * 5) as u8, (i * 7) as u8, 255]);
        }
        let encoded = serialize_frosted_cache(&pm, 0.37);
        let (decoded, luma) = parse_frosted_cache_bytes(&encoded, 8, 6).expect("valid cache");
        assert_eq!(decoded.data(), pm.data());
        assert!((luma - 0.37).abs() < 1e-6);

        // Wrong dimensions, truncated payload, bad magic, or NaN luma are rejected cleanly
        assert!(parse_frosted_cache_bytes(&encoded, 8, 7).is_none());
        assert!(parse_frosted_cache_bytes(&encoded[..encoded.len() - 1], 8, 6).is_none());
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(parse_frosted_cache_bytes(&bad_magic, 8, 6).is_none());
        let mut bad_luma = encoded;
        bad_luma[16..20].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(parse_frosted_cache_bytes(&bad_luma, 8, 6).is_none());
    }

    #[test]
    fn frosted_cache_dir_prefers_local_appdata_and_keys_include_monitor_origin() {
        let local = std::path::PathBuf::from(r"C:\Users\Demo\AppData\Local");
        let temp = std::path::PathBuf::from(r"C:\Temp");
        assert_eq!(
            frosted_cache_dir_from(Some(local.clone()), temp.clone()),
            local.join("MacDock").join("BackdropCache")
        );
        assert_eq!(
            frosted_cache_dir_from(None, temp.clone()),
            temp.join("MacDock-BackdropCache")
        );

        let k_primary = frosted_cache_key_with_fp(0x1234, 0, 0, 1920, 1080, 480, 270, 24, 0.5);
        let k_left = frosted_cache_key_with_fp(0x1234, -1920, 0, 1920, 1080, 480, 270, 24, 0.5);
        assert_ne!(k_primary, k_left, "identical-size monitors at different origins must not collide");
    }

    #[test]
    fn frosted_cache_bounded_reader_rejects_oversized_files_and_supports_atomic_overwrite() {
        let dir = std::env::temp_dir().join(format!("macdock_bd_cache_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let big = dir.join("bd_big.bin");
        std::fs::write(&big, vec![0u8; (MAX_FROSTED_CACHE_BYTES + 16) as usize]).unwrap();
        assert!(read_frosted_cache_bounded(&big).is_none());

        let path = dir.join("bd_ok.bin");
        let pm1 = Pixmap::new(4, 4).unwrap();
        save_frosted_cache(&path, &pm1, 0.25);
        let raw1 = read_frosted_cache_bounded(&path).expect("first write");
        assert!((parse_frosted_cache_bytes(&raw1, 4, 4).unwrap().1 - 0.25).abs() < 1e-6);

        // Overwrite existing cache entry atomically without failing
        save_frosted_cache(&path, &pm1, 0.75);
        let raw2 = read_frosted_cache_bounded(&path).expect("second overwrite");
        assert!((parse_frosted_cache_bytes(&raw2, 4, 4).unwrap().1 - 0.75).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
