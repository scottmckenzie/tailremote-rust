// Pure decision logic with no Windows calls, so it tests on Linux.
// Time always comes in as an argument; nothing here reads the clock.

use protocol::media::VideoCodec;
use std::collections::VecDeque;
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

/// Turns a reading of a Windows tick counter into an `Instant`. `now_ticks` and `now` are the
/// same moment. A reading in the future counts as now, so an age is never negative.
pub fn instant_from_qpc(
    ticks: i64,
    now_ticks: i64,
    ticks_per_second: i64,
    now: Instant,
) -> Instant {
    let behind = i128::from(now_ticks) - i128::from(ticks);
    if behind <= 0 || ticks_per_second <= 0 {
        return now;
    }
    let nanos = behind * 1_000_000_000 / i128::from(ticks_per_second);
    let age = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
    now.checked_sub(age).unwrap_or(now)
}

/// Y, Cb and Cr of one RGB colour: BT.709, 16-235. The shader must give the same.
pub fn bt709(rgb: [u8; 3]) -> [u8; 3] {
    let [r, g, b] = rgb.map(|v| f64::from(v) / 255.0);
    let y = 16.0 + 219.0 * (0.2126 * r + 0.7152 * g + 0.0722 * b);
    let cb = 128.0 + 224.0 * (-0.114572 * r - 0.385428 * g + 0.5 * b);
    let cr = 128.0 + 224.0 * (0.5 * r - 0.454153 * g - 0.045847 * b);
    [y, cb, cr].map(|v| v.round() as u8)
}

/// The value that `percent` of all values do not exceed (nearest rank). None without values.
pub fn percentile(values: &[Duration], percent: usize) -> Option<Duration> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let rank = (sorted.len() * percent).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

/// Gives encoder inputs their sample times (100 ns units) and finds the input an output
/// belongs to. One per encoder instance.
pub struct SampleClock {
    interval: i64,
    last: Option<(i64, Instant)>,
    pending: VecDeque<(i64, Instant)>,
}

impl SampleClock {
    /// More than any encoder holds back; older entries are frames that never came out.
    const MAX_PENDING: usize = 64;

    pub fn new(fps: u32) -> Self {
        Self {
            interval: (10_000_000 / i64::from(fps.max(1))).max(1),
            last: None,
            pending: VecDeque::new(),
        }
    }

    /// Time and duration for the next input. The times follow the capture times but always rise
    /// by one to two frame intervals, so a pause does not hand the rate control a huge budget.
    pub fn stamp(&mut self, captured_at: Instant) -> (i64, i64) {
        let (time, duration) = match self.last {
            None => (0, self.interval),
            Some((time, previous)) => {
                let passed = captured_at.saturating_duration_since(previous).as_nanos() / 100;
                let step = i64::try_from(passed)
                    .unwrap_or(i64::MAX)
                    .clamp(self.interval, self.interval * 2);
                (time + step, step)
            }
        };
        self.last = Some((time, captured_at));
        if self.pending.len() == Self::MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back((time, captured_at));
        (time, duration)
    }

    /// Capture time of the input with this sample time. Inputs are at least one interval apart,
    /// so half an interval of rounding by the driver is still certain. A driver that returns
    /// other times gets the oldest waiting input.
    pub fn take(&mut self, sample_time: i64) -> Option<Instant> {
        let tolerance = self.interval.unsigned_abs() / 2;
        let found = self
            .pending
            .iter()
            .position(|(time, _)| time.abs_diff(sample_time) <= tolerance)
            .unwrap_or(0);
        self.pending.remove(found).map(|(_, at)| at)
    }
}

/// The parameter sets in an Annex B stream, each behind a four-byte start code. A set at the
/// very end is left out because the data may be cut short there.
pub fn parameter_sets(codec: VideoCodec, annex_b: &[u8]) -> Vec<u8> {
    let mut sets = Vec::new();
    for pair in start_codes(annex_b).windows(2) {
        let mut unit = &annex_b[pair[0] + 3..pair[1]];
        // Zeros in front of a start code belong to it, not to the unit.
        while let [rest @ .., 0] = unit {
            unit = rest;
        }
        let wanted = unit.first().is_some_and(|b| match codec {
            VideoCodec::H264 => matches!(b & 0x1f, 7 | 8),
            VideoCodec::H265 => matches!((b >> 1) & 0x3f, 32..=34),
        });
        if wanted {
            sets.extend_from_slice(&[0, 0, 0, 1]);
            sets.extend_from_slice(unit);
        }
    }
    sets
}

