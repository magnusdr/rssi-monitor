//! Small software/GDI canvas for drawing the tray icon and HUD with per-pixel
//! alpha, crisp antialiased rounded rectangles, and ClearType-free text masks.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{CreateIconFromResourceEx, LR_DEFAULTCOLOR};
use windows::core::PCWSTR;

#[derive(Clone, Copy, Debug)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// RAII GDI font.
pub struct Font(HFONT);

impl Font {
    pub fn new(pixel_height: i32, weight: i32, face: &str) -> Result<Self, String> {
        // Negative height = character height (cell height) in pixels.
        let face_wide = wide(face);
        let hf = unsafe {
            CreateFontW(
                -pixel_height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                PCWSTR::from_raw(face_wide.as_ptr()),
            )
        };
        if hf.is_invalid() {
            return Err("CreateFontW failed".into());
        }
        Ok(Self(hf))
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

/// DIB section with a compatible memory DC.
/// Main canvases are 32-bit top-down BGRA; text-mask canvases are 24-bit BGR.
pub struct Canvas {
    width: i32,
    height: i32,
    bpp: usize,
    stride: usize,
    bottom_up: bool,
    hbm: HBITMAP,
    hdc: HDC,
    old_bm: HGDIOBJ,
    bits: *mut u8,
}

impl Canvas {
    pub fn new(width: i32, height: i32) -> Result<Self, String> {
        Self::new_with_bpp(width, height, 32, false)
    }

    /// 24bpp bottom-up RGB scratch surface for GDI grayscale glyph masks.
    /// GDI text output is only reliable on bottom-up DIBs.
    pub fn new_mask(width: i32, height: i32) -> Result<Self, String> {
        Self::new_with_bpp(width, height, 24, true)
    }

    fn new_with_bpp(width: i32, height: i32, bpp: usize, bottom_up: bool) -> Result<Self, String> {
        if width <= 0 || height <= 0 || !matches!(bpp, 24 | 32) {
            return Err("Invalid canvas size or bit depth".into());
        }
        let stride = (width as usize * (bpp / 8) + 3) & !3;
        unsafe {
            let screen = GetDC(None);
            let hdc = CreateCompatibleDC(Some(screen));
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: if bottom_up { height } else { -height },
                biPlanes: 1,
                biBitCount: bpp as u16,
                biCompression: BI_RGB.0,
                biSizeImage: (stride * height as usize) as u32,
                ..Default::default()
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let hbm = CreateDIBSection(
                Some(screen),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            );
            ReleaseDC(None, screen);
            let hbm = match hbm {
                Ok(hbm) if !bits.is_null() => hbm,
                _ => {
                    if !hdc.is_invalid() {
                        let _ = DeleteDC(hdc);
                    }
                    return Err("CreateDIBSection failed".into());
                }
            };
            let old_bm = SelectObject(hdc, hbm.into());
            Ok(Self {
                width,
                height,
                bpp,
                stride,
                bottom_up,
                hbm,
                hdc,
                old_bm,
                bits: bits.cast::<u8>(),
            })
        }
    }

    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    pub fn dc(&self) -> HDC {
        self.hdc
    }

    pub fn clear(&mut self) {
        self.pixels_mut().fill(0);
    }

    pub fn clear_with_black(&mut self) {
        self.pixels_mut().fill(0);
    }

    pub fn pixels_mut(&mut self) -> &mut [u8] {
        unsafe {
            std::slice::from_raw_parts_mut(self.bits, self.stride * self.height as usize)
        }
    }

    fn blend(&mut self, x: usize, y: usize, color: Rgb, alpha: u8) {
        if alpha == 0 || x >= self.width as usize || y >= self.height as usize {
            return;
        }
        let i = (y * self.width as usize + x) * 4;
        let px = &mut self.pixels_mut()[i..i + 4];
        let a = alpha as f32 / 255.0;
        let da = px[3] as f32 / 255.0;
        let out_a = a + da * (1.0 - a);
        if out_a <= 0.0 {
            return;
        }
        let inv = 1.0 - a;
        px[0] = ((color.2 as f32 * a + px[0] as f32 * da * inv) / out_a).round() as u8;
        px[1] = ((color.1 as f32 * a + px[1] as f32 * da * inv) / out_a).round() as u8;
        px[2] = ((color.0 as f32 * a + px[2] as f32 * da * inv) / out_a).round() as u8;
        px[3] = (out_a * 255.0).round() as u8;
    }

    /// Fills a rounded rectangle with analytic 1px anti-aliased edges.
    pub fn rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        color: Rgb,
        alpha: u8,
    ) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let r = radius.min(w / 2.0).min(h / 2.0);
        let cx = x + w / 2.0;
        let cy = y + h / 2.0;
        let inner_w = (w / 2.0 - r).max(0.0);
        let inner_h = (h / 2.0 - r).max(0.0);
        let x0 = (x.floor() as i32).max(0);
        let y0 = (y.floor() as i32).max(0);
        let x1 = ((x + w).ceil() as i32).min(self.width);
        let y1 = ((y + h).ceil() as i32).min(self.height);

        for py in y0..y1 {
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - inner_w;
                let dy = (py as f32 + 0.5 - cy).abs() - inner_h;
                let dist = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt()
                    + dx.max(dy).min(0.0)
                    - r;
                let coverage = (0.5 - dist).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    self.blend(
                        px as usize,
                        py as usize,
                        color,
                        ((coverage * alpha as f32).round() as u8).min(255),
                    );
                }
            }
        }
    }

    /// Draws an anti-aliased rounded-rectangle stroke.
    pub fn rounded_outline(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        thickness: f32,
        color: Rgb,
        alpha: u8,
    ) {
        let r = radius.min(w / 2.0).min(h / 2.0);
        let cx = x + w / 2.0;
        let cy = y + h / 2.0;
        let inner_w = (w / 2.0 - r).max(0.0);
        let inner_h = (h / 2.0 - r).max(0.0);
        let x0 = (x.floor() as i32).max(0);
        let y0 = (y.floor() as i32).max(0);
        let x1 = ((x + w).ceil() as i32).min(self.width);
        let y1 = ((y + h).ceil() as i32).min(self.height);
        let half = thickness / 2.0;

        for py in y0..y1 {
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - inner_w;
                let dy = (py as f32 + 0.5 - cy).abs() - inner_h;
                let dist = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt()
                    + dx.max(dy).min(0.0)
                    - r;
                let coverage = (half + 0.5 - dist.abs()).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    self.blend(
                        px as usize,
                        py as usize,
                        color,
                        ((coverage * alpha as f32).round() as u8).min(255),
                    );
                }
            }
        }
    }

    /// Draws an anti-aliased line segment of the given thickness.
    pub fn line(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        thickness: f32,
        color: Rgb,
        alpha: u8,
    ) {
        let pad = thickness / 2.0 + 1.0;
        let x0 = ((x1.min(x2) - pad).floor() as i32).max(0);
        let y0 = ((y1.min(y2) - pad).floor() as i32).max(0);
        let x1i = ((x1.max(x2) + pad).ceil() as i32).min(self.width);
        let y1i = ((y1.max(y2) + pad).ceil() as i32).min(self.height);
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len2 = dx * dx + dy * dy;
        let half = thickness / 2.0;

        for py in y0..y1i {
            for px in x0..x1i {
                let cx = px as f32 + 0.5;
                let cy = py as f32 + 0.5;
                let t = if len2 > 0.0 {
                    (((cx - x1) * dx + (cy - y1) * dy) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let dist = ((cx - (x1 + t * dx)).powi(2) + (cy - (y1 + t * dy)).powi(2)).sqrt();
                let coverage = (half + 0.5 - dist).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    self.blend(
                        px as usize,
                        py as usize,
                        color,
                        ((coverage * alpha as f32).round() as u8).min(255),
                    );
                }
            }
        }
    }

    /// Fills a vertical span at column `x` (useful for area-under-curve fills).
    pub fn fill_vspan(&mut self, x: i32, y0: i32, y1: i32, color: Rgb, alpha: u8) {
        if x < 0 || x >= self.width {
            return;
        }
        let start = y0.max(0);
        let end = (y1 + 1).min(self.height);
        for py in start..end {
            self.blend(x as usize, py as usize, color, alpha);
        }
    }

    /// Measures text using the given font on the scratch mask DC.
    pub fn measure(&self, mask: &Canvas, font: &Font, text: &str) -> (i32, i32) {
        let wide = wide_chars(text);
        unsafe {
            let old = SelectObject(mask.hdc, font.0.into());
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(mask.hdc, &wide, &mut size);
            SelectObject(mask.hdc, old);
            (size.cx, size.cy)
        }
    }

    /// Ascent (distance from the top of the text cell to the baseline) for `font`,
    /// used to baseline-align runs of different sizes.
    pub fn ascent(&self, mask: &Canvas, font: &Font) -> i32 {
        unsafe {
            let old = SelectObject(mask.hdc, font.0.into());
            let mut tm = TEXTMETRICW::default();
            let ok = GetTextMetricsW(mask.hdc, &mut tm);
            SelectObject(mask.hdc, old);
            if ok.as_bool() {
                tm.tmAscent
            } else {
                0
            }
        }
    }

    /// Renders antialiased text by drawing a grayscale mask with GDI and
    /// compositing it into the alpha canvas.
    pub fn text(
        &mut self,
        mask: &mut Canvas,
        font: &Font,
        x: i32,
        y: i32,
        text: &str,
        color: Rgb,
        alpha: u8,
        max_width: Option<i32>,
    ) {
        if text.is_empty() {
            return;
        }
        let mut clipped = text.to_string();
        if let Some(limit) = max_width {
            if self.measure(mask, font, &clipped).0 > limit {
                let ellipsis = "…";
                while !clipped.is_empty() && self.measure(mask, font, &format!("{clipped}{ellipsis}")).0 > limit {
                    clipped.pop();
                }
                clipped.push_str(ellipsis);
            }
        }
        let wide = wide_chars(&clipped);
        mask.clear_with_black();
        unsafe {
            let old_font = SelectObject(mask.hdc, font.0.into());
            SetBkMode(mask.hdc, OPAQUE);
            SetBkColor(mask.hdc, COLORREF(0));
            SetTextColor(mask.hdc, COLORREF(0x00FF_FFFF));
            SetTextAlign(mask.hdc, TA_LEFT | TA_TOP);
            let _ = TextOutW(mask.hdc, 0, 0, &wide);
            SelectObject(mask.hdc, old_font);
        }
        let (tw, th) = self.measure(mask, font, &clipped);
        let mask_stride = mask.stride;
        let mask_pixel_bytes = mask.bpp / 8;
        let mask_width = mask.width as usize;
        let mask_height = mask.height as usize;
        let mask_bottom_up = mask.bottom_up;
        let mask_px = mask.pixels_mut();
        for my in 0..th.max(0) {
            if my as usize >= mask_height {
                break;
            }
            let py = y + my;
            if py < 0 || py >= self.height {
                continue;
            }
            let mask_row = if mask_bottom_up {
                mask_height - 1 - my as usize
            } else {
                my as usize
            };
            let row = mask_row * mask_stride;
            for mx in 0..tw.max(0) {
                if mx as usize >= mask_width {
                    break;
                }
                let px = x + mx;
                if px < 0 || px >= self.width {
                    continue;
                }
                // White glyphs on a black 24bpp mask: blue channel = coverage.
                let cov = mask_px[row + mx as usize * mask_pixel_bytes] as u32;
                if cov > 0 {
                    let a = ((cov * alpha as u32) / 255).min(255) as u8;
                    self.blend(px as usize, py as usize, color, a);
                }
            }
        }
    }

    /// Converts this BGRA canvas into a 32-bit RT_ICON DIB and creates an HICON.
    pub fn to_hicon(&mut self) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, String> {
        let w = self.width as usize;
        let h = self.height as usize;
        let xor_size = w * h * 4;
        let mask_row = ((w + 31) / 32) * 4;
        let and_size = mask_row * h;
        let hdr_size = size_of::<BITMAPINFOHEADER>();
        let mut dib = vec![0u8; hdr_size + xor_size + and_size];

        // BITMAPINFOHEADER; height is doubled to cover both XOR and AND masks.
        let hdr = BITMAPINFOHEADER {
            biSize: hdr_size as u32,
            biWidth: self.width,
            biHeight: self.height * 2,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: (xor_size + and_size) as u32,
            ..Default::default()
        };
        let hdr_bytes =
            unsafe { std::slice::from_raw_parts((&hdr as *const BITMAPINFOHEADER).cast::<u8>(), hdr_size) };
        dib[..hdr_size].copy_from_slice(hdr_bytes);

        // XOR bitmap: bottom-up BGRA with per-pixel alpha.
        let xor_off = hdr_size;
        let src = self.pixels_mut();
        for row in 0..h {
            let dst_row = xor_off + (h - 1 - row) * (w * 4);
            let src_row = row * (w * 4);
            dib[dst_row..dst_row + w * 4].copy_from_slice(&src[src_row..src_row + w * 4]);
        }
        // AND mask remains zero: transparency comes from the XOR alpha channel.

        let icon = unsafe {
            CreateIconFromResourceEx(
                &dib,
                true,
                0x0003_0000,
                self.width,
                self.height,
                LR_DEFAULTCOLOR,
            )
        };
        icon.map_err(|e| format!("CreateIconFromResourceEx failed: {e}"))
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.hdc, self.old_bm);
            let _ = DeleteObject(self.hbm.into());
            let _ = DeleteDC(self.hdc);
        }
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn wide_chars(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Color for a given signal strength (dBm).
pub fn signal_color(rssi_dbm: Option<i32>) -> Rgb {
    match rssi_dbm {
        Some(dbm) if dbm >= -60 => Rgb(52, 211, 153),  // emerald
        Some(dbm) if dbm >= -70 => Rgb(250, 204, 21),  // amber
        Some(dbm) if dbm >= -80 => Rgb(251, 146, 60),  // orange
        Some(_) => Rgb(248, 113, 113),                 // red
        None => Rgb(148, 163, 184),                    // slate
    }
}
