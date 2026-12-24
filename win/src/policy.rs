// Pure decision logic with no Windows calls, so it tests on Linux.
// Time always comes in as an argument; nothing here reads the clock.

use protocol::media::VideoCodec;
use std::time::{Duration, Instant};

const STALL_FRAMES: u32 = 20;
const STALL_TIME: Duration = Duration::from_millis(2500);

/// Detects an encoder that takes frames but never outputs any. One per encoder instance.
pub struct Watchdog {
    first: Option<Instant>,
    submitted: u32,
    produced: bool,
}

impl Watchdog {
    pub fn new() -> Self {
        Self {
            first: None,
            submitted: 0,
            produced: false,
        }
    }

    /// Call per frame given to the encoder. True means the encoder is stalled.
    pub fn submitted(&mut self, now: Instant) -> bool {
        if self.produced {
            return false;
        }
        let first = *self.first.get_or_insert(now);
        self.submitted = self.submitted.saturating_add(1);
        self.submitted >= STALL_FRAMES && now.saturating_duration_since(first) >= STALL_TIME
    }

    /// Call when the encoder outputs anything; it is alive from then on.
    pub fn produced(&mut self) {
        self.produced = true;
    }
}

impl Default for Watchdog {
    fn default() -> Self {
        Self::new()
    }
}

/// Caps the frame rate. Accepts a frame slightly early so display jitter does not drop frames.
pub struct FrameLimiter {
    interval: Duration,
    next_due: Option<Instant>,
}

impl FrameLimiter {
    pub fn new(fps: u32) -> Self {
        Self {
            interval: Self::interval_for(fps),
            next_due: None,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.interval = Self::interval_for(fps);
    }

    fn interval_for(fps: u32) -> Duration {
        Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)))
    }

    pub fn accept(&mut self, captured_at: Instant) -> bool {
        let Some(due) = self.next_due else {
            self.next_due = Some(captured_at + self.interval);
            return true;
        };
        // A tolerance of interval / 10 still drops frames on a jittering 120 Hz display.
        if captured_at + self.interval / 5 < due {
            return false;
        }
        // After a long gap restart the schedule instead of accepting a burst to catch up.
        self.next_due = Some(
            if captured_at.saturating_duration_since(due) > self.interval {
                captured_at + self.interval
            } else {
                due + self.interval
            },
        );
        true
    }
}

/// Encode only if the viewer has room for the frame and nothing is already waiting.
/// The check is before encoding because an encoded frame cannot be dropped.
pub fn should_encode(input_credits: u32, backlog: usize) -> bool {
    input_credits > 0 && backlog <= 1
}

/// Delay before resending an unchanged screen, growing the longer it stays still.
pub fn still_interval(resends_since_change: u32) -> Duration {
    const MS: [u64; 6] = [35, 50, 70, 95, 120, 150];
    let ms = MS
        .get(resends_since_change as usize)
        .copied()
        .unwrap_or(250);
    Duration::from_millis(ms)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    Restart(VideoCodec),
    Software,
    GiveUp,
}

