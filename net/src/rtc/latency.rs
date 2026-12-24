//! Delay statistics in fixed memory.
use std::time::Duration;

/// 0.1 ms each. The first covers up to 0.05 ms, the last is centred on 100 ms.
const BUCKETS: usize = 1001;

#[derive(Clone, Copy, Debug, Default)]
pub struct Percentiles {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub count: u64,
}

/// `encode` is captured to encoded, `send` is encoded to last packet sent,
/// and `total` is both.
#[derive(Clone, Copy, Debug, Default)]
pub struct DelayReport {
    pub encode: Percentiles,
    pub send: Percentiles,
    pub total: Percentiles,
    pub estimate_bps: u64,
}

pub struct Histogram {
    buckets: [u64; BUCKETS],
    /// Everything slower than the last bucket.
    over: u64,
    max: Duration,
}

impl Default for Histogram {
    fn default() -> Self {
        Histogram {
            buckets: [0; BUCKETS],
            over: 0,
            max: Duration::ZERO,
        }
    }
}

impl Histogram {
    pub fn record(&mut self, value: Duration) {
        let nearest = (value.as_micros() + 50) / 100;
        match self.buckets.get_mut(nearest as usize) {
            Some(b) => *b += 1,
            None => self.over += 1,
        }
        self.max = self.max.max(value);
    }

    pub fn percentiles(&self) -> Percentiles {
        let count = self.buckets.iter().sum::<u64>() + self.over;
        let max_ms = self.max.as_secs_f64() * 1e3;
        // The smallest value that at least `percent` of all values do not exceed.
        let at = |percent: u64| {
            let rank = (count * percent).div_ceil(100);
            let mut seen = 0;
            for (i, n) in self.buckets.iter().enumerate() {
                seen += n;
                if seen >= rank {
                    return (i as f64 / 10.0).min(max_ms);
                }
            }
            max_ms
        };
        Percentiles {
            p50_ms: at(50),
            p95_ms: at(95),
            p99_ms: at(99),
            max_ms,
            count,
        }
    }
}

/// What a session has measured so far.
#[derive(Default)]
pub(super) struct Delays {
    encode: Histogram,
    send: Histogram,
    total: Histogram,
    pub(super) estimate_bps: u64,
}

impl Delays {
    pub(super) fn record(&mut self, encode: Duration, send: Duration) {
        self.encode.record(encode);
        self.send.record(send);
        self.total.record(encode + send);
    }

    pub(super) fn report(&self) -> DelayReport {
        DelayReport {
            encode: self.encode.percentiles(),
            send: self.send.percentiles(),
            total: self.total.percentiles(),
            estimate_bps: self.estimate_bps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: f64) -> Duration {
        Duration::from_secs_f64(v / 1e3)
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.1
    }

    #[test]
    fn percentiles_of_two_groups() {
        let mut h = Histogram::default();
        for _ in 0..95 {
            h.record(ms(2.0));
        }
        for _ in 0..5 {
            h.record(ms(20.0));
        }
        let p = h.percentiles();
        assert!(near(p.p50_ms, 2.0), "{p:?}");
        assert!(near(p.p95_ms, 2.0), "{p:?}");
        assert!(near(p.p99_ms, 20.0), "{p:?}");
        assert!(near(p.max_ms, 20.0), "{p:?}");
        assert_eq!(p.count, 100);
        // One more slow value puts more than 5% above 2 ms.
        h.record(ms(20.0));
        assert!(near(h.percentiles().p95_ms, 20.0));
    }

    #[test]
    fn every_bucket_reads_back() {
        for tenths in (0..=1000).step_by(7) {
            let mut h = Histogram::default();
            let v = tenths as f64 / 10.0;
            h.record(ms(v));
            assert!(near(h.percentiles().p50_ms, v), "{v}");
        }
    }

    #[test]
    fn slow_values_share_one_bucket_and_keep_the_maximum() {
        let mut h = Histogram::default();
        for _ in 0..99 {
            h.record(ms(1.0));
        }
        h.record(ms(250.0));
        h.record(ms(5000.0));
        let p = h.percentiles();
        assert!(near(p.p50_ms, 1.0));
        assert!(near(p.max_ms, 5000.0));
        // 2 of 101 are off the scale, so the 99th percentile is too.
        assert!(near(p.p99_ms, 5000.0), "{p:?}");
    }

    #[test]
    fn empty_is_zero() {
        let p = Histogram::default().percentiles();
        assert_eq!((p.count, p.p50_ms, p.p99_ms, p.max_ms), (0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn a_percentile_is_never_above_the_maximum() {
        let mut h = Histogram::default();
        h.record(Duration::from_micros(2070));
        let p = h.percentiles();
        assert!(p.p50_ms <= p.max_ms, "{p:?}");
    }
}
