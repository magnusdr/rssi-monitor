#![allow(clippy::too_many_arguments)]

mod aggregator;
mod browser;
mod draw;
mod dump;
mod http;
mod report;
mod state;
mod store;
mod telemetry;
mod tray;
mod util;
mod win;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Console::GetConsoleWindow;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use netquality_core::config::Config;
use netquality_core::model::{ConnectivityState, LinkSample, Outcome, ProbeSample, TargetRole};
use netquality_core::score::{exact_target_metrics, Grade};

use crate::aggregator::{spawn_aggregator, AggregatorHandles};
use crate::http::{start_http, HttpHandle};
use crate::report::{spawn_report_worker, Artifact, ReportHandle, ReportRequest};
use crate::state::{LiveSnapshot, ReportShared};
use crate::store::StoreMsg;
use crate::telemetry::{spawn_telemetry, TelemetryEvent, TelemetryHandles};
use crate::tray::{Tray, TrayCommand, TrayEvent, TrayView, WM_TRAY_EVENT};
use crate::util::utc_now_ms;
use crate::win::icmp::probe_once_ipv4;
use crate::win::route::{resolve_route, resolve_wan_ip, RouteInfo};
use crate::win::wifi::WifiMonitor;

const TIMER_ID: usize = 1;
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "RssiMonitorNetQuality";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default, Debug)]
struct Cli {
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    sample_interval_ms: Option<u32>,
    keep_console: bool,
    diagnose: bool,
    seconds: Option<u64>,
    json: bool,
    report_once: bool,
    out: Option<PathBuf>,
    open_report: bool,
    run_seconds: Option<u64>,
}

fn print_help() {
    println!(
        "rssi-monitor (Net Quality) {APP_VERSION} - 24-hour Wi-Fi and network quality monitor\n\
         \n\
         Usage:\n\
           rssi-monitor.exe [OPTIONS]\n\
           rssi-monitor.exe --diagnose [--seconds N] [--json]\n\
           rssi-monitor.exe --report-once --out FILE\n\
         \n\
         Options:\n\
           --config PATH            Config file (default: %LOCALAPPDATA%\\RssiMonitor\\config.toml)\n\
           --state-dir PATH         State directory (DB, report, logs)\n\
           --sample-interval MS     1000 | 500 | 250 | 100\n\
           --interval MS            Deprecated alias for --sample-interval\n\
           --console                Keep the console window visible\n\
           --open-report            Open the report after startup\n\
           --run-seconds N          Headless smoke run: collect N seconds, regenerate, exit\n\
           --diagnose               Print route, Wi-Fi capabilities and a short probe test\n\
           --seconds N              Duration for --diagnose (default 3)\n\
           --json                   JSON output for --diagnose\n\
           --report-once --out FILE Build a report from the existing DB and exit\n\
           -h, --help               Print help\n\
           -V, --version            Print version\n\
         \n\
         The tray menu contains Open Report, Regenerate Now, Pause/Resume, Export Dump, View Dumps, Start with Windows and Quit."
    );
}

fn parse_args() -> Result<Option<Cli>, String> {
    let mut cli = Cli::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0usize;
    let next = |i: &mut usize, name: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{name} requires a value"))
    };
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("rssi-monitor {APP_VERSION}");
                return Ok(None);
            }
            "--config" => cli.config = Some(PathBuf::from(next(&mut i, "--config")?)),
            "--state-dir" => cli.state_dir = Some(PathBuf::from(next(&mut i, "--state-dir")?)),
            "--sample-interval" => {
                let v = next(&mut i, "--sample-interval")?;
                cli.sample_interval_ms = Some(
                    v.parse::<u32>()
                        .map_err(|_| format!("invalid interval: {v}"))?,
                );
            }
            "--interval" => {
                let v = next(&mut i, "--interval")?;
                eprintln!("warning: --interval is deprecated; use --sample-interval");
                cli.sample_interval_ms = Some(
                    v.parse::<u32>()
                        .map_err(|_| format!("invalid interval: {v}"))?,
                );
            }
            "--console" => cli.keep_console = true,
            "--diagnose" => cli.diagnose = true,
            "--seconds" => {
                let v = next(&mut i, "--seconds")?;
                cli.seconds = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("invalid seconds: {v}"))?,
                );
            }
            "--json" => cli.json = true,
            "--report-once" => cli.report_once = true,
            "--out" => cli.out = Some(PathBuf::from(next(&mut i, "--out")?)),
            "--open-report" => cli.open_report = true,
            "--run-seconds" => {
                let v = next(&mut i, "--run-seconds")?;
                cli.run_seconds = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("invalid run seconds: {v}"))?,
                );
            }
            other => return Err(format!("unknown argument: {other} (try --help)")),
        }
        i += 1;
    }
    Ok(Some(cli))
}

