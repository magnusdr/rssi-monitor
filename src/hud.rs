//! Always-on-top, translucent layered HUD widget drawn with GDI + alpha.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, SIZE, WPARAM, LRESULT};
use windows::Win32::Graphics::Gdi::{BLENDFUNCTION, AC_SRC_ALPHA, AC_SRC_OVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{w, PCWSTR};

use crate::draw::{signal_color, wide, Canvas, Font, Rgb};
use crate::wifi::WifiSample;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corner {
    BottomRight,
    TopRight,
    BottomLeft,
    TopLeft,
}

impl Corner {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "bottom-right" | "br" => Some(Self::BottomRight),
            "top-right" | "tr" => Some(Self::TopRight),
            "bottom-left" | "bl" => Some(Self::BottomLeft),
            "top-left" | "tl" => Some(Self::TopLeft),
            _ => None,
        }
    }
}

const LOGICAL_W: f32 = 236.0;
const LOGICAL_H: f32 = 120.0;
const HISTORY_SECONDS: f32 = 60.0;
const DBM_HALF_SPAN: f32 = 10.0;

pub struct Hud {
    hwnd: HWND,
    canvas: Canvas,
    mask: Canvas,
    font_heading: Font,
    font_label: Font,
    font_small: Font,
    scale: f32,
    corner: Corner,
    click_through: bool,
    visible: bool,
    last_sample: Option<WifiSample>,
    history: VecDeque<(Instant, Option<i32>)>,
}

