//! Aggregates telemetry into live windows, 10-second rollups and SQLite batches.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use netquality_core::config::Config;
use netquality_core::model::{
    ConnectivityState, LinkSample, Outcome, ProbeSample, RouteEpochRow, TargetRole,
};
use netquality_core::rollup::{LinkAccumulator, TargetAccumulator, TargetRollup};
use netquality_core::score::{
    compute_score, exact_link_metrics, exact_target_metrics, ScoreInput, ScoreResult, TargetInput,
    Thresholds,
};

use crate::state::{LiveSnapshot, ReportShared};
use crate::store::{StoreBatch, StoreMsg};
use crate::telemetry::TelemetryEvent;
use crate::util::{mono_us, rollup_start_ms, utc_now_ms, ROLLUP_BUCKET_MS};
use crate::win::route::RouteInfo;

pub struct AggregatorHandles {
    pub thread: JoinHandle<()>,
}

struct EpochInfo {
    verified: bool,
}

pub fn spawn_aggregator(
    cfg: Config,
    rx: Receiver<TelemetryEvent>,
    store_tx: SyncSender<StoreMsg>,
    live: Arc<Mutex<Arc<LiveSnapshot>>>,
    report: Arc<Mutex<ReportShared>>,
    stop: Arc<AtomicBool>,
) -> AggregatorHandles {
    let thread = thread::Builder::new()
        .name("nq-aggregator".into())
        .spawn(move || aggregator_loop(cfg, rx, store_tx, live, report, stop))
        .expect("spawn aggregator");
    AggregatorHandles { thread }
}

struct Agg {
    cfg: Config,
    thresholds: Thresholds,
    rx: Receiver<TelemetryEvent>,
    store_tx: SyncSender<StoreMsg>,
    live: Arc<Mutex<Arc<LiveSnapshot>>>,
    #[allow(dead_code)]
    report: Arc<Mutex<ReportShared>>,
    paused: bool,
    route: Option<RouteInfo>,
    epochs: HashMap<i64, EpochInfo>,
    current_epoch: [Option<i64>; 2],
    probes: [VecDeque<ProbeSample>; 2],
    links: VecDeque<LinkSample>,
    target_accs: [Option<TargetAccumulator>; 2],
    link_acc: Option<LinkAccumulator>,
    batch: StoreBatch,
    pending_verified: Vec<i64>,
    last_publish: Instant,
    last_flush: Instant,
    last_persisted_link: Option<LinkSample>,
}

