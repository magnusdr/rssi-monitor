use crate::model::{LinkSample, Outcome, ProbeSample, TargetRole};
use crate::score::{LinkMetrics, TargetMetrics};
use crate::stats::{rfc3550_step, DurationHist};

#[derive(Clone, Debug, PartialEq)]
pub struct TargetRollup {
    pub bucket_utc_ms: i64,
    pub target: TargetRole,
    pub route_epoch_id: i64,
    pub interval_ms: u32,
    pub replies: u32,
    pub lost: u32,
    pub gaps: u32,
    pub longest_burst: u32,
    pub prefix_burst: u32,
    pub suffix_burst: u32,
    pub rtt_hist: DurationHist,
    pub jitter_hist: DurationHist,
    pub rfc3550_jitter_us: Option<u32>,
}

impl TargetRollup {
    pub fn attempts(&self) -> u32 {
        self.replies
            .saturating_add(self.lost)
            .saturating_add(self.gaps)
    }

    pub fn loss_denominator(&self) -> u32 {
        self.replies.saturating_add(self.lost)
    }

    fn all_lost(&self) -> bool {
        self.attempts() > 0 && self.replies == 0 && self.gaps == 0 && self.prefix_burst == self.lost
    }
}

#[derive(Clone, Debug)]
pub struct TargetAccumulator {
    rollup: TargetRollup,
    current_burst: u32,
    prefix_open: bool,
    prev_was_reply: bool,
    prev_reply_rtt: Option<u32>,
    prev_reply_mono: Option<u64>,
    rfc: Option<f64>,
}

impl TargetAccumulator {
    pub fn new(
        bucket_utc_ms: i64,
        target: TargetRole,
        route_epoch_id: i64,
        interval_ms: u32,
    ) -> Self {
        Self {
            rollup: TargetRollup {
                bucket_utc_ms,
                target,
                route_epoch_id,
                interval_ms,
                replies: 0,
                lost: 0,
                gaps: 0,
                longest_burst: 0,
                prefix_burst: 0,
                suffix_burst: 0,
                rtt_hist: DurationHist::new(),
                jitter_hist: DurationHist::new(),
                rfc3550_jitter_us: None,
            },
            current_burst: 0,
            prefix_open: true,
            prev_was_reply: false,
            prev_reply_rtt: None,
            prev_reply_mono: None,
            rfc: None,
        }
    }

    pub fn push(&mut self, s: &ProbeSample) {
        let r = &mut self.rollup;
        let interval_us = (r.interval_ms.max(1) as u64) * 1000;
        match s.outcome {
            Outcome::Reply => {
                r.replies = r.replies.saturating_add(1);
                self.prefix_open = false;
                self.current_burst = 0;
                r.suffix_burst = 0;
                if let Some(rtt) = s.rtt_us {
                    r.rtt_hist.add_us(rtt);
                    if let Some(pm) = self.prev_reply_mono {
                        let gap = s.sent_mono_us.saturating_sub(pm);
                        let reset_after = (3 * interval_us).max(2_000_000);
                        if self.prev_was_reply && gap <= (interval_us * 7 / 4) {
                            if let Some(pr) = self.prev_reply_rtt {
                                let d = rtt.abs_diff(pr);
                                r.jitter_hist.add_us(d);
                                let j = self.rfc.unwrap_or(0.0);
                                self.rfc = Some(rfc3550_step(j, d as f64));
                            }
                        } else if gap > reset_after {
                            self.rfc = Some(0.0);
                        }
                    }
                    self.prev_reply_rtt = Some(rtt);
                    self.prev_reply_mono = Some(s.sent_mono_us);
                }
                self.prev_was_reply = s.rtt_us.is_some();
            }
            o if o.is_lost() => {
                r.lost = r.lost.saturating_add(1);
                self.prev_was_reply = false;
                self.current_burst = self.current_burst.saturating_add(1);
                r.suffix_burst = self.current_burst;
                r.longest_burst = r.longest_burst.max(self.current_burst);
                if self.prefix_open {
                    r.prefix_burst = r.prefix_burst.saturating_add(1);
                }
            }
            _ => {
                r.gaps = r.gaps.saturating_add(1);
                self.prev_was_reply = false;
                self.current_burst = 0;
                r.suffix_burst = 0;
                self.prefix_open = false;
            }
        }
    }

