//! Windows notification-area (system tray) icon, tooltip, and event plumbing.

use std::mem::size_of;
use std::sync::mpsc::{self, Sender};

use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use crate::draw::{wide, Canvas, Rgb};
use crate::wifi::WifiSample;

pub const WM_TRAYICON: u32 = WM_APP + 1;
pub const WM_TRAY_EVENT: u32 = WM_APP + 2;

#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    LeftClick,
    RightClick,
}

pub struct Tray {
    hwnd: HWND,
    icons: [windows::Win32::UI::WindowsAndMessaging::HICON; 6],
    nid: NOTIFYICONDATAW,
    // Owns the sender whose raw pointer is stored in the tray window's GWLP_USERDATA.
    #[allow(dead_code)]
    sender: Box<Sender<TrayEvent>>,
    current_icon: usize,
    current_tip: String,
}

impl Tray {
    pub fn new() -> Result<(Self, mpsc::Receiver<TrayEvent>), String> {
        let class = wide("RssiMonitorTrayClass");
        let hinstance = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR::from_raw(class.as_ptr()),
            ..Default::default()
        };
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            let err = unsafe { GetLastError() };
            if err != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS {
                return Err(format!("RegisterClassW (tray) failed: {err:?}"));
            }
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR::from_raw(class.as_ptr()),
                PCWSTR::from_raw(wide("").as_ptr()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW (tray) failed: {e}"))?;

        let (tx, rx) = mpsc::channel();
        let sender = Box::new(tx);
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*sender as *const Sender<TrayEvent>) as isize) };

        let icons = build_icons()?;
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: icons[5],
            ..Default::default()
        };
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) }.as_bool() {
            return Err("Shell_NotifyIconW(NIM_ADD) failed".into());
        }

        Ok((
            Self {
                hwnd,
                icons,
                nid,
                sender,
                current_icon: 5,
                current_tip: String::new(),
            },
            rx,
        ))
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Updates the tray icon and tooltip only when the visual state changes.
    pub fn update(&mut self, sample: &WifiSample) {
        let icon_idx = if sample.connected {
            sample.bars() as usize
        } else {
            5
        };
        let tip = sample.tooltip();
        if icon_idx == self.current_icon && tip == self.current_tip {
            return;
        }
        self.current_icon = icon_idx;
        self.current_tip = tip.clone();

        self.nid.hIcon = self.icons[icon_idx];
        self.nid.szTip = [0u16; 128];
        let chars: Vec<u16> = tip.encode_utf16().take(127).collect();
        self.nid.szTip[..chars.len()].copy_from_slice(&chars);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut self.nid) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = Shell_NotifyIconW(NIM_DELETE, &mut self.nid);
            let _ = DestroyWindow(self.hwnd);
            for icon in self.icons {
                let _ = DestroyIcon(icon);
            }
        }
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TRAYICON {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Sender<TrayEvent>;
        if !ptr.is_null() {
            let event = match lparam.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => Some(TrayEvent::LeftClick),
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    // Give the tray window foreground so the popup menu dismisses cleanly.
                    let _ = SetForegroundWindow(hwnd);
                    Some(TrayEvent::RightClick)
                }
                _ => None,
            };
            if let Some(event) = event {
                let _ = (&*ptr).send(event);
                let _ = PostMessageW(Some(hwnd), WM_TRAY_EVENT, WPARAM(0), LPARAM(0));
            }
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Builds one cached HICON for each signal level (0..=4 bars, plus disconnected).
fn build_icons() -> Result<[windows::Win32::UI::WindowsAndMessaging::HICON; 6], String> {
    let dpi = unsafe { GetDpiForSystem() } as f32;
    let size = ((16.0 * dpi / 96.0).round() as i32).max(16);
    let colors = [
        Rgb(248, 113, 113), // 0 bars
        Rgb(251, 146, 60),  // 1 bar
        Rgb(250, 204, 21),  // 2 bars
        Rgb(163, 230, 53),  // 3 bars
        Rgb(52, 211, 153),  // 4 bars
        Rgb(148, 163, 184), // disconnected
    ];
    let mut icons = Vec::with_capacity(6);
    for bars in 0..6 {
        let mut canvas = Canvas::new(size, size)?;
        let sf = size as f32 / 16.0;
        let bar_w = 2.6 * sf;
        let gap = 1.0 * sf;
        let bottom = 14.0 * sf;
        let start_x = (size as f32 - (4.0 * bar_w + 3.0 * gap)) / 2.0;
        let active = if bars == 5 { 0 } else { bars };

        for i in 0..4 {
            let bar_h = (3.0 + i as f32 * 2.8) * sf;
            let x = start_x + i as f32 * (bar_w + gap);
            let y = bottom - bar_h;
            if i < active {
                canvas.rounded_rect(x, y, bar_w, bar_h, 0.7 * sf, colors[bars], 255);
            } else if bars == 5 {
                canvas.rounded_rect(x, y, bar_w, bar_h, 0.7 * sf, Rgb(100, 112, 130), 130);
            } else {
                canvas.rounded_rect(x, y, bar_w, bar_h, 0.7 * sf, Rgb(100, 112, 130), 110);
            }
        }
        if bars == 5 {
            // Small red dot indicating no connection.
            canvas.rounded_rect(11.8 * sf, 1.8 * sf, 3.0 * sf, 3.0 * sf, 1.5 * sf, Rgb(248, 113, 113), 255);
        }
        icons.push(canvas.to_hicon()?);
    }
    Ok(icons.try_into().map_err(|_| "icon array length".to_string())?)
}
