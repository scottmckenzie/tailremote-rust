//! Delay statistics in fixed memory.
use std::collections::VecDeque;
use std::time::Duration;

/// 0.1 ms each. The first covers up to 0.05 ms, the last is centred on 100 ms.
const BUCKETS: usize = 1001;
/// How many of the last measurements of lost packets count as recent, which is as many seconds.
const RECENT_LOSS: usize = 5;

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
    pub network: NetworkReport,
}

/// How well the viewer can be reached. This and the estimate decide whether frames leave at once.
#[derive(Clone, Copy, Debug, Default)]
pub struct NetworkReport {
    /// How long the viewer took for its last answer.
    pub reply: Option<Duration>,
    /// The fastest of its last answers, which is the one that decides.
    pub fastest: Option<Duration>,
    /// The share of lost packets in the worst of the last seconds.
    pub loss: Option<f32>,
    /// Of the whole session. Measured every second, but the viewer is asked less often, so an
    /// answer can count more than once.
    pub replies: Percentiles,
    /// The share of lost packets in the worst second of the whole session.
    pub most_loss: Option<f32>,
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
    replies: Histogram,
    reply: Option<Duration>,
    fastest: Option<Duration>,
    /// The oldest first.
    losses: VecDeque<f32>,
    most_loss: Option<f32>,
}

impl Delays {
    pub(super) fn record(&mut self, encode: Duration, send: Duration) {
        self.encode.record(encode);
        self.send.record(send);
        self.total.record(encode + send);
    }

    /// What was measured in the last second. `fastest` is of the last answers.
    pub(super) fn network(
        &mut self,
        reply: Option<Duration>,
        fastest: Option<Duration>,
        loss: Option<f32>,
    ) {
        if let Some(reply) = reply {
            self.replies.record(reply);
            self.reply = Some(reply);
        }
        self.fastest = fastest.or(self.fastest);
        if let Some(loss) = loss {
            if self.losses.len() == RECENT_LOSS {
                self.losses.pop_front();
            }
            self.losses.push_back(loss);
            self.most_loss = Some(self.most_loss.map_or(loss, |most| most.max(loss)));
        }
    }

    pub(super) fn report(&self) -> DelayReport {
        DelayReport {
            encode: self.encode.percentiles(),
            send: self.send.percentiles(),
            total: self.total.percentiles(),
            estimate_bps: self.estimate_bps,
            network: NetworkReport {
                reply: self.reply,
                fastest: self.fastest,
                loss: self.losses.iter().copied().reduce(f32::max),
                replies: self.replies.percentiles(),
                most_loss: self.most_loss,
            },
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
    fn the_network_report_has_the_last_seconds_and_the_whole_session() {
        let mut d = Delays::default();
        let n = d.report().network;
        assert_eq!(
            (n.reply, n.fastest, n.loss, n.most_loss),
            Default::default()
        );
        assert_eq!(n.replies.count, 0);

        d.network(Some(ms(30.0)), Some(ms(20.0)), Some(0.25));
        for _ in 0..RECENT_LOSS - 1 {
            d.network(Some(ms(4.0)), Some(ms(2.0)), Some(0.01));
        }
        let n = d.report().network;
        assert_eq!((n.reply, n.fastest), (Some(ms(4.0)), Some(ms(2.0))));
        assert_eq!((n.loss, n.most_loss), (Some(0.25), Some(0.25)));
        assert!(near(n.replies.p50_ms, 4.0) && near(n.replies.max_ms, 30.0));

        // The bad second is now too long ago for the last figures.
        d.network(None, None, Some(0.0));
        let n = d.report().network;
        assert_eq!((n.loss, n.most_loss), (Some(0.01), Some(0.25)));
        // A second without an answer leaves the one before it.
        assert_eq!((n.reply, n.fastest), (Some(ms(4.0)), Some(ms(2.0))));
        assert_eq!(n.replies.count, RECENT_LOSS as u64);
    }

    #[test]
    fn a_percentile_is_never_above_the_maximum() {
        let mut h = Histogram::default();
        h.record(Duration::from_micros(2070));
        let p = h.percentiles();
        assert!(p.p50_ms <= p.max_ms, "{p:?}");
    }
}