/// What to do after an encoder failure. `failures` counts failures of `current`,
/// including this one; the caller resets it to 0 whenever the codec changes.
pub fn next_recovery(current: VideoCodec, failures: u32, fallback: Option<VideoCodec>) -> Recovery {
    if failures <= 1 {
        return Recovery::Restart(current);
    }
    match current {
        VideoCodec::H264 if failures == 2 => Recovery::Software,
        VideoCodec::H264 => Recovery::GiveUp,
        VideoCodec::H265 => fallback.map_or(Recovery::GiveUp, Recovery::Restart),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureChoice {
    Auto,
    Wgc,
    Dxgi,
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::media::VideoCodec::{H264, H265};
    use std::time::{Duration, Instant};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn watchdog_needs_frames_and_time() {
        let t0 = Instant::now();

        let mut w = Watchdog::new();
        assert!((0..100).all(|i| !w.submitted(t0 + Duration::from_micros(i * 10_000))));

        let mut w = Watchdog::new();
        assert!((0..19).all(|i| !w.submitted(t0 + ms(i * 526))));

        let mut w = Watchdog::new();
        for i in 0..19 {
            assert!(!w.submitted(t0 + ms(i * 10)));
        }
        assert!(!w.submitted(t0 + ms(2499)), "20th frame, too early");
        assert!(w.submitted(t0 + ms(2500)), "21st frame, time reached");

        let mut w = Watchdog::new();
        for i in 0..30 {
            w.submitted(t0 + ms(i));
        }
        w.produced();
        assert!(!w.submitted(t0 + ms(60_000)));
    }

    #[test]
    fn limiter() {
        let t0 = Instant::now();
        let at = |ns: u64| t0 + Duration::from_nanos(ns);

        // 120 Hz display with a repeating jitter pattern of +-0.5 ms. The first frame is late and the
        // second early, so it is 1 ms ahead of its due time, which interval / 10 would reject.
        let jitter: [i64; 6] = [500_000, -500_000, 300_000, -300_000, 450_000, -450_000];
        let mut l = FrameLimiter::new(120);
        for i in 0..1200u64 {
            let t = (i as i64 * 8_333_333 + 1_000_000 + jitter[i as usize % 6]) as u64;
            assert!(l.accept(at(t)), "frame {i} dropped");
        }

        // 240 Hz input, every second frame.
        let mut l = FrameLimiter::new(120);
        let n = (0..2400u64).filter(|i| l.accept(at(i * 4_166_666))).count();
        assert_eq!(n, 1200);
        let mut l = FrameLimiter::new(120);
        let pattern: Vec<bool> = (0..6u64).map(|i| l.accept(at(i * 4_166_666))).collect();
        assert_eq!(pattern, [true, false, true, false, true, false]);

        // 144 Hz input over 10 s.
        let mut l = FrameLimiter::new(120);
        let n = (0..1440u64).filter(|i| l.accept(at(i * 6_944_444))).count();
        assert!((1150..=1205).contains(&n), "accepted {n}");

        // After a 1 s gap: accepted, and pacing resumes without a burst.
        let mut l = FrameLimiter::new(120);
        assert!(l.accept(at(0)));
        let gap = 1_000_000_000;
        assert!(l.accept(at(gap)));
        let n = (1..=10u64)
            .filter(|i| l.accept(at(gap + i * 4_166_666)))
            .count();
        assert_eq!(n, 5);
    }

    #[test]
    fn limiter_set_fps_changes_pace() {
        let t0 = Instant::now();
        let mut l = FrameLimiter::new(30);
        assert!(l.accept(t0));
        l.set_fps(60);
        // The 30 fps schedule still applies to the next frame, then 60 fps pacing takes over.
        assert!(l.accept(t0 + ms(34)));
        assert!(!l.accept(t0 + ms(40)));
        assert!(l.accept(t0 + ms(51)));
    }

    #[test]
    fn gate() {
        assert!(!should_encode(0, 0));
        assert!(should_encode(1, 0));
        assert!(should_encode(1, 1));
        assert!(!should_encode(1, 2));
    }

    #[test]
    fn still_frames() {
        let want = [35, 50, 70, 95, 120, 150];
        for (n, w) in want.iter().enumerate() {
            assert_eq!(still_interval(n as u32), ms(*w));
        }
        assert_eq!(still_interval(6), ms(250));
        assert_eq!(still_interval(1000), ms(250));
        assert_eq!(still_interval(u32::MAX), ms(250));
    }

    #[test]
    fn recovery() {
        assert_eq!(next_recovery(H265, 1, Some(H264)), Recovery::Restart(H265));
        assert_eq!(next_recovery(H265, 2, Some(H264)), Recovery::Restart(H264));
        assert_eq!(next_recovery(H264, 1, None), Recovery::Restart(H264));
        assert_eq!(next_recovery(H264, 2, None), Recovery::Software);
        assert_eq!(next_recovery(H264, 3, None), Recovery::GiveUp);
        assert_eq!(next_recovery(H264, 9, None), Recovery::GiveUp);
        assert_eq!(next_recovery(H265, 1, None), Recovery::Restart(H265));
        assert_eq!(next_recovery(H265, 2, None), Recovery::GiveUp);
    }
}
