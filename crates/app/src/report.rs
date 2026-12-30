//! Report generation, artifact publishing and the periodic report worker.
#![allow(clippy::items_after_test_module)]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use netquality_core::config::Config;
use netquality_core::model::{ConnectivityState, ProbeSample, TargetRole};
use netquality_core::rollup::{
    merge_link_rollup_in_place, merge_target_rollup_in_place, rollup_to_link_metrics,
    rollup_to_target_metrics, LinkAccumulator, LinkRollup, TargetRollup,
};
use netquality_core::score::{
    compute_score, exact_target_metrics, LinkMetrics, ScoreInput, ScoreResult, TargetInput,
    TargetMetrics, Thresholds,
};

use crate::state::{LiveSnapshot, ReportShared};
use crate::store;
use crate::util::{
    hex, rollup_start_ms, set_thread_priority_below_normal, utc_now_ms, ROLLUP_BUCKET_MS,
};

const REPORT_HTML: &str = include_str!("../../../assets/report/report.html");
const REPORT_CSS: &str = include_str!("../../../assets/report/report.css");
const REPORT_JS: &str = include_str!("../../../assets/report/report.js");
const UPLOT_CSS: &str = include_str!("../../../assets/report/vendor/uplot/uPlot.min.css");
const UPLOT_JS: &str = include_str!("../../../assets/report/vendor/uplot/uPlot.iife.min.js");

#[derive(Clone, Debug)]
pub struct Artifact {
    pub html: Vec<u8>,
    pub etag: String,
    pub generation: u64,
    pub built_at_utc_ms: i64,
}

pub enum ReportRequest {
    Regenerate,
    Shutdown,
}

pub struct ReportHandle {
    pub tx: Sender<ReportRequest>,
    pub join: JoinHandle<()>,
}

pub fn spawn_report_worker(
    db_path: PathBuf,
    state_dir: PathBuf,
    cfg: Config,
    live: Arc<Mutex<Arc<LiveSnapshot>>>,
    artifact: Arc<Mutex<Option<Arc<Artifact>>>>,
    shared: Arc<Mutex<ReportShared>>,
    stop: Arc<AtomicBool>,
) -> ReportHandle {
    let (tx, rx) = channel::<ReportRequest>();
    let join = thread::Builder::new()
        .name("nq-report".into())
        .spawn(move || {
            set_thread_priority_below_normal();
            report_loop(db_path, state_dir, cfg, live, artifact, shared, stop, rx)
        })
        .expect("spawn report worker");
    ReportHandle { tx, join }
}

fn report_loop(
    db_path: PathBuf,
    state_dir: PathBuf,
    cfg: Config,
    live: Arc<Mutex<Arc<LiveSnapshot>>>,
    artifact: Arc<Mutex<Option<Arc<Artifact>>>>,
    shared: Arc<Mutex<ReportShared>>,
    stop: Arc<AtomicBool>,
    rx: Receiver<ReportRequest>,
) {
    let periodic = Duration::from_millis(cfg.monitor.report_refresh_ms.max(30_000));
    let mut dirty = true;
    let mut last_build = Instant::now();
    let mut first_build = true;
    let mut shutdown = false;
    while !stop.load(Ordering::Relaxed) && !shutdown {
        if dirty {
            if let Ok(mut g) = shared.lock() {
                g.building = true;
            }
            let result = (|| -> Result<Artifact> {
                let reader = store::open_reader(&db_path)?;
                let snap = live.lock().map(|g| g.clone()).unwrap_or_default();
                let value = build_report_data(&reader, &cfg, &snap, &db_path, &shared)?;
                let generation = shared.lock().map(|g| g.generation + 1).unwrap_or(1);
                let mut value = value;
                if let Some(o) = value.as_object_mut() {
                    o.insert("generation".into(), json!(generation));
                }
                let json_text = escape_json_for_script(
                    &serde_json::to_string(&value).context("serialize report json")?,
                );
                let html = render_html(&json_text)?;
                let etag = hex(&Sha256::digest(&html));
                let built = utc_now_ms();
                let art = Artifact {
                    html,
                    etag,
                    generation,
                    built_at_utc_ms: built,
                };
                write_latest_atomic(&state_dir, &art)?;
                Ok(art)
            })();

            match result {
                Ok(art) => {
                    let built = art.built_at_utc_ms;
                    let generation = art.generation;
                    let etag = art.etag.clone();
                    if let Ok(mut a) = artifact.lock() {
                        *a = Some(Arc::new(art));
                    }
                    if let Ok(mut g) = shared.lock() {
                        g.building = false;
                        g.generation = generation;
                        g.built_at_utc_ms = Some(built);
                        g.last_error = None;
                    }
                    let _ = etag;
                }
                Err(e) => {
                    eprintln!("netquality: report build failed: {e:#}");
                    if let Ok(mut g) = shared.lock() {
                        g.building = false;
                        g.last_error = Some(format!("{e:#}"));
                    }
                }
            }
            dirty = false;
            last_build = Instant::now();
            if first_build {
                // The first artifact is built before probes have accumulated. Pull a
                // follow-up forward so early browsers see real data within seconds.
                first_build = false;
                last_build = Instant::now()
                    .checked_sub(periodic.saturating_sub(Duration::from_secs(12)))
                    .unwrap_or_else(Instant::now);
            }
        }

        let wait = periodic
            .saturating_sub(last_build.elapsed())
            .min(Duration::from_millis(500));
        match rx.recv_timeout(wait) {
            Ok(ReportRequest::Regenerate) => {
                dirty = true;
                while let Ok(ReportRequest::Regenerate) = rx.try_recv() {}
            }
            Ok(ReportRequest::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                shutdown = true;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if last_build.elapsed() >= periodic {
            dirty = true;
        }
    }
}

fn write_latest_atomic(state_dir: &Path, art: &Artifact) -> Result<()> {
    fs::create_dir_all(state_dir).context("create state dir")?;
    let path = state_dir.join("latest.html");
    match write_file_atomic(&path, &art.html, art.generation) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Fallback: keep a complete versioned file instead of failing the whole report.
            let fallback = state_dir.join(format!("latest-{}.html", art.generation));
            match write_file_atomic(&fallback, &art.html, art.generation) {
                Ok(()) => {
                    eprintln!(
                        "netquality: latest.html could not be replaced ({e:#}); wrote {} instead",
                        fallback.display()
                    );
                    // Do not let versioned fallback files accumulate if latest.html stays locked.
                    if let Ok(rd) = fs::read_dir(state_dir) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            let name = entry.file_name().to_string_lossy().to_string();
                            if name.starts_with("latest-")
                                && name.ends_with(".html")
                                && p != fallback
                            {
                                let _ = fs::remove_file(p);
                            }
                        }
                    }
                    Ok(())
                }
                Err(e2) => Err(e2),
            }
        }
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8], generation: u64) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).context("create export directory")?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("report.html");
    let tmp = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), generation));
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
    }
    let mut last_err = None;
    for _ in 0..5 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(40));
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(anyhow!(
        "atomic replace of {} failed: {}",
        path.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    ))
}