/// Where the start codes of an Annex B stream are.
fn start_codes(annex_b: &[u8]) -> Vec<usize> {
    annex_b
        .windows(3)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1])
        .map(|(i, _)| i)
        .collect()
}

/// How many bytes of a frame are filler, which some encoders add to hold a constant bitrate.
pub fn filler(codec: VideoCodec, annex_b: &[u8]) -> usize {
    let starts = start_codes(annex_b);
    let ends = starts.iter().copied().skip(1).chain([annex_b.len()]);
    starts
        .iter()
        .zip(ends)
        .filter(|(start, _)| {
            annex_b.get(*start + 3).is_some_and(|b| match codec {
                VideoCodec::H264 => b & 0x1f == 12,
                VideoCodec::H265 => (b >> 1) & 0x3f == 38,
            })
        })
        .map(|(start, end)| end - start)
        .sum()
}

/// Whether the frames are large enough to hold the pattern's noise. Copying a texture reports no
/// errors, and an encoder that gets empty pictures still delivers perfect frames, only tiny ones.
/// Per frame and not per second, because a slow encoder is no broken one. `bytes` is without
/// filler.
pub fn enough_bits(bytes: usize, frames: usize, bitrate: u32, fps: u32) -> Result<(), String> {
    let budget = u64::from(bitrate) / u64::from(fps.max(1));
    let found = bytes as u64 * 8 / frames.max(1) as u64;
    if found >= budget / 4 {
        return Ok(());
    }
    Err(format!(
        "only {} kbit per frame where {} kbit were allowed, so the encoder probably got empty pictures",
        found / 1000,
        budget / 1000
    ))
}

/// Cuts everything up to the last backslash from every line. The shader compiler puts the
/// current folder in front of file names, and that can contain the user's name.
pub fn without_paths(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.rsplit('\\').next().unwrap_or(line))
        .collect();
    lines.join("\n")
}

/// One encoder output in the self-test.
#[derive(Clone, Copy, Debug)]
pub struct Output {
    /// Number of the input it belongs to.
    pub frame: Option<usize>,
    pub key: bool,
    pub parameter_sets: bool,
}

/// Judges the outputs, in the order they arrived, of an encoder that was given `submitted`
/// frames and asked to make the frames in `keys` keyframes.
pub fn check_outputs(submitted: usize, keys: &[usize], outputs: &[Output]) -> Result<(), String> {
    if outputs.len() != submitted {
        return Err(format!("{} of {submitted} frames came out", outputs.len()));
    }
    let mut last = None;
    for o in outputs {
        let Some(frame) = o.frame else {
            return Err("an output belongs to no input".into());
        };
        if last.is_some_and(|l| frame <= l) {
            return Err(format!(
                "frame {frame} came out of order, so the encoder uses B-frames"
            ));
        }
        last = Some(frame);
        if keys.contains(&frame) && !o.key {
            return Err(format!(
                "frame {frame} was asked to be a keyframe but is not"
            ));
        }
        if o.key && !o.parameter_sets {
            return Err(format!("keyframe {frame} has no parameter sets"));
        }
    }
    Ok(())
}

/// How one hardware encoder did in the self-test.
#[derive(Clone, Debug)]
pub struct Encoding {
    pub name: String,
    /// The frame rate the program would use.
    pub wanted_fps: u32,
    /// The first way that worked. The program's own way is tried first.
    pub works: Option<Works>,
}

#[derive(Clone, Copy, Debug)]
pub struct Works {
    pub fps: u32,
    /// With a new texture for every frame, because the allocator's failed.
    pub fresh: bool,
}