    pub fn snapshot(&self) -> TargetRollup {
        let mut r = self.rollup.clone();
        r.rfc3550_jitter_us = self.rfc.map(|v| v.round().max(0.0) as u32);
        r
    }

    pub fn finish(self) -> TargetRollup {
        let mut r = self.rollup;
        r.rfc3550_jitter_us = self.rfc.map(|v| v.round().max(0.0) as u32);
        r
    }

    pub fn target(&self) -> TargetRole {
        self.rollup.target
    }

    pub fn route_epoch_id(&self) -> i64 {
        self.rollup.route_epoch_id
    }

    pub fn bucket_utc_ms(&self) -> i64 {
        self.rollup.bucket_utc_ms
    }
}

/// Merge `b` (an older bucket) into `a` in place, preserving the same
/// semantics as [`merge_two_target_rollups`] without reallocating histograms.
pub fn merge_target_rollup_in_place(a: &mut TargetRollup, b: &TargetRollup) {
    let a_all_lost = a.all_lost();
    let b_all_lost = b.all_lost();

    let prefix = if a_all_lost {
        a.prefix_burst.saturating_add(b.prefix_burst)
    } else {
        a.prefix_burst
    };
    let suffix = if b_all_lost {
        b.suffix_burst.saturating_add(a.suffix_burst)
    } else {
        b.suffix_burst
    };
    let longest = a
        .longest_burst
        .max(b.longest_burst)
        .max(a.suffix_burst.saturating_add(b.prefix_burst));

    a.rtt_hist.merge(&b.rtt_hist);
    a.jitter_hist.merge(&b.jitter_hist);
    a.bucket_utc_ms = a.bucket_utc_ms.min(b.bucket_utc_ms);
    a.interval_ms = b.interval_ms;
    a.replies = a.replies.saturating_add(b.replies);
    a.lost = a.lost.saturating_add(b.lost);
    a.gaps = a.gaps.saturating_add(b.gaps);
    a.longest_burst = longest;
    a.prefix_burst = prefix;
    a.suffix_burst = suffix;
    a.rfc3550_jitter_us = b.rfc3550_jitter_us.or(a.rfc3550_jitter_us);
}

pub fn merge_two_target_rollups(a: &TargetRollup, b: &TargetRollup) -> TargetRollup {
    let mut out = a.clone();
    merge_target_rollup_in_place(&mut out, b);
    out
}

pub fn merge_target_rollups(rollups: &[TargetRollup]) -> Option<TargetRollup> {
    let mut iter = rollups.iter();
    let first = iter.next()?.clone();
    let mut acc = first;
    for r in iter {
        acc = merge_two_target_rollups(&acc, r);
    }
    Some(acc)
}

pub fn rollup_to_target_metrics(r: &TargetRollup) -> TargetMetrics {
    let denom = r.loss_denominator();
    TargetMetrics {
        attempts: r.attempts(),
        replies: r.replies,
        lost: r.lost,
        gaps: r.gaps,
        rtt_p50_us: r.rtt_hist.quantile_us(0.50),
        rtt_p95_us: r.rtt_hist.quantile_us(0.95),
        rtt_p99_us: r.rtt_hist.quantile_us(0.99),
        rtt_p999_us: r.rtt_hist.quantile_us(0.999),
        tail_jitter_p95_us: r.jitter_hist.quantile_us(0.95),
        rfc3550_jitter_us: r.rfc3550_jitter_us,
        longest_burst: r.longest_burst,
        interval_ms: r.interval_ms,
        loss_fraction: (denom > 0).then(|| r.lost as f64 / denom as f64),
        longest_outage_ms: r.longest_burst as f64 * r.interval_ms as f64,
    }
}

