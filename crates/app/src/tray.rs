//! Windows notification-area icon, tooltip and context menu.
#![allow(clippy::all)]

use std::mem::size_of;
use std::sync::mpsc::{self, Receiver, Sender};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::draw::{wide, Canvas, Rgb};

pub const WM_TRAYICON: u32 = WM_APP + 1;
pub const WM_TRAY_EVENT: u32 = WM_APP + 2;

const ID_OPEN_REPORT: u32 = 1;
const ID_REGENERATE: u32 = 2;
const ID_TOGGLE_PAUSE: u32 = 3;
const ID_EXPORT_DUMP: u32 = 4;
const ID_STARTUP: u32 = 5;
const ID_QUIT: u32 = 6;
const ID_CLEAR_HISTORY: u32 = 7;
const ID_VIEW_DUMPS: u32 = 8;

#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    LeftClick,
    RightClick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    OpenReport,
    Regenerate,
    ClearHistory,
    TogglePause,
    ExportDump,
    ViewDumps,
    ToggleStartup,
    Quit,
}

#[derive(Clone, Debug)]
pub struct TrayView {
    /// 0 excellent, 1 good, 2 fair, 3 poor, 4 critical/offline, 5 unknown/paused
    pub icon: usize,
    pub tip: String,
}

pub struct Tray {
    hwnd: HWND,
    icons: [HICON; 6],
    nid: NOTIFYICONDATAW,
    #[allow(dead_code)]
    sender: Box<Sender<TrayEvent>>,
    current_icon: usize,
    current_tip: String,
}

impl Tray {
    pub fn new() -> Result<(Self, Receiver<TrayEvent>), String> {
        let class = wide("NetQualityTrayClass");
        let hinstance =
            unsafe { GetModuleHandleW(None) }.map_err(|e| format!("GetModuleHandleW: {e}"))?;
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
                PCWSTR::from_raw(wide("NetQuality").as_ptr()),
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
        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&*sender as *const Sender<TrayEvent>) as isize,
            );
        }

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
    pub fn update(&mut self, view: &TrayView) {
        let icon_idx = view.icon.min(5);
        if icon_idx == self.current_icon && view.tip == self.current_tip {
            return;
        }
        self.current_icon = icon_idx;
        self.current_tip = view.tip.clone();
        self.nid.hIcon = self.icons[icon_idx];
        self.nid.szTip = [0u16; 128];
        let chars: Vec<u16> = view.tip.encode_utf16().take(127).collect();
        self.nid.szTip[..chars.len()].copy_from_slice(&chars);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut self.nid) };
    }

    pub fn show_menu(&self, paused: bool, startup_enabled: bool) -> Option<TrayCommand> {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return None;
            };
            let checked = |on: bool| if on { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };
            append_item(menu, MF_STRING, ID_OPEN_REPORT as usize, "Open Report");
            append_item(menu, MF_STRING, ID_REGENERATE as usize, "Regenerate Now");
            append_item(
                menu,
                MF_STRING,
                ID_CLEAR_HISTORY as usize,
                "Clear History...",
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::default());
            append_item(
                menu,
                MF_STRING,
                ID_TOGGLE_PAUSE as usize,
                if paused {
                    "Resume monitoring"
                } else {
                    "Pause monitoring"
                },
            );
            append_item(menu, MF_STRING, ID_EXPORT_DUMP as usize, "Export Dump...");
            append_item(menu, MF_STRING, ID_VIEW_DUMPS as usize, "View Dumps...");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::default());
            append_item(
                menu,
                MF_STRING | checked(startup_enabled),
                ID_STARTUP as usize,
                "Start with Windows",
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::default());
            append_item(menu, MF_STRING, ID_QUIT as usize, "Quit");

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenuEx(
                menu,
                (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_TOPALIGN).0,
                pt.x,
                pt.y,
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            match cmd.0 as u32 {
                ID_OPEN_REPORT => Some(TrayCommand::OpenReport),
                ID_REGENERATE => Some(TrayCommand::Regenerate),
                ID_CLEAR_HISTORY => Some(TrayCommand::ClearHistory),
                ID_TOGGLE_PAUSE => Some(TrayCommand::TogglePause),
                ID_EXPORT_DUMP => Some(TrayCommand::ExportDump),
                ID_VIEW_DUMPS => Some(TrayCommand::ViewDumps),
                ID_STARTUP => Some(TrayCommand::ToggleStartup),
                ID_QUIT => Some(TrayCommand::Quit),
                _ => None,
            }
        }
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

unsafe fn append_item(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, label: &str) {
    let text = wide(label);
    let _ = AppendMenuW(menu, flags, id, PCWSTR::from_raw(text.as_ptr()));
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

fn build_icons() -> Result<[HICON; 6], String> {
    let dpi = unsafe { GetDpiForSystem() } as f32;
    let size = ((16.0 * dpi / 96.0).round() as i32).max(16);
    let colors = [
        Rgb(52, 211, 153),  // excellent
        Rgb(163, 230, 53),  // good
        Rgb(250, 204, 21),  // fair
        Rgb(251, 146, 60),  // poor
        Rgb(248, 113, 113), // critical / offline
        Rgb(100, 116, 139), // unknown / paused
    ];
    let mut icons = Vec::with_capacity(6);
    for (idx, color) in colors.iter().enumerate() {
        let mut canvas = Canvas::new(size, size)?;
        let sf = size as f32 / 16.0;
        // Colored rounded disc with a darker rim for contrast on light and dark taskbars.
        canvas.rounded_rect(
            1.0 * sf,
            1.0 * sf,
            14.0 * sf,
            14.0 * sf,
            4.2 * sf,
            Rgb(11, 18, 28),
            210,
        );
        canvas.rounded_rect(
            1.8 * sf,
            1.8 * sf,
            12.4 * sf,
            12.4 * sf,
            3.6 * sf,
            *color,
            255,
        );
        if idx == 5 {
            // Pause bars for unknown/paused.
            canvas.rounded_rect(
                5.6 * sf,
                4.8 * sf,
                1.8 * sf,
                6.4 * sf,
                0.7 * sf,
                Rgb(15, 23, 36),
                235,
            );
            canvas.rounded_rect(
                8.6 * sf,
                4.8 * sf,
                1.8 * sf,
                6.4 * sf,
                0.7 * sf,
                Rgb(15, 23, 36),
                235,
            );
        } else {
            // Small heartbeat/pulse mark.
            let line = Rgb(9, 16, 26);
            canvas.line(4.0 * sf, 8.4 * sf, 6.2 * sf, 8.4 * sf, 1.7 * sf, line, 235);
            canvas.line(6.2 * sf, 8.4 * sf, 7.6 * sf, 5.2 * sf, 1.7 * sf, line, 235);
            canvas.line(7.6 * sf, 5.2 * sf, 9.2 * sf, 11.2 * sf, 1.7 * sf, line, 235);
            canvas.line(
                9.2 * sf,
                11.2 * sf,
                10.6 * sf,
                7.6 * sf,
                1.7 * sf,
                line,
                235,
            );
            canvas.line(
                10.6 * sf,
                7.6 * sf,
                12.0 * sf,
                8.4 * sf,
                1.7 * sf,
                line,
                235,
            );
        }
        icons.push(canvas.to_hicon()?);
    }
    icons
        .try_into()
        .map_err(|_| "icon array length".to_string())
}