impl Hud {
    pub fn new(corner: Corner, click_through: bool, visible: bool) -> Result<Self, String> {
        let scale = (unsafe { GetDpiForSystem() } as f32 / 96.0).max(1.0);
        let width = (LOGICAL_W * scale).round() as i32;
        let height = (LOGICAL_H * scale).round() as i32;

        let class = wide("RssiMonitorHudClass");
        let hinstance = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hud_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR::from_raw(class.as_ptr()),
            ..Default::default()
        };
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            // ERROR_CLASS_ALREADY_EXISTS is fine (e.g. second instance).
            if err != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS {
                return Err(format!("RegisterClassW (HUD) failed: {err:?}"));
            }
        }

        let mut ex_style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        if click_through {
            ex_style |= WS_EX_TRANSPARENT;
        }
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR::from_raw(class.as_ptr()),
                w!("RSSI Monitor HUD"),
                WS_POPUP,
                0,
                0,
                width,
                height,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW (HUD) failed: {e}"))?;

        let canvas = Canvas::new(width, height)?;
        let mask = Canvas::new_mask(width, height)?;
        let font_heading = Font::new((14.0 * scale).round() as i32, 600, "Segoe UI Semibold")?;
        let font_label = Font::new((10.0 * scale).round() as i32, 600, "Segoe UI Semibold")?;
        let font_small = Font::new((10.0 * scale).round() as i32, 400, "Segoe UI")?;

        let mut hud = Self {
            hwnd,
            canvas,
            mask,
            font_heading,
            font_label,
            font_small,
            scale,
            corner,
            click_through,
            visible: false,
            last_sample: None,
            history: VecDeque::new(),
        };
        hud.reposition();
        hud.set_visible(visible);
        Ok(hud)
    }

    pub fn corner(&self) -> Corner {
        self.corner
    }

    pub fn click_through(&self) -> bool {
        self.click_through
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    pub fn set_corner(&mut self, corner: Corner) {
        self.corner = corner;
        self.reposition();
        if let Some(sample) = self.last_sample.clone() {
            self.render(&sample);
        }
    }

    pub fn set_click_through(&mut self, enabled: bool) {
        self.click_through = enabled;
        unsafe {
            let mut style = WINDOW_EX_STYLE(GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32);
            if enabled {
                style |= WS_EX_TRANSPARENT;
            } else {
                style &= !WS_EX_TRANSPARENT;
            }
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style.0 as isize);
            let _ = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        let _ = unsafe { ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE }) };
        if visible {
            if let Some(sample) = self.last_sample.clone() {
                self.render(&sample);
            }
        }
    }

    pub fn reposition(&mut self) {
        let mut work = RECT::default();
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&mut work as *mut RECT).cast::<c_void>()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        let (wa_left, wa_top, wa_right, wa_bottom) = if ok.is_ok() {
            (work.left, work.top, work.right, work.bottom)
        } else {
            (0, 0, 1920, 1040)
        };
        let margin = (16.0 * self.scale).round() as i32;
        let w = self.canvas.width();
        let h = self.canvas.height();
        let (x, y) = match self.corner {
            Corner::BottomRight => (wa_right - margin - w, wa_bottom - margin - h),
            Corner::TopRight => (wa_right - margin - w, wa_top + margin),
            Corner::BottomLeft => (wa_left + margin, wa_bottom - margin - h),
            Corner::TopLeft => (wa_left + margin, wa_top + margin),
        };
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }

    /// Appends a new RSSI reading to the rolling 60-second history.
    /// Called once per poll, not on redraws triggered by reposition/show.
    pub fn record(&mut self, sample: &WifiSample) {
        let now = Instant::now();
        self.history.push_back((now, sample.rssi_dbm));
        while let Some((ts, _)) = self.history.front() {
            if now.duration_since(*ts).as_secs_f32() > HISTORY_SECONDS {
                self.history.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn render(&mut self, sample: &WifiSample) {
        self.last_sample = Some(sample.clone());
        self.draw(sample);
        let pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: self.canvas.width(),
            cy: self.canvas.height(),
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None, // keep the window's current corner position
                None,
                Some(&size),
                Some(self.canvas.dc()),
                Some(&pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    fn draw(&mut self, sample: &WifiSample) {
        self.canvas.clear();
        let s = self.scale;
        let sf = |v: f32| v * s;
        let si = |v: f32| (v * s).round() as i32;
        let w = self.canvas.width() as f32;
        let color = signal_color(sample.rssi_dbm);

        // Panel + subtle border
        self.canvas
            .rounded_rect(1.0, 1.0, w - 2.0, LOGICAL_H * s - 2.0, 14.0 * s, Rgb(20, 25, 34), 232);
        self.canvas.rounded_outline(
            0.75,
            0.75,
            w - 1.5,
            LOGICAL_H * s - 1.5,
            14.0 * s,
            1.2 * s,
            Rgb(115, 135, 165),
            120,
        );

        // Header: status dot + title, band/channel on the right
        self.canvas
            .rounded_rect(sf(14.0), sf(14.0), sf(6.0), sf(6.0), 3.0 * s, color, 255);
        self.canvas.text(
            &mut self.mask,
            &self.font_label,
            si(25.0),
            si(10.0),
            "WI-FI RSSI",
            Rgb(158, 174, 196),
            255,
            None,
        );
        let band = match (sample.band, sample.channel) {
            (Some(b), Some(ch)) => format!("{b} · Ch {ch}"),
            (Some(b), None) => b.to_string(),
            _ => String::new(),
        };
        if !band.is_empty() {
            let bw = self.canvas.measure(&self.mask, &self.font_small, &band).0;
            self.canvas.text(
                &mut self.mask,
                &self.font_small,
                (w - sf(14.0)).round() as i32 - bw,
                si(11.0),
                &band,
                Rgb(140, 156, 178),
                255,
                None,
            );
        }

        // Compact readout row: RSSI + unit on the left, signal quality on the right.
        let heading_y = si(24.0);
        let value = sample
            .rssi_dbm
            .map(|d| format!("{d}"))
            .unwrap_or_else(|| "--".into());
        self.canvas.text(
            &mut self.mask,
            &self.font_heading,
            si(14.0),
            heading_y,
            &value,
            color,
            255,
            None,
        );
        let vw = self.canvas.measure(&self.mask, &self.font_heading, &value).0;
        let unit_y = heading_y
            + self.canvas.ascent(&self.mask, &self.font_heading)
            - self.canvas.ascent(&self.mask, &self.font_small);
        self.canvas.text(
            &mut self.mask,
            &self.font_small,
            si(14.0) + vw + si(4.0),
            unit_y,
            "dBm",
            Rgb(158, 174, 196),
            255,
            None,
        );

        let pct = format!("{}%", sample.quality_pct);
        let pct_w = self.canvas.measure(&self.mask, &self.font_heading, &pct).0;
        self.canvas.text(
            &mut self.mask,
            &self.font_heading,
            (w - sf(14.0)).round() as i32 - pct_w,
            heading_y,
            &pct,
            color,
            255,
            None,
        );

        // Rolling 60-second RSSI history graph
        self.draw_history(s, color, sample.rssi_dbm);
    }

    fn draw_history(&mut self, s: f32, color: Rgb, rssi_dbm: Option<i32>) {
        let sf = |v: f32| v * s;
        let w = self.canvas.width() as f32;

        // Graph card
        self.canvas.rounded_rect(
            sf(13.0), sf(46.0), w - sf(26.0), sf(60.0), 7.0 * s,
            Rgb(13, 18, 26), 225,
        );
        self.canvas.rounded_outline(
            sf(13.0), sf(46.0), w - sf(26.0), sf(60.0), 7.0 * s,
            0.8 * s, Rgb(90, 112, 140), 95,
        );
        self.canvas.text(
            &mut self.mask, &self.font_small,
            sf(17.0).round() as i32, sf(48.0).round() as i32,
            "RSSI · last 60 s", Rgb(120, 140, 166), 215, None,
        );

        let plot_l = sf(43.0);
        let plot_r = w - sf(17.0);
        let plot_t = sf(64.0);
        let plot_b = sf(98.0);
        let plot_w = plot_r - plot_l;
        let plot_h = plot_b - plot_t;

        // Vertical scale follows the current reading: current ± 10 dB.
        let center = rssi_dbm.unwrap_or(-70) as f32;
        let y_for = |dbm: f32| {
            let norm = ((center + DBM_HALF_SPAN) - dbm) / (2.0 * DBM_HALF_SPAN);
            plot_t + norm.clamp(0.0, 1.0) * plot_h
        };

        // Reference grid: +10 dB (top), current (middle), -10 dB (bottom).
        for dbm in [center + DBM_HALF_SPAN, center, center - DBM_HALF_SPAN] {
            let gy = y_for(dbm);
            self.canvas.line(plot_l, gy, plot_r, gy, 0.7 * s, Rgb(105, 128, 156), 55);
            let label = format!("{}", dbm.round() as i32);
            let lw = self.canvas.measure(&self.mask, &self.font_small, &label).0;
            self.canvas.text(
                &mut self.mask, &self.font_small,
                sf(40.0).round() as i32 - lw,
                (gy - sf(6.0)).round() as i32,
                &label, Rgb(115, 134, 158), 190, None,
            );
        }

        // Build plot segments (split on missing readings), oldest -> newest
        let now = Instant::now();
        let mut segments: Vec<Vec<(f32, f32)>> = Vec::new();
        for (ts, dbm) in &self.history {
            let age = now.duration_since(*ts).as_secs_f32();
            if age > HISTORY_SECONDS {
                continue;
            }
            let x = plot_r - (age / HISTORY_SECONDS) * plot_w;
            match dbm {
                Some(dbm) => {
                    let p = (x, y_for(*dbm as f32));
                    if let Some(last) = segments.last_mut() {
                        last.push(p);
                    } else {
                        segments.push(vec![p]);
                    }
                }
                None => segments.push(Vec::new()),
            }
        }

        // Area fill under each segment and the antialiased polyline
        for segment in &segments {
            if segment.len() >= 2 {
                let x_start = segment[0].0.ceil() as i32;
                let x_end = segment[segment.len() - 1].0.floor() as i32;
                let mut idx = 0usize;
                for px in x_start..=x_end {
                    let x = px as f32 + 0.5;
                    while idx + 1 < segment.len() && segment[idx + 1].0 < x {
                        idx += 1;
                    }
                    let (xa, ya) = segment[idx];
                    let (xb, yb) = segment[(idx + 1).min(segment.len() - 1)];
                    let t = if (xb - xa).abs() > 0.0001 {
                        ((x - xa) / (xb - xa)).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let y = ya + (yb - ya) * t;
                    self.canvas.fill_vspan(px, y.ceil() as i32, plot_b as i32 - 1, color, 32);
                }
                for pair in segment.windows(2) {
                    self.canvas.line(
                        pair[0].0, pair[0].1, pair[1].0, pair[1].1,
                        1.6 * s, color, 235,
                    );
                }
            }
            if let Some(&(x, y)) = segment.last() {
                self.canvas.rounded_rect(
                    x - 2.2 * s, y - 2.2 * s, 4.4 * s, 4.4 * s, 2.2 * s, color, 255,
                );
            }
        }
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        unsafe { let _ = DestroyWindow(self.hwnd); };
    }
}

unsafe extern "system" fn hud_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
