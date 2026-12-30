//! ICMPv4 probe worker using the unprivileged Windows ICMP helper API.
//!
//! One worker owns up to 8 in-flight requests, each with its own event and
//! reply buffer, and emits samples strictly in sequence order.

use std::collections::BTreeMap;
use std::mem::size_of;
use std::net::Ipv4Addr;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, WAIT_EVENT};
use windows::Win32::NetworkManagement::IpHelper::{
    IcmpCloseHandle, IcmpCreateFile, IcmpParseReplies, IcmpSendEcho2, ICMP_ECHO_REPLY,
    IP_BAD_DESTINATION, IP_DEST_HOST_UNREACHABLE, IP_DEST_NET_UNREACHABLE,
    IP_DEST_PORT_UNREACHABLE, IP_DEST_PROT_UNREACHABLE, IP_REQ_TIMED_OUT, IP_SUCCESS,
    IP_TTL_EXPIRED_REASSEM, IP_TTL_EXPIRED_TRANSIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, ResetEvent, SetWaitableTimer, WaitForMultipleObjects,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

use netquality_core::model::{Outcome, ProbeSample, TargetRole};

use crate::util::{mono_us, utc_now_ms};

const REQ_LEN: usize = 32;

struct Pending {
    seq: u64,
    sent_mono_us: u64,
    sent_utc_ms: i64,
}

struct Slot {
    event: HANDLE,
    buf: Vec<u64>,
    buf_bytes: u32,
    req: [u8; REQ_LEN],
    pending: Option<Pending>,
}

fn classify_status(status: u32) -> Outcome {
    match status {
        IP_SUCCESS => Outcome::Reply,
        IP_REQ_TIMED_OUT => Outcome::Timeout,
        IP_DEST_HOST_UNREACHABLE
        | IP_DEST_NET_UNREACHABLE
        | IP_DEST_PORT_UNREACHABLE
        | IP_DEST_PROT_UNREACHABLE
        | IP_TTL_EXPIRED_TRANSIT
        | IP_TTL_EXPIRED_REASSEM
        | IP_BAD_DESTINATION => Outcome::Unreachable,
        _ => Outcome::LocalError,
    }
}

fn classify_sync_error(err: u32) -> Outcome {
    match err {
        1231 | 1232 | 1234 => Outcome::NoRoute, // network/host/netname unreachable
        IP_REQ_TIMED_OUT => Outcome::Timeout,
        x if classify_status(x) == Outcome::Unreachable => Outcome::Unreachable,
        _ => Outcome::LocalError,
    }
}

fn parse_slot(slot: &Slot, dest: Ipv4Addr) -> Option<(Outcome, Option<u32>)> {
    let count = unsafe { IcmpParseReplies(slot.buf.as_ptr() as *mut _, slot.buf_bytes) };
    if count == 0 {
        let err = unsafe { GetLastError() }.0;
        return Some((classify_sync_error(err), None));
    }
    let reply = unsafe { *(slot.buf.as_ptr() as *const ICMP_ECHO_REPLY) };
    let outcome = classify_status(reply.Status);
    if outcome == Outcome::Reply {
        let expected = u32::from_ne_bytes(dest.octets());
        if reply.Address != expected {
            return Some((Outcome::LocalError, None));
        }
    }
    let p = slot.pending.as_ref()?;
    let rtt = if outcome == Outcome::Reply {
        let now = mono_us();
        Some(now.saturating_sub(p.sent_mono_us).min(u32::MAX as u64) as u32)
    } else {
        None
    };
    Some((outcome, rtt))
}

/// One synchronous probe, used by `--diagnose` and tests. Never call from the UI thread of a running app.
pub fn probe_once_ipv4(
    role: TargetRole,
    epoch_id: i64,
    seq: u64,
    dest: Ipv4Addr,
    timeout_ms: u32,
) -> ProbeSample {
    let sent_utc = utc_now_ms();
    let sent_mono = mono_us();
    let icmp = match unsafe { IcmpCreateFile() } {
        Ok(h) => h,
        Err(_) => return ProbeSample::gap(role, epoch_id, seq, sent_utc, sent_mono),
    };
    let reply_bytes = (size_of::<ICMP_ECHO_REPLY>() + REQ_LEN + 8 + 7) & !7;
    let mut buf = vec![0u64; reply_bytes / 8];
    let mut req = [0u8; REQ_LEN];
    req[0..8].copy_from_slice(&seq.to_le_bytes());
    let ret = unsafe {
        IcmpSendEcho2(
            icmp,
            None,
            None,
            None,
            u32::from_ne_bytes(dest.octets()),
            req.as_ptr().cast(),
            REQ_LEN as u16,
            None,
            buf.as_mut_ptr().cast(),
            reply_bytes as u32,
            timeout_ms,
        )
    };
    let sample = if ret > 0 {
        let reply = unsafe { *(buf.as_ptr() as *const ICMP_ECHO_REPLY) };
        let outcome = classify_status(reply.Status);
        let rtt = (outcome == Outcome::Reply)
            .then(|| mono_us().saturating_sub(sent_mono).min(u32::MAX as u64) as u32);
        ProbeSample {
            target: role,
            route_epoch_id: epoch_id,
            seq,
            ts_utc_ms: sent_utc,
            sent_mono_us: sent_mono,
            rtt_us: rtt,
            outcome,
        }
    } else {
        let err = unsafe { GetLastError() }.0;
        ProbeSample {
            target: role,
            route_epoch_id: epoch_id,
            seq,
            ts_utc_ms: sent_utc,
            sent_mono_us: sent_mono,
            rtt_us: None,
            outcome: classify_sync_error(err),
        }
    };
    let _ = unsafe { IcmpCloseHandle(icmp) };
    sample
}

/// Run the probe loop until `stop` is signaled. Emits samples in seq order.
/// Must be called on its own thread; it blocks on Win32 events.
pub fn run_ipv4_probe_worker<F: FnMut(ProbeSample)>(
    role: TargetRole,
    epoch_id: i64,
    dest: Ipv4Addr,
    interval_ms: u32,
    timeout_ms: u32,
    stop: HANDLE,
    mut emit: F,
) {
    let interval_us = (interval_ms.max(1) as u64) * 1000;
    let n_slots = (((timeout_ms + interval_ms - 1) / interval_ms.max(1)) as usize + 1).clamp(2, 8);
    let dest_u32 = u32::from_ne_bytes(dest.octets());
    let reply_bytes = (size_of::<ICMP_ECHO_REPLY>() + REQ_LEN + 8 + 7) & !7;
    let words = reply_bytes / 8;

    let icmp = match unsafe { IcmpCreateFile() } {
        Ok(h) => h,
        Err(_) => {
            // No probe can ever be sent: emit a short gap burst so aggregator coverage reflects it.
            for seq in 0..3u64 {
                emit(ProbeSample::gap(
                    role,
                    epoch_id,
                    seq,
                    utc_now_ms(),
                    mono_us(),
                ));
            }
            return;
        }
    };

    let timer = match unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    } {
        Ok(h) => h,
        Err(_) => {
            let _ = unsafe { IcmpCloseHandle(icmp) };
            emit(ProbeSample::gap(role, epoch_id, 0, utc_now_ms(), mono_us()));
            return;
        }
    };

    let mut slots: Vec<Slot> = Vec::with_capacity(n_slots);
    for _ in 0..n_slots {
        match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
            Ok(event) => slots.push(Slot {
                event,
                buf: vec![0u64; words],
                buf_bytes: reply_bytes as u32,
                req: [0u8; REQ_LEN],
                pending: None,
            }),
            Err(_) => break,
        }
    }
    if slots.is_empty() {
        unsafe {
            let _ = CloseHandle(timer);
            let _ = IcmpCloseHandle(icmp);
        }
        emit(ProbeSample::gap(role, epoch_id, 0, utc_now_ms(), mono_us()));
        return;
    }

    let mut handles: Vec<HANDLE> = Vec::with_capacity(2 + slots.len());
    handles.push(stop);
    handles.push(timer);
    for s in &slots {
        handles.push(s.event);
    }

    let start_us = mono_us();
    let mut next_tick_us = start_us;
    let mut seq_next: u64 = 0;
    let mut next_emit: u64 = 0;
    let mut results: BTreeMap<u64, ProbeSample> = BTreeMap::new();

    let drain = |results: &mut BTreeMap<u64, ProbeSample>, next_emit: &mut u64, emit: &mut F| {
        while let Some(s) = results.remove(next_emit) {
            emit(s);
            *next_emit += 1;
        }
    };

    'outer: loop {
        // Dispatch any due tick(s). If we fell behind by a full interval, record
        // skipped ticks as gaps instead of catch-up bursts.
        loop {
            let now = mono_us();
            if now < next_tick_us {
                break;
            }
            let late = now - next_tick_us;
            if late >= interval_us {
                // Record up to 32 missed ticks as explicit gaps; then jump the schedule
                // forward instead of flooding the channel after a long suspend/hibernate.
                let missed = (late / interval_us).min(32);
                for _ in 0..missed {
                    let seq = seq_next;
                    seq_next += 1;
                    results.insert(
                        seq,
                        ProbeSample::gap(role, epoch_id, seq, utc_now_ms(), now),
                    );
                    next_tick_us += interval_us;
                }
                if now.saturating_sub(next_tick_us) >= interval_us {
                    let skip = (now - next_tick_us) / interval_us;
                    next_tick_us = next_tick_us.saturating_add(skip.saturating_mul(interval_us));
                }
            }
            let seq = seq_next;
            seq_next += 1;
            let free = slots.iter().position(|s| s.pending.is_none());
            if let Some(si) = free {
                let slot = &mut slots[si];
                let _ = unsafe { ResetEvent(slot.event) };
                slot.req[0..8].copy_from_slice(&seq.to_le_bytes());
                let sent_mono = mono_us();
                let sent_utc = utc_now_ms();
                slot.pending = Some(Pending {
                    seq,
                    sent_mono_us: sent_mono,
                    sent_utc_ms: sent_utc,
                });
                let ret = unsafe {
                    IcmpSendEcho2(
                        icmp,
                        Some(slot.event),
                        None,
                        None,
                        dest_u32,
                        slot.req.as_ptr().cast(),
                        REQ_LEN as u16,
                        None,
                        slot.buf.as_mut_ptr().cast(),
                        slot.buf_bytes,
                        timeout_ms,
                    )
                };
                if ret == 0 {
                    let err = unsafe { GetLastError() }.0;
                    if err != 997 {
                        // 997 = ERROR_IO_PENDING; anything else is an immediate local/network error.
                        slot.pending = None;
                        let o = classify_sync_error(err);
                        results.insert(
                            seq,
                            ProbeSample {
                                target: role,
                                route_epoch_id: epoch_id,
                                seq,
                                ts_utc_ms: sent_utc,
                                sent_mono_us: sent_mono,
                                rtt_us: None,
                                outcome: o,
                            },
                        );
                    }
                } else {
                    // Rare synchronous completion.
                    let parsed = parse_slot(slot, dest);
                    slot.pending = None;
                    let (outcome, rtt) = parsed.unwrap_or((Outcome::LocalError, None));
                    results.insert(
                        seq,
                        ProbeSample {
                            target: role,
                            route_epoch_id: epoch_id,
                            seq,
                            ts_utc_ms: sent_utc,
                            sent_mono_us: sent_mono,
                            rtt_us: rtt,
                            outcome,
                        },
                    );
                }
            } else {
                results.insert(
                    seq,
                    ProbeSample::gap(role, epoch_id, seq, utc_now_ms(), now),
                );
            }
            next_tick_us += interval_us;
        }

        drain(&mut results, &mut next_emit, &mut emit);

        // Arm the one-shot high-resolution timer for the next tick.
        let now = mono_us();
        let remain_us = next_tick_us.saturating_sub(now).max(1);
        let due: i64 = -((remain_us as i64) * 10).max(1);
        let armed = unsafe { SetWaitableTimer(timer, &due, 0, None, None, false) };
        if armed.is_err() {
            // Fall back to a short finite wait if the timer cannot be armed.
        }
        let wait_ms = if armed.is_ok() { INFINITE } else { 10 };
        let w: WAIT_EVENT = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
        let code = w.0;

        if code == 0 {
            break 'outer; // stop event
        }
        if code == 1 {
            continue; // timer -> next tick
        }
        let slot_idx = code.wrapping_sub(2) as usize;
        if slot_idx < slots.len() {
            let slot = &mut slots[slot_idx];
            if slot.pending.is_some() {
                let parsed = parse_slot(slot, dest);
                if let Some(p) = slot.pending.take() {
                    let (outcome, rtt) = parsed.unwrap_or((Outcome::LocalError, None));
                    results.insert(
                        p.seq,
                        ProbeSample {
                            target: role,
                            route_epoch_id: epoch_id,
                            seq: p.seq,
                            ts_utc_ms: p.sent_utc_ms,
                            sent_mono_us: p.sent_mono_us,
                            rtt_us: rtt,
                            outcome,
                        },
                    );
                }
            }
        } else if code == 0xFFFF_FFFF {
            // WAIT_FAILED: avoid a busy loop.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    // Flush every still-open sequence as gaps; completed out-of-order replies
    // that arrived before stop are preserved.
    while next_emit < seq_next {
        let s = results.remove(&next_emit).unwrap_or_else(|| {
            ProbeSample::gap(role, epoch_id, next_emit, utc_now_ms(), mono_us())
        });
        emit(s);
        next_emit += 1;
    }

    unsafe {
        for s in &slots {
            let _ = CloseHandle(s.event);
        }
        let _ = CloseHandle(timer);
        let _ = IcmpCloseHandle(icmp);
    }
}
