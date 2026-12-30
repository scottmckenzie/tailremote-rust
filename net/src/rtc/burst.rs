//! Decides whether a frame may leave all at once.
//!
//! `str0m` spreads the packets of a frame out, a little faster than its estimate of the network.
//! On a home network that only costs time: 4 ms for a frame at 50 Mbit/s and 60 fps. So there a
//! frame goes out in one go, as upstream does it. Its limits are upstream's as well.

use super::bitrate::encoder_bitrate;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A viewer that answers sooner is at home, or as good as there.
const NEAR: Duration = Duration::from_millis(15);
/// So many of the last answers count, which is as many seconds.
const RECENT: usize = 10;
/// The share of lost packets from which on the network has trouble.
const LOSS: f32 = 0.02;
/// How long frames are spread out after trouble.
const REST: Duration = Duration::from_secs(3);
/// The most bytes at once. Keyframes are larger, and a switch or an access point might have no
/// room for one.
const MOST: usize = 256 * 1024;

#[derive(Default)]
pub(super) struct Burst {
    /// How long the last answers took, the oldest first.
    answers: VecDeque<Duration>,
    trouble: Option<Instant>,
}

impl Burst {
    /// What `str0m` measured in the last second.
    pub(super) fn measured(&mut self, answer: Option<Duration>, loss: Option<f32>, now: Instant) {
        if let Some(answer) = answer {
            if self.answers.len() == RECENT {
                self.answers.pop_front();
            }
            self.answers.push_back(answer);
        }
        if loss.is_some_and(|l| l >= LOSS) {
            self.trouble = Some(now);
        }
    }

    /// The fastest of the last answers. It decides, because a laptop on Wi-Fi often sleeps and then
    /// answers late.
    pub(super) fn fastest(&self) -> Option<Duration> {
        self.answers.iter().min().copied()
    }

    /// `waiting`: the bytes of the new frame and of those before it that have not left yet.
    pub(super) fn allowed(
        &self,
        estimate_bps: u64,
        cap_bps: u32,
        waiting: usize,
        now: Instant,
    ) -> bool {
        let near = self.fastest().is_some_and(|a| a < NEAR);
        let resting = self
            .trouble
            .is_some_and(|t| now.saturating_duration_since(t) < REST);
        // Falls below when the network gets slower, also by what is sent here.
        let room = encoder_bitrate(estimate_bps, cap_bps) == cap_bps;
        near && !resting && room && waiting <= MOST
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: u32 = 50_000_000;
    const PLENTY: u64 = 150_000_000;
    const FRAME: usize = 100_000;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// One that has seen a near viewer without loss.
    fn near(now: Instant) -> Burst {
        let mut b = Burst::default();
        b.measured(Some(ms(2)), Some(0.0), now);
        b
    }

    #[test]
    fn a_frame_to_a_near_viewer_goes_at_once() {
        let now = Instant::now();
        assert!(near(now).allowed(PLENTY, CAP, FRAME, now));
    }

    #[test]
    fn nothing_goes_at_once_before_the_network_was_measured() {
        let now = Instant::now();
        let mut b = Burst::default();
        assert!(!b.allowed(PLENTY, CAP, FRAME, now));
        b.measured(None, None, now);
        assert!(!b.allowed(PLENTY, CAP, FRAME, now));
    }

    #[test]
    fn a_far_viewer_gets_its_frames_spread_out() {
        let now = Instant::now();
        let mut b = Burst::default();
        b.measured(Some(ms(15)), Some(0.0), now);
        assert!(!b.allowed(PLENTY, CAP, FRAME, now));
    }

    #[test]
    fn one_slow_answer_does_not_make_a_near_viewer_far() {
        // A laptop on Wi-Fi sleeps between packets and then answers late.
        let now = Instant::now();
        let mut b = near(now);
        for _ in 0..RECENT - 1 {
            b.measured(Some(ms(80)), Some(0.0), now);
        }
        assert!(b.allowed(PLENTY, CAP, FRAME, now));
        // But only slow answers do: the viewer has left the house.
        b.measured(Some(ms(80)), Some(0.0), now);
        assert!(!b.allowed(PLENTY, CAP, FRAME, now));
    }

    #[test]
    fn the_report_gets_the_answer_that_decides() {
        let now = Instant::now();
        let mut b = Burst::default();
        assert_eq!(b.fastest(), None);
        for n in [30, 20, 40] {
            b.measured(Some(ms(n)), Some(0.0), now);
        }
        assert_eq!(b.fastest(), Some(ms(20)));
    }

    #[test]
    fn lost_packets_stop_it_for_a_while() {
        let start = Instant::now();
        let mut b = near(start);
        b.measured(Some(ms(2)), Some(0.02), start);
        assert!(!b.allowed(PLENTY, CAP, FRAME, start));
        b.measured(Some(ms(2)), Some(0.0), start + ms(1000));
        assert!(!b.allowed(PLENTY, CAP, FRAME, start + REST - ms(1)));
        assert!(b.allowed(PLENTY, CAP, FRAME, start + REST));
        // A packet now and then is normal.
        b.measured(Some(ms(2)), Some(0.019), start + REST);
        assert!(b.allowed(PLENTY, CAP, FRAME, start + REST));
    }

    #[test]
    fn the_network_must_have_room_for_the_full_bitrate() {
        let now = Instant::now();
        let b = near(now);
        // The encoder gets 90 % of the estimate.
        assert!(!b.allowed(55_000_000, CAP, FRAME, now));
        assert!(b.allowed(56_000_000, CAP, FRAME, now));
        // A viewer that wants little needs little.
        assert!(b.allowed(4_000_000, 3_000_000, FRAME, now));
    }

    #[test]
    fn too_much_at_once_is_spread_out() {
        let now = Instant::now();
        let b = near(now);
        assert!(b.allowed(PLENTY, CAP, MOST, now));
        assert!(!b.allowed(PLENTY, CAP, MOST + 1, now));
    }
}
