//! Probe supervisor and Wi-Fi poller threads.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

use netquality_core::config::Config;
use netquality_core::model::{LinkSample, MonitorEvent, ProbeSample, RouteEpochRow, TargetRole};

use crate::util::utc_now_ms;
use crate::win::icmp::run_ipv4_probe_worker;
use crate::win::route::{resolve_route, resolve_wan_v4, RouteInfo};
use crate::win::wifi::WifiMonitor;

pub enum TelemetryEvent {
    Probe(ProbeSample),
    Link(LinkSample),
    Epoch(RouteEpochRow),
    Route(Option<RouteInfo>),
    Paused(bool),
    Event(MonitorEvent),
}

pub struct TelemetryHandles {
    pub supervisor: JoinHandle<()>,
    pub wifi: JoinHandle<()>,
}

/// Win32 event handle wrapper that may be moved to a worker thread.
#[derive(Clone, Copy)]
struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

impl SendHandle {
    fn raw(self) -> HANDLE {
        self.0
    }
}

fn create_event(manual_reset: bool) -> Option<SendHandle> {
    unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }
        .ok()
        .map(SendHandle)
}

fn signal(h: SendHandle) {
    unsafe {
        let _ = SetEvent(h.0);
    }
}

fn close(h: SendHandle) {
    unsafe {
        let _ = CloseHandle(h.0);
    }
}