/// The self-test's result and its last line.
pub fn closing_line(captured: bool, encoders: &[Encoding]) -> (bool, String) {
    let encoded = encoders.iter().any(|e| e.works.is_some());
    let passed = captured && encoded;
    let some = |any: bool| if any { "at least one" } else { "no" };
    let mut line = format!(
        "{}: {} capture method and {} hardware encoder work",
        if passed { "PASS" } else { "FAIL" },
        some(captured),
        some(encoded),
    );
    for e in encoders {
        let Some(works) = e.works else { continue };
        if works.fresh {
            line += &format!(
                "; the allocator failed for {}, which only works with fresh textures",
                e.name
            );
        }
        if works.fps < e.wanted_fps {
            line += &format!(
                "; {} works at {} frames per second but not at {}",
                e.name, works.fps, e.wanted_fps
            );
        }
    }
    (passed, line)
}

/// The colours of the self-test pattern as RGB: primaries for the matrix, greys and mixed
/// colours because only those show a wrong gamma step.
pub const BARS: [[u8; 3]; 12] = [
    [255, 255, 255],
    [0, 0, 0],
    [128, 128, 128],
    [64, 64, 64],
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [191, 191, 0],
    [0, 191, 191],
    [191, 0, 191],
    [200, 120, 40],
    [30, 90, 160],
];

/// The self-test's picture, as BGRA rows without padding: still colour bars above a strip of
/// noise that is different in every frame, so the encoder has to spend its whole bitrate.
pub struct Pattern {
    width: usize,
    height: usize,
    noise: Vec<u8>,
}

impl Pattern {
    /// So many frames in a row share no noise. With less, an encoder that keeps older frames or
    /// looks far for movement copies the noise instead of coding it, and its frames get as small
    /// as those of empty pictures.
    const STRIPS: usize = 6;
    /// Noise costs 5 bits per pixel and more even in a driver that limits its quality, so this is
    /// twice what `enough_bits` asks for at 24 frames per second and 40 Mbit/s.
    const NOISE_PIXELS: usize = 160_000;

