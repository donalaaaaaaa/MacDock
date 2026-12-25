//! Image/icon decoding (WIC/ICO/HICON), Lanczos3/box-filter resizing, and adaptive icon tinting.

use super::*;

pub fn resize_lanczos3(src: &Pixmap, dst_w: u32, dst_h: u32) -> Option<Pixmap> {
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return None;
    }
    if sw == dw && sh == dh {
        return Some(src.clone());
    }
    const A: f32 = 3.0;
    let lanczos = |x: f32| -> f32 {
        let ax = x.abs();
        if ax < 1e-6 {
            1.0
        } else if ax >= A {
            0.0
        } else {
            let px = std::f32::consts::PI * ax;
            (px.sin() / px) * ((px / A).sin() / (px / A))
        }
    };
    let build_taps = |src_n: usize, dst_n: usize| -> Vec<(usize, Vec<f32>)> {
        let scale = src_n as f32 / dst_n as f32;
        let support = (A * scale.max(1.0)).ceil();
        let inv_scale = 1.0 / scale.max(1.0);
        (0..dst_n)
            .map(|i| {
                let center = (i as f32 + 0.5) * scale - 0.5;
                let left = (center - support).floor().max(0.0) as usize;
                let right = (center + support).ceil().min((src_n - 1) as f32) as usize;
                let mut w = Vec::with_capacity(right - left + 1);
                let mut sum = 0.0f32;
                for s in left..=right {
                    let v = lanczos((s as f32 - center) * inv_scale);
                    w.push(v);
                    sum += v;
                }
                let norm = if sum.abs() > 1e-6 { 1.0 / sum } else { 1.0 };
                for v in &mut w {
                    *v *= norm;
                }
                (left, w)
            })
            .collect()
    };

    let x_taps = build_taps(sw, dw);
    let y_taps = build_taps(sh, dh);
    let sdata = src.data();

    // Horizontal pass into f32 premultiplied BGRA buffer
    let mut tmp = vec![0.0f32; sh * dw * 4];
    for y in 0..sh {
        let srow = y * sw * 4;
        let trow = y * dw * 4;
        for (x, (left, weights)) in x_taps.iter().enumerate() {
            let (mut b, mut g, mut r, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (k, &w) in weights.iter().enumerate() {
                let o = srow + (*left + k) * 4;
                b += sdata[o] as f32 * w;
                g += sdata[o + 1] as f32 * w;
                r += sdata[o + 2] as f32 * w;
                a += sdata[o + 3] as f32 * w;
            }
            let o = trow + x * 4;
            tmp[o] = b;
            tmp[o + 1] = g;
            tmp[o + 2] = r;
            tmp[o + 3] = a;
        }
    }

    // Vertical pass into valid premultiplied u8 BGRA output
    let mut out = vec![0u8; dh * dw * 4];
    for (y, (top, weights)) in y_taps.iter().enumerate() {
        let orow = y * dw * 4;
        for x in 0..dw {
            let (mut b, mut g, mut r, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (k, &w) in weights.iter().enumerate() {
                let o = ((*top + k) * dw + x) * 4;
                b += tmp[o] * w;
                g += tmp[o + 1] * w;
                r += tmp[o + 2] * w;
                a += tmp[o + 3] * w;
            }
            let au = a.round().clamp(0.0, 255.0) as u8;
            let max_c = au as f32;
            let o = orow + x * 4;
            out[o] = b.round().clamp(0.0, max_c) as u8;
            out[o + 1] = g.round().clamp(0.0, max_c) as u8;
            out[o + 2] = r.round().clamp(0.0, max_c) as u8;
            out[o + 3] = au;
        }
    }
    Pixmap::from_vec(out, IntSize::from_wh(dst_w, dst_h)?)
}


/// Halve a picture with a box filter while it is at least 2w px wide, so it ends between w and 2w (a last
/// bicubic step after it does not skip pixels and shimmer).
pub fn shrink(mut img: Pixmap, w: u32) -> Pixmap {
    while img.width() >= w * 2 && img.height() >= 4 {
        let (sw, nw, nh) = (img.width() as usize, img.width() / 2, img.height() / 2);
        let Some(mut out) = Pixmap::new(nw, nh) else { break };
        let (src, dst) = (img.data(), out.data_mut());
        for y in 0..nh as usize {
            for x in 0..nw as usize {
                let i = |dx: usize, dy: usize| ((2 * y + dy) * sw + 2 * x + dx) * 4;
                for c in 0..4 {
                    let s = src[i(0, 0) + c] as u32 + src[i(1, 0) + c] as u32 + src[i(0, 1) + c] as u32 + src[i(1, 1) + c] as u32;
                    dst[(y * nw as usize + x) * 4 + c] = ((s + 2) / 4) as u8;
                }
            }
        }
        img = out;
    }
    img
}

/// `img` resized to `w` x `h` by area averaging: every output pixel is the weighted mean of the source pixels it
/// covers. For shrinking, where Bilinear / Bicubic sample only a few source pixels each and small text breaks up
/// into jagged dots. Separable, premultiplied, all four channels.
pub fn resize_area(img: &Pixmap, w: u32, h: u32) -> Option<Pixmap> {
    let (sw, sh) = (img.width() as usize, img.height() as usize);
    let (w, h) = (w.max(1) as usize, h.max(1) as usize);
    // for each output index, the source indices it covers with their weights (summing to 1)
    fn spans(src: usize, dst: usize) -> Vec<Vec<(usize, f32)>> {
        let k = src as f32 / dst as f32;
        (0..dst)
            .map(|o| {
                let (a, b) = (o as f32 * k, (o as f32 + 1.0) * k);
                let mut v = Vec::new();
                let mut i = a.floor() as usize;
                while (i as f32) < b && i < src {
                    let cover = (b.min(i as f32 + 1.0) - a.max(i as f32)).max(0.0);
                    if cover > 0.0 {
                        v.push((i, cover / k));
                    }
                    i += 1;
                }
                if v.is_empty() {
                    v.push(((a as usize).min(src - 1), 1.0));
                }
                v
            })
            .collect()
    }
    let (xs, ys) = (spans(sw, w), spans(sh, h));
    let src = img.data();
    // rows first: sh x w, as f32
    let mut mid = vec![0f32; sh * w * 4];
    for y in 0..sh {
        let row = &src[y * sw * 4..(y + 1) * sw * 4];
        for (ox, sp) in xs.iter().enumerate() {
            let mut acc = [0f32; 4];
            for &(i, wt) in sp {
                for c in 0..4 {
                    acc[c] += row[i * 4 + c] as f32 * wt;
                }
            }
            mid[(y * w + ox) * 4..(y * w + ox) * 4 + 4].copy_from_slice(&acc);
        }
    }
    let mut out = Pixmap::new(w as u32, h as u32)?;
    let dst = out.data_mut();
    for (oy, sp) in ys.iter().enumerate() {
        for x in 0..w {
            let mut acc = [0f32; 4];
            for &(j, wt) in sp {
                for c in 0..4 {
                    acc[c] += mid[(j * w + x) * 4 + c] * wt;
                }
            }
            let a = acc[3].round().clamp(0.0, 255.0);
            for c in 0..4 {
                // premultiplied: a colour can never exceed its alpha
                dst[(oy * w + x) * 4 + c] = acc[c].round().clamp(0.0, a) as u8;
            }
        }
    }
    Some(out)
}

/// Decode an image file (PNG etc.) with WIC into premultiplied BGRA, shrunk to fit `max_px` if larger.
pub fn image_file(path: &str, max_px: u32) -> Option<Pixmap> {
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(path);
        let dec = f.CreateDecoderFromFilename(PCWSTR(wp.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
        decode(&f, &dec, max_px)
    }
}

/// Decode an encoded image held in memory (album art).
pub fn image_bytes(bytes: &[u8], max_px: u32) -> Option<Pixmap> {
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let st = f.CreateStream().ok()?;
        st.InitializeFromMemory(bytes).ok()?;
        let dec = f.CreateDecoderFromStream(&st, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        decode(&f, &dec, max_px)
    }
}

unsafe fn decode(f: &IWICImagingFactory, dec: &IWICBitmapDecoder, max_px: u32) -> Option<Pixmap> {
    {
        let mut frame = dec.GetFrame(0).ok()?;
        if dec.GetContainerFormat().ok() == Some(GUID_ContainerFormatIco) {
            // ICO frames are alternative sizes; other multi-frame images keep their first frame.
            let rank = |edge: u32| (edge < max_px, edge.abs_diff(max_px));
            let mut best = None;
            for i in 0..dec.GetFrameCount().unwrap_or(0) {
                let Ok(candidate) = dec.GetFrame(i) else { continue };
                let (mut w, mut h) = (0, 0);
                if candidate.GetSize(&mut w, &mut h).is_err() || w == 0 || h == 0 { continue; }
                let score = rank(w.max(h));
                if best.is_none_or(|old| score < old) {
                    best = Some(score);
                    frame = candidate;
                }
            }
        }
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let s = (max_px as f64 / w.max(h) as f64).min(1.0);
        let (dw, dh) = (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1));
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, dw, dh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(&sc, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let mut v = vec![0u8; (dw * dh * 4) as usize];
        cv.CopyPixels(std::ptr::null(), dw * 4, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(dw, dh)?)
    }
}

#[cfg(test)]
#[test]
fn ico_selects_the_smallest_sufficient_frame_or_the_largest_available() {
    unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
    // Each frame has a distinct colour so simply resizing the first frame cannot pass.
    let ico = include_bytes!("../../tests/fixtures/icon-sizes.ico");
    for (request, size, bgra) in [
        (16, 16, [0, 0, 255, 255]), (48, 48, [0, 128, 0, 255]),
        (91, 91, [255, 0, 0, 255]), (256, 128, [255, 0, 0, 255]),
    ] {
        let pm = image_bytes(ico, request).unwrap();
        assert_eq!((pm.width(), pm.height()), (size, size));
        assert_eq!(&pm.data()[..4], &bgra);
    }
}

/// Native pixel dimensions of an `HICON`'s underlying bitmap (always frees temporary GDI bitmaps).
pub fn icon_native_size(h: HICON) -> Option<(u32, u32)> {
    if h.0.is_null() {
        return None;
    }
    unsafe {
        let mut ii = windows::Win32::UI::WindowsAndMessaging::ICONINFO::default();
        windows::Win32::UI::WindowsAndMessaging::GetIconInfo(h, &mut ii).ok()?;
        let mut res = None;
        if !ii.hbmColor.is_invalid() {
            let mut bm = BITMAP::default();
            if GetObjectW(ii.hbmColor, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                && bm.bmWidth > 0
                && bm.bmHeight != 0
            {
                res = Some((bm.bmWidth as u32, bm.bmHeight.unsigned_abs()));
            }
        } else if !ii.hbmMask.is_invalid() {
            let mut bm = BITMAP::default();
            if GetObjectW(ii.hbmMask, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                && bm.bmWidth > 0
                && bm.bmHeight != 0
            {
                res = Some((bm.bmWidth as u32, (bm.bmHeight.unsigned_abs() / 2).max(1)));
            }
        }
        if !ii.hbmColor.is_invalid() {
            let _ = DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.is_invalid() {
            let _ = DeleteObject(ii.hbmMask);
        }
        res
    }
}

/// Extract an `HICON` at its exact native pixel dimensions (never stretching small tray icons via GDI).
pub fn icon_pixmap_native(h: HICON, fallback_px: u32) -> Option<Pixmap> {
    let (w, ht) = icon_native_size(h)
        .map(|(w, ht)| (w.clamp(1, 256), ht.clamp(1, 256)))
        .unwrap_or((fallback_px.clamp(1, 256), fallback_px.clamp(1, 256)));
    icon_pixmap_wh(h, w, ht)
}

/// An HICON as premultiplied BGRA: drawn on black and on white, alpha from the difference (works for 32-bit
/// icons and for old masked ones alike).
pub fn icon_pixmap(h: HICON, px: u32) -> Option<Pixmap> {
    icon_pixmap_wh(h, px, px)
}

fn icon_pixmap_wh(h: HICON, w: u32, ht: u32) -> Option<Pixmap> {
    if h.0.is_null() || w == 0 || ht == 0 {
        return None;
    }
    let draw = |bg: u8| -> Option<Vec<u8>> {
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(ht as i32), biPlanes: 1,
                    biBitCount: 32, biCompression: BI_RGB.0, ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            if dc.0.is_null() { return None; }
            let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let old = SelectObject(dc, bmp);
            std::ptr::write_bytes(bits as *mut u8, bg, (w * ht * 4) as usize);
            let ok = DrawIconEx(dc, 0, 0, h, w as i32, ht as i32, 0, HBRUSH::default(), DI_NORMAL).is_ok();
            let _ = GdiFlush();
            let v = std::slice::from_raw_parts(bits as *const u8, (w * ht * 4) as usize).to_vec();
            SelectObject(dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(dc);
            ok.then_some(v)
        }
    };
    let (b, wh) = (draw(0)?, draw(255)?);
    let mut out = vec![0u8; b.len()];
    for i in (0..b.len()).step_by(4) {
        // on black: c·a ; on white: c·a + (1 - a)·255  →  a = 255 - (white - black)
        let d = (0..3).map(|k| wh[i + k] as i32 - b[i + k] as i32).max().unwrap_or(0);
        let a = (255 - d).clamp(0, 255) as u8;
        for k in 0..3 {
            out[i + k] = b[i + k].min(a);
        }
        out[i + 3] = a;
    }
    Pixmap::from_vec(out, IntSize::from_wh(w, ht)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first blur, one window per column, kept to check the faster one against.
    fn blur_reference(pm: &mut Pixmap, radius: f32) {
        let r = ((radius / 2.0) * 0.9).round().max(1.0) as usize;
        let (w, h) = (pm.width() as usize, pm.height() as usize);
        let data = pm.data_mut();
        let mut tmp = vec![0u8; data.len()];
        for _ in 0..3 {
            box_pass(data, &mut tmp, w, h, r, true);
            box_pass(&tmp, data, w, h, r, false);
        }
    }

    fn box_pass(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize, horizontal: bool) {
        let (n, lines) = if horizontal { (w, h) } else { (h, w) };
        let idx = |line: usize, i: usize| if horizontal { (line * w + i) * 4 } else { (i * w + line) * 4 };
        let div = (2 * r + 1) as u32;
        for line in 0..lines {
            let mut acc = [0u32; 4];
            // window [-r, r] around 0, clamped (outside counts as transparent)
            for i in 0..=r.min(n - 1) {
                let p = idx(line, i);
                for c in 0..4 {
                    acc[c] += src[p + c] as u32;
                }
            }
            for i in 0..n {
                let p = idx(line, i);
                for c in 0..4 {
                    dst[p + c] = (acc[c] / div) as u8;
                }
                let add = i + r + 1;
                if add < n {
                    let q = idx(line, add);
                    for c in 0..4 {
                        acc[c] += src[q + c] as u32;
                    }
                }
                if i >= r {
                    let q = idx(line, i - r);
                    for c in 0..4 {
                        acc[c] -= src[q + c] as u32;
                    }
                }
            }
        }
    }


    #[test]
    fn blur_gives_the_same_pixels_as_the_simple_box_blur() {
        let mut seed = 12345u32;
        for &(w, h, radius) in &[(1, 1, 9.0), (3, 7, 30.0), (64, 33, 9.0), (200, 120, 45.0), (17, 300, 2.0), (40, 40, 600.0)] {
            let mut a = Pixmap::new(w, h).unwrap();
            for b in a.data_mut() {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                *b = (seed >> 16) as u8;
            }
            let mut b = a.clone();
            blur(&mut a, radius);
            blur_reference(&mut b, radius);
            assert!(a.data() == b.data(), "{w}x{h} radius {radius}");
        }
    }
    #[test]
    fn solid_background_is_the_desktop_colour() {
        let c = unsafe { windows::Win32::Graphics::Gdi::GetSysColor(windows::Win32::Graphics::Gdi::COLOR_BACKGROUND) };
        let p = super::wallpaper::solid_background(4, 2).unwrap();
        let px = p.pixel(3, 1).unwrap();
        assert_eq!((px.red(), px.green(), px.blue(), px.alpha()), ((c & 0xFF) as u8, (c >> 8 & 0xFF) as u8, (c >> 16 & 0xFF) as u8, 255));
    }

    #[test]
    fn wallpaper_loads_here() {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED); }
        assert!(super::wallpaper(64, 36).is_some());
    }
}

/// Auto-adapt pure monochrome template tray icons (e.g. white Windows Speaker/Battery on light glass,
/// or black monochrome glyphs on dark glass) while leaving colored and boxed icons untouched.
pub fn adaptive_tray_icon(img: &Pixmap, light_glass: bool) -> Option<Pixmap> {
    let data = img.data();
    let (mut total, mut light_mono, mut dark_mono) = (0u32, 0u32, 0u32);
    for c in data.chunks_exact(4) {
        let a = c[3] as u32;
        if a < 64 {
            continue;
        }
        total += 1;
        let b = (c[0] as u32 * 255 / a).min(255);
        let g = (c[1] as u32 * 255 / a).min(255);
        let r = (c[2] as u32 * 255 / a).min(255);
        let hi = r.max(g).max(b);
        let lo = r.min(g).min(b);
        if hi - lo <= 26 {
            let avg = (r + g + b) / 3;
            if avg >= 195 {
                light_mono += 1;
            } else if avg <= 52 {
                dark_mono += 1;
            }
        }
    }
    if total == 0 {
        return None;
    }
    let target_bgra: [u32; 3] = if light_glass && light_mono * 100 >= total * 88 {
        [44, 30, 22] // crisp dark slate rgb(22, 30, 44) in BGRA
    } else if !light_glass && dark_mono * 100 >= total * 88 {
        [252, 248, 244] // crisp luminous white rgb(244, 248, 252) in BGRA
    } else {
        return None;
    };
    let mut out = Pixmap::new(img.width(), img.height())?;
    for (dst, src) in out.data_mut().chunks_exact_mut(4).zip(data.chunks_exact(4)) {
        let a = src[3] as u32;
        dst[0] = ((target_bgra[0] * a + 127) / 255) as u8;
        dst[1] = ((target_bgra[1] * a + 127) / 255) as u8;
        dst[2] = ((target_bgra[2] * a + 127) / 255) as u8;
        dst[3] = src[3];
    }
    Some(out)
}

#[test]
fn adaptive_tray_icon_inverts_monochrome_templates_only() {
    // Pure white template icon (Speaker / Battery) -> dark slate on light glass, untouched on dark glass
    let mut white_ico = Pixmap::new(16, 16).unwrap();
    white_ico.fill(tiny_skia::Color::from_rgba8(255, 255, 255, 255));
    let dark_tint = adaptive_tray_icon(&white_ico, true).expect("white template tinted for light glass");
    assert!(dark_tint.data()[2] < 50 && dark_tint.data()[3] == 255);
    assert!(adaptive_tray_icon(&white_ico, false).is_none());

    // Pure black template icon (3x3 grid / OpenAI) -> white on dark glass, untouched on light glass
    let mut black_ico = Pixmap::new(16, 16).unwrap();
    black_ico.fill(tiny_skia::Color::from_rgba8(18, 18, 18, 255));
    let light_tint = adaptive_tray_icon(&black_ico, false).expect("black template tinted for dark glass");
    assert!(light_tint.data()[2] > 220 && light_tint.data()[3] == 255);
    assert!(adaptive_tray_icon(&black_ico, true).is_none());

    // Colored icon (Red G) -> untouched in both modes
    let mut red_ico = Pixmap::new(16, 16).unwrap();
    red_ico.fill(tiny_skia::Color::from_rgba8(30, 40, 230, 255));
    assert!(adaptive_tray_icon(&red_ico, true).is_none());
    assert!(adaptive_tray_icon(&red_ico, false).is_none());
}

/// Weight coloured glyphs above their neutral tiles. The fixed sample
/// count keeps work independent of DPI and source icon resolution.
pub(crate) fn icon_reflection(icon:&Pixmap)->[u8;3] {
    let mut sum=[0u32;3];
    let mut weight=0;
    for j in 1..=5 {
        for i in 1..=5 {
            let index=((icon.height()*j/6)*icon.width()+icon.width()*i/6) as usize*4;
            let p=&icon.data()[index..index+4];
            if p[3]<160 {continue;}
            let chroma=p[0].max(p[1]).max(p[2])-p[0].min(p[1]).min(p[2]);
            let w=1+(chroma as u32/20).pow(2);
            for k in 0..3 {sum[k]+=p[k] as u32*w;}
            weight+=w;
        }
    }
    sum.map(|v|(v/weight.max(1)) as u8)
}

#[test]
fn icon_glow_favours_the_mark() {
    let mut i=Pixmap::new(6,6).unwrap();
    assert_eq!(icon_reflection(&i),[0;3]);
    i.data_mut().fill(255);
    for p in i.data_mut().chunks_exact_mut(4).skip(14).take(3) {
        p.copy_from_slice(&[255,64,12,255]);
    }
    let c=icon_reflection(&i);
    assert!(c[0]==255 && c[2]<50);
}

