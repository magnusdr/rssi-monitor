# rssi-monitor

A lightweight Windows tray icon and always-on-top HUD widget that shows live Wi-Fi RSSI (dBm), signal quality, band, and channel, plus a rolling 60-second RSSI history graph (scaled to ±10 dB around the current reading). The tray tooltip and menu also include the SSID. Written in pure Rust with direct Win32 calls — the only dependency is the `windows` crate.

## Build

```powershell
cargo build --release
# binary: target\release\rssi-monitor.exe
```

Requires Rust on Windows (MSVC toolchain) and a Wi-Fi adapter.

## Usage

Run `rssi-monitor.exe` directly, or pass options:

```
--interval <MS>     Polling interval in ms (200..60000, default: 1000)
--hud               Show the HUD widget at startup (default)
--no-hud            Start with the HUD hidden
--click-through     HUD ignores mouse input (default)
--no-click-through  HUD accepts mouse input
--pos <CORNER>      bottom-right (default), bottom-left, top-right, top-left
--console           Keep the console window visible
-h, --help          Print help
-V, --version       Print version
```

- **Left-click** the tray icon to toggle the HUD.
- **Right-click** for the menu: Show HUD, Click-through HUD, Start with Windows, HUD position, Refresh interval, Refresh now, Copy details, Exit.

The tray tooltip displays RSSI in dBm, Windows signal quality percentage, SSID, band, and channel. The icon changes color and bar count with signal strength.

## Install / uninstall (PowerShell)

```powershell
# Install to %LOCALAPPDATA%\RssiMonitor, enable launch at login, and start it
powershell -ExecutionPolicy Bypass -File .\install.ps1

# Stop it, remove the launch-at-login entry, and delete the installed files
powershell -ExecutionPolicy Bypass -File .\uninstall.ps1
```

Both scripts take no arguments. `install.ps1` always runs `cargo build --release`, installs to `C:\Program Files\rssi-monitor\rssi-monitor.exe`, registers that path for launch at login, and starts it. `uninstall.ps1` stops the app, removes the launch-at-login entry, and deletes `C:\Program Files\rssi-monitor`. Both auto-elevate to Administrator (UAC prompt) because Program Files is protected.

You can also enable launch at login at any time from the tray menu (**Start with Windows**), which writes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\RssiMonitor`.

## How it works

- `src/wifi.rs` — `WlanOpenHandle`, `WlanEnumInterfaces`, `WlanQueryInterface` (current connection), and `WlanGetNetworkBssList` matched by BSSID for raw `lRssi` dBm and channel center frequency; falls back to quality-based dBm estimation if the BSS list is unavailable.
- `src/tray.rs` — `Shell_NotifyIconW` with six cached 32-bit alpha HICONs generated in memory; tray callbacks are marshalled to the main thread through an mpsc channel.
- `src/hud.rs` — compact layered, topmost, tool-window HUD positioned in the work-area corner using `UpdateLayeredWindow` with a 32bpp BGRA DIB: header, one readout row (RSSI left, quality % right), and the rolling 60-second RSSI history graph auto-scaled to current RSSI ±10 dB.
- `src/draw.rs` — software canvas with analytic antialiased rounded rectangles/lines, GDI grayscale text masks, and in-memory `RT_ICON` DIB → `CreateIconFromResourceEx`.
- `src/main.rs` — CLI parsing, single-instance mutex, timer-driven sampling, context menu, registry startup toggle, and clipboard helper.

Note: Windows 11 may initially place new tray icons under the **^** (Show hidden icons) overflow, where they can be pinned to the taskbar.