struct Worker {
    #[allow(dead_code)]
    role: TargetRole,
    #[allow(dead_code)]
    epoch_id: i64,
    stop: SendHandle,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    fn stop(mut self) {
        signal(self.stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        close(self.stop);
    }
}

fn short_sleep(stop: &AtomicBool, ms: u64) {
    let mut left = ms;
    while left > 0 && !stop.load(Ordering::Relaxed) {
        let step = left.min(100);
        thread::sleep(Duration::from_millis(step));
        left -= step;
    }
}

pub fn spawn_telemetry(
    cfg: Config,
    session_id: i64,
    tx: SyncSender<TelemetryEvent>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    shared_route: Arc<Mutex<Option<RouteInfo>>>,
) -> TelemetryHandles {
    let tx_sup = tx.clone();
    let paused_sup = paused.clone();
    let stop_sup = stop.clone();
    let route_sup = shared_route.clone();
    let cfg_sup = cfg.clone();
    let supervisor = thread::Builder::new()
        .name("nq-probe-sup".into())
        .spawn(move || {
            supervisor_loop(cfg_sup, session_id, tx_sup, paused_sup, stop_sup, route_sup)
        })
        .expect("spawn probe supervisor");

    let tx_wifi = tx;
    let paused_wifi = paused;
    let stop_wifi = stop;
    let route_wifi = shared_route;
    let wifi = thread::Builder::new()
        .name("nq-wifi".into())
        .spawn(move || wifi_loop(cfg, tx_wifi, paused_wifi, stop_wifi, route_wifi))
        .expect("spawn wifi poller");

    TelemetryHandles { supervisor, wifi }
}

fn supervisor_loop(
    cfg: Config,
    session_id: i64,
    tx: SyncSender<TelemetryEvent>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    shared_route: Arc<Mutex<Option<RouteInfo>>>,
) {
    let interval = cfg.monitor.sample_interval_ms;
    let timeout = cfg.monitor.probe_timeout_ms();
    let wan_host = cfg.target.wan.host.clone();
    let wan_label = cfg.target.wan.label.clone();

    let mut wan_ip: Option<Ipv4Addr> = None;
    let mut last_dns_try = 0i64;
    let mut last_route_resolve = 0i64;
    let mut current_key: Option<String> = None;
    let mut workers: Vec<Worker> = Vec::new();
    let mut epoch_seq: i64 = utc_now_ms().saturating_mul(1000);
    let mut was_paused = false;
    let mut announced_pause = false;

    let stop_workers = |workers: &mut Vec<Worker>| {
        for w in workers.drain(..) {
            w.stop();
        }
    };

    while !stop.load(Ordering::Relaxed) {
        let now = utc_now_ms();
        if paused.load(Ordering::Relaxed) {
            if !was_paused {
                was_paused = true;
                stop_workers(&mut workers);
                let _ = tx.try_send(TelemetryEvent::Paused(true));
                if !announced_pause {
                    announced_pause = true;
                    let _ = tx.try_send(TelemetryEvent::Event(MonitorEvent {
                        ts_utc_ms: now,
                        kind: "pause".into(),
                        detail: None,
                    }));
                }
            }
            short_sleep(&stop, 200);
            continue;
        } else if was_paused {
            was_paused = false;
            let _ = tx.try_send(TelemetryEvent::Paused(false));
            let _ = tx.try_send(TelemetryEvent::Event(MonitorEvent {
                ts_utc_ms: now,
                kind: "resume".into(),
                detail: None,
            }));
        }

        // Resolve the WAN hostname (off the probe path) at startup and every 6 hours.
        if wan_ip.is_none() && now - last_dns_try >= 30_000 {
            last_dns_try = now;
            if let Some(v4) = resolve_wan_v4(&wan_host) {
                wan_ip = Some(v4);
            }
        }
        if wan_ip.is_some() && now - last_route_resolve >= 2_000 {
            last_route_resolve = now;
            if now % 21_600_000 < 2_500 {
                if let Some(v4) = resolve_wan_v4(&wan_host) {
                    wan_ip = Some(v4);
                }
            }
            let route = wan_ip.and_then(resolve_route);
            let new_key = route.as_ref().map(|r| r.key.clone());
            if new_key != current_key {
                stop_workers(&mut workers);
                current_key = new_key;
                match route {
                    Some(r) => {
                        {
                            let mut guard = shared_route.lock().unwrap();
                            *guard = Some(r.clone());
                        }
                        let mut new_workers = Vec::new();
                        if let Some(gw) = r.gateway_ip {
                            epoch_seq += 1;
                            let gw_epoch = epoch_seq;
                            let row = make_epoch_row(
                                gw_epoch,
                                session_id,
                                now,
                                TargetRole::Gateway,
                                "Gateway",
                                gw.to_string(),
                                None,
                                &r,
                            );
                            let _ = tx.try_send(TelemetryEvent::Epoch(row));
                            spawn_worker(
                                &tx,
                                &mut new_workers,
                                TargetRole::Gateway,
                                gw_epoch,
                                gw,
                                interval,
                                timeout,
                            );
                        }
                        epoch_seq += 1;
                        let wan_epoch = epoch_seq;
                        let row = make_epoch_row(
                            wan_epoch,
                            session_id,
                            now,
                            TargetRole::Wan,
                            &wan_label,
                            r.wan_ip.to_string(),
                            r.gateway_ip.map(|g| g.to_string()),
                            &r,
                        );
                        let _ = tx.try_send(TelemetryEvent::Epoch(row));
                        spawn_worker(
                            &tx,
                            &mut new_workers,
                            TargetRole::Wan,
                            wan_epoch,
                            r.wan_ip,
                            interval,
                            timeout,
                        );
                        workers = new_workers;
                        let _ = tx.try_send(TelemetryEvent::Route(Some(r.clone())));
                        let detail = format!(
                            "if={} type={} gw={} wan={}",
                            r.if_alias,
                            r.if_type,
                            r.gateway_ip
                                .map(|g| g.to_string())
                                .unwrap_or_else(|| "-".into()),
                            r.wan_ip
                        );
                        let _ = tx.try_send(TelemetryEvent::Event(MonitorEvent {
                            ts_utc_ms: now,
                            kind: "route_change".into(),
                            detail: Some(detail),
                        }));
                    }
                    None => {
                        {
                            let mut guard = shared_route.lock().unwrap();
                            *guard = None;
                        }
                        let _ = tx.try_send(TelemetryEvent::Route(None));
                        let _ = tx.try_send(TelemetryEvent::Event(MonitorEvent {
                            ts_utc_ms: now,
                            kind: "route_lost".into(),
                            detail: None,
                        }));
                    }
                }
            }
        }
        short_sleep(&stop, 200);
    }

    stop_workers(&mut workers);
    {
        let mut guard = shared_route.lock().unwrap();
        *guard = None;
    }
}

fn make_epoch_row(
    id: i64,
    session_id: i64,
    started_utc_ms: i64,
    target: TargetRole,
    label: &str,
    addr: String,
    next_hop: Option<String>,
    r: &RouteInfo,
) -> RouteEpochRow {
    RouteEpochRow {
        id,
        session_id,
        started_utc_ms,
        target,
        target_label: label.to_string(),
        target_addr: addr,
        next_hop,
        src_addr: r.local_ip.map(|v| v.to_string()),
        if_index: r.if_index,
        if_alias: r.if_alias.clone(),
        if_type: r.if_type,
        verified: false,
    }
}

fn spawn_worker(
    tx: &SyncSender<TelemetryEvent>,
    workers: &mut Vec<Worker>,
    role: TargetRole,
    epoch_id: i64,
    addr: Ipv4Addr,
    interval_ms: u32,
    timeout_ms: u32,
) {
    let Some(stop) = create_event(true) else {
        return;
    };
    let tx = tx.clone();
    let name = match role {
        TargetRole::Gateway => "nq-probe-gw",
        TargetRole::Wan => "nq-probe-wan",
    };
    let join = thread::Builder::new().name(name.into()).spawn(move || {
        run_ipv4_probe_worker(
            role,
            epoch_id,
            addr,
            interval_ms,
            timeout_ms,
            stop.raw(),
            |s| {
                let _ = tx.try_send(TelemetryEvent::Probe(s));
            },
        );
    });
    match join {
        Ok(j) => workers.push(Worker {
            role,
            epoch_id,
            stop,
            join: Some(j),
        }),
        Err(_) => close(stop),
    }
}

fn wifi_loop(
    cfg: Config,
    tx: SyncSender<TelemetryEvent>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    shared_route: Arc<Mutex<Option<RouteInfo>>>,
) {
    let mut monitor = match WifiMonitor::open() {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.try_send(TelemetryEvent::Event(MonitorEvent {
                ts_utc_ms: utc_now_ms(),
                kind: "wifi_error".into(),
                detail: Some(e),
            }));
            return;
        }
    };
    let poll_ms = cfg.monitor.wifi_poll_ms.max(500) as u64;
    let identity_ms = cfg.monitor.identity_poll_ms;
    while !stop.load(Ordering::Relaxed) {
        if !paused.load(Ordering::Relaxed) {
            let underlay = shared_route
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|r| r.underlay_wifi))
                .unwrap_or(false);
            let now = utc_now_ms();
            let s = monitor.poll(now, cfg.monitor.wifi_poll_ms, identity_ms, underlay);
            let _ = tx.try_send(TelemetryEvent::Link(s));
        }
        short_sleep(&stop, poll_ms);
    }
}