    pub fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width as usize, height as usize);
        let mut p = Self {
            width,
            height,
            noise: Vec::new(),
        };
        let pixels = p.strip_rows().1 as usize * width * Self::STRIPS;
        let mut x = 0x9E37_79B9_u32;
        p.noise = (0..pixels)
            .flat_map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x.to_le_bytes()
            })
            .collect();
        p
    }

    /// The bars, over the full height.
    pub fn base(&self) -> Vec<u8> {
        let row: Vec<u8> = (0..self.width)
            .flat_map(|x| {
                let [r, g, b] = BARS[x * BARS.len() / self.width];
                [b, g, r, 255]
            })
            .collect();
        row.repeat(self.height)
    }

    /// Where to look for the pure colour of a bar.
    pub fn bar_centre(&self, bar: usize) -> (u32, u32) {
        let x = (2 * bar + 1) * self.width / (2 * BARS.len());
        ((x & !1) as u32, ((self.height / 4) & !1) as u32)
    }

    /// First row and number of rows of the strip: an eighth of the picture, more on small ones,
    /// but never more than half because the bars are measured in the upper half.
    pub fn strip_rows(&self) -> (u32, u32) {
        let rows = (self.height / 8).max(Self::NOISE_PIXELS.div_ceil(self.width));
        let top = (self.height - rows.min(self.height / 2)).next_multiple_of(2);
        (top as u32, (self.height - top) as u32)
    }

    /// The strip's pixels for one frame.
    pub fn strip(&self, frame: usize) -> &[u8] {
        let bytes = self.strip_rows().1 as usize * self.width * 4;
        &self.noise[frame % Self::STRIPS * bytes..][..bytes]
    }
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

    #[test]
    fn qpc_ticks_become_instants() {
        let now = Instant::now();
        // 10 MHz, the usual rate: 5 ms are 50,000 ticks.
        let at = |ticks| instant_from_qpc(ticks, 1_000_000_000, 10_000_000, now);
        assert_eq!(at(1_000_000_000 - 50_000), now - ms(5));
        assert_eq!(at(1_000_000_000), now);
        assert_eq!(at(1_000_000_001), now, "a tick in the future is now");
        assert_eq!(at(i64::MAX), now);
        // An odd rate, and a counter so large that ticks * 1e9 does not fit in 64 bits.
        let big = 9_000_000_000_000_000;
        assert_eq!(
            instant_from_qpc(big - 3_579_545, big, 3_579_545, now),
            now - ms(1000)
        );
        // Nonsense must not panic.
        assert_eq!(instant_from_qpc(0, 5, 0, now), now);
        instant_from_qpc(i64::MIN, i64::MAX, 1, now);
    }

    #[test]
    fn bt709_known_colours() {
        assert_eq!(bt709([0, 0, 0]), [16, 128, 128]);
        assert_eq!(bt709([255, 255, 255]), [235, 128, 128]);
        assert_eq!(bt709([128, 128, 128]), [126, 128, 128]);
        assert_eq!(bt709([255, 0, 0]), [63, 102, 240]);
        assert_eq!(bt709([0, 255, 0]), [173, 42, 26]);
        assert_eq!(bt709([0, 0, 255]), [32, 240, 118]);
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let up_to = |n: u64| (1..=n).rev().map(ms).collect::<Vec<_>>();
        assert_eq!(percentile(&up_to(100), 50), Some(ms(50)));
        assert_eq!(percentile(&up_to(100), 95), Some(ms(95)));
        assert_eq!(percentile(&up_to(100), 100), Some(ms(100)));
        assert_eq!(percentile(&up_to(10), 95), Some(ms(10)));
        assert_eq!(percentile(&up_to(1), 50), Some(ms(1)));
        assert_eq!(percentile(&up_to(3), 0), Some(ms(1)));
        assert_eq!(percentile(&[], 50), None);
    }

    #[test]
    fn sample_times_always_rise() {
        let t0 = Instant::now();
        let mut c = SampleClock::new(100); // one frame is 100,000 units of 100 ns
        assert_eq!(c.stamp(t0), (0, 100_000));
        assert_eq!(c.stamp(t0 + ms(15)), (150_000, 150_000), "real time passed");
        assert_eq!(c.stamp(t0 + ms(16)), (250_000, 100_000), "too close");
        assert_eq!(c.stamp(t0 + ms(16)), (350_000, 100_000), "same moment");
        assert_eq!(c.stamp(t0), (450_000, 100_000), "back in time");
        assert_eq!(c.stamp(t0 + ms(5000)), (650_000, 200_000), "after a pause");
        // A nonsense rate must not divide by zero or stop the clock.
        let mut c = SampleClock::new(0);
        let first = c.stamp(t0).0;
        assert!(c.stamp(t0).0 > first);
        let mut c = SampleClock::new(u32::MAX);
        let first = c.stamp(t0).0;
        assert!(c.stamp(t0).0 > first);
    }

    #[test]
    fn outputs_find_their_input_by_sample_time() {
        let t0 = Instant::now();
        let at = |i: u64| t0 + ms(i * 10);
        let mut c = SampleClock::new(100);
        let times: Vec<i64> = (0..4).map(|i| c.stamp(at(i)).0).collect();
        assert_eq!(
            c.take(times[1]),
            Some(at(1)),
            "frame 0 is late or was skipped"
        );
        assert_eq!(c.take(times[2] + 7), Some(at(2)), "a driver may round");
        assert_eq!(c.take(times[0]), Some(at(0)));
        // A driver that loses the times: outputs come in the order of the inputs.
        assert_eq!(c.take(-1), Some(at(3)));
        assert_eq!(c.take(times[3]), None, "nothing left");
        // Frames that never come out must not pile up.
        let mut c = SampleClock::new(100);
        for i in 0..1000 {
            c.stamp(at(i));
        }
        assert!(c.pending.len() <= 64);
        assert_eq!(c.take(999 * 100_000), Some(at(999)));
    }

    #[test]
    fn parameter_sets_are_cut_out() {
        // H.264: access unit delimiter, SPS, PPS, IDR slice, with both start code lengths.
        let key = [
            0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9,
        ];
        let sets = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3];
        assert_eq!(parameter_sets(H264, &key), sets);
        // H.265: VPS, SPS, PPS, IDR slice.
        let key = [
            0, 0, 0, 1, 0x40, 1, 5, 0, 0, 0, 1, 0x42, 1, 6, 0, 0, 0, 1, 0x44, 1, 7, 0, 0, 1, 0x26,
            1,
        ];
        let sets = [
            0, 0, 0, 1, 0x40, 1, 5, 0, 0, 0, 1, 0x42, 1, 6, 0, 0, 0, 1, 0x44, 1, 7,
        ];
        assert_eq!(parameter_sets(H265, &key), sets);
        // Nothing to find, and a set that may be cut short is left out.
        assert!(parameter_sets(H264, &[0, 0, 1, 0x65, 1]).is_empty());
        assert!(parameter_sets(H264, &[0, 0, 1, 0x67, 1, 2]).is_empty());
        assert!(parameter_sets(H264, &[]).is_empty());
        assert!(parameter_sets(H264, &[0, 0, 1]).is_empty());
    }

    fn output(frame: usize) -> Output {
        let key = frame == 0 || frame == 5;
        Output {
            frame: Some(frame),
            key,
            parameter_sets: key,
        }
    }

    #[test]
    fn closing_line_says_what_does_not_work() {
        let encoder = |name: &str, works| Encoding {
            name: name.into(),
            wanted_fps: 120,
            works,
        };
        let works = |fps, fresh| Some(Works { fps, fresh });
        let good = encoder("H264 on DISPLAY1", works(120, false));
        let fresh_only = encoder("H265 on DISPLAY1", works(120, true));
        let slow_only = encoder("H264 on DISPLAY2", works(60, false));
        let bad = encoder("H265 on DISPLAY2", None);

        let both = "PASS: at least one capture method and at least one hardware encoder work";
        let says = |captured, encoders: &[&Encoding], passed: bool, text: &str| {
            let encoders: Vec<Encoding> = encoders.iter().map(|e| (*e).clone()).collect();
            assert_eq!(
                closing_line(captured, &encoders),
                (passed, text.to_string())
            );
        };
        says(true, &[&good], true, both);
        says(
            true,
            &[&fresh_only, &good, &bad],
            true,
            &format!(
                "{both}; the allocator failed for H265 on DISPLAY1, which only works with fresh textures"
            ),
        );
        says(
            true,
            &[&slow_only],
            true,
            &format!("{both}; H264 on DISPLAY2 works at 60 frames per second but not at 120"),
        );
        let no_encoder = "FAIL: at least one capture method and no hardware encoder work";
        says(true, &[&bad], false, no_encoder);
        says(true, &[], false, no_encoder);
        says(
            false,
            &[&good],
            false,
            "FAIL: no capture method and at least one hardware encoder work",
        );
    }

    #[test]
    fn paths_are_cut_from_every_line() {
        // What the shader compiler says about a source that has a bare name.
        let compiler = "C:\\Users\\Some One\\Desktop\\nv12.hlsl(3,4): warning X1: a\r\n\
                        C:\\Users\\Some One\\Desktop\\nv12.hlsl(5,6): error X2: b\n";
        assert_eq!(
            without_paths(compiler),
            "nv12.hlsl(3,4): warning X1: a\nnv12.hlsl(5,6): error X2: b"
        );
        assert_eq!(without_paths("nothing to cut: 1/2"), "nothing to cut: 1/2");
        assert_eq!(without_paths("first\nsecond"), "first\nsecond");
        assert_eq!(without_paths(""), "");
        // A backslash in the message itself costs some of the message, but the path goes.
        assert_eq!(
            without_paths("C:\\Users\\Some One\\nv12.hlsl(1,1): error X3: bad '\\' in line"),
            "' in line"
        );
    }

    #[test]
    fn empty_pictures_show_in_the_bits_per_frame() {
        // 40 Mbit/s at 100 frames per second is 50,000 bytes per frame.
        let check = |bytes| enough_bits(bytes, 240, 40_000_000, 100);
        assert_eq!(check(240 * 50_000), Ok(()));
        assert_eq!(check(240 * 12_500), Ok(()));
        let e = check(240 * 12_499).unwrap_err();
        assert!(e.contains("empty pictures"), "{e}");
        assert!(e.contains("99 kbit") && e.contains("400 kbit"), "{e}");
        assert!(check(0).is_err());
        assert!(enough_bits(0, 0, 40_000_000, 100).is_err());
    }

    #[test]
    fn filler_is_told_from_picture_data() {
        // A slice, then a unit of filler: type 12 in H.264, 38 in H.265.
        let h264 = [0, 0, 0, 1, 0x41, 7, 7, 7, 0, 0, 1, 12, 255, 255, 0x80];
        assert_eq!(filler(VideoCodec::H264, &h264), 7);
        assert_eq!(filler(VideoCodec::H265, &h264), 0);
        let h265 = [0, 0, 1, 38 << 1, 1, 255, 255, 0x80, 0, 0, 1, 2, 1, 7];
        assert_eq!(filler(VideoCodec::H265, &h265), 8);
        assert_eq!(filler(VideoCodec::H264, &[]), 0);
    }

    #[test]
    fn noise_is_new_and_enough_at_every_size() {
        let sizes = [
            (640, 480),
            (960, 540),
            (976, 548),
            (1280, 720),
            (1366, 768),
            (1080, 1920),
            (2560, 1440),
            (3840, 2160),
        ];
        for (w, h) in sizes {
            let p = Pattern::new(w, h);
            let (top, rows) = p.strip_rows();
            assert!(rows * w >= 150_000, "{w}x{h}: only {} pixels", rows * w);
            assert_eq!((top % 2, top + rows), (0, h));
            for bar in 0..BARS.len() {
                assert!(p.bar_centre(bar).1 + 16 < top, "{w}x{h}: noise over a bar");
            }
            // Nothing of a frame is in the five before it, wherever an encoder looks.
            for frame in 5..14 {
                let range = |f| p.strip(f).as_ptr_range();
                let new = range(frame);
                for old in (frame - 5..frame).map(range) {
                    assert!(new.end <= old.start || old.end <= new.start, "{w}x{h}");
                }
            }
        }
    }

    #[test]
    fn encoder_verdict() {
        let good = || (0..10).map(output).collect::<Vec<_>>();
        let check = |o: &[Output]| check_outputs(10, &[0, 5], o);
        assert_eq!(check(&good()), Ok(()));

        let says = |o: &[Output], part: &str| {
            let e = check(o).unwrap_err();
            assert!(e.contains(part), "{e}");
        };
        says(&good()[..9], "9 of 10");
        says(&[], "0 of 10");
        let mut o = good();
        o.swap(3, 4);
        says(&o, "order");
        let mut o = good();
        o[2].frame = None;
        says(&o, "belongs to no input");
        let mut o = good();
        o[0].key = false;
        says(&o, "frame 0 was asked to be a keyframe");
        let mut o = good();
        o[0].parameter_sets = false;
        says(&o, "parameter sets");
        // A keyframe that comes one frame late is not the one that was asked for.
        let mut o = good();
        o[5].key = false;
        o[6].key = true;
        o[6].parameter_sets = true;
        says(&o, "frame 5 was asked to be a keyframe");
        // An extra keyframe is allowed, but it must carry its parameter sets too.
        let mut o = good();
        o[7].key = true;
        says(&o, "keyframe 7 has no parameter sets");
        o[7].parameter_sets = true;
        assert_eq!(check(&o), Ok(()));
    }

    #[test]
    fn pattern_has_bars_and_a_changing_strip() {
        let (w, h) = (1282usize, 722usize);
        let p = Pattern::new(w as u32, h as u32);
        let base = p.base();
        assert_eq!(base.len(), w * h * 4);
        for (i, [r, g, b]) in BARS.iter().enumerate() {
            let (x, y) = p.bar_centre(i);
            let at = (y as usize * w + x as usize) * 4;
            assert_eq!(base[at..at + 4], [*b, *g, *r, 255], "bar {i}");
            assert_eq!((x % 2, y % 2), (0, 0));
            // The 8 pixels around a centre have the same colour, so chroma sampling cannot mix bars.
            assert_eq!(base[at - 16..at - 12], base[at..at + 4]);
            assert_eq!(base[at + 16..at + 20], base[at..at + 4]);
        }
        let (top, rows) = p.strip_rows();
        assert!(top >= h as u32 / 2 && top + rows <= h as u32 && rows > 0);
        let strips: Vec<_> = (0..300).map(|i| p.strip(i).to_vec()).collect();
        assert!(strips.iter().all(|s| s.len() == rows as usize * w * 4));
        assert!(strips.windows(2).all(|s| s[0] != s[1]));
        // Tiny and huge sizes must not panic.
        Pattern::new(2, 2).strip(1_000_000);
    }
}