// ---------------------------------------------------------------------------
// Link rollups

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmallHist {
    lo: i32,
    hi: i32,
    bins: Vec<u32>,
}

impl SmallHist {
    fn new(lo: i32, hi: i32, n: usize) -> Self {
        Self {
            lo,
            hi: hi.max(lo + 1),
            bins: vec![0; n.max(1)],
        }
    }

    pub fn rssi() -> Self {
        Self::new(-100, -29, 72) // 1 dBm bins from -100 to -29 inclusive
    }

    pub fn snr() -> Self {
        Self::new(0, 50, 51)
    }

    pub fn busy() -> Self {
        Self::new(0, 100, 51) // 2% bins
    }

    pub fn add(&mut self, value: f32) {
        let v = value.round() as i32;
        let n = self.bins.len() as i32;
        let span = (self.hi - self.lo + 1).max(1);
        let idx = (((v - self.lo) as f32 / span as f32) * n as f32).floor() as i32;
        let idx = idx.clamp(0, n - 1) as usize;
        self.bins[idx] = self.bins[idx].saturating_add(1);
    }

    pub fn merge(&mut self, other: &SmallHist) {
        if self.bins.len() != other.bins.len() {
            return;
        }
        for (a, b) in self.bins.iter_mut().zip(other.bins.iter()) {
            *a = a.saturating_add(*b);
        }
    }

    pub fn count(&self) -> u32 {
        self.bins.iter().fold(0u32, |a, &b| a.saturating_add(b))
    }

