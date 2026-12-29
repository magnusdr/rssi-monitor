mod draw;
mod hud;
mod tray;
mod wifi;

use std::ptr;
use std::sync::mpsc;

use windows::Win32::Foundation::{GetLastError, HANDLE, LPARAM, POINT, WPARAM};
use windows::Win32::System::Console::GetConsoleWindow;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{w, PCWSTR};

use crate::draw::wide;
use crate::hud::{Corner, Hud};
use crate::tray::{Tray, TrayEvent, WM_TRAY_EVENT};
use crate::wifi::{WifiMonitor, WifiSample};

const TIMER_ID: usize = 1;
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "RssiMonitor";

const ID_HUD: u32 = 1;
const ID_CLICK_THROUGH: u32 = 2;
const ID_STARTUP: u32 = 3;
const ID_POS_TL: u32 = 10;
const ID_POS_TR: u32 = 11;
const ID_POS_BL: u32 = 12;
const ID_POS_BR: u32 = 13;
const ID_INTERVAL_500: u32 = 20;
const ID_INTERVAL_1000: u32 = 21;
const ID_INTERVAL_2000: u32 = 22;
const ID_INTERVAL_5000: u32 = 23;
const ID_REFRESH: u32 = 30;
const ID_COPY: u32 = 31;
const ID_EXIT: u32 = 32;

struct Config {
    interval_ms: u32,
    hud_visible: bool,
    click_through: bool,
    corner: Corner,
    keep_console: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval_ms: 1000,
            hud_visible: true,
            click_through: true,
            corner: Corner::BottomRight,
            keep_console: false,
        }
    }
}

fn print_help() {
    println!(
        "rssi-monitor - live Wi-Fi RSSI tray icon & HUD for Windows\n\
         \n\
         Usage: rssi-monitor [OPTIONS]\n\
         \n\
         Options:\n\
           --interval <MS>     Polling interval in ms (200..60000, default: 1000)\n\
           --hud               Show the HUD widget at startup (default)\n\
           --no-hud            Start with the HUD hidden\n\
           --click-through     HUD ignores mouse input (default)\n\
           --no-click-through  HUD accepts mouse input\n\
           --pos <CORNER>      bottom-right (default), bottom-left, top-right, top-left\n\
           --console           Keep the console window visible\n\
           -h, --help          Print this help\n\
           -V, --version       Print the version\n\
         \n\
         Left-click the tray icon to toggle the HUD; right-click for the menu."
    );
}

fn parse_args() -> Result<Option<Config>, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("rssi-monitor {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--hud" => cfg.hud_visible = true,
            "--no-hud" => cfg.hud_visible = false,
            "--click-through" => cfg.click_through = true,
            "--no-click-through" => cfg.click_through = false,
            "--console" => cfg.keep_console = true,
            "--interval" => {
                let value = args
                    .next()
                    .ok_or("--interval requires a value in milliseconds")?;
                cfg.interval_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("Invalid interval: {value}"))?
                    .clamp(200, 60_000);
            }
            "--pos" => {
                let value = args.next().ok_or("--pos requires a corner name")?;
                cfg.corner =
                    Corner::parse(&value).ok_or_else(|| format!("Invalid position: {value}"))?;
            }
            other => return Err(format!("Unknown argument: {other} (try --help)")),
        }
    }
    Ok(Some(cfg))
}

struct App {
    wifi: WifiMonitor,
    tray: Tray,
    hud: Hud,
    interval_ms: u32,
    sample: WifiSample,
}

impl App {
    fn poll(&mut self) {
        let sample = self.wifi.sample();
        self.tray.update(&sample);
        self.hud.record(&sample);
        if self.hud.visible() {
            self.hud.render(&sample);
        }
        self.sample = sample;
    }

    fn set_interval(&mut self, ms: u32) {
        self.interval_ms = ms;
        unsafe { SetTimer(Some(self.tray.hwnd()), TIMER_ID, ms, None) };
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return,
        Err(err) => {
            eprintln!("rssi-monitor: {err}");
            std::process::exit(2);
        }
    };

