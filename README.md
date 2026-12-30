# Net Quality (`rssi-monitor`)

A lightweight, long-running Windows 11 system-tray monitor for network performance. It continuously probes the **local gateway** and a **configurable WAN / remote target**, correlates those probes with **Wi-Fi link quality**, computes a **net quality score over a rolling 5-minute window**, keeps **24 hours of telemetry** in SQLite, and serves a self-contained HTML report from a **loopback-only** HTTP server.

The tray icon changes color with the live health state. Left-click opens the report; right-click gives the menu.

> The implementation uses a deliberately synchronous runtime: one OS thread per blocking responsibility, bounded channels, and Win32 events for probe timing. Extended soak testing, optional external AP providers, and release signing are not yet implemented; see [Limitations](#limitations).

## Build and run

Requires Rust on Windows (MSVC toolchain) and Windows 11.

```powershell
cargo build --release
# binary: target\release\rssi-monitor.exe
cargo run --release -- --help
```

Run the binary normally to get the tray icon. No administrator rights are needed for telemetry, ICMP, SQLite, the tray, or the HTTP listener.

To install to `C:\Program Files\rssi-monitor`, enable launch at login, and start it (elevates only for the Program Files copy):

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
powershell -ExecutionPolicy Bypass -File .\uninstall.ps1   # stops it, removes Run entry and binaries; keeps telemetry state
```

### CLI

```text
rssi-monitor.exe [--config PATH] [--state-dir PATH] [--sample-interval MS] [--console] [--open-report]
rssi-monitor.exe --diagnose [--seconds N] [--json]
rssi-monitor.exe --report-once --out FILE
rssi-monitor.exe --run-seconds N --console          # headless smoke run
```

| Option | Meaning |
|---|---|
| `--sample-interval MS` | `1000` (default), `500`, `250` (fast), or `100` (expert; ~4× the disk load of 250 ms). The old `--interval` is accepted as a deprecated alias. |
| `--diagnose [--seconds N] [--json]` | No tray and no DB writes. Prints the resolved route, Wi-Fi capabilities/provenance, and a short gateway/WAN probe test. |
| `--report-once --out FILE` | Builds an offline report from the existing database and exits. |
| `--run-seconds N --console` | Headless end-to-end smoke run: collects for N seconds, regenerates the report, shuts down cleanly. Prints the DB, report path, and loopback URL. |
| `--open-report` | Opens the report after startup. (If another instance already owns the tray, the second process exits; signalling a running instance is not implemented yet.) |

### Tray menu

- **Open Report** (also left-click): opens the live loopback report in the default browser.
- **Regenerate Now**: rebuilds the report immediately.
- **Clear History…**: asks for confirmation, then deletes all stored telemetry, samples, rollups, events and route epochs from the database, starts a fresh session, resets the live chart window, and regenerates the report. The report/HTTP server stays up and an open report reloads automatically.
- **Pause / Resume monitoring**: stops/starts probes and link polling; paused time is left as a gap, not scored as zero.
- **Export Dump…**: creates `%USERPROFILE%\Documents\NetQuality\netquality-dump-<UTC-timestamp>\` containing `report.html` (the self-contained report), `netquality.sqlite` (consistent SQLite backup), and `README.md` (schema/units guide for LLM or manual analysis). Shows the folder path.
- **View Dumps…**: opens `Documents\NetQuality\dumps.html`, listing all exported dump folders with links to each report, README, and SQLite file (open reports in separate tabs to compare days).
- **Start with Windows**: toggles `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\RssiMonitorNetQuality`.
- **Quit**: stops probes, flushes SQLite, checkpoints the WAL, stops the HTTP listener, and removes the tray icon.

## State and configuration

Everything lives under `%LOCALAPPDATA%\RssiMonitor\` by default:

| Path | Purpose |
|---|---|
| `config.toml` | Auto-created with defaults on first run; edit and restart. |
| `netquality.db` (+ `-wal`, `-shm`) | Rolling 24 h raw telemetry, 10-second rollups (the last hour is rebuilt at 1-second resolution from raw samples), route epochs, events, sessions. |
| `latest.html` | Latest self-contained report, written atomically. |
| `logs/` | Reserved for sparse logs (the current build writes diagnostics to stderr; no per-probe logging). |

Default configuration:

```toml
[monitor]
sample_interval_ms = 1000      # 1000 | 500 | 250 | 100
wifi_poll_ms = 2000            # clamped 1000..30000
identity_poll_ms = 60000       # clamped 10000..3600000; SSID/BSSID refresh
report_refresh_ms = 300000     # clamped 30000..86400000 (default 5 min)
live_window_ms = 300000        # clamped 60000..3600000
retention_hours = 24           # clamped 1..72

[target.wan]
host = "1.1.1.1"               # IP literal preferred; hostname resolves off the probe path (IPv4 only in this build)
label = "WAN / remote target"
expected_rtt_ms = 25           # tune to a good baseline for your region / target
initial_verify_probes = 5

[server]
bind_ipv6 = false              # reserved; the current build binds IPv4 loopback only

[external]                     # reserved for optional AP/controller adapters
unifi_enabled = false
openwrt_enabled = false
```

**State directory and DB** are local and per-user. The app previously stored nothing with this name; a fresh database is created on first run.

## What is measured

| Metric | Source / cadence | Provenance |
|---|---|---|
| Gateway & WAN RTT, loss, jitter | Unprivileged `IcmpSendEcho2` on dedicated probe threads; default 1 s, configurable to 250/100 ms. Gateway filters and unverified WAN targets are detected and excluded rather than scored as fake loss. | Native network observation (ICMP echo as a general latency proxy) |
| p50 / p95 / p99 / p99.9, RFC 3550 jitter, tail jitter p95 | Computed from probe samples; live window is exact, 24 h summary is exact from raw rows, the 10-second timeline uses mergeable 192-bin log histograms, and the most recent hour is rebuilt at 1-second resolution from raw probes/link samples | Derived |
| RSSI dBm, signal quality, Tx/Rx PHY rate, band, channel, width, PHY type | `wlanapi.dll`: tries the newer location-free `wlan_intf_opcode_realtime_connection_quality` (opcode 19, parsed with explicit bounds), falls back to `wlan_intf_opcode_rssi` and cached `current_connection`; identity/rates refresh at most every 60 s with backoff on `ERROR_ACCESS_DENIED` | Native (RSSI derived from quality only as a last resort) |
| SSID, BSSID | Location-gated `current_connection`; shown when Windows permits it. | Native / unavailable |
| TX retry fraction | Ratio-of-sums of per-poll PHY counter deltas (`WLAN_STATISTICS` → `WLAN_PHY_FRAME_STATISTICS[]`); counter resets emit no data. | Derived (proxy) |
| Noise floor / SNR | Not exposed by the public Windows WLAN API. | Native-unavailable; optional external provider later |
| Channel utilization / airtime busy | No public Windows API. | Native-unavailable; optional external provider later |

Provenance badges in the report make the Native / Derived / Unavailable / External distinction explicit. No external AP provider is built in yet, so SNR and channel-utilization fields remain `Unavailable` in this build.

### Wi-Fi caveats visible in the UI

- A gateway that drops ICMP is reported as **ICMP-filtered** and excluded from the score while the WAN target replies. On networks where the gateway does not answer pings, the report still scores WAN latency/loss and the Wi-Fi link.
- If the WAN target never answers at startup, it is marked **unverified** and excluded with a notice. Once verified, later silence counts as real loss.
- Windows 11 may require precise-location consent for SSID/BSSID; the realtime quality/RSSI path is tried first and identity refresh backs off rather than prompting repeatedly.
- VPN/tunnel egress is excluded from Wi-Fi link credit unless the underlay is proven. Interface switches start a new route epoch and a fresh score window.
- IPv4 is the supported probe path in this build; an IPv6-only route is reported as unavailable rather than guessed.

## Score in one paragraph

Five-minute trailing window of active monitoring; score 0–100 (higher is better). Weights: WAN p99 25, gateway p99 10, WAN tail jitter 15, gateway tail jitter 5, WAN loss 10, gateway loss 5, burst outage 10, Wi-Fi signal 10, retry 5, channel busy 5. Good/bad ramps and hard caps are described in the report's methodology section. Missing NIC features (SNR, retries, channel busy) or a non-Wi-Fi egress renormalize away; measured outages do not. Hard caps: loss ≥ 5% or an outage ≥ 2 s caps at 49; loss ≥ 2% or an outage ≥ 1 s caps at 69; offline at window end forces 0; extended Wi-Fi disconnects cap at 49. Tail metrics and longest bursts are used so good averages cannot hide micro-stutters.

Grades: 85+ Excellent (green), 70–84 Good (lime), 55–69 Fair (amber), 40–54 Poor (orange), below 40 or offline Critical (red), no data/paused slate.

## Report and loopback server

- A periodic worker (default every 5 minutes, plus on-demand and a 12-second follow-up after startup) builds the report from a read-only SQLite connection, writes `latest.html` via temp-file + fsync + rename, then swaps the in-memory artifact served by HTTP.
- HTTP uses `tiny_http`, bound explicitly to `127.0.0.1` on an OS-assigned ephemeral port with a per-process 128-bit token in the URL path:
  `http://127.0.0.1:<port>/r/<token>/`.
- Only `GET`/`HEAD`; the `Host` header must equal the loopback authority; wrong host/token/path returns 404. No CORS, no directory serving. Security headers include `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY`, COOP/CORP, ETag, and a hash-based Content-Security-Policy. The CSP allows inline uPlot/report JS only by exact SHA-256 hash; no `unsafe-inline` or `unsafe-eval` in `script-src`.
- `Cache-Control: no-store` means reloads get the newest report. An open hosted page polls `api/version` every 60 seconds and reloads itself when the generation changes. Offline `file://` snapshots skip the polling.
- The report is one self-contained HTML file: inline CSS, vendored uPlot 1.6.32 (MIT, under `assets/report/vendor/uplot/`), inline report JS, and embedded telemetry JSON. No network requests are made while viewing it.

### Report contents

Summary cards (current score, 24 h median/worst, exact WAN/gateway percentiles, loss, active coverage), provenance badges, synchronized uPlot timelines (score, RTT percentiles, jitter, loss, outage, Wi-Fi signal, retry/busy, PHY rate), ranked bad-window cards with a sparkline and "Zoom timeline" (plus correlated peak RTT/loss/outage/RSSI/retry stats), link/environment details, and a methodology/component breakdown. On the timelines, roll the mouse wheel down over any chart to zoom out from the default latest-5-minute view all the way to 24 hours, roll up to zoom back in (1-second buckets for the latest hour, 10-second buckets older), drag to select a time range, or double-click to reset to the latest 5 minutes; all charts stay synchronized. All displayed times use local time with a 24-hour clock (`HH:mm`, or `HH:mm:ss` on zoomed-in axes).

## Architecture

```text
crates/
├─ core/   netquality-core — pure scoring, thresholds, histograms, rollups, config (no Windows, DB, or runtime)
└─ app/    rssi-monitor (binary)
   ├─ win/{route,icmp,wifi}.rs   Win32 route, asynchronous ICMPv4 worker, WLAN sampler
   ├─ telemetry.rs               probe supervisor + Wi-Fi poller threads
   ├─ aggregator.rs              live 5-min windows, 1-min accumulators, rollups, batches
   ├─ store.rs                   SQLite WAL writer thread, retention, read-only report queries
   ├─ report.rs                  report model/build, atomic file, periodic worker
   ├─ http.rs                    loopback tiny_http server and request policy
   ├─ tray.rs / draw.rs          Win32 tray icon, menu, GDI icon rendering
   └─ main.rs                    CLI, lifecycle, single instance, shutdown, diagnose
assets/report/                  HTML shell, CSS, JS, vendored uPlot + LICENSE
```

No Tokio, no async runtime: probes block on Win32 events and a high-resolution waitable timer; the aggregator, SQLite writer, report worker, HTTP listener, and Win32 message loop each own an OS thread. Probe workers are restarted on route/pause changes; a bounded queue drop is a gap, never packet loss.

## Tests and verification so far

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p rssi-monitor -- --diagnose --seconds 5 --json
```

Automated coverage currently includes 27 tests (16 core tests for score vectors, caps, renormalization, histogram accuracy/merge, burst merging and metrics; 11 app tests for SQLite schema/rollup round-trip, migration, pruning, dump export, timeline building, JSON script escaping, CSP shell rendering and base64 vectors) and clippy at `-D warnings`. Manual checks performed on this machine: gateway ICMP filtering, realtime WLAN quality + location-gated identity fallback, debug and release headless end-to-end runs (SQLite WAL, rollups, report, loopback HTTP), offline `--report-once`, tray-mode startup/listener check, report rendering in Chromium with zero console errors, token/host/root 404 hardening, and 127.0.0.1-only listening. A full interactive tray session (menu clicks, Export Dump/View Dumps, Pause/Resume, Quit) still needs a hands-on pass.

## Limitations

- **Power events and long runs:** explicit suspend/resume coalescing and long-duration (48 h+) soak verification are not finished. Clock handling follows UTC/monotonic rules at rollup boundaries, but power-event gaps rely on the probe stream stopping. Worker supervision is basic.
- **External providers:** UniFi / OpenWrt external adapters (SNR, noise, channel busy, AP-side retry data) are not included. The `Unavailable`/`External` provenance structure is in place for them. IPv4 probe targets only; an optional `[::1]` listener and a native Save As dialog are not implemented yet.
- **Release tooling:** `install.ps1` / `uninstall.ps1` have been updated for the new Run value and workspace build, and a release binary builds cleanly, but there is no code signing, automated CI, or formal license audit yet.
- The old RSSI HUD was retired in favor of the tray + report; there is no on-screen overlay or application hooking.
- Retry percentages are driver counter proxies; RSSI calibration varies by NIC vendor. ICMP echo is a general reachability and latency probe, not a measurement of a specific application's traffic.

## License notes

uPlot is vendored under `assets/report/vendor/uplot/` with its MIT `LICENSE`. Rust dependencies are declared in the workspace Cargo manifests; run `cargo deny`/license review before distribution.