/// Build a self-contained offline copy from the current DB without touching live state.
pub fn build_offline_report(db_path: &Path, out_path: &Path, cfg: &Config) -> Result<()> {
    let reader = store::open_reader(db_path)?;
    let live = LiveSnapshot::default();
    let shared = Arc::new(Mutex::new(ReportShared::default()));
    let mut value = build_report_data(&reader, cfg, &live, db_path, &shared)?;
    if let Some(o) = value.as_object_mut() {
        o.insert("generation".into(), json!(0));
    }
    let json_text =
        escape_json_for_script(&serde_json::to_string(&value).context("serialize report json")?);
    let html = render_html(&json_text)?;
    write_file_atomic(out_path, &html, 0)?;
    Ok(())
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        out.push(T[((b0 >> 2) & 63) as usize] as char);
        out.push(T[(((b0 << 4) | (b1 >> 4)) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[(((b1 << 2) | (b2 >> 6)) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(b2 & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Canonicalize newlines to LF. HTML parsers normalize CRLF/CR to LF in
/// `<style>` and `<script>` text before CSP hashes are checked, so hashing and
/// embedding the raw include_str! bytes would break CSP on checkouts with
/// CRLF line endings (e.g. core.autocrlf=true on Windows).
fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

fn sha256_b64(text: &str) -> String {
    b64(&Sha256::digest(normalize_newlines(text).as_bytes()))
}

fn render_html(json_text: &str) -> Result<Vec<u8>> {
    // frame-ancestors is only meaningful in an HTTP header (browsers warn when it
    // appears in a meta tag), so the embedded offline policy omits it; the HTTP
    // header still carries the full policy.
    let csp = csp_for_assets().replace("; frame-ancestors 'none'", "");
    // Insert data last so placeholder-like text in telemetry can never be re-expanded.
    let mut html = normalize_newlines(REPORT_HTML)
        .replace("{{CSP}}", &csp)
        .replace("{{UPLOT_CSS}}", &normalize_newlines(UPLOT_CSS))
        .replace("{{REPORT_CSS}}", &normalize_newlines(REPORT_CSS))
        .replace("{{UPLOT_JS}}", &normalize_newlines(UPLOT_JS))
        .replace("{{REPORT_JS}}", &normalize_newlines(REPORT_JS));
    let Some(pos) = html.find("{{REPORT_DATA}}") else {
        return Err(anyhow!("report template has no data placeholder"));
    };
    html.replace_range(pos..pos + "{{REPORT_DATA}}".len(), json_text);
    Ok(html.into_bytes())
}

fn escape_json_for_script(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

pub fn csp_for_assets() -> String {
    format!(
        "default-src 'none'; script-src 'sha256-{}' 'sha256-{}'; style-src-elem 'sha256-{}' 'sha256-{}'; style-src-attr 'unsafe-inline'; img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        sha256_b64(UPLOT_JS),
        sha256_b64(REPORT_JS),
        sha256_b64(UPLOT_CSS),
        sha256_b64(REPORT_CSS),
    )
}

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn opt_max(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn score_json(sr: &ScoreResult) -> Value {
    let mut v = serde_json::to_value(sr).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.insert(
            "value".into(),
            o.get("score").cloned().unwrap_or(Value::Null),
        );
    }
    v
}

#[derive(Clone)]
struct TimelinePoint {
    bucket_start: i64,
    score: Option<f64>,
    gw: Option<TargetMetrics>,
    wan: Option<TargetMetrics>,
    link: Option<LinkMetrics>,
    link_roll: Option<LinkRollup>,
    gw_filtered: bool,
    wan_verified: bool,
}

struct TimelineBuild {
    t: Vec<i64>,
    score: Vec<Option<f64>>,
    gw_p50: Vec<Option<f64>>,
    gw_p95: Vec<Option<f64>>,
    gw_p99: Vec<Option<f64>>,
    gw_p999: Vec<Option<f64>>,
    gw_tail: Vec<Option<f64>>,
    gw_rfc: Vec<Option<f64>>,
    gw_loss: Vec<Option<f64>>,
    gw_outage: Vec<Option<f64>>,
    wan_p50: Vec<Option<f64>>,
    wan_p95: Vec<Option<f64>>,
    wan_p99: Vec<Option<f64>>,
    wan_p999: Vec<Option<f64>>,
    wan_tail: Vec<Option<f64>>,
    wan_rfc: Vec<Option<f64>>,
    wan_loss: Vec<Option<f64>>,
    wan_outage: Vec<Option<f64>>,
    rssi: Vec<Option<f64>>,
    snr: Vec<Option<f64>>,
    retry_pct: Vec<Option<f64>>,
    busy_pct: Vec<Option<f64>>,
    tx_kbps: Vec<Option<f64>>,
    rx_kbps: Vec<Option<f64>>,
    points: Vec<TimelinePoint>,
}

impl TimelineBuild {
    fn empty() -> Self {
        Self {
            t: vec![],
            score: vec![],
            gw_p50: vec![],
            gw_p95: vec![],
            gw_p99: vec![],
            gw_p999: vec![],
            gw_tail: vec![],
            gw_rfc: vec![],
            gw_loss: vec![],
            gw_outage: vec![],
            wan_p50: vec![],
            wan_p95: vec![],
            wan_p99: vec![],
            wan_p999: vec![],
            wan_tail: vec![],
            wan_rfc: vec![],
            wan_loss: vec![],
            wan_outage: vec![],
            rssi: vec![],
            snr: vec![],
            retry_pct: vec![],
            busy_pct: vec![],
            tx_kbps: vec![],
            rx_kbps: vec![],
            points: vec![],
        }
    }

    /// Replace the trailing coarse 10-second points with the 1-second series.
    /// `points` (used by the incident builder) stays coarse and is not touched.
    fn replace_tail(&mut self, fine: TimelineBuild, drop_coarse: usize) {
        let cut = self.t.len().saturating_sub(drop_coarse);
        self.t.truncate(cut);
        self.score.truncate(cut);
        self.gw_p50.truncate(cut);
        self.gw_p95.truncate(cut);
        self.gw_p99.truncate(cut);
        self.gw_p999.truncate(cut);
        self.gw_tail.truncate(cut);
        self.gw_rfc.truncate(cut);
        self.gw_loss.truncate(cut);
        self.gw_outage.truncate(cut);
        self.wan_p50.truncate(cut);
        self.wan_p95.truncate(cut);
        self.wan_p99.truncate(cut);
        self.wan_p999.truncate(cut);
        self.wan_tail.truncate(cut);
        self.wan_rfc.truncate(cut);
        self.wan_loss.truncate(cut);
        self.wan_outage.truncate(cut);
        self.rssi.truncate(cut);
        self.snr.truncate(cut);
        self.retry_pct.truncate(cut);
        self.busy_pct.truncate(cut);
        self.tx_kbps.truncate(cut);
        self.rx_kbps.truncate(cut);
        self.t.extend(fine.t);
        self.score.extend(fine.score);
        self.gw_p50.extend(fine.gw_p50);
        self.gw_p95.extend(fine.gw_p95);
        self.gw_p99.extend(fine.gw_p99);
        self.gw_p999.extend(fine.gw_p999);
        self.gw_tail.extend(fine.gw_tail);
        self.gw_rfc.extend(fine.gw_rfc);
        self.gw_loss.extend(fine.gw_loss);
        self.gw_outage.extend(fine.gw_outage);
        self.wan_p50.extend(fine.wan_p50);
        self.wan_p95.extend(fine.wan_p95);
        self.wan_p99.extend(fine.wan_p99);
        self.wan_p999.extend(fine.wan_p999);
        self.wan_tail.extend(fine.wan_tail);
        self.wan_rfc.extend(fine.wan_rfc);
        self.wan_loss.extend(fine.wan_loss);
        self.wan_outage.extend(fine.wan_outage);
        self.rssi.extend(fine.rssi);
        self.snr.extend(fine.snr);
        self.retry_pct.extend(fine.retry_pct);
        self.busy_pct.extend(fine.busy_pct);
        self.tx_kbps.extend(fine.tx_kbps);
        self.rx_kbps.extend(fine.rx_kbps);
    }
}

struct IncidentSeed {
    bucket_start: i64,
    causes: BTreeSet<&'static str>,
}

fn load_epoch_verified(conn: &Connection, from_ms: i64, to_ms: i64) -> Result<HashMap<i64, bool>> {
    let mut stmt = conn.prepare(
        "SELECT id, verified FROM route_epoch
         WHERE started_utc_ms <= ?2 AND (ended_utc_ms IS NULL OR ended_utc_ms >= ?1)",
    )?;
    let rows = stmt.query_map(params![from_ms, to_ms], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, v) = row?;
        out.insert(id, v);
    }
    Ok(out)
}

fn point_causes(p: &TimelinePoint, th: &Thresholds, expected_wan_ms: f64) -> BTreeSet<&'static str> {
    let mut s = BTreeSet::new();
    if let Some(score) = p.score {
        if score < 70.0 {
            s.insert("low_score");
        }
    }
    if let Some(g) = &p.gw {
        if !p.gw_filtered {
            if g.loss_fraction.unwrap_or(0.0) >= 0.02 || g.longest_outage_ms >= 1000.0 {
                s.insert("gateway_loss");
            }
            if g.rtt_p99_us
                .map(|v| v as f64 > th.gw_p99_bad_us)
                .unwrap_or(false)
            {
                s.insert("gateway_latency");
            }
            if g.tail_jitter_p95_us
                .map(|v| v as f64 > th.gw_jitter_bad_us)
                .unwrap_or(false)
            {
                s.insert("gateway_jitter");
            }
        }
    }
    if p.wan_verified {
        if let Some(w) = &p.wan {
            if w.loss_fraction.unwrap_or(0.0) >= 0.02 || w.longest_outage_ms >= 1000.0 {
                s.insert("wan_loss");
            }
            if w.rtt_p99_us
                .map(|v| v as f64 > th.wan_p99_bad_us)
                .unwrap_or(false)
            {
                s.insert("wan_latency");
            }
            if w.tail_jitter_p95_us
                .map(|v| v as f64 > th.wan_jitter_bad_us)
                .unwrap_or(false)
            {
                s.insert("wan_jitter");
            }
        }
    }
    if let Some(l) = &p.link {
        if l.underlay_wifi {
            if l.link_down_fraction >= 0.20 {
                s.insert("wifi_disconnect");
            }
            if l.rssi_p10_dbm.map(|v| v <= -75.0).unwrap_or(false) {
                s.insert("wifi_signal");
            }
            if l.snr_p10_db.map(|v| v <= 15.0).unwrap_or(false) {
                s.insert("wifi_snr");
            }
            if l.retry_fraction.map(|v| v >= 0.10).unwrap_or(false) && l.retry_tx_frames >= 100 {
                s.insert("wifi_retry");
            }
            if l.busy_p90_pct.map(|v| v >= 70.0).unwrap_or(false) {
                s.insert("busy_channel");
            }
        }
    }
    if let Some(lr) = &p.link_roll {
        if lr.underlay_wifi && lr.roam_count > 0 {
            s.insert("wifi_roam");
        }
    }
    let _ = expected_wan_ms;
    s
}

fn cause_label(c: &str) -> &'static str {
    match c {
        "low_score" => "Score dip",
        "wan_loss" => "WAN loss / outage",
        "wan_latency" => "WAN p99 latency spike",
        "wan_jitter" => "WAN tail jitter",
        "gateway_loss" => "Gateway loss / outage",
        "gateway_latency" => "Gateway p99 latency",
        "gateway_jitter" => "Gateway jitter",
        "wifi_signal" => "Weak Wi-Fi signal",
        "wifi_snr" => "Low SNR",
        "wifi_retry" => "High Wi-Fi retries",
        "wifi_roam" => "Wi-Fi roaming",
        "wifi_disconnect" => "Wi-Fi disconnects",
        "busy_channel" => "Busy channel",
        _ => "Anomaly",
    }
}

fn incident_title(causes: &BTreeSet<&'static str>) -> String {
    let pick = |keys: &[&str]| keys.iter().any(|k| causes.contains(k));
    if pick(&["wan_loss"]) {
        "WAN outage or packet-loss burst".into()
    } else if pick(&["wan_latency", "wan_jitter"]) {
        "WAN latency / jitter spike".into()
    } else if pick(&["wifi_disconnect", "wifi_roam"]) {
        "Wi-Fi disconnect or roam".into()
    } else if pick(&["wifi_retry", "wifi_signal", "wifi_snr", "busy_channel"]) {
        "Wi-Fi link degradation".into()
    } else if pick(&["gateway_loss", "gateway_latency", "gateway_jitter"]) {
        "Gateway / access-link issue".into()
    } else {
        "Score dip".into()
    }
}

/// One rolling five-minute window of 10-second buckets.
const WINDOW_BUCKETS: i64 = 300_000 / ROLLUP_BUCKET_MS;
/// 24 hours of 10-second timeline buckets.
const TIMELINE_BUCKETS: i64 = 86_400_000 / ROLLUP_BUCKET_MS;
/// The most recent hour is rebuilt at 1-second resolution from raw samples.
const FINE_WINDOW_MS: i64 = 3_600_000;
const FINE_BUCKET_MS: i64 = 1_000;
const FINE_BUCKETS: i64 = FINE_WINDOW_MS / FINE_BUCKET_MS;
const FINE_REPLACED_COARSE_BUCKETS: usize = (FINE_WINDOW_MS / ROLLUP_BUCKET_MS) as usize;

#[allow(clippy::too_many_arguments)]
fn push_scored_point(
    tb: &mut TimelineBuild,
    bucket_start: i64,
    bucket_ms: i64,
    merged_for: [Option<TargetMetrics>; 2],
    ending_epochs: [Option<i64>; 2],
    verified_flags: [bool; 2],
    link_merged: Option<LinkRollup>,
    cfg: &Config,
    th: &Thresholds,
) -> Option<ScoreResult> {
    tb.t.push(bucket_start + bucket_ms);

    let gw_verified = verified_flags[0];
    let wan_verified = verified_flags[1];
    let gw_raw = merged_for[0].clone();
    let wan_raw = merged_for[1].clone();
    let gw_filtered = ending_epochs[0].is_some()
        && gw_raw
            .as_ref()
            .map(|m| m.replies == 0 && m.lost > 0)
            .unwrap_or(false)
        && wan_verified
        && wan_raw.as_ref().map(|m| m.replies >= 10).unwrap_or(false);
    let mut shown_metrics: [Option<TargetMetrics>; 2] = [None, None];
    shown_metrics[0] = if gw_verified && !gw_filtered {
        gw_raw.clone()
    } else {
        None
    };
    shown_metrics[1] = if wan_verified { wan_raw.clone() } else { None };

    let link_metrics = link_merged.as_ref().map(rollup_to_link_metrics);

    let gw_in = TargetInput {
        configured: ending_epochs[0].is_some(),
        verified: gw_verified,
        filtered: gw_filtered,
        metrics: gw_raw.clone(),
        expected_attempts: gw_raw.as_ref().map(|m| m.attempts).unwrap_or(0),
    };
    let wan_in = TargetInput {
        configured: ending_epochs[1].is_some(),
        verified: wan_verified,
        filtered: false,
        metrics: wan_raw.clone(),
        expected_attempts: wan_raw.as_ref().map(|m| m.attempts).unwrap_or(0),
    };

    let applicable: Vec<&TargetMetrics> = [
        (gw_verified && !gw_filtered)
            .then_some(gw_raw.as_ref())
            .flatten(),
        wan_verified.then_some(wan_raw.as_ref()).flatten(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let attempts_sum: u32 = applicable.iter().map(|m| m.replies + m.lost).sum();
    let replies_sum: u32 = applicable.iter().map(|m| m.replies).sum();
    let lost_sum: u32 = applicable.iter().map(|m| m.lost).sum();
    let state = if (ending_epochs[0].is_none() && ending_epochs[1].is_none()) || attempts_sum == 0
    {
        ConnectivityState::Warming
    } else if replies_sum == 0 && attempts_sum >= 3 {
        ConnectivityState::Offline
    } else if lost_sum as f64 / attempts_sum.max(1) as f64 >= 0.02 {
        ConnectivityState::Degraded
    } else {
        ConnectivityState::Online
    };
    let max_attempts = applicable.iter().map(|m| m.attempts).max().unwrap_or(0);
    let interval = cfg.monitor.sample_interval_ms.max(1);
    let active_ms = ((max_attempts as u64).saturating_mul(interval as u64)).min(300_000);
    let external_busy = link_metrics
        .as_ref()
        .map(|l| l.busy_p90_pct.is_some())
        .unwrap_or(false);

    let input = ScoreInput {
        gateway: gw_in,
        wan: wan_in,
        link: link_metrics.clone(),
        external_busy_available: external_busy,
        state,
        window_ms: 300_000,
        active_monitored_ms: active_ms,
        expected_rtt_ms: cfg.target.wan.expected_rtt_ms,
    };
    let sr = compute_score(&input, th);
    let score_val = sr.score;
    tb.score.push(score_val);
    let keep_result = score_val.is_some() || ending_epochs.iter().any(|e| e.is_some());

    let gw_out = shown_metrics[0].as_ref();
    let wan_out = shown_metrics[1].as_ref();
    push_target_series(
        &mut tb.gw_p50,
        &mut tb.gw_p95,
        &mut tb.gw_p99,
        &mut tb.gw_p999,
        &mut tb.gw_tail,
        &mut tb.gw_rfc,
        &mut tb.gw_loss,
        &mut tb.gw_outage,
        gw_out,
    );
    push_target_series(
        &mut tb.wan_p50,
        &mut tb.wan_p95,
        &mut tb.wan_p99,
        &mut tb.wan_p999,
        &mut tb.wan_tail,
        &mut tb.wan_rfc,
        &mut tb.wan_loss,
        &mut tb.wan_outage,
        wan_out,
    );
    tb.rssi.push(
        link_metrics
            .as_ref()
            .and_then(|l| l.rssi_p10_dbm)
            .map(|v| r2(v as f64)),
    );
    tb.snr.push(
        link_metrics
            .as_ref()
            .and_then(|l| l.snr_p10_db)
            .map(|v| r2(v as f64)),
    );
    tb.retry_pct.push(
        link_metrics
            .as_ref()
            .and_then(|l| l.retry_fraction)
            .map(|v| r2(v * 100.0)),
    );
    tb.busy_pct.push(
        link_metrics
            .as_ref()
            .and_then(|l| l.busy_p90_pct)
            .map(|v| r2(v as f64)),
    );
    tb.tx_kbps.push(
        link_merged
            .as_ref()
            .and_then(|l| l.tx_rate_avg_kbps)
            .map(|v| v as f64),
    );
    tb.rx_kbps.push(
        link_merged
            .as_ref()
            .and_then(|l| l.rx_rate_avg_kbps)
            .map(|v| v as f64),
    );

    tb.points.push(TimelinePoint {
        bucket_start,
        score: score_val,
        gw: if gw_verified && !gw_filtered {
            gw_raw
        } else {
            None
        },
        wan: if wan_verified { wan_raw } else { None },
        link: link_metrics,
        link_roll: link_merged,
        gw_filtered,
        wan_verified,
    });

    keep_result.then_some(sr)
}

/// Build the last hour at 1-second resolution directly from raw probe and link
/// samples, using the same rolling 5-minute scoring window at each 1 s mark.
fn build_fine_timeline(
    conn: &Connection,
    cfg: &Config,
    th: &Thresholds,
    epochs: &HashMap<i64, bool>,
    end_ms: i64,
) -> Result<(TimelineBuild, Option<ScoreResult>)> {
    let first_start = end_ms - FINE_WINDOW_MS;
    let load_from = first_start - 300_000;
    let raw_probes = store::load_probe_samples_between(conn, load_from, end_ms)?;
    let raw_links = store::load_link_samples_between(conn, load_from, end_ms)?;
    let mut probes: [Vec<ProbeSample>; 2] = [Vec::new(), Vec::new()];
    for s in raw_probes {
        probes[s.target.index()].push(s);
    }
    let interval_ms = cfg.monitor.sample_interval_ms.max(1);
    let mut tb = TimelineBuild::empty();
    let mut last_sr: Option<ScoreResult> = None;

    for i in 0..FINE_BUCKETS {
        let bucket = first_start + i * FINE_BUCKET_MS;
        let t = bucket + FINE_BUCKET_MS;
        let win_start = t - 300_000;
        let mut merged_for: [Option<TargetMetrics>; 2] = [None, None];
        let mut ending_epochs: [Option<i64>; 2] = [None, None];
        let mut verified_flags: [bool; 2] = [false, false];

        for role in TargetRole::ALL {
            let arr = &probes[role.index()];
            let br = arr.partition_point(|s| s.ts_utc_ms < t);
            let bl = arr.partition_point(|s| s.ts_utc_ms < bucket);
            if bl == br {
                continue;
            }
            let epoch = arr[br - 1].route_epoch_id;
            ending_epochs[role.index()] = Some(epoch);
            verified_flags[role.index()] = *epochs.get(&epoch).unwrap_or(&false);
            let wl = arr.partition_point(|s| s.ts_utc_ms < win_start);
            let same_epoch = arr[wl..br].iter().all(|s| s.route_epoch_id == epoch);
            let metrics = if same_epoch {
                exact_target_metrics(&arr[wl..br], interval_ms)
            } else {
                let filtered: Vec<ProbeSample> = arr[wl..br]
                    .iter()
                    .filter(|s| s.route_epoch_id == epoch)
                    .cloned()
                    .collect();
                exact_target_metrics(&filtered, interval_ms)
            };
            merged_for[role.index()] = Some(metrics);
        }

        let lr = raw_links.partition_point(|s| s.ts_utc_ms < t);
        let ll = raw_links.partition_point(|s| s.ts_utc_ms < win_start);
        let link_merged = if ll < lr {
            let mut acc = LinkAccumulator::new(bucket);
            for s in &raw_links[ll..lr] {
                acc.push(s);
            }
            Some(acc.finish())
        } else {
            None
        };

        if let Some(sr) = push_scored_point(
            &mut tb,
            bucket,
            FINE_BUCKET_MS,
            merged_for,
            ending_epochs,
            verified_flags,
            link_merged,
            cfg,
            th,
        ) {
            last_sr = Some(sr);
        }
    }
    Ok((tb, last_sr))
}

fn build_report_data(
    conn: &Connection,
    cfg: &Config,
    live: &LiveSnapshot,
    _db_path: &Path,
    _shared: &Arc<Mutex<ReportShared>>,
) -> Result<Value> {
    let th = Thresholds::with_wan_baseline(cfg.target.wan.expected_rtt_ms);
    let now = utc_now_ms();
    let last_complete_start = rollup_start_ms(now) - ROLLUP_BUCKET_MS;
    let first_start = last_complete_start - (TIMELINE_BUCKETS - 1) * ROLLUP_BUCKET_MS;
    let window_from = first_start;
    let window_to = last_complete_start + ROLLUP_BUCKET_MS;
    let load_from = first_start - (WINDOW_BUCKETS - 1) * ROLLUP_BUCKET_MS;

    let epochs = load_epoch_verified(conn, window_from, window_to)?;
    let target_rollups = store::load_target_rollups(conn, load_from, last_complete_start + 1)?;
    let link_rollups = store::load_link_rollups(conn, load_from, last_complete_start + 1)?;
    let any_data = !target_rollups.is_empty() || !link_rollups.is_empty();

    let mut by_target: BTreeMap<(i64, TargetRole), &TargetRollup> = BTreeMap::new();
    for r in &target_rollups {
        by_target.insert((r.bucket_utc_ms, r.target), r);
    }
    let mut link_map: BTreeMap<i64, &LinkRollup> = BTreeMap::new();
    for r in &link_rollups {
        link_map.insert(r.bucket_utc_ms, r);
    }

    let mut tb = TimelineBuild::empty();
    let mut last_score_result: Option<ScoreResult> = None;
    let mut fine_timeline: Option<TimelineBuild> = None;

    if any_data {
        for i in 0..TIMELINE_BUCKETS {
            let bucket = first_start + i * ROLLUP_BUCKET_MS;
            let mut merged_for: [Option<TargetMetrics>; 2] = [None, None];
            let mut verified_flags: [bool; 2] = [false, false];
            let mut ending_epochs: [Option<i64>; 2] = [None, None];

            for role in TargetRole::ALL {
                if let Some(end) = by_target.get(&(bucket, role)) {
                    ending_epochs[role.index()] = Some(end.route_epoch_id);
                    verified_flags[role.index()] =
                        *epochs.get(&end.route_epoch_id).unwrap_or(&false);
                    let mut merged: Option<TargetRollup> = None;
                    for k in 0..WINDOW_BUCKETS {
                        if let Some(r) = by_target.get(&(bucket - k * ROLLUP_BUCKET_MS, role)) {
                            if r.route_epoch_id == end.route_epoch_id {
                                match &mut merged {
                                    Some(acc) => merge_target_rollup_in_place(acc, r),
                                    None => merged = Some((*r).clone()),
                                }
                            }
                        }
                    }
                    if let Some(merged) = merged {
                        let m = rollup_to_target_metrics(&merged);
                        merged_for[role.index()] = Some(m);
                    }
                }
            }

            // Link trailing five minutes of 10-second buckets.
            let mut link_merged: Option<LinkRollup> = None;
            for k in 0..WINDOW_BUCKETS {
                if let Some(r) = link_map.get(&(bucket - k * ROLLUP_BUCKET_MS)) {
                    match &mut link_merged {
                        Some(acc) => merge_link_rollup_in_place(acc, r),
                        None => link_merged = Some((*r).clone()),
                    }
                }
            }

            if let Some(sr) = push_scored_point(
                &mut tb,
                bucket,
                ROLLUP_BUCKET_MS,
                merged_for,
                ending_epochs,
                verified_flags,
                link_merged,
                cfg,
                &th,
            ) {
                last_score_result = Some(sr);
            }
        }

        let (fine, fine_last) = build_fine_timeline(conn, cfg, &th, &epochs, window_to)?;
        if let Some(sr) = fine_last {
            last_score_result = Some(sr);
        }
        fine_timeline = Some(fine);
    }

    // Summary ---------------------------------------------------------------
    let raw = store::raw_summary(conn, window_from, window_to)?;
    let valid_scores: Vec<f64> = tb.score.iter().filter_map(|v| *v).collect();
    let median24 = median(&valid_scores);
    let worst24 = valid_scores
        .iter()
        .cloned()
        .fold(None, |a: Option<f64>, b| {
            Some(a.map(|x| x.min(b)).unwrap_or(b))
        });
    let below_fair = if valid_scores.is_empty() {
        None
    } else {
        Some(
            valid_scores.iter().filter(|s| **s < 55.0).count() as f64 / valid_scores.len() as f64
                * 100.0,
        )
    };
    let interval = cfg.monitor.sample_interval_ms.max(1);
    let active_ms_total = raw
        .iter()
        .map(|m| (m.attempts as u64).saturating_mul(interval as u64))
        .max()
        .unwrap_or(0)
        .min(window_to.saturating_sub(window_from) as u64);
    let covered_pct = if tb.t.is_empty() {
        None
    } else {
        Some(valid_scores.len() as f64 / tb.t.len() as f64 * 100.0)
    };

    let route_epoch_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM route_epoch WHERE started_utc_ms <= ?2 AND (ended_utc_ms IS NULL OR ended_utc_ms >= ?1)",
            params![window_from, window_to],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let current_score: Option<Value> = live
        .score
        .as_ref()
        .map(score_json)
        .or_else(|| last_score_result.as_ref().map(score_json));

    let summary = json!({
        "score": current_score,
        "median24h": median24,
        "worst24h": worst24,
        "belowFairPct": below_fair,
        "validPoints": valid_scores.len(),
        "coveredPct": covered_pct,
        "activeHours": active_ms_total as f64 / 3_600_000.0,
        "routeEpochs": route_epoch_count,
        "targets": {
            "gateway": target_summary_json(&raw[0]),
            "wan": target_summary_json(&raw[1]),
        }
    });

    // Current link sample and provenance ------------------------------------
    let recent_links =
        store::load_link_samples_between(conn, now - 1_800_000, now + 1_000).unwrap_or_default();
    let cur_link = recent_links
        .iter()
        .rev()
        .find(|l| l.connected && l.rssi_dbm.is_some())
        .or_else(|| recent_links.iter().rev().find(|l| l.connected))
        .or_else(|| recent_links.last());
    let last_ep = store::last_epoch_for(conn, TargetRole::Wan).ok().flatten();
    let route_text = last_ep.as_ref().map(|e| {
        format!(
            "{} · {} · next hop {}",
            e.if_alias,
            if e.if_type == 71 {
                "Wi-Fi"
            } else if e.if_type == 23 || e.if_type == 131 {
                "VPN/tunnel"
            } else {
                "other"
            },
            e.next_hop.clone().unwrap_or_else(|| "-".into())
        )
    });
    let underlay_wifi = cur_link.map(|l| l.underlay_wifi).unwrap_or(false);
    let link_json = json!({
        "underlayWifi": underlay_wifi,
        "routeText": route_text,
        "current": {
            "ssid": cur_link.and_then(|l| l.ssid.clone()),
            "bssid": cur_link.and_then(|l| l.bssid.clone()),
            "band": cur_link.and_then(|l| l.band.clone()),
            "channel": cur_link.and_then(|l| l.channel),
            "widthMhz": cur_link.and_then(|l| l.width_mhz),
            "phyType": cur_link.and_then(|l| l.phy_type.clone()),
            "rssiDbm": cur_link.and_then(|l| l.rssi_dbm),
            "snrDb": cur_link.and_then(|l| l.snr_db),
            "busyPct": cur_link.and_then(|l| l.channel_busy_pct),
            "retryAvailable": link_rollups.iter().any(|r| r.tx_frames_delta > 0),
            "source": cur_link.and_then(|l| l.source).map(|s| s.label()).unwrap_or("wlanapi"),
        }
    });

    let snr_seen = link_rollups.iter().any(|r| r.snr_hist.is_some());
    let busy_seen = link_rollups.iter().any(|r| r.busy_hist.is_some());
    let retry_seen = link_rollups.iter().any(|r| r.tx_frames_delta > 0);
    let rssi_seen = link_rollups.iter().any(|r| r.rssi_hist.is_some());
    let identity_seen = cur_link.map(|l| l.ssid.is_some()).unwrap_or(false);
    let provenance = vec![
        json!({"metric": "RTT / loss / jitter", "badge": "native", "reason": "ICMP echo to gateway and pinned WAN target (unprivileged IcmpSendEcho2)"}),
        json!({"metric": "Percentiles / tail jitter", "badge": "derived", "reason": "Computed from raw probes; timeline buckets use mergeable 192-bin histograms"}),
        json!({"metric": "RSSI / PHY rate", "badge": if rssi_seen { "native" } else { "unavailable" }, "reason": if rssi_seen { "wlanapi realtime quality or driver RSSI; vendor-calibrated" } else { "Not exposed by the current WLAN driver/API" }}),
        json!({"metric": "SSID / BSSID", "badge": if identity_seen { "native" } else { "unavailable" }, "reason": if identity_seen { "Location-gated Windows WLAN identity" } else { "Unavailable without precise-location permission; not required for score" }}),
        json!({"metric": "SNR / noise floor", "badge": if snr_seen { "external" } else { "unavailable" }, "reason": if snr_seen { "External AP/controller source" } else { "Windows public WLAN API exposes no noise floor" }}),
        json!({"metric": "TX retry %", "badge": if retry_seen { "derived" } else { "unavailable" }, "reason": if retry_seen { "PHY counter deltas (ullRetryCount / ullTransmittedFrameCount); proxy, not application retransmits" } else { "NIC did not expose usable PHY retry counters" }}),
        json!({"metric": "Channel utilization", "badge": if busy_seen { "external" } else { "unavailable" }, "reason": if busy_seen { "External AP/controller source" } else { "No public Windows API; no AP controller source configured" }}),
    ];

    // Events ----------------------------------------------------------------
    let events_rows = store::load_events(conn, window_from, window_to).unwrap_or_default();
    let events: Vec<Value> = events_rows
        .iter()
        .map(|e| {
            let label = e.detail.clone().unwrap_or_else(|| e.kind.replace('_', " "));
            json!({"t": e.ts_utc_ms, "kind": e.kind, "label": label})
        })
        .collect();

    // Incidents -------------------------------------------------------------
    let incidents = build_incidents(conn, &tb.points, &th, cfg, window_from, window_to)?;

    // Swap the last hour of the coarse timeline for the 1-second series only
    // after the summary and incidents (which use the uniform 10 s points) are done.
    if let Some(fine) = fine_timeline.take() {
        tb.replace_tail(fine, FINE_REPLACED_COARSE_BUCKETS);
    }

    let timeline_json = if any_data {
        json!({
            "bucketMs": ROLLUP_BUCKET_MS,
            "fineBucketMs": FINE_BUCKET_MS,
            "fineWindowMs": FINE_WINDOW_MS,
            "t": tb.t,
            "score": tb.score,
            "gw": {"p50": tb.gw_p50, "p95": tb.gw_p95, "p99": tb.gw_p99, "p999": tb.gw_p999, "tailJitter": tb.gw_tail, "rfcJitter": tb.gw_rfc, "lossPct": tb.gw_loss, "maxOutageMs": tb.gw_outage},
            "wan": {"p50": tb.wan_p50, "p95": tb.wan_p95, "p99": tb.wan_p99, "p999": tb.wan_p999, "tailJitter": tb.wan_tail, "rfcJitter": tb.wan_rfc, "lossPct": tb.wan_loss, "maxOutageMs": tb.wan_outage},
            "link": {"rssi": tb.rssi, "snr": tb.snr, "retryPct": tb.retry_pct, "busyPct": tb.busy_pct, "txRateKbps": tb.tx_kbps, "rxRateKbps": tb.rx_kbps},
        })
    } else {
        json!({
            "bucketMs": ROLLUP_BUCKET_MS,
            "fineBucketMs": FINE_BUCKET_MS,
            "fineWindowMs": FINE_WINDOW_MS,
            "t": [],
            "score": [],
            "gw": {},
            "wan": {},
            "link": {}
        })
    };

    let method = method_json(cfg, &th);
    let targets = json!([
        {"role": "gateway", "label": "Gateway", "addr": last_ep.as_ref().filter(|e| e.target == TargetRole::Wan).and_then(|e| e.next_hop.clone()).unwrap_or_else(|| "auto".into()), "intervalMs": cfg.monitor.sample_interval_ms},
        {"role": "wan", "label": cfg.target.wan.label, "addr": last_ep.as_ref().map(|e| e.target_addr.clone()).unwrap_or_else(|| cfg.target.wan.host.clone()), "intervalMs": cfg.monitor.sample_interval_ms, "baselineMs": cfg.target.wan.expected_rtt_ms},
    ]);

    let mut notes = Vec::<String>::new();
    notes.push("RTT is measured with ICMP echo and is a proxy for general network latency, not the latency of a specific application protocol.".into());
    if live.state == ConnectivityState::Paused {
        notes.push(
            "Monitoring was paused at report time; the timeline shows gaps rather than zeroes."
                .into(),
        );
    }
    if !underlay_wifi {
        notes.push("Wi-Fi is not the active egress underlay (Ethernet, VPN with unknown underlay, or no Wi-Fi): Wi-Fi link metrics are excluded from the score.".into());
    }
    if live.gateway_filtered {
        notes.push("Gateway ICMP filtering was detected: gateway loss/RTT are excluded from the score while the WAN target still replies.".into());
    }
    if !live.wan_verified {
        notes.push("The WAN target is unverified or not replying to ICMP; WAN metrics are excluded until it answers. Choose a responsive target in config.toml if this persists.".into());
    }

    Ok(json!({
        "schema": 1,
        "generatedAt": now,
        "window": {"from": window_from, "to": window_to, "activeMs": active_ms_total},
        "summary": summary,
        "targets": targets,
        "timeline": timeline_json,
        "events": events,
        "incidents": incidents,
        "link": link_json,
        "provenance": provenance,
        "method": method,
        "notes": notes,
    }))
}

fn target_summary_json(m: &TargetMetrics) -> Value {
    json!({
        "p50Ms": m.rtt_p50_us.map(|v| r2(v as f64 / 1000.0)),
        "p95Ms": m.rtt_p95_us.map(|v| r2(v as f64 / 1000.0)),
        "p99Ms": m.rtt_p99_us.map(|v| r2(v as f64 / 1000.0)),
        "p999Ms": m.rtt_p999_us.map(|v| r2(v as f64 / 1000.0)),
        "lossPct": m.loss_fraction.map(|v| r2(v * 100.0)),
        "longestOutageMs": r2(m.longest_outage_ms),
        "attempts": m.attempts,
        "replies": m.replies,
        "lost": m.lost,
    })
}

fn push_target_series(
    p50: &mut Vec<Option<f64>>,
    p95: &mut Vec<Option<f64>>,
    p99: &mut Vec<Option<f64>>,
    p999: &mut Vec<Option<f64>>,
    tail: &mut Vec<Option<f64>>,
    rfc: &mut Vec<Option<f64>>,
    loss: &mut Vec<Option<f64>>,
    outage: &mut Vec<Option<f64>>,
    m: Option<&TargetMetrics>,
) {
    let us = |v: Option<u32>| v.map(|x| r2(x as f64 / 1000.0));
    p50.push(m.and_then(|x| us(x.rtt_p50_us)));
    p95.push(m.and_then(|x| us(x.rtt_p95_us)));
    p99.push(m.and_then(|x| us(x.rtt_p99_us)));
    p999.push(m.and_then(|x| us(x.rtt_p999_us)));
    tail.push(m.and_then(|x| us(x.tail_jitter_p95_us)));
    rfc.push(m.and_then(|x| us(x.rfc3550_jitter_us)));
    loss.push(m.and_then(|x| x.loss_fraction.map(|v| r2(v * 100.0))));
    outage.push(m.map(|x| r2(x.longest_outage_ms)));
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

fn build_incidents(
    conn: &Connection,
    points: &[TimelinePoint],
    th: &Thresholds,
    cfg: &Config,
    window_from: i64,
    window_to: i64,
) -> Result<Vec<Value>> {
    let prior_window = (12 * 60_000 / ROLLUP_BUCKET_MS) as usize;
    let severity_scale = ROLLUP_BUCKET_MS as f64 / 60_000.0;
    let mut seeds: Vec<IncidentSeed> = Vec::new();
    let mut prior_scores: Vec<f64> = Vec::new();
    for p in points {
        let causes = point_causes(p, th, cfg.target.wan.expected_rtt_ms);
        let mut extra: BTreeSet<&'static str> = BTreeSet::new();
        if let Some(s) = p.score {
            if prior_scores.len() >= 3 {
                if let Some(med) = median(&prior_scores) {
                    if s <= med - 10.0 {
                        extra.insert("low_score");
                    }
                }
            }
        }
        if !causes.is_empty() || !extra.is_empty() {
            let mut all = causes;
            all.extend(extra);
            seeds.push(IncidentSeed {
                bucket_start: p.bucket_start,
                causes: all,
            });
        }
        if let Some(s) = p.score {
            prior_scores.push(s);
            if prior_scores.len() > prior_window {
                prior_scores.remove(0);
            }
        }
    }

    // Merge seeds within two minutes.
    let mut groups: Vec<(i64, i64, BTreeSet<&'static str>)> = Vec::new();
    for s in seeds {
        if let Some(last) = groups.last_mut() {
            if s.bucket_start - last.1 <= 120_000 {
                last.1 = s.bucket_start;
                last.2.extend(s.causes);
                continue;
            }
        }
        groups.push((s.bucket_start, s.bucket_start, s.causes));
    }

    struct Built {
        start: i64,
        end: i64,
        core_start: i64,
        core_end: i64,
        severity: f64,
        worst: Option<f64>,
        causes: BTreeSet<&'static str>,
        peak_wan: Option<f64>,
        peak_gw: Option<f64>,
        max_loss: Option<f64>,
        outage_sec: f64,
        min_rssi: Option<f64>,
        max_retry: Option<f64>,
    }
    let mut built: Vec<Built> = Vec::new();
    for (first_bucket, last_bucket, causes) in groups {
        let core_start = first_bucket;
        let core_end = last_bucket + ROLLUP_BUCKET_MS;
        let start = (core_start - ROLLUP_BUCKET_MS).max(window_from);
        let end = (core_end + ROLLUP_BUCKET_MS).min(window_to);
        let mut worst: Option<f64> = None;
        let mut severity = 0.0;
        let mut peak_wan = None::<f64>;
        let mut peak_gw = None::<f64>;
        let mut max_loss = None::<f64>;
        let mut outage_sec = 0.0f64;
        let mut min_rssi = None::<f64>;
        let mut max_retry = None::<f64>;
        let mut all_causes = causes.clone();
        for p in points
            .iter()
            .filter(|p| p.bucket_start >= first_bucket && p.bucket_start <= last_bucket)
        {
            all_causes.extend(point_causes(p, th, cfg.target.wan.expected_rtt_ms));
            if let Some(s) = p.score {
                worst = Some(worst.map(|x: f64| x.min(s)).unwrap_or(s));
                severity += (100.0 - s).max(0.0) * severity_scale;
            }
            if !p.gw_filtered {
                if let Some(g) = &p.gw {
                    peak_gw = opt_max(peak_gw, g.rtt_p99_us.map(|v| v as f64 / 1000.0));
                    max_loss = opt_max(max_loss, g.loss_fraction.map(|v| v * 100.0));
                    outage_sec = outage_sec.max(g.longest_outage_ms / 1000.0);
                }
            }
            if p.wan_verified {
                if let Some(w) = &p.wan {
                    peak_wan = opt_max(peak_wan, w.rtt_p99_us.map(|v| v as f64 / 1000.0));
                    max_loss = opt_max(max_loss, w.loss_fraction.map(|v| v * 100.0));
                    outage_sec = outage_sec.max(w.longest_outage_ms / 1000.0);
                }
            }
            if let Some(l) = &p.link {
                if l.underlay_wifi {
                    min_rssi = match (min_rssi, l.rssi_p10_dbm) {
                        (Some(a), Some(b)) => Some(a.min(b as f64)),
                        (None, Some(b)) => Some(b as f64),
                        (a, _) => a,
                    };
                    max_retry = opt_max(max_retry, l.retry_fraction.map(|v| v * 100.0));
                }
            }
        }
        severity += 10.0 * outage_sec;
        if max_retry.unwrap_or(0.0) >= 10.0 {
            severity += 10.0;
        }
        if min_rssi.map(|v| v <= -75.0).unwrap_or(false) {
            severity += 10.0;
        }
        built.push(Built {
            start,
            end,
            core_start,
            core_end,
            severity: r2(severity.min(999.0)),
            worst,
            causes: all_causes,
            peak_wan,
            peak_gw,
            max_loss,
            outage_sec: r2(outage_sec),
            min_rssi,
            max_retry,
        });
    }
    built.sort_by(|a, b| {
        b.severity
            .partial_cmp(&a.severity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut out = Vec::new();
    for (idx, b) in built.into_iter().take(10).enumerate() {
        let slice_from = (b.core_start - 60_000).max(window_from);
        let slice_to = (b.core_end + 60_000).min(window_to);
        let raw_probes =
            store::load_probe_samples_between(conn, slice_from, slice_to).unwrap_or_default();
        let slices = build_slices(&raw_probes, slice_from, slice_to);
        let causes: Vec<Value> = b.causes.iter().map(|c| json!(cause_label(c))).collect();
        out.push(json!({
            "id": idx + 1,
            "start": b.start,
            "end": b.end,
            "durationSec": ((b.end - b.start) as f64 / 1000.0).round(),
            "severity": b.severity,
            "worstScore": b.worst,
            "title": incident_title(&b.causes),
            "causes": causes,
            "peakWanRttMs": b.peak_wan.map(r2),
            "peakGwRttMs": b.peak_gw.map(r2),
            "maxLossPct": b.max_loss.map(r2),
            "outageSec": b.outage_sec,
            "minRssiDbm": b.min_rssi.map(r2),
            "maxRetryPct": b.max_retry.map(r2),
            "slices": slices,
        }));
    }
    Ok(out)
}

fn build_slices(
    samples: &[netquality_core::model::ProbeSample],
    from_ms: i64,
    to_ms: i64,
) -> Value {
    // 1-second bins, capped by widening the bin if the incident is very long.
    let span_secs = ((to_ms - from_ms) / 1000).max(1);
    let step = ((span_secs + 599) / 600).max(1);
    #[derive(Default, Clone)]
    struct Bin {
        gw_max: Option<f64>,
        wan_max: Option<f64>,
        gw_lost: u32,
        wan_lost: u32,
    }
    let mut bins: BTreeMap<i64, Bin> = BTreeMap::new();
    for s in samples {
        let sec = s.ts_utc_ms / 1000;
        let key = (sec / step) * step;
        let b = bins.entry(key).or_default();
        let is_gw = s.target == TargetRole::Gateway;
        match s.outcome {
            netquality_core::model::Outcome::Reply => {
                if let Some(rtt) = s.rtt_us {
                    let ms = rtt as f64 / 1000.0;
                    if is_gw {
                        b.gw_max = opt_max(b.gw_max, Some(ms));
                    } else {
                        b.wan_max = opt_max(b.wan_max, Some(ms));
                    }
                }
            }
            o if o.is_lost() => {
                if is_gw {
                    b.gw_lost += 1;
                } else {
                    b.wan_lost += 1;
                }
            }
            _ => {}
        }
    }
    let mut t = Vec::new();
    let mut wan = Vec::new();
    let mut gw = Vec::new();
    let mut wan_lost = Vec::new();
    let mut gw_lost = Vec::new();
    for (sec, b) in bins {
        t.push(sec * 1000);
        wan.push(b.wan_max.map(r2));
        gw.push(b.gw_max.map(r2));
        wan_lost.push(b.wan_lost);
        gw_lost.push(b.gw_lost);
    }
    json!({"t": t, "wanRttMs": wan, "gwRttMs": gw, "wanLost": wan_lost, "gwLost": gw_lost})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escape_breaks_out_of_script_blocks() {
        let raw = "{\"ssid\":\"</script><script>alert(1)</script>\\u2028\"}";
        let escaped = escape_json_for_script(raw);
        assert!(!escaped.contains("</script>"));
        assert!(!escaped.contains('<'));
        assert!(escaped.contains("\\u003c/script>"));
        // The escaped text is still valid JSON with the original value.
        let v: Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(v["ssid"], "</script><script>alert(1)</script>\u{2028}");
    }

    #[test]
    fn rendered_shell_is_self_contained_and_has_no_placeholders() {
        let html = String::from_utf8(render_html("{\"schema\":1}").unwrap()).unwrap();
        assert!(html.contains("default-src 'none'"));
        assert!(html.contains("report-data"));
        assert!(!html.contains("{{REPORT_DATA}}"));
        assert!(!html.contains("{{UPLOT_JS}}"));
        assert!(!html.contains("{{CSP}}"));
        assert!(!html.contains("frame-ancestors")); // only meaningful in the HTTP header, not the meta policy
                                                    // No external resource elements in the shell (links/scripts/images with remote URLs).
        assert!(!html.contains("<script src="));
        assert!(!html.contains("<link rel=\"stylesheet\""));
        assert!(!html.contains("<img "));
    }

    #[test]
    fn timeline_builds_ten_second_buckets() {
        use netquality_core::model::{Outcome, ProbeSample, RouteEpochRow};
        use netquality_core::rollup::TargetAccumulator;

        let path = std::env::temp_dir().join(format!(
            "nq-report-test-{}-{}.db",
            std::process::id(),
            utc_now_ms()
        ));
        let (conn, sid, _) = store::init_database(&path, "test", "cfg").unwrap();
        let last = rollup_start_ms(utc_now_ms()) - ROLLUP_BUCKET_MS;
        let bucket = last - 20 * ROLLUP_BUCKET_MS;
        let mut batch = store::StoreBatch::default();
        batch.epochs.push(RouteEpochRow {
            id: 1,
            session_id: sid,
            started_utc_ms: bucket - 1_000,
            target: TargetRole::Wan,
            target_label: "WAN".into(),
            target_addr: "1.1.1.1".into(),
            ..Default::default()
        });
        batch.verified_epochs.push(1);
        let mut acc = TargetAccumulator::new(bucket, TargetRole::Wan, 1, 1000);
        for seq in 0..10u64 {
            let sample = ProbeSample {
                target: TargetRole::Wan,
                route_epoch_id: 1,
                seq,
                ts_utc_ms: bucket + seq as i64 * 1000,
                sent_mono_us: seq * 1_000_000,
                rtt_us: Some(10_000),
                outcome: Outcome::Reply,
            };
            acc.push(&sample);
            batch.probes.push(sample);
        }
        batch.target_rollups.push(acc.finish());
        store::apply_batch(&conn, &batch).unwrap();

        let shared = Arc::new(Mutex::new(ReportShared::default()));
        let value = build_report_data(
            &conn,
            &Config::default(),
            &LiveSnapshot::default(),
            &path,
            &shared,
        )
        .unwrap();
        assert_eq!(value["timeline"]["bucketMs"], 10_000);
        assert_eq!(value["timeline"]["fineBucketMs"], 1_000);
        assert_eq!(value["timeline"]["fineWindowMs"], 3_600_000);
        let t = value["timeline"]["t"].as_array().unwrap();
        let expected_len = TIMELINE_BUCKETS - FINE_REPLACED_COARSE_BUCKETS as i64 + FINE_BUCKETS;
        assert_eq!(t.len() as i64, expected_len);
        assert_eq!(
            t[1].as_i64().unwrap() - t[0].as_i64().unwrap(),
            ROLLUP_BUCKET_MS
        );
        let n = t.len();
        assert_eq!(
            t[n - 1].as_i64().unwrap() - t[n - 2].as_i64().unwrap(),
            FINE_BUCKET_MS
        );
        assert!(value["timeline"]["score"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.is_number()));
        drop(conn);
        let _ = std::fs::remove_file(&path);
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    #[test]
    fn csp_hashes_ignore_crlf_line_endings() {
        let lf = REPORT_CSS;
        let crlf = REPORT_CSS.replace('\n', "\r\n");
        let cr = REPORT_CSS.replace('\n', "\r");
        assert_eq!(sha256_b64(lf), sha256_b64(&crlf));
        assert_eq!(sha256_b64(lf), sha256_b64(&cr));
        assert_eq!(normalize_newlines(&crlf), lf);
        assert_eq!(normalize_newlines(&cr), lf);
        // The rendered shell is always LF-only even if assets were checked out with CRLF.
        let html = String::from_utf8(render_html("{\"schema\":1}").unwrap()).unwrap();
        assert!(!html.contains('\r'));
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
    }
}

fn method_json(cfg: &Config, th: &Thresholds) -> Value {
    let base = cfg.target.wan.expected_rtt_ms;
    let rows = vec![
        json!({"name": "WAN p99 RTT", "weight": 25, "good": format!("≤ {:.0} ms", base + 5.0), "bad": format!("≥ {:.0} ms", base + 60.0), "note": "Tail latency to the configured target; the median is never used for scoring"}),
        json!({"name": "Gateway p99 RTT", "weight": 10, "good": "≤ 2 ms", "bad": "≥ 25 ms", "note": "Access-link latency budget"}),
        json!({"name": "WAN tail jitter", "weight": 15, "good": "≤ 2 ms", "bad": "≥ 20 ms", "note": "p95 of consecutive |ΔRTT|, not average jitter"}),
        json!({"name": "Gateway tail jitter", "weight": 5, "good": "≤ 1 ms", "bad": "≥ 10 ms", "note": "p95 of consecutive |ΔRTT|"}),
        json!({"name": "WAN loss", "weight": 10, "good": "0%", "bad": "≥ 3%", "note": "Lost / (replies + lost) over the window"}),
        json!({"name": "Gateway loss", "weight": 5, "good": "0%", "bad": "≥ 3%", "note": "Excluded if the gateway is detected as ICMP-filtered"}),
        json!({"name": "Burst outage", "weight": 10, "good": "0 ms", "bad": "≥ 1,000 ms", "note": "Worst consecutive loss run × probe cadence across applicable targets"}),
        json!({"name": "Link signal", "weight": 10, "good": "SNR ≥ 30 dB / RSSI ≥ −55 dBm", "bad": "SNR ≤ 10 dB / RSSI ≤ −80 dBm", "note": "p10 over the window; SNR when available, otherwise RSSI"}),
        json!({"name": "Wi-Fi retry overhead", "weight": 5, "good": "≤ 1%", "bad": "≥ 15%", "note": "Ratio of sums from PHY counter deltas (proxy)"}),
        json!({"name": "Channel busy", "weight": 5, "good": "≤ 20%", "bad": "≥ 70%", "note": "External AP/controller data only; excluded otherwise"}),
    ];
    json!({
        "rows": rows,
        "explanation": "Health ramps linearly from 1 at 'good' to 0 at 'bad'. The reported score is 100 × Σ(weight × health) / Σ(weight) over available, applicable components. Missing NIC features (SNR, retries, utilization) or a non-Wi-Fi egress are renormalized away; measured outages are not. Tail p99, p95 ΔRTT and longest burst are used so averages cannot hide micro-stutters.",
        "caps": [
            "End-of-window offline (no replies from any applicable target) forces 0.".to_string(),
            format!("Loss ≥ {:.0}% or an outage ≥ {:.0} ms in the 5-minute window caps the score at 49.", th.cap_hard_loss * 100.0, th.cap_hard_outage_ms),
            format!("Loss ≥ {:.0}% or an outage ≥ {:.0} ms caps the score at 69.", th.cap_soft_loss * 100.0, th.cap_soft_outage_ms),
            format!("Wi-Fi underlay disconnected ≥ {:.0}% of the window caps the score at 49.", th.link_down_cap_fraction * 100.0),
        ]
    })
}