    // Hide the console unless explicitly requested (no-op when launched from Explorer).
    if !cfg.keep_console {
        unsafe {
            let con = GetConsoleWindow();
            if !con.is_invalid() {
                let _ = ShowWindow(con, SW_HIDE);
            }
        }
    }

    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    // Prevent stray duplicate tray icons when launched twice.
    let mutex_name = wide("Local\\RssiMonitorSingleInstance");
    if let Ok(handle) = unsafe { CreateMutexW(None, false, PCWSTR::from_raw(mutex_name.as_ptr())) } {
        if unsafe { GetLastError() } == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
            return;
        }
        // Intentionally never call CloseHandle: the mutex lives for the process lifetime.
        let _ = handle;
    }

    let wifi = match WifiMonitor::open() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("rssi-monitor: {e}");
            std::process::exit(1);
        }
    };
    let (tray, events) = match Tray::new() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("rssi-monitor: {e}");
            std::process::exit(1);
        }
    };
    let hud = match Hud::new(cfg.corner, cfg.click_through, cfg.hud_visible) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("rssi-monitor: {e}");
            std::process::exit(1);
        }
    };

    let mut app = App {
        wifi,
        tray,
        hud,
        interval_ms: cfg.interval_ms,
        sample: WifiSample::default(),
    };
    app.poll();
    unsafe { SetTimer(Some(app.tray.hwnd()), TIMER_ID, app.interval_ms, None) };

    let mut msg = MSG::default();
    loop {
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if !status.as_bool() {
            if status.0 == -1 {
                eprintln!("rssi-monitor: GetMessageW failed");
            }
            break;
        }
        if msg.message == WM_TIMER && msg.wParam.0 == TIMER_ID {
            app.poll();
            continue;
        }
        if msg.message == WM_TRAY_EVENT {
            while let Ok(event) = events.try_recv() {
                if !handle_event(&mut app, &events, event) {
                    unsafe {
                        let _ = KillTimer(Some(app.tray.hwnd()), TIMER_ID);
                        PostQuitMessage(0);
                    }
                    return;
                }
            }
            continue;
        }
        if msg.message == WM_DISPLAYCHANGE || msg.message == WM_SETTINGCHANGE {
            app.hud.reposition();
            app.poll();
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    unsafe { let _ = KillTimer(Some(app.tray.hwnd()), TIMER_ID); };
}

fn handle_event(
    app: &mut App,
    events: &mpsc::Receiver<TrayEvent>,
    event: TrayEvent,
) -> bool {
    match event {
        TrayEvent::LeftClick => {
            let next = !app.hud.visible();
            app.hud.set_visible(next);
            app.poll();
            true
        }
        TrayEvent::RightClick => show_menu(app, events),
    }
}

unsafe fn append_item(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, label: &str) {
    let text = wide(label);
    let _ = AppendMenuW(menu, flags, id, PCWSTR::from_raw(text.as_ptr()));
}

fn show_menu(app: &mut App, events: &mpsc::Receiver<TrayEvent>) -> bool {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return true;
        };
        let checked = |on: bool| if on { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };

        append_item(
            menu,
            MF_STRING | checked(app.hud.visible()),
            ID_HUD as usize,
            "Show HUD",
        );
        append_item(
            menu,
            MF_STRING | checked(app.hud.click_through()),
            ID_CLICK_THROUGH as usize,
            "Click-through HUD",
        );
        append_item(
            menu,
            MF_STRING | checked(startup_enabled()),
            ID_STARTUP as usize,
            "Start with Windows",
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::default());

        let Ok(pos_menu) = CreatePopupMenu() else {
            let _ = DestroyMenu(menu);
            return true;
        };
        for (id, label, corner) in [
            (ID_POS_TL, "Top-left", Corner::TopLeft),
            (ID_POS_TR, "Top-right", Corner::TopRight),
            (ID_POS_BL, "Bottom-left", Corner::BottomLeft),
            (ID_POS_BR, "Bottom-right", Corner::BottomRight),
        ] {
            append_item(
                pos_menu,
                MF_STRING | checked(app.hud.corner() == corner),
                id as usize,
                label,
            );
        }
        let _ = AppendMenuW(
            menu,
            MF_POPUP | MF_STRING,
            pos_menu.0 as usize,
            w!("HUD position"),
        );

        let Ok(interval_menu) = CreatePopupMenu() else {
            let _ = DestroyMenu(pos_menu);
            let _ = DestroyMenu(menu);
            return true;
        };
        for (id, label, ms) in [
            (ID_INTERVAL_500, "0.5 s", 500),
            (ID_INTERVAL_1000, "1 s", 1000),
            (ID_INTERVAL_2000, "2 s", 2000),
            (ID_INTERVAL_5000, "5 s", 5000),
        ] {
            append_item(
                interval_menu,
                MF_STRING | checked(app.interval_ms == ms),
                id as usize,
                label,
            );
        }
        let _ = AppendMenuW(
            menu,
            MF_POPUP | MF_STRING,
            interval_menu.0 as usize,
            w!("Refresh interval"),
        );

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::default());
        append_item(menu, MF_STRING, ID_REFRESH as usize, "Refresh now");
        append_item(menu, MF_STRING, ID_COPY as usize, "Copy details");
        append_item(menu, MF_STRING, ID_EXIT as usize, "Exit");

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(app.tray.hwnd());
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pt.x,
            pt.y,
            app.tray.hwnd(),
            None,
        );
        let _ = DestroyMenu(menu); // submenus are destroyed with the parent
        let _ = PostMessageW(Some(app.tray.hwnd()), WM_NULL, WPARAM(0), LPARAM(0));

        if cmd.0 > 0 {
            // Process any queued events first, then the selected command.
            while let Ok(ev) = events.try_recv() {
                if !handle_event(app, events, ev) {
                    return false;
                }
            }
            return handle_command(app, cmd.0 as u32);
        }
        true
    }
}

