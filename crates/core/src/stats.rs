/// Nearest-rank quantile over unsorted values. Sorts the slice in place.
pub fn quantile_u32(values: &mut [u32], p: f64) -> Option<u32> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let n = values.len();
    let rank = ((p.clamp(0.0, 1.0)) * n as f64).ceil() as usize;
    let idx = rank.clamp(1, n) - 1;
    Some(values[idx])
}

/// RFC 3550-style smoothed jitter step. RTT differences are used instead of
/// transit-time differences; the fixed clock offset cancels for round trips.
pub fn rfc3550_step(previous_us: f64, abs_rtt_delta_us: f64) -> f64 {
    previous_us + (abs_rtt_delta_us - previous_us) / 16.0
}

pub const HIST_BINS: usize = 192;
const HIST_BINS_F: f64 = HIST_BINS as f64;
const HIST_LN_MAX: f64 = 9.210440366976517; // ln(1 + 10_000) = ln(10001)

/// Mergeable log1p duration histogram.
///
/// Bin b covers [lower(b), lower(b+1)) where
/// lower(b) = 1000 * ((1 + 10_000)^(b / 192) - 1) microseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DurationHist {
    bins: [u32; HIST_BINS],
}

impl Default for DurationHist {
    fn default() -> Self {
        Self::new()
    }
}

impl DurationHist {
    pub fn new() -> Self {
        Self {
            bins: [0u32; HIST_BINS],
        }
    }

    pub fn bin_for_us(us: u32) -> usize {
        let x_ms = us as f64 / 1000.0;
        let b = ((1.0 + x_ms).ln() / HIST_LN_MAX * HIST_BINS_F).floor();
        if b <= 0.0 {
            0
        } else if b >= (HIST_BINS - 1) as f64 {
            HIST_BINS - 1
        } else {
            b as usize
        }
    }

    pub fn lower_us(bin: usize) -> u32 {
        let b = bin.min(HIST_BINS) as f64;
        let x = 10001.0f64.powf(b / HIST_BINS_F); // 1 + max duration in ms
        (1000.0 * (x - 1.0)).round().max(0.0) as u32
    }

    pub fn add_us(&mut self, us: u32) {
        let b = Self::bin_for_us(us);
        self.bins[b] = self.bins[b].saturating_add(1);
    }

    pub fn merge(&mut self, other: &DurationHist) {
        for (a, b) in self.bins.iter_mut().zip(other.bins.iter()) {
            *a = a.saturating_add(*b);
        }
    }

    pub fn count(&self) -> u32 {
        self.bins.iter().fold(0u32, |a, &b| a.saturating_add(b))
    }

    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    pub fn quantile_us(&self, p: f64) -> Option<u32> {
        let n = self.count();
        if n == 0 {
            return None;
        }
        let rank = ((p.clamp(0.0, 1.0)) * n as f64).ceil().max(1.0) as u32;
        let rank = rank.min(n);
        let mut before = 0u32;
        for (i, &c) in self.bins.iter().enumerate() {
            if c == 0 {
                continue;
            }
            if before + c >= rank {
                let lo = Self::lower_us(i) as f64;
                let hi = Self::lower_us(i + 1) as f64;
                let frac = ((rank - before) as f64 - 0.5).max(0.0) / c as f64;
                return Some((lo + (hi - lo) * frac.clamp(0.0, 1.0)).round() as u32);
            }
            before += c;
        }
        Some(Self::lower_us(HIST_BINS - 1))
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HIST_BINS * 4);
        for b in self.bins {
            out.extend_from_slice(&b.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != HIST_BINS * 4 {
            return None;
        }
        let mut h = Self::new();
        for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
            h.bins[i] = u32::from_le_bytes(*chunk);
        }
        Some(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_roundtrip_and_accuracy() {
        let samples: Vec<u32> = (1..=10_000).map(|i| ((i * 37) % 250_000) as u32).collect();
        let mut hist = DurationHist::new();
        let mut exact = samples.clone();
        for &s in &samples {
            hist.add_us(s);
        }
        let decoded = DurationHist::from_bytes(&hist.to_bytes()).unwrap();
        assert_eq!(hist, decoded);
        for p in [0.5, 0.95, 0.99, 0.999] {
            let e = quantile_u32(&mut exact, p).unwrap() as f64;
            let h = hist.quantile_us(p).unwrap() as f64;
            let err = (h - e).abs() / e.max(1.0);
            assert!(err < 0.06, "p={p} exact={e} hist={h} err={err}");
        }
    }

    #[test]
    fn merging_equals_one_shot() {
        let mut a = DurationHist::new();
        let mut b = DurationHist::new();
        let mut all = DurationHist::new();
        for i in 1..=500u32 {
            let v = i * 333;
            if i % 2 == 0 {
                a.add_us(v);
            } else {
                b.add_us(v);
            }
            all.add_us(v);
        }
        a.merge(&b);
        assert_eq!(a, all);
    }
}