fn aggregator_loop(
    cfg: Config,
    rx: Receiver<TelemetryEvent>,
    store_tx: SyncSender<StoreMsg>,
    live: Arc<Mutex<Arc<LiveSnapshot>>>,
    report: Arc<Mutex<ReportShared>>,
    stop: Arc<AtomicBool>,
) {
    let thresholds = Thresholds::with_wan_baseline(cfg.target.wan.expected_rtt_ms);
    let mut agg = Agg {
        cfg,
        thresholds,
        rx,
        store_tx,
        live,
        report,
        paused: false,
        route: None,
        epochs: HashMap::new(),
        current_epoch: [None, None],
        probes: [VecDeque::new(), VecDeque::new()],
        links: VecDeque::new(),
        target_accs: [None, None],
        link_acc: None,
        batch: StoreBatch::default(),
        pending_verified: Vec::new(),
        last_publish: Instant::now() - Duration::from_secs(10),
        last_flush: Instant::now() - Duration::from_secs(10),
        last_persisted_link: None,
    };
    agg.publish();
    loop {
        let stopping = stop.load(Ordering::Relaxed);
        let wait = if stopping {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(50)
        };
        match agg.rx.recv_timeout(wait) {
            Ok(ev) => {
                agg.handle(ev);
                // Drain quickly available events before periodic work.
                let mut n = 0;
                while n < 512 {
                    match agg.rx.try_recv() {
                        Ok(ev) => agg.handle(ev),
                        Err(_) => break,
                    }
                    n += 1;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now_utc = utc_now_ms();
        agg.close_due_rollups(now_utc);
        if !agg.paused && agg.last_publish.elapsed() >= Duration::from_secs(1) {
            agg.publish();
        }
        if agg.last_flush.elapsed() >= Duration::from_secs(2) || stop.load(Ordering::Relaxed) {
            agg.flush_batch();
        }
        if stop.load(Ordering::Relaxed) {
            // Give queued events one final drain, then close and flush.
            while let Ok(ev) = agg.rx.try_recv() {
                agg.handle(ev);
            }
            break;
        }
    }
    for role in [TargetRole::Gateway, TargetRole::Wan] {
        agg.finish_target_acc(role);
    }
    if let Some(a) = agg.link_acc.take() {
        agg.batch.link_rollups.push(a.finish());
    }
    agg.flush_batch();
}

impl Agg {
    fn handle(&mut self, ev: TelemetryEvent) {
        match ev {
            TelemetryEvent::Probe(s) => self.on_probe(s),
            TelemetryEvent::Link(s) => self.on_link(s),
            TelemetryEvent::Epoch(row) => self.on_epoch(row),
            TelemetryEvent::Route(r) => self.on_route(r),
            TelemetryEvent::Paused(p) => self.on_paused(p),
            TelemetryEvent::Event(ev) => self.batch.events.push(ev),
        }
    }

    fn on_epoch(&mut self, row: RouteEpochRow) {
        let role = row.target;
        // Close the previous accumulator before switching route epochs.
        self.finish_target_acc(role);
        self.current_epoch[role.index()] = Some(row.id);
        self.epochs.insert(
            row.id,
            EpochInfo {
                verified: row.verified,
            },
        );
        self.batch.epochs.push(row);
        // A route epoch restarts the live 5-minute score window.
        self.probes[role.index()].clear();
        self.links.clear();
        self.last_persisted_link = None;
    }

    fn on_route(&mut self, r: Option<RouteInfo>) {
        match r {
            Some(route) => {
                self.route = Some(route);
            }
            None => {
                for role in [TargetRole::Gateway, TargetRole::Wan] {
                    self.finish_target_acc(role);
                    self.probes[role.index()].clear();
                    self.current_epoch[role.index()] = None;
                }
                self.links.clear();
                self.last_persisted_link = None;
                self.route = None;
            }
        }
    }

    fn on_paused(&mut self, p: bool) {
        self.paused = p;
        if p {
            // Do not emit partial rollups for a paused interval; raw samples remain
            // and the gap is explicit. Resume starts a fresh live window.
            self.target_accs = [None, None];
            self.link_acc = None;
            self.probes = [VecDeque::new(), VecDeque::new()];
            self.links.clear();
            self.flush_batch();
            self.publish();
        } else {
            self.last_publish = Instant::now() - Duration::from_secs(10);
        }
    }

    fn on_probe(&mut self, s: ProbeSample) {
        let role = s.target;
        if self.current_epoch[role.index()] != Some(s.route_epoch_id) {
            return;
        }
        // Mark epoch verified on the first reply.
        if s.outcome == Outcome::Reply {
            if let Some(info) = self.epochs.get_mut(&s.route_epoch_id) {
                if !info.verified {
                    info.verified = true;
                    self.pending_verified.push(s.route_epoch_id);
                }
            }
        }

        let bucket = rollup_start_ms(s.ts_utc_ms);
        let need_new = match &self.target_accs[role.index()] {
            Some(a) => a.bucket_utc_ms() != bucket || a.route_epoch_id() != s.route_epoch_id,
            None => true,
        };
        if need_new {
            self.finish_target_acc(role);
            self.target_accs[role.index()] = Some(TargetAccumulator::new(
                bucket,
                role,
                s.route_epoch_id,
                self.cfg.monitor.sample_interval_ms,
            ));
        }
        if let Some(a) = self.target_accs[role.index()].as_mut() {
            a.push(&s);
        }
        self.probes[role.index()].push_back(s.clone());
        self.batch.probes.push(s);
    }

    fn on_link(&mut self, s: LinkSample) {
        let bucket = rollup_start_ms(s.ts_utc_ms);
        let need_new = match &self.link_acc {
            Some(a) => a.bucket_utc_ms() != bucket,
            None => true,
        };
        if need_new {
            if let Some(a) = self.link_acc.take() {
                self.batch.link_rollups.push(a.finish());
            }
            self.link_acc = Some(LinkAccumulator::new(bucket));
        }
        if let Some(a) = self.link_acc.as_mut() {
            a.push(&s);
        }
        self.links.push_back(s.clone());
        self.last_persisted_link = Some(s.clone());
        self.batch.links.push(s);
    }

    fn finish_target_acc(&mut self, role: TargetRole) -> Option<TargetRollup> {
        let acc = self.target_accs[role.index()].take()?;
        let r = acc.finish();
        self.batch.target_rollups.push(r.clone());
        Some(r)
    }

    fn close_due_rollups(&mut self, now_utc: i64) {
        let close_after = ROLLUP_BUCKET_MS + 1_000;
        for role in [TargetRole::Gateway, TargetRole::Wan] {
            let due = self.target_accs[role.index()]
                .as_ref()
                .map(|a| a.bucket_utc_ms() + close_after <= now_utc)
                .unwrap_or(false);
            if due {
                self.finish_target_acc(role);
            }
        }
        let link_due = self
            .link_acc
            .as_ref()
            .map(|a| a.bucket_utc_ms() + close_after <= now_utc)
            .unwrap_or(false);
        if link_due {
            if let Some(a) = self.link_acc.take() {
                self.batch.link_rollups.push(a.finish());
            }
        }
    }

    fn flush_batch(&mut self) {
        if !self.pending_verified.is_empty() {
            self.batch
                .verified_epochs
                .append(&mut self.pending_verified);
        }
        self.last_flush = Instant::now();
        if self.batch.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.batch);
        match self.store_tx.try_send(StoreMsg::Batch(batch)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                eprintln!("netquality: store queue full; dropping telemetry batch");
            }
            Err(TrySendError::Disconnected(_)) => {
                eprintln!("netquality: store writer stopped");
            }
        }
    }

    fn publish(&mut self) {
        self.last_publish = Instant::now();
        let now_utc = utc_now_ms();
        let now_mono = mono_us();
        let window_ms = self.cfg.monitor.live_window_ms;
        let window_us = window_ms.saturating_mul(1000);
        let interval_ms = self.cfg.monitor.sample_interval_ms;

        let mut snapshot = LiveSnapshot {
            captured_at_utc_ms: now_utc,
            paused: self.paused,
            ..Default::default()
        };

        if let Some(r) = &self.route {
            snapshot.route_text = Some(if r.is_vpn {
                format!("VPN / {} (type {})", r.if_alias, r.if_type)
            } else {
                format!(
                    "{} ({})",
                    r.if_alias,
                    if r.is_wifi { "Wi-Fi" } else { "other" }
                )
            });
            snapshot.underlay_wifi = r.underlay_wifi;
            snapshot.is_vpn = r.is_vpn;
        }

        if self.paused {
            snapshot.state = ConnectivityState::Paused;
            self.store_snapshot(snapshot);
            return;
        }

        // Prune live rings by active/rolling window.
        for role in TargetRole::ALL {
            let ring = &mut self.probes[role.index()];
            while let Some(front) = ring.front() {
                if now_mono.saturating_sub(front.sent_mono_us) > window_us {
                    ring.pop_front();
                } else {
                    break;
                }
            }
        }
        let link_cut = now_utc - window_ms as i64;
        while let Some(front) = self.links.front() {
            if front.ts_utc_ms < link_cut {
                self.links.pop_front();
            } else {
                break;
            }
        }

        let mut metrics: [Option<netquality_core::score::TargetMetrics>; 2] = [None, None];
        for role in TargetRole::ALL {
            let ring = &mut self.probes[role.index()];
            ring.make_contiguous();
            let data = ring.as_slices().0;
            if !data.is_empty() {
                metrics[role.index()] = Some(exact_target_metrics(data, interval_ms));
            }
        }

        let gw_metrics = metrics[TargetRole::Gateway.index()].clone();
        let wan_metrics = metrics[TargetRole::Wan.index()].clone();

        let gw_epoch = self.current_epoch[TargetRole::Gateway.index()];
        let wan_epoch = self.current_epoch[TargetRole::Wan.index()];
        let gw_verified = gw_epoch
            .and_then(|id| self.epochs.get(&id))
            .map(|e| e.verified)
            .unwrap_or(false);
        let wan_verified = wan_epoch
            .and_then(|id| self.epochs.get(&id))
            .map(|e| e.verified)
            .unwrap_or(false);

        let gw_metrics_data = gw_metrics.as_ref();
        let gateway_filtered = gw_epoch.is_some()
            && wan_verified
            && gw_metrics_data
                .map(|m| m.replies == 0 && m.lost > 0)
                .unwrap_or(false)
            && wan_metrics
                .as_ref()
                .map(|m| m.replies >= 10)
                .unwrap_or(false);

        let wan_ok_metrics = if wan_verified {
            wan_metrics.clone()
        } else {
            None
        };

        let gateway_input = TargetInput {
            configured: gw_epoch.is_some(),
            verified: gw_verified,
            filtered: gateway_filtered,
            expected_attempts: gw_metrics_data.map(|m| m.attempts).unwrap_or(0),
            metrics: gw_metrics.clone(),
        };
        let wan_input = TargetInput {
            configured: wan_epoch.is_some(),
            verified: wan_verified,
            filtered: false,
            expected_attempts: wan_metrics.as_ref().map(|m| m.attempts).unwrap_or(0),
            metrics: wan_metrics.clone(),
        };

        // Link live metrics only if the Wi-Fi link currently underlies the egress route.
        let underlay = self
            .route
            .as_ref()
            .map(|r| r.underlay_wifi)
            .unwrap_or(false);
        self.links.make_contiguous();
        let link_data = self.links.as_slices().0;
        let link_metrics = if underlay && !link_data.is_empty() {
            Some(exact_link_metrics(link_data, true))
        } else {
            None
        };

        // Recent state: look at the last max(3 intervals, 3 s).
        let recent_us = ((interval_ms as u64 * 3).max(3_000)) * 1000;
        let mut recent_replies = 0u32;
        let mut recent_lost = 0u32;
        let mut recent_attempts = 0u32;
        for role in TargetRole::ALL {
            let epoch = self.current_epoch[role.index()];
            let verified = epoch
                .and_then(|id| self.epochs.get(&id))
                .map(|e| e.verified)
                .unwrap_or(false);
            if !verified {
                continue;
            }
            for s in &self.probes[role.index()] {
                if now_mono.saturating_sub(s.sent_mono_us) <= recent_us {
                    recent_attempts += 1;
                    match s.outcome {
                        Outcome::Reply => recent_replies += 1,
                        o if o.is_lost() => recent_lost += 1,
                        _ => {}
                    }
                }
            }
        }
        let recent_loss = if recent_replies + recent_lost > 0 {
            recent_lost as f64 / (recent_replies + recent_lost) as f64
        } else {
            0.0
        };
        let state = if self.route.is_none() {
            if self.epochs.is_empty() {
                ConnectivityState::Warming
            } else {
                ConnectivityState::Offline
            }
        } else if recent_replies > 0 {
            if recent_loss < 0.02 {
                ConnectivityState::Online
            } else {
                ConnectivityState::Degraded
            }
        } else if recent_attempts >= 3 {
            ConnectivityState::Offline
        } else {
            ConnectivityState::Warming
        };

        let max_attempts = metrics
            .iter()
            .flatten()
            .map(|m| m.attempts)
            .max()
            .unwrap_or(0);
        let active_ms = ((max_attempts as u64).saturating_mul(interval_ms as u64)).min(window_ms);

        let mut external_busy_available = false;
        if let Some(lm) = &link_metrics {
            external_busy_available = lm.busy_p90_pct.is_some();
        }

        let input = ScoreInput {
            gateway: gateway_input,
            wan: wan_input,
            link: link_metrics,
            external_busy_available,
            state,
            window_ms,
            active_monitored_ms: active_ms,
            expected_rtt_ms: self.cfg.target.wan.expected_rtt_ms,
        };
        let result: ScoreResult = compute_score(&input, &self.thresholds);

        snapshot.state = result.state;
        snapshot.score = Some(result);
        snapshot.gateway_p99_us = gw_metrics.as_ref().and_then(|m| m.rtt_p99_us);
        snapshot.wan_p99_us = wan_ok_metrics.as_ref().and_then(|m| m.rtt_p99_us);
        let loss_source = wan_ok_metrics
            .as_ref()
            .and_then(|m| m.loss_fraction)
            .or_else(|| gw_metrics.as_ref().and_then(|m| m.loss_fraction));
        snapshot.loss_pct = loss_source.map(|v| v * 100.0);
        if state == ConnectivityState::Offline {
            snapshot.loss_pct = Some(100.0);
        }
        snapshot.wan_verified = wan_verified;
        snapshot.gateway_filtered = gateway_filtered;
        if let Some(l) = &self.last_persisted_link {
            snapshot.rssi_dbm = l.rssi_dbm;
        }
        self.store_snapshot(snapshot);
    }

    fn store_snapshot(&self, snapshot: LiveSnapshot) {
        if let Ok(mut guard) = self.live.lock() {
            *guard = Arc::new(snapshot);
        }
    }
}
