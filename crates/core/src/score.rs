use crate::model::{ConnectivityState, LinkSample, Outcome, ProbeSample};
use crate::stats::{quantile_u32, rfc3550_step};
use serde::Serialize;

pub const W_WAN_P99: u32 = 25;
pub const W_GW_P99: u32 = 10;
pub const W_WAN_JITTER: u32 = 15;
pub const W_GW_JITTER: u32 = 5;
pub const W_WAN_LOSS: u32 = 10;
pub const W_GW_LOSS: u32 = 5;
pub const W_BURST: u32 = 10;
pub const W_SIGNAL: u32 = 10;
pub const W_RETRY: u32 = 5;
pub const W_BUSY: u32 = 5;

#[derive(Clone, Debug)]
pub struct Thresholds {
    pub wan_p99_good_us: f64,
    pub wan_p99_bad_us: f64,
    pub gw_p99_good_us: f64,
    pub gw_p99_bad_us: f64,
    pub wan_jitter_good_us: f64,
    pub wan_jitter_bad_us: f64,
    pub gw_jitter_good_us: f64,
    pub gw_jitter_bad_us: f64,
    pub loss_good: f64,
    pub loss_bad: f64,
    pub burst_good_ms: f64,
    pub burst_bad_ms: f64,
    pub snr_good_db: f64,
    pub snr_bad_db: f64,
    pub rssi_good_dbm: f64,
    pub rssi_bad_dbm: f64,
    pub retry_good: f64,
    pub retry_bad: f64,
    pub busy_good_pct: f64,
    pub busy_bad_pct: f64,
    pub cap_soft_score: f64,
    pub cap_hard_score: f64,
    pub cap_hard_loss: f64,
    pub cap_soft_loss: f64,
    pub cap_hard_outage_ms: f64,
    pub cap_soft_outage_ms: f64,
    pub link_down_cap_fraction: f64,
}