fn handle_command(app: &mut App, id: u32) -> bool {
    match id {
        ID_HUD => {
            app.hud.set_visible(!app.hud.visible());
            app.poll();
        }
        ID_CLICK_THROUGH => app.hud.set_click_through(!app.hud.click_through()),
        ID_STARTUP => {
            let enable = !startup_enabled();
            if let Err(e) = set_startup(enable) {
                eprintln!("rssi-monitor: failed to update startup setting: {e}");
            }
        }
        ID_POS_TL => app.hud.set_corner(Corner::TopLeft),
        ID_POS_TR => app.hud.set_corner(Corner::TopRight),
        ID_POS_BL => app.hud.set_corner(Corner::BottomLeft),
        ID_POS_BR => app.hud.set_corner(Corner::BottomRight),
        ID_INTERVAL_500 => app.set_interval(500),
        ID_INTERVAL_1000 => app.set_interval(1000),
        ID_INTERVAL_2000 => app.set_interval(2000),
        ID_INTERVAL_5000 => app.set_interval(5000),
        ID_REFRESH => app.poll(),
        ID_COPY => {
            if let Err(e) = copy_to_clipboard(&app.sample.details_text()) {
                eprintln!("rssi-monitor: clipboard failed: {e}");
            }
        }
        ID_EXIT => return false,
        _ => {}
    }
    true
}

fn startup_enabled() -> bool {
    let key_name = wide(RUN_KEY);
    let value_name = wide(RUN_VALUE);
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != windows::Win32::Foundation::ERROR_SUCCESS {
        return false;
    }
    let mut buf = [0u8; 1024];
    let mut len = buf.len() as u32;
    let result = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR::from_raw(value_name.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
    };
    let _ = unsafe { RegCloseKey(key) };
    result == windows::Win32::Foundation::ERROR_SUCCESS
}

fn set_startup(enable: bool) -> Result<(), String> {
    let key_name = wide(RUN_KEY);
    let value_name = wide(RUN_VALUE);
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if status != windows::Win32::Foundation::ERROR_SUCCESS {
        return Err(format!("RegOpenKeyExW failed ({status:?})"));
    }
    let result = if enable {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let cmd = wide(&format!("\"{}\"", exe.display()));
        let bytes = unsafe {
            std::slice::from_raw_parts(cmd.as_ptr().cast::<u8>(), cmd.len() * 2)
        };
        unsafe {
            RegSetValueExW(
                key,
                PCWSTR::from_raw(value_name.as_ptr()),
                None,
                REG_SZ,
                Some(bytes),
            )
        }
    } else {
        unsafe { RegDeleteValueW(key, PCWSTR::from_raw(value_name.as_ptr())) }
    };
    let _ = unsafe { RegCloseKey(key) };
    if result == windows::Win32::Foundation::ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("registry update failed ({result:?})"))
    }
}

fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let data = wide(text);
    let bytes = data.len() * 2;
    unsafe {
        OpenClipboard(None).map_err(|e| format!("OpenClipboard: {e}"))?;
        let result = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("EmptyClipboard: {e}"))?;
            let mem =
                GlobalAlloc(GMEM_MOVEABLE, bytes).map_err(|e| format!("GlobalAlloc: {e}"))?;
            let ptr = GlobalLock(mem);
            if ptr.is_null() {
                return Err("GlobalLock failed".into());
            }
            ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), ptr.cast::<u8>(), bytes);
            let _ = GlobalUnlock(mem);
            // Ownership of `mem` transfers to the clipboard on success.
            SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0)))
                .map_err(|e| format!("SetClipboardData: {e}"))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