    pub fn quantile(&self, p: f64) -> Option<f32> {
        let n = self.count();
        if n == 0 {
            return None;
        }
        let rank = ((p.clamp(0.0, 1.0)) * n as f64).ceil().max(1.0) as u32;
        let rank = rank.min(n);
        let mut before = 0u32;
        let nbins = self.bins.len() as i32;
        let span = (self.hi - self.lo + 1) as f32;
        for (i, &c) in self.bins.iter().enumerate() {
            if c == 0 {
                continue;
            }
            if before + c >= rank {
                let lo = self.lo as f32 + span * (i as f32 / nbins as f32);
                let hi = self.lo as f32 + span * ((i + 1) as f32 / nbins as f32);
                let frac = ((rank - before) as f32 - 0.5).max(0.0) / c as f32;
                return Some((lo + (hi - lo) * frac.clamp(0.0, 1.0)).round());
            }
            before += c;
        }
        Some(self.hi as f32)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bins.len() * 4);
        for b in &self.bins {
            out.extend_from_slice(&b.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bytes: &[u8], lo: i32, hi: i32, n: usize) -> Option<Self> {
        if bytes.len() != n * 4 {
            return None;
        }
        let mut h = Self::new(lo, hi, n);
        for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
            h.bins[i] = u32::from_le_bytes(*chunk);
        }
        Some(h)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkRollup {
    pub bucket_utc_ms: i64,
    pub underlay_wifi: bool,
    pub samples: u32,
    pub connected: u32,
    pub rssi_hist: Option<SmallHist>,
    pub snr_hist: Option<SmallHist>,
    pub busy_hist: Option<SmallHist>,
    pub retry_delta: u64,
    pub tx_frames_delta: u64,
    pub disconnect_count: u32,
    pub roam_count: u32,
    pub tx_rate_avg_kbps: Option<u32>,
    pub rx_rate_avg_kbps: Option<u32>,
}

impl LinkRollup {
    pub fn empty(bucket_utc_ms: i64) -> Self {
        Self {
            bucket_utc_ms,
            underlay_wifi: false,
            samples: 0,
            connected: 0,
            rssi_hist: None,
            snr_hist: None,
            busy_hist: None,
            retry_delta: 0,
            tx_frames_delta: 0,
            disconnect_count: 0,
            roam_count: 0,
            tx_rate_avg_kbps: None,
            rx_rate_avg_kbps: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LinkAccumulator {
    rollup: LinkRollup,
    last_bssid: Option<String>,
    last_connected: Option<bool>,
    tx_rate_sum: u64,
    rx_rate_sum: u64,
    rate_count: u64,
}

impl LinkAccumulator {
    pub fn new(bucket_utc_ms: i64) -> Self {
        Self {
            rollup: LinkRollup::empty(bucket_utc_ms),
            last_bssid: None,
            last_connected: None,
            tx_rate_sum: 0,
            rx_rate_sum: 0,
            rate_count: 0,
        }
    }

    pub fn push(&mut self, s: &LinkSample) {
        let r = &mut self.rollup;
        r.samples = r.samples.saturating_add(1);
        r.underlay_wifi = s.underlay_wifi;
        if let Some(prev) = self.last_connected {
            if prev && !s.connected {
                r.disconnect_count = r.disconnect_count.saturating_add(1);
            }
        }
        self.last_connected = Some(s.connected);

        if let (Some(prev), Some(cur)) = (self.last_bssid.as_deref(), s.bssid.as_deref()) {
            if !prev.eq_ignore_ascii_case(cur) {
                r.roam_count = r.roam_count.saturating_add(1);
            }
        }
        if let Some(b) = &s.bssid {
            self.last_bssid = Some(b.clone());
        }

        if !s.connected {
            return;
        }
        r.connected = r.connected.saturating_add(1);
        if let Some(v) = s.rssi_dbm {
            r.rssi_hist
                .get_or_insert_with(SmallHist::rssi)
                .add(v as f32);
        }
        if let Some(v) = s.snr_db {
            r.snr_hist.get_or_insert_with(SmallHist::snr).add(v);
        }
        if let Some(v) = s.channel_busy_pct {
            r.busy_hist.get_or_insert_with(SmallHist::busy).add(v);
        }
        if let (Some(rd), Some(tx)) = (s.retry_delta, s.tx_frames_delta) {
            if rd <= tx.saturating_mul(20) {
                r.retry_delta = r.retry_delta.saturating_add(rd as u64);
                r.tx_frames_delta = r.tx_frames_delta.saturating_add(tx as u64);
            }
        }
        if let Some(v) = s.tx_rate_kbps {
            self.tx_rate_sum += v as u64;
        }
        if let Some(v) = s.rx_rate_kbps {
            self.rx_rate_sum += v as u64;
        }
        self.rate_count += 1;
    }

    pub fn snapshot(&self) -> LinkRollup {
        let mut r = self.rollup.clone();
        let tx = self.tx_rate_sum.checked_div(self.rate_count);
        let rx = self.rx_rate_sum.checked_div(self.rate_count);
        if tx.is_some() || rx.is_some() {
            r.tx_rate_avg_kbps = tx.map(|v| v as u32);
            r.rx_rate_avg_kbps = rx.map(|v| v as u32);
        }
        r
    }

    pub fn finish(self) -> LinkRollup {
        let mut r = self.rollup;
        let tx = self.tx_rate_sum.checked_div(self.rate_count);
        let rx = self.rx_rate_sum.checked_div(self.rate_count);
        if tx.is_some() || rx.is_some() {
            r.tx_rate_avg_kbps = tx.map(|v| v as u32);
            r.rx_rate_avg_kbps = rx.map(|v| v as u32);
        }
        r
    }

    pub fn bucket_utc_ms(&self) -> i64 {
        self.rollup.bucket_utc_ms
    }
}

fn merge_hists_into(a: &mut Option<SmallHist>, b: &Option<SmallHist>) {
    match (a.as_mut(), b) {
        (Some(x), Some(y)) => x.merge(y),
        (None, Some(y)) => *a = Some(y.clone()),
        _ => {}
    }
}

/// Merge `b` (an older bucket) into `a` in place, preserving the same
/// semantics as [`merge_two_link_rollups`] without reallocating histograms.
pub fn merge_link_rollup_in_place(a: &mut LinkRollup, b: &LinkRollup) {
    let merge_rate = |x: Option<u32>, y: Option<u32>, wa: f64, wb: f64| -> Option<u32> {
        match (x, y) {
            (Some(x), Some(y)) if wa + wb > 0.0 => {
                Some(((x as f64 * wa + y as f64 * wb) / (wa + wb)).round() as u32)
            }
            (Some(x), _) => Some(x),
            (_, Some(y)) => Some(y),
            _ => None,
        }
    };
    let wa = a.connected.max(1) as f64;
    let wb = b.connected.max(1) as f64;
    let tx = merge_rate(a.tx_rate_avg_kbps, b.tx_rate_avg_kbps, wa, wb);
    let rx = merge_rate(a.rx_rate_avg_kbps, b.rx_rate_avg_kbps, wa, wb);
    a.bucket_utc_ms = a.bucket_utc_ms.min(b.bucket_utc_ms);
    a.underlay_wifi = a.underlay_wifi || b.underlay_wifi;
    a.samples = a.samples.saturating_add(b.samples);
    a.connected = a.connected.saturating_add(b.connected);
    merge_hists_into(&mut a.rssi_hist, &b.rssi_hist);
    merge_hists_into(&mut a.snr_hist, &b.snr_hist);
    merge_hists_into(&mut a.busy_hist, &b.busy_hist);
    a.retry_delta = a.retry_delta.saturating_add(b.retry_delta);
    a.tx_frames_delta = a.tx_frames_delta.saturating_add(b.tx_frames_delta);
    a.disconnect_count = a.disconnect_count.saturating_add(b.disconnect_count);
    a.roam_count = a.roam_count.saturating_add(b.roam_count);
    a.tx_rate_avg_kbps = tx;
    a.rx_rate_avg_kbps = rx;
}

pub fn merge_two_link_rollups(a: &LinkRollup, b: &LinkRollup) -> LinkRollup {
    let mut out = a.clone();
    merge_link_rollup_in_place(&mut out, b);
    out
}

pub fn merge_link_rollups(rollups: &[LinkRollup]) -> Option<LinkRollup> {
    let mut iter = rollups.iter();
    let mut acc = iter.next()?.clone();
    for r in iter {
        acc = merge_two_link_rollups(&acc, r);
    }
    Some(acc)
}

pub fn rollup_to_link_metrics(r: &LinkRollup) -> LinkMetrics {
    LinkMetrics {
        samples: r.samples,
        connected: r.connected,
        rssi_p10_dbm: r.rssi_hist.as_ref().and_then(|h| h.quantile(0.10)),
        snr_p10_db: r.snr_hist.as_ref().and_then(|h| h.quantile(0.10)),
        retry_fraction: (r.tx_frames_delta >= 50)
            .then(|| r.retry_delta as f64 / r.tx_frames_delta as f64),
        retry_tx_frames: r.tx_frames_delta,
        busy_p90_pct: r.busy_hist.as_ref().and_then(|h| h.quantile(0.90)),
        link_down_fraction: if r.samples > 0 {
            (r.samples - r.connected) as f64 / r.samples as f64
        } else {
            0.0
        },
        underlay_wifi: r.underlay_wifi,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Outcome, TargetRole};

    fn s(seq: u64, mono: u64, outcome: Outcome, rtt: Option<u32>) -> ProbeSample {
        ProbeSample {
            target: TargetRole::Wan,
            route_epoch_id: 1,
            seq,
            ts_utc_ms: 0,
            sent_mono_us: mono,
            rtt_us: rtt,
            outcome,
        }
    }

    #[test]
    fn burst_merges_across_bucket_boundary() {
        let mut a = TargetAccumulator::new(0, TargetRole::Wan, 1, 1000);
        a.push(&s(0, 0, Outcome::Reply, Some(10_000)));
        a.push(&s(1, 1_000_000, Outcome::Timeout, None));
        a.push(&s(2, 2_000_000, Outcome::Timeout, None));
        let a = a.finish();
        let mut b = TargetAccumulator::new(60_000, TargetRole::Wan, 1, 1000);
        b.push(&s(3, 3_000_000, Outcome::Timeout, None));
        b.push(&s(4, 4_000_000, Outcome::Timeout, None));
        b.push(&s(5, 5_000_000, Outcome::Reply, Some(12_000)));
        let b = b.finish();
        let m = merge_target_rollups(&[a, b]).unwrap();
        assert_eq!(m.longest_burst, 4);
        assert_eq!(m.replies, 2);
        assert_eq!(m.lost, 4);
        assert_eq!(m.attempts(), 6);
        let mm = rollup_to_target_metrics(&m);
        assert_eq!(mm.longest_outage_ms, 4000.0);
        assert!((mm.loss_fraction.unwrap() - 4.0 / 6.0).abs() < 1e-9);
    }

    #[test]
    fn prefix_suffix_across_all_lost_bucket() {
        let mut a = TargetAccumulator::new(0, TargetRole::Wan, 1, 1000);
        a.push(&s(0, 0, Outcome::Reply, Some(10_000)));
        a.push(&s(1, 1_000_000, Outcome::Timeout, None));
        let a = a.finish();
        let mut b = TargetAccumulator::new(60_000, TargetRole::Wan, 1, 1000);
        b.push(&s(2, 2_000_000, Outcome::Timeout, None));
        b.push(&s(3, 3_000_000, Outcome::Timeout, None));
        let b = b.finish();
        let mut c = TargetAccumulator::new(120_000, TargetRole::Wan, 1, 1000);
        c.push(&s(4, 4_000_000, Outcome::Timeout, None));
        c.push(&s(5, 5_000_000, Outcome::Reply, Some(11_000)));
        let c = c.finish();
        let m = merge_target_rollups(&[a, b, c]).unwrap();
        assert_eq!(m.longest_burst, 4);
        assert_eq!(m.prefix_burst, 0);
        assert_eq!(m.suffix_burst, 0);
    }

    #[test]
    fn in_place_merges_match_value_merges() {
        let mut a = TargetAccumulator::new(0, TargetRole::Wan, 1, 1000);
        a.push(&s(0, 0, Outcome::Reply, Some(10_000)));
        a.push(&s(1, 1_000_000, Outcome::Timeout, None));
        let a = a.finish();
        let mut b = TargetAccumulator::new(10_000, TargetRole::Wan, 1, 1000);
        b.push(&s(2, 2_000_000, Outcome::Timeout, None));
        b.push(&s(3, 3_000_000, Outcome::Reply, Some(12_000)));
        let b = b.finish();
        let expected = merge_two_target_rollups(&a, &b);
        let mut actual = a.clone();
        merge_target_rollup_in_place(&mut actual, &b);
        assert_eq!(actual, expected);

        let make = |rssi: i16, tx: u32, ts: i64| LinkSample {
            ts_utc_ms: ts,
            connected: true,
            rssi_dbm: Some(rssi),
            tx_rate_kbps: Some(tx),
            rx_rate_kbps: Some(tx / 2),
            underlay_wifi: true,
            ..Default::default()
        };
        let mut la = LinkAccumulator::new(0);
        la.push(&make(-60, 1000, 0));
        la.push(&make(-58, 1100, 1000));
        let la = la.finish();
        let mut lb = LinkAccumulator::new(10_000);
        lb.push(&make(-62, 900, 10_000));
        let lb = lb.finish();
        let expected = merge_two_link_rollups(&la, &lb);
        let mut actual = la.clone();
        merge_link_rollup_in_place(&mut actual, &lb);
        assert_eq!(actual, expected);
    }

    #[test]
    fn link_hist_quantiles_and_merge() {
        let mut h = SmallHist::rssi();
        for v in -80..=-50 {
            h.add(v as f32);
        }
        let q = h.quantile(0.10).unwrap();
        assert!((q - -77.0).abs() <= 1.5, "q={q}");
        let mut h2 = h.clone();
        h2.merge(&h);
        assert_eq!(h2.count(), h.count() * 2);
    }
}