impl Thresholds {
    pub fn with_wan_baseline(expected_rtt_ms: f64) -> Self {
        Self {
            wan_p99_good_us: (expected_rtt_ms + 5.0) * 1000.0,
            wan_p99_bad_us: (expected_rtt_ms + 60.0) * 1000.0,
            gw_p99_good_us: 2_000.0,
            gw_p99_bad_us: 25_000.0,
            wan_jitter_good_us: 2_000.0,
            wan_jitter_bad_us: 20_000.0,
            gw_jitter_good_us: 1_000.0,
            gw_jitter_bad_us: 10_000.0,
            loss_good: 0.0,
            loss_bad: 0.03,
            burst_good_ms: 0.0,
            burst_bad_ms: 1_000.0,
            snr_good_db: 30.0,
            snr_bad_db: 10.0,
            rssi_good_dbm: -55.0,
            rssi_bad_dbm: -80.0,
            retry_good: 0.01,
            retry_bad: 0.15,
            busy_good_pct: 20.0,
            busy_bad_pct: 70.0,
            cap_soft_score: 69.0,
            cap_hard_score: 49.0,
            cap_hard_loss: 0.05,
            cap_soft_loss: 0.02,
            cap_hard_outage_ms: 2_000.0,
            cap_soft_outage_ms: 1_000.0,
            link_down_cap_fraction: 0.20,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TargetMetrics {
    pub attempts: u32,
    pub replies: u32,
    pub lost: u32,
    pub gaps: u32,
    pub rtt_p50_us: Option<u32>,
    pub rtt_p95_us: Option<u32>,
    pub rtt_p99_us: Option<u32>,
    pub rtt_p999_us: Option<u32>,
    pub tail_jitter_p95_us: Option<u32>,
    pub rfc3550_jitter_us: Option<u32>,
    pub longest_burst: u32,
    pub interval_ms: u32,
    pub loss_fraction: Option<f64>,
    pub longest_outage_ms: f64,
}

impl TargetMetrics {
    pub fn loss_denominator(&self) -> u32 {
        self.replies.saturating_add(self.lost)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkMetrics {
    pub samples: u32,
    pub connected: u32,
    pub rssi_p10_dbm: Option<f32>,
    pub snr_p10_db: Option<f32>,
    pub retry_fraction: Option<f64>,
    pub retry_tx_frames: u64,
    pub busy_p90_pct: Option<f32>,
    pub link_down_fraction: f64,
    pub underlay_wifi: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TargetInput {
    /// A target exists for this environment (a gateway was found, or WAN is configured).
    pub configured: bool,
    /// WAN: replied at least once in this route epoch. Gateway: gateway exists.
    pub verified: bool,
    /// Gateway-only: 100% loss while WAN replies (excluded, not treated as outage).
    pub filtered: bool,
    pub metrics: Option<TargetMetrics>,
    /// Ticks the monitor attempted or deliberately skipped during active time.
    pub expected_attempts: u32,
}

impl TargetInput {
    pub fn applicable(&self) -> bool {
        self.configured && self.verified && !self.filtered
    }
}

#[derive(Clone, Debug)]
pub struct ScoreInput {
    pub gateway: TargetInput,
    pub wan: TargetInput,
    pub link: Option<LinkMetrics>,
    pub external_busy_available: bool,
    pub state: ConnectivityState,
    pub window_ms: u64,
    pub active_monitored_ms: u64,
    pub expected_rtt_ms: f64,
}

impl Default for ScoreInput {
    fn default() -> Self {
        Self {
            gateway: TargetInput::default(),
            wan: TargetInput::default(),
            link: None,
            external_busy_available: false,
            state: ConnectivityState::Warming,
            window_ms: 300_000,
            active_monitored_ms: 0,
            expected_rtt_ms: 25.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Grade {
    Excellent,
    Good,
    Fair,
    Poor,
    Critical,
    Unknown,
}

impl Grade {
    pub fn label(self) -> &'static str {
        match self {
            Grade::Excellent => "Excellent",
            Grade::Good => "Good",
            Grade::Fair => "Fair",
            Grade::Poor => "Poor",
            Grade::Critical => "Critical",
            Grade::Unknown => "No data",
        }
    }

    pub fn from_score(score: f64) -> Self {
        if score >= 85.0 {
            Grade::Excellent
        } else if score >= 70.0 {
            Grade::Good
        } else if score >= 55.0 {
            Grade::Fair
        } else if score >= 40.0 {
            Grade::Poor
        } else {
            Grade::Critical
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

#[derive(Clone, Debug, Serialize)]
pub struct ComponentScore {
    pub id: &'static str,
    pub weight: u32,
    pub health: Option<f64>,
    pub applicable: bool,
    pub value: Option<f64>,
    pub unit: &'static str,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScoreResult {
    pub score: Option<f64>,
    pub raw: Option<f64>,
    pub grade: Grade,
    pub state: ConnectivityState,
    pub confidence: Confidence,
    pub coverage: Option<f64>,
    pub window_fill: f64,
    pub applicable_weight: u32,
    pub available_weight: u32,
    pub components: Vec<ComponentScore>,
    pub caps_applied: Vec<&'static str>,
    pub limited: bool,
}

impl ScoreResult {
    pub fn empty(state: ConnectivityState) -> Self {
        Self {
            score: None,
            raw: None,
            grade: Grade::Unknown,
            state,
            confidence: Confidence::Low,
            coverage: None,
            window_fill: 0.0,
            applicable_weight: 0,
            available_weight: 0,
            components: Vec::new(),
            caps_applied: Vec::new(),
            limited: false,
        }
    }
}

fn ramp_down(x: f64, good: f64, bad: f64) -> f64 {
    if bad <= good {
        return if x <= good { 1.0 } else { 0.0 };
    }
    ((bad - x) / (bad - good)).clamp(0.0, 1.0)
}

fn ramp_up(x: f64, good: f64, bad: f64) -> f64 {
    if good <= bad {
        return if x >= good { 1.0 } else { 0.0 };
    }
    ((x - bad) / (good - bad)).clamp(0.0, 1.0)
}

fn clean(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn min_attempts(expected: u32) -> u32 {
    (expected / 2).max(10)
}

struct Comp {
    id: &'static str,
    weight: u32,
    health: Option<f64>,
    applicable: bool,
    value: Option<f64>,
    unit: &'static str,
    note: Option<String>,
}

impl Comp {
    fn new(id: &'static str, weight: u32, applicable: bool) -> Self {
        Self {
            id,
            weight,
            health: None,
            applicable,
            value: None,
            unit: "",
            note: None,
        }
    }
}

/// Compute the composite score. Pure and deterministic.
pub fn compute_score(input: &ScoreInput, th: &Thresholds) -> ScoreResult {
    let mut comps = Vec::with_capacity(10);
    let gw_ok = input.gateway.applicable();
    let wan_ok = input.wan.applicable();

    let gw = prepared_target(&input.gateway);
    let wan = prepared_target(&input.wan);

    push_target_comps(
        &mut comps,
        "gw",
        gw_ok,
        gw.as_ref(),
        th,
        W_GW_P99,
        W_GW_JITTER,
        W_GW_LOSS,
        false,
    );
    push_target_comps(
        &mut comps,
        "wan",
        wan_ok,
        wan.as_ref(),
        th,
        W_WAN_P99,
        W_WAN_JITTER,
        W_WAN_LOSS,
        true,
    );

    // Burst outage uses the worst applicable target that has enough data.
    let mut burst = Comp::new("burst_outage", W_BURST, gw_ok || wan_ok);
    let mut worst_outage = 0.0f64;
    let mut any_burst = false;
    if gw_ok {
        if let Some(m) = gw.as_ref() {
            worst_outage = worst_outage.max(m.longest_outage_ms);
            any_burst = true;
        }
    }
    if wan_ok {
        if let Some(m) = wan.as_ref() {
            worst_outage = worst_outage.max(m.longest_outage_ms);
            any_burst = true;
        }
    }
    if any_burst {
        burst.value = Some(worst_outage);
        burst.unit = "ms";
        burst.health = Some(clean(ramp_down(
            worst_outage,
            th.burst_good_ms,
            th.burst_bad_ms,
        )));
    }
    comps.push(burst);

    let link = input.link.as_ref();
    let link_ok = link.map(|l| l.underlay_wifi).unwrap_or(false);

    let mut signal = Comp::new("link_signal", W_SIGNAL, link_ok);
    if link_ok {
        if let Some(l) = link {
            let snr_samples = l.connected;
            let use_snr = l.snr_p10_db.is_some() && snr_samples >= 5;
            if use_snr {
                if let Some(snr) = l.snr_p10_db {
                    signal.value = Some(snr as f64);
                    signal.unit = "dB";
                    signal.health = Some(clean(ramp_up(snr as f64, th.snr_good_db, th.snr_bad_db)));
                }
            } else if let Some(rssi) = l.rssi_p10_dbm {
                signal.value = Some(rssi as f64);
                signal.unit = "dBm";
                signal.health = Some(clean(ramp_up(
                    rssi as f64,
                    th.rssi_good_dbm,
                    th.rssi_bad_dbm,
                )));
            }
        }
    }
    comps.push(signal);

    let mut retry = Comp::new("link_retry", W_RETRY, link_ok);
    if link_ok {
        if let Some(l) = link {
            if l.retry_tx_frames >= 50 {
                if let Some(r) = l.retry_fraction {
                    retry.value = Some(r);
                    retry.unit = "fraction";
                    retry.health = Some(clean(ramp_down(r, th.retry_good, th.retry_bad)));
                }
            }
        }
    }
    comps.push(retry);

    let busy_applicable = link_ok && input.external_busy_available;
    let mut busy = Comp::new("channel_busy", W_BUSY, busy_applicable);
    if busy_applicable {
        if let Some(l) = link {
            if let Some(b) = l.busy_p90_pct {
                busy.value = Some(b as f64);
                busy.unit = "%";
                busy.health = Some(clean(ramp_down(
                    b as f64,
                    th.busy_good_pct,
                    th.busy_bad_pct,
                )));
            }
        }
    }
    comps.push(busy);

    let applicable_weight: u32 = comps
        .iter()
        .filter(|c| c.applicable)
        .map(|c| c.weight)
        .sum();
    let available_weight: u32 = comps
        .iter()
        .filter(|c| c.applicable && c.health.is_some())
        .map(|c| c.weight)
        .sum();
    let transport_available: u32 = comps
        .iter()
        .filter(|c| {
            c.health.is_some() && !matches!(c.id, "link_signal" | "link_retry" | "channel_busy")
        })
        .map(|c| c.weight)
        .sum();
    let coverage = if applicable_weight > 0 {
        Some(available_weight as f64 / applicable_weight as f64)
    } else {
        None
    };
    let window_fill = if input.window_ms > 0 {
        (input.active_monitored_ms as f64 / input.window_ms as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let limited = (input.wan.configured && !input.wan.verified) || input.gateway.filtered;

    let base_components: Vec<ComponentScore> = comps
        .into_iter()
        .map(|c| ComponentScore {
            id: c.id,
            weight: c.weight,
            health: c.health,
            applicable: c.applicable,
            value: c.value,
            unit: c.unit,
            note: c.note,
        })
        .collect();

    let mut result = ScoreResult {
        score: None,
        raw: None,
        grade: Grade::Unknown,
        state: input.state,
        confidence: Confidence::Low,
        coverage,
        window_fill,
        applicable_weight,
        available_weight,
        components: base_components,
        caps_applied: Vec::new(),
        limited,
    };

    if applicable_weight == 0
        || available_weight == 0
        || transport_available < 20
        || coverage.unwrap_or(0.0) < 0.35
    {
        return result;
    }

    let weighted: f64 = result
        .components
        .iter()
        .filter_map(|c| c.health.map(|h| h * c.weight as f64))
        .sum();
    let raw = 100.0 * weighted / available_weight as f64;
    let raw = raw.clamp(0.0, 100.0);

    // Caps.
    let mut final_score = raw;
    let mut caps: Vec<&'static str> = Vec::new();
    if input.state == ConnectivityState::Offline {
        final_score = 0.0;
        caps.push("offline");
    } else {
        let mut worst_loss = 0.0f64;
        let mut worst_outage = 0.0f64;
        let mut have = false;
        for (ok, m) in [(gw_ok, gw.as_ref()), (wan_ok, wan.as_ref())] {
            if ok {
                if let Some(m) = m {
                    if let Some(l) = m.loss_fraction {
                        worst_loss = worst_loss.max(l);
                        worst_outage = worst_outage.max(m.longest_outage_ms);
                        have = true;
                    }
                }
            }
        }
        if have {
            if worst_loss >= th.cap_hard_loss || worst_outage >= th.cap_hard_outage_ms {
                final_score = final_score.min(th.cap_hard_score);
                caps.push("loss_or_outage_hard");
            } else if worst_loss >= th.cap_soft_loss || worst_outage >= th.cap_soft_outage_ms {
                final_score = final_score.min(th.cap_soft_score);
                caps.push("loss_or_outage_soft");
            }
        }
        if let Some(l) = link {
            if link_ok && l.samples >= 5 && l.link_down_fraction >= th.link_down_cap_fraction {
                final_score = final_score.min(th.cap_hard_score);
                caps.push("link_down");
            }
        }
    }
    final_score = final_score.clamp(0.0, 100.0);

    let mut confidence = if coverage.unwrap_or(0.0) >= 0.80 && window_fill >= 0.80 {
        Confidence::High
    } else if coverage.unwrap_or(0.0) >= 0.55 && window_fill >= 0.40 {
        Confidence::Medium
    } else {
        Confidence::Low
    };
    if limited && confidence == Confidence::High {
        confidence = Confidence::Medium;
    }

    result.raw = Some(clean(raw));
    result.score = Some(clean(final_score));
    result.grade = Grade::from_score(final_score);
    result.confidence = confidence;
    result.caps_applied = caps;
    result
}

fn prepared_target(t: &TargetInput) -> Option<TargetMetrics> {
    if !t.applicable() {
        return None;
    }
    let m = t.metrics.as_ref()?;
    if m.attempts < min_attempts(t.expected_attempts) {
        return None;
    }
    if m.loss_denominator() == 0 {
        return None;
    }
    Some(m.clone())
}

#[allow(clippy::too_many_arguments)]
fn push_target_comps(
    comps: &mut Vec<Comp>,
    prefix: &str,
    applicable: bool,
    m: Option<&TargetMetrics>,
    th: &Thresholds,
    w_p99: u32,
    w_jitter: u32,
    w_loss: u32,
    is_wan: bool,
) {
    // IDs are static strings; build only the six known variants explicitly.
    let (id_p99, id_jit, id_loss) = if prefix == "wan" {
        ("wan_p99", "wan_tail_jitter", "wan_loss")
    } else {
        ("gw_p99", "gw_tail_jitter", "gw_loss")
    };

    let mut c_p99 = Comp::new(id_p99, w_p99, applicable);
    let mut c_jit = Comp::new(id_jit, w_jitter, applicable);
    let mut c_loss = Comp::new(id_loss, w_loss, applicable);

    if let Some(m) = m {
        let replies = m.replies;
        let denom = m.loss_denominator();
        if denom > 0 {
            let loss = m.lost as f64 / denom as f64;
            c_loss.value = Some(loss * 100.0);
            c_loss.unit = "%";
            c_loss.health = Some(clean(ramp_down(loss, th.loss_good, th.loss_bad)));
        }
        if replies == 0 {
            c_p99.health = Some(0.0);
            c_p99.note = Some("no replies in window".into());
            c_jit.health = Some(0.0);
            c_jit.note = Some("no replies in window".into());
        } else {
            if let Some(p99) = m.rtt_p99_us {
                c_p99.value = Some(p99 as f64);
                c_p99.unit = "us";
                let (good, bad) = if is_wan {
                    (th.wan_p99_good_us, th.wan_p99_bad_us)
                } else {
                    (th.gw_p99_good_us, th.gw_p99_bad_us)
                };
                c_p99.health = Some(clean(ramp_down(p99 as f64, good, bad)));
            }
            if let Some(j) = m.tail_jitter_p95_us {
                c_jit.value = Some(j as f64);
                c_jit.unit = "us";
                let (good, bad) = if is_wan {
                    (th.wan_jitter_good_us, th.wan_jitter_bad_us)
                } else {
                    (th.gw_jitter_good_us, th.gw_jitter_bad_us)
                };
                c_jit.health = Some(clean(ramp_down(j as f64, good, bad)));
            }
        }
    }

    comps.push(c_p99);
    comps.push(c_jit);
    comps.push(c_loss);
}

/// Exact target metrics from ordered raw samples in a time window.
pub fn exact_target_metrics(samples: &[ProbeSample], interval_ms: u32) -> TargetMetrics {
    let interval_us = (interval_ms.max(1) as u64) * 1000;
    let mut replies = 0u32;
    let mut lost = 0u32;
    let mut gaps = 0u32;
    let mut rtts: Vec<u32> = Vec::new();
    let mut deltas: Vec<u32> = Vec::new();
    let mut longest_burst = 0u32;
    let mut current_burst = 0u32;

    let mut prev_was_reply = false;
    let mut prev_reply_rtt: Option<u32> = None;
    let mut prev_reply_mono: Option<u64> = None;
    let mut rfc: Option<f64> = None;

    for s in samples {
        match s.outcome {
            Outcome::Reply => {
                replies += 1;
                current_burst = 0;
                let rtt = s.rtt_us.unwrap_or(0);
                rtts.push(rtt);
                if let Some(pm) = prev_reply_mono {
                    let gap = s.sent_mono_us.saturating_sub(pm);
                    let reset_after = (3 * interval_us).max(2_000_000);
                    if prev_was_reply && gap <= (interval_us * 7 / 4) {
                        if let Some(pr) = prev_reply_rtt {
                            let d = rtt.abs_diff(pr);
                            deltas.push(d);
                            let j = rfc.unwrap_or(0.0);
                            rfc = Some(rfc3550_step(j, d as f64));
                        }
                    } else if gap > reset_after {
                        rfc = Some(0.0);
                    }
                }
                prev_was_reply = true;
                prev_reply_rtt = Some(rtt);
                prev_reply_mono = Some(s.sent_mono_us);
            }
            o if o.is_lost() => {
                lost += 1;
                current_burst += 1;
                longest_burst = longest_burst.max(current_burst);
                prev_was_reply = false;
            }
            _ => {
                gaps += 1;
                current_burst = 0;
                prev_was_reply = false;
            }
        }
    }

    let attempts = replies.saturating_add(lost).saturating_add(gaps);
    let denom = replies.saturating_add(lost);
    let loss_fraction = (denom > 0).then(|| lost as f64 / denom as f64);
    let mut rtts_sorted = rtts.clone();
    let mut rtt_jit = deltas.clone();
    TargetMetrics {
        attempts,
        replies,
        lost,
        gaps,
        rtt_p50_us: quantile_u32(&mut rtts_sorted, 0.50),
        rtt_p95_us: quantile_u32(&mut rtts_sorted, 0.95),
        rtt_p99_us: quantile_u32(&mut rtts_sorted, 0.99),
        rtt_p999_us: quantile_u32(&mut rtts_sorted, 0.999),
        tail_jitter_p95_us: quantile_u32(&mut rtt_jit, 0.95),
        rfc3550_jitter_us: rfc.map(|v| v.round() as u32),
        longest_burst,
        interval_ms,
        loss_fraction,
        longest_outage_ms: longest_burst as f64 * interval_ms as f64,
    }
}

fn quantile_i16(values: &mut [i16], p: f64) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let n = values.len();
    let rank = ((p.clamp(0.0, 1.0)) * n as f64).ceil() as usize;
    Some(values[rank.clamp(1, n) - 1] as f32)
}

/// Exact link metrics from ordered raw link samples.
pub fn exact_link_metrics(samples: &[LinkSample], underlay_wifi: bool) -> LinkMetrics {
    let total = samples.len() as u32;
    let mut connected = 0u32;
    let mut rssi: Vec<i16> = Vec::new();
    let mut snr: Vec<i16> = Vec::new();
    let mut busy: Vec<i16> = Vec::new();
    let mut retry_sum = 0u64;
    let mut tx_sum = 0u64;

    for s in samples {
        if !s.connected {
            continue;
        }
        connected += 1;
        if let Some(v) = s.rssi_dbm {
            rssi.push(v);
        }
        if let Some(v) = s.snr_db {
            if s.source_mask & crate::model::SRC_SNR_EXTERNAL != 0
                || s.source == Some(crate::model::LinkSource::WlanApi)
            {
                snr.push(v.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16);
            }
        }
        if let Some(v) = s.channel_busy_pct {
            busy.push(v.round().clamp(0.0, 100.0) as i16);
        }
        if let (Some(rd), Some(tx)) = (s.retry_delta, s.tx_frames_delta) {
            if rd <= tx.saturating_mul(20) {
                retry_sum += rd as u64;
                tx_sum += tx as u64;
            }
        }
    }

    let snr_p10 = quantile_i16(&mut snr, 0.10);
    let rssi_p10 = quantile_i16(&mut rssi, 0.10);
    LinkMetrics {
        samples: total,
        connected,
        rssi_p10_dbm: rssi_p10,
        snr_p10_db: snr_p10,
        retry_fraction: (tx_sum >= 50).then(|| retry_sum as f64 / tx_sum as f64),
        retry_tx_frames: tx_sum,
        busy_p90_pct: quantile_i16(&mut busy, 0.90),
        link_down_fraction: if total > 0 {
            (total - connected) as f64 / total as f64
        } else {
            0.0
        },
        underlay_wifi,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ConnectivityState;

    fn healthy_metrics() -> TargetMetrics {
        TargetMetrics {
            attempts: 300,
            replies: 300,
            lost: 0,
            gaps: 0,
            rtt_p50_us: Some(18_000),
            rtt_p95_us: Some(26_000),
            rtt_p99_us: Some(32_000),
            rtt_p999_us: Some(38_000),
            tail_jitter_p95_us: Some(3_000),
            rfc3550_jitter_us: Some(1_500),
            longest_burst: 0,
            interval_ms: 1000,
            loss_fraction: Some(0.0),
            longest_outage_ms: 0.0,
        }
    }

    fn te(attempts: u32) -> TargetInput {
        TargetInput {
            configured: true,
            verified: true,
            filtered: false,
            expected_attempts: attempts,
            metrics: None,
        }
    }

    fn input_base() -> ScoreInput {
        ScoreInput {
            gateway: TargetInput {
                metrics: Some(TargetMetrics {
                    rtt_p99_us: Some(4_000),
                    tail_jitter_p95_us: Some(1_500),
                    loss_fraction: Some(0.0),
                    ..healthy_metrics()
                }),
                ..te(300)
            },
            wan: TargetInput {
                metrics: Some(healthy_metrics()),
                ..te(300)
            },
            link: Some(LinkMetrics {
                samples: 150,
                connected: 150,
                rssi_p10_dbm: Some(-52.0),
                snr_p10_db: None,
                retry_fraction: Some(0.02),
                retry_tx_frames: 10_000,
                busy_p90_pct: None,
                link_down_fraction: 0.0,
                underlay_wifi: true,
            }),
            external_busy_available: false,
            state: ConnectivityState::Online,
            window_ms: 300_000,
            active_monitored_ms: 300_000,
            expected_rtt_ms: 25.0,
        }
    }

    #[test]
    fn healthy_example() {
        let th = Thresholds::with_wan_baseline(25.0);
        let r = compute_score(&input_base(), &th);
        assert_eq!(r.grade, Grade::Excellent);
        let s = r.score.unwrap();
        assert!((s - 96.6).abs() < 0.2, "score {s}");
        assert!(!r.caps_applied.contains(&"loss_or_outage_hard"));
    }

    #[test]
    fn micro_stutter_is_not_hidden_by_median() {
        let th = Thresholds::with_wan_baseline(25.0);
        let mut inp = input_base();
        inp.wan.metrics = Some(TargetMetrics {
            rtt_p50_us: Some(20_000),
            rtt_p99_us: Some(120_000),
            tail_jitter_p95_us: Some(18_000),
            loss_fraction: Some(0.005),
            longest_burst: 0,
            longest_outage_ms: 0.0,
            ..healthy_metrics()
        });
        inp.gateway.metrics = Some(TargetMetrics {
            rtt_p99_us: Some(5_000),
            tail_jitter_p95_us: Some(1_500),
            ..input_base().gateway.metrics.unwrap()
        });
        let r = compute_score(&inp, &th);
        let s = r.score.unwrap();
        assert!(s > 50.0 && s < 62.0, "score {s}");
        assert_eq!(r.grade, Grade::Fair);
    }

    #[test]
    fn ethernet_renormalizes() {
        let th = Thresholds::with_wan_baseline(25.0);
        let r0 = compute_score(&input_base(), &th).raw.unwrap();
        assert!(r0 > 95.0);
        let mut inp = input_base();
        inp.link = None;
        let r = compute_score(&inp, &th);
        assert_eq!(r.grade, Grade::Excellent);
        assert!(r.raw.unwrap() > 96.0, "raw={:?}", r.raw);
        assert_eq!(r.applicable_weight, 80);
    }

    #[test]
    fn outage_caps_score() {
        let th = Thresholds::with_wan_baseline(25.0);
        let mut inp = input_base();
        inp.wan.metrics = Some(TargetMetrics {
            replies: 270,
            lost: 30,
            loss_fraction: Some(0.10),
            longest_burst: 30,
            longest_outage_ms: 30_000.0,
            ..healthy_metrics()
        });
        let r = compute_score(&inp, &th);
        assert!(r.score.unwrap() <= 49.0);
        assert!(r.caps_applied.contains(&"loss_or_outage_hard"));
    }

    #[test]
    fn gateway_filtered_is_excluded_and_limited() {
        let th = Thresholds::with_wan_baseline(25.0);
        let mut inp = input_base();
        inp.gateway.filtered = true;
        inp.gateway.metrics = None;
        let r = compute_score(&inp, &th);
        assert!(r.score.unwrap() > 80.0);
        assert_eq!(r.confidence, Confidence::Medium);
        assert!(r.limited);
        assert_eq!(r.applicable_weight, 75);
    }

    #[test]
    fn unverified_wan_is_excluded_and_limited() {
        let th = Thresholds::with_wan_baseline(25.0);
        let mut inp = input_base();
        inp.wan.verified = false;
        inp.wan.metrics = None;
        let r = compute_score(&inp, &th);
        assert!(r.score.unwrap() > 80.0);
        assert_eq!(r.confidence, Confidence::Medium);
        assert!(r.limited);
        assert_eq!(r.applicable_weight, 45);
    }

    #[test]
    fn no_transport_is_none() {
        let th = Thresholds::with_wan_baseline(25.0);
        let mut inp = input_base();
        inp.gateway.filtered = true;
        inp.gateway.metrics = None;
        inp.wan.verified = false;
        inp.wan.metrics = None;
        let r = compute_score(&inp, &th);
        assert!(r.score.is_none());
    }

    #[test]
    fn paused_or_no_data_is_none() {
        let th = Thresholds::with_wan_baseline(25.0);
        let mut inp = input_base();
        inp.gateway.metrics = None;
        inp.gateway.configured = false;
        inp.wan.metrics = None;
        inp.wan.configured = false;
        inp.link = None;
        let r = compute_score(&inp, &th);
        assert!(r.score.is_none());
        assert_eq!(r.grade, Grade::Unknown);
    }

    #[test]
    fn offline_zero() {
        let th = Thresholds::with_wan_baseline(25.0);
        let mut inp = input_base();
        inp.state = ConnectivityState::Offline;
        let r = compute_score(&inp, &th);
        assert_eq!(r.score, Some(0.0));
        assert_eq!(r.grade, Grade::Critical);
    }

    #[test]
    fn exact_metrics_counts_and_jitter() {
        let mk = |seq, mono, rtt, o| ProbeSample {
            target: crate::model::TargetRole::Wan,
            route_epoch_id: 1,
            seq,
            ts_utc_ms: mono as i64 / 1000,
            sent_mono_us: mono,
            rtt_us: rtt,
            outcome: o,
        };
        let samples = vec![
            mk(0, 1_000_000, Some(10_000), Outcome::Reply),
            mk(1, 2_000_000, Some(14_000), Outcome::Reply),
            mk(2, 3_000_000, None, Outcome::Timeout),
            mk(3, 4_000_000, Some(20_000), Outcome::Reply),
            mk(4, 5_000_000, Some(20_000), Outcome::Reply),
            ProbeSample::gap(crate::model::TargetRole::Wan, 1, 5, 0, 6_000_000),
        ];
        let m = exact_target_metrics(&samples, 1000);
        assert_eq!(m.replies, 4);
        assert_eq!(m.lost, 1);
        assert_eq!(m.gaps, 1);
        assert_eq!(m.longest_burst, 1);
        assert!((m.loss_fraction.unwrap() - 0.2).abs() < 1e-9);
        let mut expected = vec![10_000, 14_000, 20_000, 20_000];
        assert_eq!(m.rtt_p99_us, quantile_u32(&mut expected, 0.99));
        assert_eq!(m.tail_jitter_p95_us, Some(4_000));
    }
}