fn default_state_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("RssiMonitor");
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile)
            .join("AppData")
            .join("Local")
            .join("RssiMonitor");
    }
    PathBuf::from("rssi-monitor-state")
}

fn documents_export_dir(state_dir: &Path) -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join("Documents").join("NetQuality");
    }
    state_dir.join("exports")
}

fn acquire_single_instance() -> Result<bool, String> {
    let name = draw::wide("Local\\RssiMonitorNetQualitySingleInstance");
    let handle = unsafe { CreateMutexW(None, false, PCWSTR::from_raw(name.as_ptr())) }
        .map_err(|e| format!("CreateMutexW failed: {e}"))?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(false);
    }
    // Intentionally leaked: the mutex lives for the process lifetime.
    let _ = handle;
    Ok(true)
}

fn show_message(text: &str) {
    let t = draw::wide(text);
    let cap = draw::wide("Net Quality");
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR::from_raw(t.as_ptr()),
            PCWSTR::from_raw(cap.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn confirm_clear_history() -> bool {
    let t = draw::wide(
        "Clear all monitoring history?\n\nThis permanently deletes the stored probes, Wi-Fi samples, rollups, events and route epochs, then starts a new session. The report will be regenerated.",
    );
    let cap = draw::wide("Net Quality");
    let result = unsafe {
        MessageBoxW(
            None,
            PCWSTR::from_raw(t.as_ptr()),
            PCWSTR::from_raw(cap.as_ptr()),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        )
    };
    result.0 == IDYES.0
}

fn startup_enabled() -> bool {
    let key_name = draw::wide(RUN_KEY);
    let value_name = draw::wide(RUN_VALUE);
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
    let key_name = draw::wide(RUN_KEY);
    let value_name = draw::wide(RUN_VALUE);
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
        let cmd = draw::wide(&format!("\"{}\"", exe.display()));
        let bytes = unsafe { std::slice::from_raw_parts(cmd.as_ptr().cast::<u8>(), cmd.len() * 2) };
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

struct RuntimeHandles {
    tele_stop: Arc<AtomicBool>,
    agg_stop: Arc<AtomicBool>,
    telemetry: Option<TelemetryHandles>,
    aggregator: Option<AggregatorHandles>,
}

impl RuntimeHandles {
    fn start(
        cfg: &Config,
        session_id: i64,
        store_tx: &mpsc::SyncSender<StoreMsg>,
        live: &Arc<Mutex<Arc<LiveSnapshot>>>,
        report_shared: &Arc<Mutex<ReportShared>>,
        paused: &Arc<AtomicBool>,
        shared_route: &Arc<Mutex<Option<RouteInfo>>>,
    ) -> Self {
        let (tele_tx, tele_rx) = mpsc::sync_channel::<TelemetryEvent>(8192);
        let tele_stop = Arc::new(AtomicBool::new(false));
        let agg_stop = Arc::new(AtomicBool::new(false));
        let aggregator = spawn_aggregator(
            cfg.clone(),
            tele_rx,
            store_tx.clone(),
            live.clone(),
            report_shared.clone(),
            agg_stop.clone(),
        );
        let telemetry = spawn_telemetry(
            cfg.clone(),
            session_id,
            tele_tx,
            paused.clone(),
            tele_stop.clone(),
            shared_route.clone(),
        );
        Self {
            tele_stop,
            agg_stop,
            telemetry: Some(telemetry),
            aggregator: Some(aggregator),
        }
    }

    fn stop(&mut self) {
        // Stop collectors first while the aggregator is still draining.
        self.tele_stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.telemetry.take() {
            let _ = t.supervisor.join();
            let _ = t.wifi.join();
        }
        self.agg_stop.store(true, Ordering::SeqCst);
        if let Some(a) = self.aggregator.take() {
            let _ = a.thread.join();
        }
    }
}

struct Services {
    runtime: RuntimeHandles,
    web_stop: Arc<AtomicBool>,
    report: Option<ReportHandle>,
    http: Option<HttpHandle>,
    store_tx: mpsc::SyncSender<StoreMsg>,
    store_join: Option<JoinHandle<()>>,
    session_id: i64,
}

impl Services {
    /// Stop collectors, wipe all history through the writer thread, then restart
    /// telemetry on a fresh session. Report worker and HTTP server stay up.
    fn clear_history(
        &mut self,
        cfg: &Config,
        live: &Arc<Mutex<Arc<LiveSnapshot>>>,
        report_shared: &Arc<Mutex<ReportShared>>,
        paused: &Arc<AtomicBool>,
        shared_route: &Arc<Mutex<Option<RouteInfo>>>,
    ) -> Result<(), String> {
        self.runtime.stop();
        let is_paused = paused.load(Ordering::Relaxed);
        if let Ok(mut guard) = live.lock() {
            *guard = Arc::new(LiveSnapshot {
                state: if is_paused {
                    ConnectivityState::Paused
                } else {
                    ConnectivityState::Warming
                },
                paused: is_paused,
                ..Default::default()
            });
        }
        let (ack_tx, ack_rx) = mpsc::channel();
        let reply = self
            .store_tx
            .send(StoreMsg::Clear {
                app_version: APP_VERSION.to_string(),
                config_hash: cfg.config_hash(),
                reply: ack_tx,
            })
            .map_err(|e| format!("store writer unavailable: {e}"));
        let new_session = match reply {
            Ok(()) => match ack_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(Ok(id)) => Ok(id),
                Ok(Err(e)) => Err(format!("database clear failed: {e}")),
                Err(_) => Err("database clear timed out".into()),
            },
            Err(e) => Err(e),
        };
        match new_session {
            Ok(id) => {
                self.session_id = id;
                self.runtime = RuntimeHandles::start(
                    cfg,
                    id,
                    &self.store_tx,
                    live,
                    report_shared,
                    paused,
                    shared_route,
                );
                if let Some(r) = &self.report {
                    let _ = r.tx.send(ReportRequest::Regenerate);
                }
                Ok(())
            }
            Err(e) => {
                // The old session is still valid after a rolled-back clear; resume collecting.
                self.runtime = RuntimeHandles::start(
                    cfg,
                    self.session_id,
                    &self.store_tx,
                    live,
                    report_shared,
                    paused,
                    shared_route,
                );
                Err(e)
            }
        }
    }

    fn shutdown(mut self) {
        self.runtime.stop();
        self.web_stop.store(true, Ordering::SeqCst);
        if let Some(r) = self.report.take() {
            let _ = r.tx.send(ReportRequest::Shutdown);
            let _ = r.join.join();
        }
        if let Some(h) = self.http.take() {
            let _ = h.thread.join();
        }
        let _ = self.store_tx.send(StoreMsg::Shutdown);
        if let Some(j) = self.store_join.take() {
            let _ = j.join();
        }
    }
}

fn score_grade(
    score: Option<&netquality_core::score::ScoreResult>,
    state: ConnectivityState,
) -> Grade {
    if let Some(s) = score {
        if s.score.is_some() {
            return s.grade;
        }
    }
    if state == ConnectivityState::Offline {
        Grade::Critical
    } else {
        Grade::Unknown
    }
}

fn fmt_ms(us: Option<u32>) -> String {
    match us {
        Some(v) => format!("{:.1} ms", v as f64 / 1000.0),
        None => "--".into(),
    }
}

fn truncate_utf16(s: &str, max_units: usize) -> String {
    let v: Vec<u16> = s.encode_utf16().take(max_units).collect();
    String::from_utf16_lossy(&v)
}

fn tray_view(snap: &LiveSnapshot, paused: bool) -> TrayView {
    let state = if paused {
        ConnectivityState::Paused
    } else {
        snap.state
    };
    let grade = if paused {
        Grade::Unknown
    } else {
        score_grade(snap.score.as_ref(), state)
    };
    let icon =
        if paused || state == ConnectivityState::Paused || state == ConnectivityState::Warming {
            5
        } else if state == ConnectivityState::Offline {
            4
        } else {
            match grade {
                Grade::Excellent => 0,
                Grade::Good => 1,
                Grade::Fair => 2,
                Grade::Poor => 3,
                Grade::Critical => 4,
                Grade::Unknown => 5,
            }
        };
    let line1 = if paused {
        "Net Quality - Paused".to_string()
    } else if state == ConnectivityState::Offline {
        "Net Quality - Offline".to_string()
    } else if let Some(score) = snap.score.as_ref().and_then(|s| s.score) {
        format!("Net Quality - {:.0}/100 ({})", score, grade.label())
    } else {
        "Net Quality - Warming up".to_string()
    };
    let line2 = format!(
        "GW p99 {} | WAN p99 {}",
        fmt_ms(snap.gateway_p99_us),
        fmt_ms(snap.wan_p99_us)
    );
    let loss = snap
        .loss_pct
        .map(|v| format!("{v:.2}%"))
        .unwrap_or_else(|| "--".into());
    let rssi = snap
        .rssi_dbm
        .map(|v| format!("{v} dBm"))
        .unwrap_or_else(|| "--".into());
    let line3 = format!("Loss {loss} | Wi-Fi {rssi}");
    TrayView {
        icon,
        tip: truncate_utf16(&format!("{line1}\n{line2}\n{line3}"), 127),
    }
}

fn update_tray(tray: &mut Tray, live: &Arc<Mutex<Arc<LiveSnapshot>>>, paused: bool) {
    let snap = live.lock().map(|g| g.clone()).unwrap_or_default();
    let view = tray_view(&snap, paused);
    tray.update(&view);
}

fn open_report(shared: &Arc<Mutex<ReportShared>>) -> Result<(), String> {
    let url = shared
        .lock()
        .ok()
        .and_then(|g| g.url.clone())
        .ok_or_else(|| "HTTP server is not ready".to_string())?;
    browser::open_url(&url)
}

fn outcome_name(o: Outcome) -> &'static str {
    match o {
        Outcome::Reply => "reply",
        Outcome::Timeout => "timeout",
        Outcome::Unreachable => "unreachable",
        Outcome::NoRoute => "no_route",
        Outcome::LocalError => "local_error",
    }
}

fn link_to_json(s: &LinkSample) -> serde_json::Value {
    serde_json::json!({
        "connected": s.connected,
        "source": s.source.map(|x| x.label()),
        "ssid": s.ssid,
        "bssid": s.bssid,
        "band": s.band,
        "channel": s.channel,
        "width_mhz": s.width_mhz,
        "phy_type": s.phy_type,
        "rssi_dbm": s.rssi_dbm,
        "quality_pct": s.quality_pct,
        "tx_rate_kbps": s.tx_rate_kbps,
        "rx_rate_kbps": s.rx_rate_kbps,
        "retry_delta": s.retry_delta,
        "tx_frames_delta": s.tx_frames_delta,
        "source_mask": s.source_mask,
        "underlay_wifi": s.underlay_wifi,
    })
}

fn metrics_to_json(m: &netquality_core::score::TargetMetrics) -> serde_json::Value {
    serde_json::json!({
        "attempts": m.attempts,
        "replies": m.replies,
        "lost": m.lost,
        "gaps": m.gaps,
        "p50_ms": m.rtt_p50_us.map(|v| v as f64 / 1000.0),
        "p95_ms": m.rtt_p95_us.map(|v| v as f64 / 1000.0),
        "p99_ms": m.rtt_p99_us.map(|v| v as f64 / 1000.0),
        "p999_ms": m.rtt_p999_us.map(|v| v as f64 / 1000.0),
        "tail_jitter_p95_ms": m.tail_jitter_p95_us.map(|v| v as f64 / 1000.0),
        "rfc3550_jitter_ms": m.rfc3550_jitter_us.map(|v| v as f64 / 1000.0),
        "loss_pct": m.loss_fraction.map(|v| v * 100.0),
        "longest_outage_ms": m.longest_outage_ms,
    })
}

fn run_diagnose(cfg: &Config, seconds: u64, json_output: bool) -> Result<(), String> {
    let wan_ip = match resolve_wan_ip(&cfg.target.wan.host) {
        Some(std::net::IpAddr::V4(v4)) => v4,
        Some(std::net::IpAddr::V6(_)) => {
            return Err("diagnose: this build supports IPv4 probe targets only".into())
        }
        None => {
            return Err(format!(
                "could not resolve WAN target '{}'",
                cfg.target.wan.host
            ))
        }
    };
    let route =
        resolve_route(wan_ip).ok_or_else(|| "no IPv4 route to the WAN target".to_string())?;
    let mut wifi = WifiMonitor::open().ok();
    let link = wifi
        .as_mut()
        .map(|w| {
            w.poll(
                utc_now_ms(),
                cfg.monitor.wifi_poll_ms,
                cfg.monitor.identity_poll_ms,
                route.underlay_wifi,
            )
        })
        .unwrap_or_else(|| LinkSample::disconnected(route.underlay_wifi));

    if !json_output {
        println!(
            "Route: wan={} gateway={:?} local={:?} if={} type={} wifi={} vpn={} underlay_wifi={}",
            route.wan_ip,
            route.gateway_ip,
            route.local_ip,
            route.if_alias,
            route.if_type,
            route.is_wifi,
            route.is_vpn,
            route.underlay_wifi
        );
        println!(
            "Wi-Fi: connected={} source={:?} ssid={:?} rssi={:?} quality={:?} band={:?} ch={:?} width={:?} phy={:?} tx={:?}kbps rx={:?}kbps underlay={}",
            link.connected, link.source, link.ssid, link.rssi_dbm, link.quality_pct, link.band,
            link.channel, link.width_mhz, link.phy_type, link.tx_rate_kbps, link.rx_rate_kbps, link.underlay_wifi
        );
        println!(
            "Probing for {seconds}s every {} ms ...",
            cfg.monitor.sample_interval_ms
        );
    }

    let interval = Duration::from_millis(cfg.monitor.sample_interval_ms.max(100) as u64);
    let timeout = cfg.monitor.probe_timeout_ms();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut all: Vec<ProbeSample> = Vec::new();
    let mut seq = 0u64;
    while Instant::now() < deadline {
        let round_start = Instant::now();
        if let Some(gw) = route.gateway_ip {
            let s = probe_once_ipv4(TargetRole::Gateway, 1, seq, gw, timeout);
            if !json_output {
                println!(
                    "  {} gw  {} {}",
                    s.ts_utc_ms,
                    outcome_name(s.outcome),
                    s.rtt_us
                        .map(|v| format!("{:.2} ms", v as f64 / 1000.0))
                        .unwrap_or_default()
                );
            }
            all.push(s);
        }
        let s = probe_once_ipv4(TargetRole::Wan, 2, seq, wan_ip, timeout);
        if !json_output {
            println!(
                "  {} wan {} {}",
                s.ts_utc_ms,
                outcome_name(s.outcome),
                s.rtt_us
                    .map(|v| format!("{:.2} ms", v as f64 / 1000.0))
                    .unwrap_or_default()
            );
        }
        all.push(s);
        seq += 1;
        let elapsed = round_start.elapsed();
        if elapsed < interval {
            std::thread::sleep(interval - elapsed);
        }
    }
    let gw_samples: Vec<ProbeSample> = all
        .iter()
        .filter(|s| s.target == TargetRole::Gateway)
        .cloned()
        .collect();
    let wan_samples: Vec<ProbeSample> = all
        .iter()
        .filter(|s| s.target == TargetRole::Wan)
        .cloned()
        .collect();
    let gw_m = exact_target_metrics(&gw_samples, cfg.monitor.sample_interval_ms);
    let wan_m = exact_target_metrics(&wan_samples, cfg.monitor.sample_interval_ms);
    if json_output {
        let out = serde_json::json!({
            "route": {
                "wan_ip": route.wan_ip.to_string(),
                "gateway_ip": route.gateway_ip.map(|v| v.to_string()),
                "local_ip": route.local_ip.map(|v| v.to_string()),
                "if_alias": route.if_alias,
                "if_type": route.if_type,
                "is_wifi": route.is_wifi,
                "is_vpn": route.is_vpn,
                "underlay_wifi": route.underlay_wifi,
            },
            "wifi": link_to_json(&link),
            "samples": all.iter().map(|s| serde_json::json!({
                "target": s.target.key(),
                "seq": s.seq,
                "ts_utc_ms": s.ts_utc_ms,
                "outcome": outcome_name(s.outcome),
                "rtt_us": s.rtt_us,
            })).collect::<Vec<_>>(),
            "summary": {"gateway": metrics_to_json(&gw_m), "wan": metrics_to_json(&wan_m)},
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        for (name, m) in [("gateway", &gw_m), ("wan", &wan_m)] {
            println!(
                "{name}: replies={}/{} lost={} gaps={} p50={:?} p95={:?} p99={:?} p99.9={:?} tail={:?} loss={:?}% longest_outage={:.0} ms",
                m.replies, m.attempts, m.lost, m.gaps, m.rtt_p50_us, m.rtt_p95_us, m.rtt_p99_us, m.rtt_p999_us,
                m.tail_jitter_p95_us, m.loss_fraction.map(|v| v * 100.0), m.longest_outage_ms
            );
        }
    }
    Ok(())
}

fn main() {
    match run() {
        Ok(()) => {}
        Err(e) => {
            eprintln!("rssi-monitor: {e}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<(), String> {
    let cli = match parse_args()? {
        Some(c) => c,
        None => return Ok(()),
    };
    let state_dir = cli.state_dir.clone().unwrap_or_else(default_state_dir);
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| state_dir.join("config.toml"));
    std::fs::create_dir_all(&state_dir)
        .map_err(|e| format!("create state dir {}: {e}", state_dir.display()))?;
    let (mut cfg, created_config) = Config::load_or_default(&config_path)?;
    if created_config {
        eprintln!(
            "netquality: wrote default config to {}",
            config_path.display()
        );
    }
    if let Some(ms) = cli.sample_interval_ms {
        cfg.monitor.sample_interval_ms = ms;
        cfg.validate()?;
    }
    if cli.diagnose {
        return run_diagnose(&cfg, cli.seconds.unwrap_or(3).max(1), cli.json);
    }
    let db_path = state_dir.join("netquality.db");
    if cli.report_once {
        let out = cli
            .out
            .clone()
            .ok_or_else(|| "--report-once requires --out FILE".to_string())?;
        report::build_offline_report(&db_path, &out, &cfg)
            .map_err(|e| format!("report-once failed: {e:#}"))?;
        println!("{}", out.display());
        return Ok(());
    }

    // Normal monitoring mode. Only one instance can own the tray, DB and HTTP listener.
    let first = acquire_single_instance()?;
    if !first {
        if cli.open_report {
            eprintln!("rssi-monitor: another instance is already running; open the report from its tray icon");
        }
        return Ok(());
    }

    let headless = cli.run_seconds.is_some();
    if !headless && !cli.keep_console {
        unsafe {
            let con = GetConsoleWindow();
            if !con.is_invalid() {
                let _ = ShowWindow(con, SW_HIDE);
            }
        }
    }
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    let (conn, session_id, recovered) =
        store::init_database(&db_path, APP_VERSION, &cfg.config_hash())
            .map_err(|e| format!("database initialization failed: {e:#}"))?;
    if recovered {
        eprintln!("netquality: existing database was unreadable and has been moved aside; starting a fresh DB");
    }
    let (store_tx, store_join) = store::spawn_writer(conn, session_id, cfg.monitor.retention_hours);

    let live: Arc<Mutex<Arc<LiveSnapshot>>> =
        Arc::new(Mutex::new(Arc::new(LiveSnapshot::default())));
    let report_shared: Arc<Mutex<ReportShared>> = Arc::new(Mutex::new(ReportShared::default()));
    let artifact: Arc<Mutex<Option<Arc<Artifact>>>> = Arc::new(Mutex::new(None));
    let paused = Arc::new(AtomicBool::new(false));
    let web_stop = Arc::new(AtomicBool::new(false));
    let shared_route: Arc<Mutex<Option<RouteInfo>>> = Arc::new(Mutex::new(None));

    let http = start_http(artifact.clone(), report_shared.clone(), web_stop.clone());
    if let Some(err) = &http.error {
        eprintln!("netquality: {err}");
    }
    let http_url = http.url.clone();
    let report_handle = spawn_report_worker(
        db_path.clone(),
        state_dir.clone(),
        cfg.clone(),
        live.clone(),
        artifact.clone(),
        report_shared.clone(),
        web_stop.clone(),
    );
    let report_tx = report_handle.tx.clone();
    let runtime = RuntimeHandles::start(
        &cfg,
        session_id,
        &store_tx,
        &live,
        &report_shared,
        &paused,
        &shared_route,
    );
    let mut services = Services {
        runtime,
        web_stop,
        report: Some(report_handle),
        http: Some(http),
        store_tx,
        store_join: Some(store_join),
        session_id,
    };

    if let Some(secs) = cli.run_seconds {
        println!("state_dir={}", state_dir.display());
        println!("db={}", db_path.display());
        println!("report_url={http_url}");
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(200));
        }
        // Give the smoke run a report containing the collected samples before shutdown.
        let _ = report_tx.send(ReportRequest::Regenerate);
        let wait_until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(100));
        }
        services.shutdown();
        println!(
            "headless run complete; latest report at {}",
            state_dir.join("latest.html").display()
        );
        return Ok(());
    }

    let (mut tray_inst, tray_events) =
        Tray::new().map_err(|e| format!("tray initialization failed: {e}"))?;
    unsafe {
        SetTimer(Some(tray_inst.hwnd()), TIMER_ID, 500, None);
    }
    update_tray(&mut tray_inst, &live, paused.load(Ordering::Relaxed));
    if cli.open_report {
        if let Err(e) = open_report(&report_shared) {
            eprintln!("netquality: {e}");
        }
    }

    let mut quit = false;
    let mut msg = MSG::default();
    loop {
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if !status.as_bool() {
            break;
        }
        if msg.message == WM_TIMER && msg.wParam.0 == TIMER_ID {
            update_tray(&mut tray_inst, &live, paused.load(Ordering::Relaxed));
            continue;
        }
        if msg.message == WM_TRAY_EVENT {
            while let Ok(ev) = tray_events.try_recv() {
                match ev {
                    TrayEvent::LeftClick => {
                        if let Err(e) = open_report(&report_shared) {
                            show_message(&format!("Could not open the report:\n{e}"));
                        }
                    }
                    TrayEvent::RightClick => {
                        let is_paused = paused.load(Ordering::Relaxed);
                        if let Some(cmd) = tray_inst.show_menu(is_paused, startup_enabled()) {
                            match cmd {
                                TrayCommand::OpenReport => {
                                    if let Err(e) = open_report(&report_shared) {
                                        show_message(&format!("Could not open the report:\n{e}"));
                                    }
                                }
                                TrayCommand::Regenerate => {
                                    let _ = report_tx.send(ReportRequest::Regenerate);
                                }
                                TrayCommand::ClearHistory => {
                                    if confirm_clear_history() {
                                        match services.clear_history(
                                            &cfg,
                                            &live,
                                            &report_shared,
                                            &paused,
                                            &shared_route,
                                        ) {
                                            Ok(()) => {
                                                update_tray(
                                                    &mut tray_inst,
                                                    &live,
                                                    paused.load(Ordering::Relaxed),
                                                );
                                            }
                                            Err(e) => show_message(&format!(
                                                "Could not clear history:\n{e}"
                                            )),
                                        }
                                    }
                                }
                                TrayCommand::TogglePause => {
                                    paused.store(!is_paused, Ordering::SeqCst);
                                    update_tray(
                                        &mut tray_inst,
                                        &live,
                                        paused.load(Ordering::Relaxed),
                                    );
                                }
                                TrayCommand::ExportDump => {
                                    let art = artifact.lock().ok().and_then(|g| g.clone());
                                    match art {
                                        Some(art) => {
                                            let root = documents_export_dir(&state_dir);
                                            match dump::export_dump(
                                                &root,
                                                &db_path,
                                                &art.html,
                                                APP_VERSION,
                                            ) {
                                                Ok(path) => show_message(&format!(
                                                    "Dump saved to:\n{}\n\nContains report.html, netquality.sqlite and README.md.",
                                                    path.display()
                                                )),
                                                Err(e) => show_message(&format!(
                                                    "Dump export failed:\n{e:#}"
                                                )),
                                            }
                                        }
                                        None => show_message(
                                            "No report has been generated yet. Try again in a few seconds.",
                                        ),
                                    }
                                }
                                TrayCommand::ViewDumps => {
                                    let root = documents_export_dir(&state_dir);
                                    match dump::write_index(&root) {
                                        Ok(path) => {
                                            if let Err(e) = browser::open_url(&path.to_string_lossy()) {
                                                show_message(&format!(
                                                    "Could not open dumps page:\n{e}"
                                                ));
                                            }
                                        }
                                        Err(e) => show_message(&format!(
                                            "Could not build dumps page:\n{e:#}"
                                        )),
                                    }
                                }
                                TrayCommand::ToggleStartup => {
                                    if let Err(e) = set_startup(!startup_enabled()) {
                                        show_message(&format!(
                                            "Could not update startup setting:\n{e}"
                                        ));
                                    }
                                }
                                TrayCommand::Quit => {
                                    quit = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if quit {
                break;
            }
            update_tray(&mut tray_inst, &live, paused.load(Ordering::Relaxed));
            continue;
        }
        if msg.message == WM_QUERYENDSESSION || msg.message == WM_ENDSESSION {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    unsafe {
        let _ = KillTimer(Some(tray_inst.hwnd()), TIMER_ID);
    }
    drop(tray_inst);
    services.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn clear_history_wipes_db_and_restarts_runtime() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nq-clear-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("netquality.db");

        let mut cfg = Config::default();
        cfg.validate().unwrap();
        let (conn, session_id, _) = store::init_database(&db_path, "test", "cfg").unwrap();
        // Seed pre-clear history directly.
        conn.execute(
            "INSERT INTO route_epoch(id, session_id, started_utc_ms, target_role, target_label, target_addr, if_index, if_alias, if_type)
             VALUES (777, ?1, ?2, 1, 'WAN', '1.1.1.1', 1, 'Test adapter', 71)",
            params![session_id, utc_now_ms()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO probe_sample(target_role, route_epoch_id, ts_utc_ms, seq, outcome, rtt_us)
             VALUES (1, 777, ?1, 0, 0, 12000)",
            params![utc_now_ms()],
        )
        .unwrap();

        let (store_tx, store_join) =
            store::spawn_writer(conn, session_id, cfg.monitor.retention_hours);
        let live: Arc<Mutex<Arc<LiveSnapshot>>> =
            Arc::new(Mutex::new(Arc::new(LiveSnapshot::default())));
        let report_shared: Arc<Mutex<ReportShared>> = Arc::new(Mutex::new(ReportShared::default()));
        // Paused so the restarted runtime does not need a real route or network during the test.
        let paused = Arc::new(AtomicBool::new(true));
        let shared_route: Arc<Mutex<Option<RouteInfo>>> = Arc::new(Mutex::new(None));
        let runtime = RuntimeHandles::start(
            &cfg,
            session_id,
            &store_tx,
            &live,
            &report_shared,
            &paused,
            &shared_route,
        );
        let mut services = Services {
            runtime,
            web_stop: Arc::new(AtomicBool::new(false)),
            report: None,
            http: None,
            store_tx,
            store_join: Some(store_join),
            session_id,
        };

        services
            .clear_history(&cfg, &live, &report_shared, &paused, &shared_route)
            .unwrap();
        let snap = live.lock().unwrap().clone();
        assert_eq!(snap.state, ConnectivityState::Paused);
        services.shutdown();

        let conn = Connection::open(&db_path).unwrap();
        for table in [
            "probe_sample",
            "rollup_10s",
            "link_rollup_10s",
            "link_sample",
            "monitor_event",
            "route_epoch",
        ] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} should be empty after Clear History");
        }
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sessions, 1);
        drop(conn);
        let _ = std::fs::remove_file(&db_path);
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", db_path.display(), suffix));
        }
        let _ = std::fs::remove_dir(&dir);
    }
}
