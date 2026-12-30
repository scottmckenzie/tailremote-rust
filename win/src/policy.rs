// Pure decision logic with no Windows calls, so it tests on Linux.
// Time always comes in as an argument; nothing here reads the clock.

use protocol::media::VideoCodec;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const STALL_FRAMES: u32 = 20;
/// How long an encoder may take pictures and give none.
pub const STALL_TIME: Duration = Duration::from_millis(2500);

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

    /// A frame went out without being asked for here. The next one is due an interval later.
    fn restart(&mut self, now: Instant) {
        self.next_due = Some(now + self.interval);
    }

    /// `at` is when the frame came. All calls must use the same clock.
    pub fn accept(&mut self, at: Instant) -> bool {
        let Some(due) = self.next_due else {
            self.next_due = Some(at + self.interval);
            return true;
        };
        // A tolerance of interval / 10 still drops frames on a jittering 120 Hz display.
        if at + self.interval / 5 < due {
            return false;
        }
        // After a long gap restart the schedule instead of accepting a burst to catch up.
        self.next_due = Some(if at.saturating_duration_since(due) > self.interval {
            at + self.interval
        } else {
            due + self.interval
        });
        true
    }
}

/// Encode only if the viewer has room for the frame and nothing is already waiting.
/// The check is before encoding because an encoded frame cannot be dropped.
pub fn should_encode(input_credits: u32, backlog: usize) -> bool {
    input_credits > 0 && backlog <= 1
}

/// How far ahead of other programs' the graphics work of this one can go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsClass {
    High,
    AboveNormal,
}

/// Asks Windows for the best class and, when it refuses, for the next. There is one above "high",
/// "realtime", but some drivers are known to hang with it. `device` then asks that the device goes
/// first within the class.
///
/// Gives the words for the report. The number of a refusal is Windows' own: without
/// administrator rights it can refuse all of this, and the program works all the same.
pub fn graphics_priority(
    mut ask: impl FnMut(GraphicsClass) -> Result<(), u32>,
    device: impl FnOnce() -> Result<(), u32>,
) -> String {
    let mut reached = "normal";
    let mut refused = vec![];
    for (class, name) in [
        (GraphicsClass::High, "high"),
        (GraphicsClass::AboveNormal, "above normal"),
    ] {
        match ask(class) {
            Ok(()) => {
                reached = name;
                break;
            }
            Err(code) => refused.push(format!("{name} {code:#010X}")),
        }
    }
    if let Err(code) = device() {
        refused.push(format!("device {code:#010X}"));
    }
    match refused.is_empty() {
        true => reached.into(),
        false => format!("{reached} (refused: {})", refused.join(", ")),
    }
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

/// The two ways to capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Wgc,
    Dxgi,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Wgc => "wgc",
            Method::Dxgi => "dxgi",
        }
    }
}

/// How long a capture may take to give its first picture. Even a still desktop gives one.
pub const FIRST_PICTURE: Duration = Duration::from_secs(2);

impl CaptureChoice {
    /// The best first.
    pub fn methods(self) -> &'static [Method] {
        match self {
            CaptureChoice::Auto => &[Method::Wgc, Method::Dxgi],
            CaptureChoice::Wgc => &[Method::Wgc],
            CaptureChoice::Dxgi => &[Method::Dxgi],
        }
    }
}

/// Which way of capturing to open next.
pub struct CaptureOrder {
    order: Vec<Method>,
    failures: usize,
}

impl CaptureOrder {
    /// `order` is never empty.
    pub fn new(order: Vec<Method>) -> Self {
        Self { order, failures: 0 }
    }

    pub fn method(&self) -> Method {
        self.order[self.failures % self.order.len()]
    }

    /// Call when the method did not start or gave no picture. It can also fail for a reason that
    /// hits both, such as a display that is just being switched off, so `Auto` goes back and
    /// forth. True when the other way has not been tried yet.
    pub fn failed(&mut self) -> bool {
        self.failures += 1;
        self.failures < self.order.len()
    }
}

/// The displays and graphics cards of this PC, as far as it matters for what fails on it.
pub struct Hardware {
    /// The card that drives the display of the stream.
    pub card: String,
    /// All displays and their cards.
    pub all: String,
}

/// An encoder as it can be opened. Windows has one in software for H.264 only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderKind {
    pub codec: VideoCodec,
    pub software: bool,
}

/// What a stream can do in more than one way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Capture(Method),
    Encoder(EncoderKind),
}

impl From<Method> for Way {
    fn from(method: Method) -> Self {
        Way::Capture(method)
    }
}

impl From<EncoderKind> for Way {
    fn from(kind: EncoderKind) -> Self {
        Way::Encoder(kind)
    }
}

/// How long a failure is remembered.
const REMEMBERED: Duration = Duration::from_secs(5 * 60);

/// After so many lost graphics devices within `LOST_TIME`, no device is made for as long again.
/// Windows stops the whole PC when it has to reset the graphics driver for the sixth time within
/// a minute (TdrLimitCount and TdrLimitTime in Microsoft's "Timeout Detection and Recovery"), and
/// other programs can have a share in that.
pub const MOST_LOST: usize = 3;
const LOST_TIME: Duration = Duration::from_secs(60);
/// How long something that was left behind while it closed can still end the graphics driver.
/// Windows gives a driver 2 s before it resets it, and then 5 s for that (TdrDelay and
/// TdrDdiDelay). Where it is set to give much more, there cannot be six resets in a minute.
pub const HANG_TIME: Duration = Duration::from_secs(10);
/// The same for what has closed well. The graphics card can still work on what it was given last.
pub const LATE_TIME: Duration = Duration::from_secs(5);
/// Two devices that are lost within this time are lost by one crash, because a graphics card has to
/// hang for that long before Windows resets the driver (TdrDelay).
const ONE_CRASH: Duration = Duration::from_secs(2);
/// What the viewer and the status say about a lost device.
pub const DEVICE_LOST: &str = "The graphics driver stopped working";

/// What the encoder can have to do with the loss of the graphics device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blame {
    /// There is none, or it has had no picture to encode yet.
    None,
    /// It got a picture and gave none.
    Sure,
    /// It was opened at this time, whether that worked or not, and has just been or gave pictures
    /// since.
    Maybe(Instant),
}

/// An encoder that can be the reason if a device is lost.
pub struct Suspect {
    pub card: String,
    pub kind: EncoderKind,
    pub blame: Blame,
    /// Also if the device is lost by the time everything is closed, and not only if that comes
    /// later.
    pub at_once: bool,
}

/// What failed a short while ago. A viewer without a picture connects anew after 4, 6 and 8
/// seconds and then gives up, and every connection is a new stream, which must not lose the same
/// time again. The rules, for encoders and ways of capturing alike:
///
/// - What a stream gives up is remembered: what fails before its first picture, and an encoder that
///   has given some when it fails twice.
/// - So is an encoder that takes `STALL_TIME` or longer to open, because few viewers wait for it.
///   That may never return, so the next stream looks for it.
/// - What is remembered is tried last, and what failed the longest ago is the first of that. So
///   no stream gives up before it has tried everything, and each connection begins with
///   something else than the one before.
/// - It is forgotten after `REMEMBERED` and when a display or card changes, because the reason may
///   be gone by then: another program had the encoder, for example. An encoder also when it gives
///   a picture, which it can if some viewer plays nothing else.
/// - Not remembered is a capture that fails while the display may still be waking up.
/// - An encoder that loses the graphics device with its first picture has failed. One that loses it
///   when it is opened, also if it does not open then, or after it gave pictures, has failed the
///   second time that this happens within `REMEMBERED`. It does not count if the encoder was
///   opened `REMEMBERED` ago or longer: a game that crashes and a new driver end the device as
///   well. The time is that long because an encoder that does it every other minute is of no use
///   either.
/// - Whatever the cause, over all streams: after `MOST_LOST` lost devices within `LOST_TIME` no
///   stream makes another one for `LOST_TIME`. It ends and says so. The device that a second
///   stream has at that moment, while one viewer replaces another, can still be one more.
/// - Closing the encoder or the capture can end the driver too. A device counts as lost while that
///   goes on, and if something does not close and is left behind, for up to `HANG_TIME` after that.
///   As long as none is really lost, one more may count so: the driver is slow then, not broken.
///   If all has closed, it counts only if it is lost within `LATE_TIME`. When the next stream has
///   lost its device to the same crash, that is one loss, and the encoder before gets no blame.
///
/// A stream asks when it starts and when it opens the screen again after a picture. In between it
/// stays with what works, so one that is in software may stay there much longer than `REMEMBERED`.
#[derive(Default)]
pub struct Known {
    /// `Hardware::all`.
    parts: String,
    failures: Vec<Failure>,
    /// Encoders that are being opened, each as the failure that it will be if that does not end.
    opening: Vec<Failure>,
    /// Encoders that have lost the device once.
    suspects: Vec<Failure>,
    /// Encoders that get the blame for a loss after their closing when the next stream starts,
    /// unless a device in use was lost with that one.
    late: Vec<(Suspect, Instant)>,
    /// The lost devices, as far as `LOST_TIME` before the last one.
    lost: Vec<Loss>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Loss {
    at: Instant,
    how: How,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    InUse,
    /// Not lost yet, see `Known::closing`.
    Closing,
    /// See `Known::lost_late`.
    Late,
}

struct Failure {
    /// The graphics card. Another one has other encoders.
    card: String,
    way: Way,
    reason: String,
    at: Instant,
}

impl Known {
    /// Call when a stream starts.
    pub fn check(&mut self, hardware: &Hardware, now: Instant) {
        if self.parts.is_empty() {
            // What is known already is from the test for H.265, before the first stream.
            self.parts.clone_from(&hardware.all);
        } else if self.parts != hardware.all {
            *self = Self {
                parts: hardware.all.clone(),
                // Windows goes on counting them.
                lost: std::mem::take(&mut self.lost),
                ..Self::default()
            };
        }
        let late: Vec<_> = self
            .opening
            .extract_if(.., |f| f.age(now) >= STALL_TIME)
            .collect();
        late.into_iter().for_each(|f| self.remember(f));
        for (s, at) in std::mem::take(&mut self.late) {
            self.blame(&s.card, s.kind, s.blame, at);
        }
        self.forget(now);
    }

    /// Drops what is too old.
    pub fn forget(&mut self, now: Instant) {
        self.failures.retain(|f| f.age(now) < REMEMBERED);
        self.suspects.retain(|f| f.age(now) < REMEMBERED);
    }

    fn remember(&mut self, failure: Failure) {
        self.failures.retain(|f| !f.is(&failure.card, failure.way));
        self.failures.push(failure);
    }

    /// `ways`, the best of them first, in the order in which to try them. If that does not begin
    /// with the best one, also when and why the last of the better ones failed.
    pub fn order<T: Copy + Into<Way>>(
        &self,
        card: &str,
        ways: &[T],
    ) -> (Vec<T>, Option<(Instant, &str)>) {
        let failure = |way: &T| self.failures.iter().find(|f| f.is(card, (*way).into()));
        let mut order = ways.to_vec();
        order.sort_by_key(|way| failure(way).map(|f| f.at));
        let first = order.first().map(|way| (*way).into());
        let better = ways.iter().take_while(|way| Some((**way).into()) != first);
        let last = better.filter_map(failure).max_by_key(|f| f.at);
        (order, last.map(|f| (f.at, f.reason.as_str())))
    }

    pub fn failed(&mut self, card: &str, way: impl Into<Way>, reason: &str, now: Instant) {
        self.remember(Failure {
            card: card.into(),
            way: way.into(),
            reason: reason.into(),
            at: now,
        });
    }

    /// The encoder gave its first picture.
    pub fn worked(&mut self, card: &str, kind: EncoderKind) {
        self.failures.retain(|f| !f.is(card, kind.into()));
    }

    /// Call before an encoder is opened, and `opened` with the same time as soon as that has
    /// returned, whatever came of it.
    pub fn opening(&mut self, card: &str, kind: EncoderKind, now: Instant) {
        self.opening.push(Failure {
            card: card.into(),
            way: kind.into(),
            reason: "opening the encoder took too long".into(),
            at: now,
        });
    }

    pub fn opened(&mut self, card: &str, kind: EncoderKind, since: Instant, now: Instant) {
        let this = |f: &mut Failure| f.is(card, kind.into()) && f.at == since;
        // When a later stream has found it, there is nothing to add.
        let note = self.opening.extract_if(.., this).next();
        if let Some(late) = note.filter(|f| f.age(now) >= STALL_TIME) {
            self.remember(late);
        }
    }

    /// Call once for each graphics device that is lost, whatever was the reason.
    pub fn device_lost(&mut self, now: Instant) {
        let same = |at: Instant| now.saturating_duration_since(at) < ONE_CRASH;
        self.lost.retain(|l| l.how != How::Late || !same(l.at));
        self.late.retain(|(_, at)| !same(*at));
        self.count(now, How::InUse);
    }

    /// The same for a device that nothing used any more, everything was closed well. `well`: when
    /// it was not lost yet. Whoever lost another one since then has lost it to the same crash.
    pub fn lost_late(&mut self, suspect: Option<Suspect>, well: Instant, now: Instant) {
        let same = |l: &Loss| l.how != How::Closing && l.at >= well;
        if self.lost.iter().any(same) {
            return;
        }
        self.count(now, How::Late);
        self.late.extend(suspect.map(|suspect| (suspect, now)));
    }

    /// Call before everything that uses a graphics device is closed, and `closed` with the same
    /// time as soon as it is clear whether that has ended the driver, and when.
    pub fn closing(&mut self, now: Instant) {
        self.count(now, How::Closing);
    }

    #[cfg(test)]
    pub fn is_closing(&self) -> bool {
        self.lost.iter().any(|l| l.how == How::Closing)
    }

    pub fn closed(&mut self, since: Instant, lost: Option<Instant>) {
        let this = Loss {
            at: since,
            how: How::Closing,
        };
        // It is not there any more if that took longer than a minute.
        if let Some(place) = self.lost.iter().position(|loss| *loss == this) {
            self.lost.remove(place);
        }
        if let Some(at) = lost {
            self.device_lost(at);
        }
    }

    fn count(&mut self, at: Instant, how: How) {
        self.lost
            .retain(|loss| at.saturating_duration_since(loss.at) < LOST_TIME);
        self.lost.push(Loss { at, how });
    }

    /// How many devices were lost within the last minute.
    pub fn lost_lately(&self, now: Instant) -> usize {
        let lately = |l: &&Loss| now.saturating_duration_since(l.at) < LOST_TIME;
        self.lost.iter().filter(lately).count()
    }

    /// When no graphics device may be made now: how many were lost, and for how long to make none.
    pub fn too_many_lost(&self, now: Instant) -> Option<(usize, Duration)> {
        let slow = self.lost.iter().all(|l| l.how == How::Closing);
        let too_many = self.lost.len() >= MOST_LOST + usize::from(slow);
        let last = self.lost.iter().map(|l| l.at).max().filter(|_| too_many)?;
        let left = LOST_TIME.saturating_sub(now.saturating_duration_since(last));
        (!left.is_zero()).then_some((self.lost.len(), left))
    }

    /// Why no graphics device may be made now, for the viewer.
    pub fn pause(&self, now: Instant) -> Option<String> {
        let (times, left) = self.too_many_lost(now)?;
        let closing = |l: &Loss| l.how == How::Closing;
        let what = match (self.lost.iter().any(closing), self.lost.iter().all(closing)) {
            (_, true) => "The graphics driver did not respond",
            (true, false) => "The graphics driver stopped working or did not respond",
            (false, _) => DEVICE_LOST,
        };
        Some(format!(
            "{what} {times} times within a minute. If that goes on, Windows stops the whole \
             PC, so there is no video for now. Try again in {} s.",
            left.as_secs_f64().ceil()
        ))
    }

    /// Call when the device was lost while this encoder was open or being opened. True when the
    /// encoder has failed with that.
    pub fn blame(&mut self, card: &str, kind: EncoderKind, blame: Blame, now: Instant) -> bool {
        self.forget(now);
        let failed = match blame {
            Blame::None => false,
            Blame::Sure => true,
            Blame::Maybe(opened) if now.saturating_duration_since(opened) >= REMEMBERED => false,
            Blame::Maybe(_) => {
                let before = self.suspects.len();
                self.suspects.retain(|f| !f.is(card, kind.into()));
                let again = self.suspects.len() < before;
                self.suspects.push(Failure {
                    card: card.into(),
                    way: kind.into(),
                    reason: DEVICE_LOST.into(),
                    at: now,
                });
                again
            }
        };
        if failed {
            self.failed(card, kind, DEVICE_LOST, now);
        }
        failed
    }
}

impl Failure {
    fn is(&self, card: &str, way: Way) -> bool {
        self.card == card && self.way == way
    }

    fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.at)
    }
}

/// The encoders for a viewer, the best first: the way down that `next_recovery` describes.
pub fn encoders_for(codec: VideoCodec, fallback: Option<VideoCodec>) -> Vec<EncoderKind> {
    let (mut kind, mut fallback) = (
        EncoderKind {
            codec,
            software: false,
        },
        fallback,
    );
    let mut all = vec![kind];
    loop {
        let failures = if kind.software { 3 } else { 2 };
        match next_recovery(kind.codec, failures, fallback) {
            Recovery::Restart(codec) => (kind.codec, fallback) = (codec, None),
            Recovery::Software => kind.software = true,
            Recovery::GiveUp => return all,
        }
        all.push(kind);
    }
}

/// Which encoder to open next.
pub struct EncoderSteps {
    order: Vec<EncoderKind>,
    place: usize,
    /// The present one has had its second try.
    repeated: bool,
}

impl EncoderSteps {
    /// `order` is never empty.
    pub fn new(order: Vec<EncoderKind>) -> Self {
        Self {
            order,
            place: 0,
            repeated: false,
        }
    }

    pub fn kind(&self) -> EncoderKind {
        self.order[self.place]
    }

    /// Whether one of them is for this format.
    pub fn plays(&self, codec: VideoCodec) -> bool {
        self.order.iter().any(|kind| kind.codec == codec)
    }

    /// Call when the encoder did not open or stopped working. `gave_pictures`: it is worth a
    /// second try. The viewer has no time for one with an encoder that never gave any. False:
    /// nothing is left to try.
    pub fn failed(&mut self, gave_pictures: bool) -> bool {
        if gave_pictures && !std::mem::replace(&mut self.repeated, true) {
            return true;
        }
        self.repeated = false;
        let left = self.place + 1 < self.order.len();
        self.place += usize::from(left);
        left
    }

    /// Call when the encoder has worked for a good while: a failure from before says nothing
    /// about the next one. The encoder stays.
    pub fn worked(&mut self) {
        self.repeated = false;
    }
}

/// The formats to offer viewers, best first. `wanted` is what `--codec` says, `h265` whether a
/// hardware encoder for it works. H.264 always works, because Windows has a software encoder.
/// Empty when only H.265 is wanted and there is none.
pub fn offered_codecs(wanted: Option<VideoCodec>, h265: bool) -> Vec<VideoCodec> {
    [(VideoCodec::H265, h265), (VideoCodec::H264, true)]
        .into_iter()
        .filter(|&(codec, works)| works && wanted.is_none_or(|w| w == codec))
        .map(|(codec, _)| codec)
        .collect()
}

/// Half a second of video, as the number an encoder is given for its buffer size. Upstream gives
/// hardware encoders bits, but Microsoft's page says bytes for H.264. AMD's encoders take it for
/// bytes with both formats: with the number of bits they sent half as much again as they should.
pub fn buffer_size(bitrate: u32) -> u32 {
    (bitrate / 16).max(1)
}

/// What the user reads when no encoder is left. `reason` is the last failure.
pub fn no_encoder_left(codec: VideoCodec, reason: &str) -> String {
    match codec {
        VideoCodec::H264 => format!("No video encoder works on this PC. Last problem: {reason}"),
        VideoCodec::H265 => format!(
            "This PC cannot encode H.265, and H.264 is no way out: this viewer cannot play it, or \
             --codec h265 rules it out. Last problem: {reason}"
        ),
    }
}

/// Merges keyframe requests. A viewer sends one for every picture it misses and repeats them
/// until a keyframe comes, and keyframes are large.
#[derive(Default)]
pub struct KeyframeRequests {
    asked: bool,
    last: Option<Instant>,
}

impl KeyframeRequests {
    /// A request this soon after a keyframe was sent before the viewer could have it, so that
    /// keyframe is the answer. If it was lost on the way, the viewer asks again.
    const ANSWERED: Duration = Duration::from_millis(100);
    /// Chrome's own encoders make at most one keyframe on request in this time as well.
    const INTERVAL: Duration = Duration::from_millis(300);

    pub fn new() -> Self {
        Self::default()
    }

    pub fn ask(&mut self, now: Instant) {
        if !self.sent_within(Self::ANSWERED, now) {
            self.asked = true;
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        self.asked && !self.sent_within(Self::INTERVAL, now)
    }

    /// Call when a keyframe goes to the encoder, for whatever reason.
    pub fn submitted(&mut self, now: Instant) {
        self.asked = false;
        self.last = Some(now);
    }

    fn sent_within(&self, time: Duration, now: Instant) -> bool {
        self.last
            .is_some_and(|last| now.saturating_duration_since(last) < time)
    }
}

/// What to do with the newest picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Give it to the encoder. `again`: it was there before and the screen stands still.
    Submit { again: bool },
    /// Wait for a newer one, but no longer than this.
    Wait(Duration),
}

/// Decides when a picture goes to the encoder. It knows only the newest one: an older one that
/// had to wait is forgotten the moment a newer one comes, so nothing can queue here.
///
/// All times are when a picture arrived here, never when it was captured: every picture is a
/// few milliseconds old by then, and not all of them the same.
pub struct Pace {
    fps: u32,
    refresh_rate: u32,
    limiter: FrameLimiter,
    picture: Picture,
    /// When the newest picture came.
    arrived: Option<Instant>,
}

enum Picture {
    None,
    Waiting {
        /// The frame rate allows a picture now. Stays true for a newer one that replaces it.
        allowed: bool,
        /// If it does not: when this one goes out all the same, as the last of a movement.
        alone: Instant,
    },
    Sent {
        at: Instant,
        resends: u32,
    },
}

impl Pace {
    /// How soon to look again whether there is room. Nothing wakes the loop for that.
    const LOOK: Duration = Duration::from_millis(1);

    pub fn new(fps: u32) -> Self {
        Self {
            fps,
            refresh_rate: 60,
            limiter: FrameLimiter::new(fps),
            picture: Picture::None,
            arrived: None,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.fps = fps;
        self.limiter.set_fps(fps);
    }

    /// A screen was opened. The last picture is gone, because the capture it came from is.
    pub fn start(&mut self, refresh_rate: u32) {
        self.refresh_rate = refresh_rate.max(1);
        self.picture = Picture::None;
        self.arrived = None;
    }

    /// A new picture came. True when it replaces one that the frame rate allowed but for which
    /// there was no room: that one is lost.
    pub fn captured(&mut self, now: Instant) -> bool {
        let lost = matches!(self.picture, Picture::Waiting { allowed: true, .. });
        // A display that is hardly faster than the wanted rate gets no limit. "60 Hz" can be
        // 60.02, and pictures do not come evenly, so a limit would drop many more than it has to.
        let hardly_faster = self.refresh_rate * 10 <= self.fps.saturating_mul(11);
        let allowed = lost || hardly_faster || self.limiter.accept(now);
        // A picture is too early when others came shortly before, so the next one should follow
        // as quickly. If it has not come after twice that time, the movement is over.
        let gap = self
            .arrived
            .replace(now)
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .max(FrameLimiter::interval_for(self.refresh_rate));
        self.picture = Picture::Waiting {
            allowed,
            alone: now + 2 * gap,
        };
        lost
    }

    /// `room`: the encoder and the viewer can take a picture. `key`: a keyframe is due, which
    /// waits neither for the frame rate nor for a change on the screen.
    pub fn next(&mut self, now: Instant, room: bool, key: bool) -> Next {
        let (due, again) = match self.picture {
            Picture::None => return Next::Wait(Duration::MAX),
            Picture::Waiting { allowed: true, .. } => (now, false),
            Picture::Waiting { alone, .. } => (alone, false),
            Picture::Sent { at, resends } => {
                let pause = still_interval(resends).max(self.limiter.interval);
                (at + pause, true)
            }
        };
        if due > now && !key {
            return Next::Wait(due - now);
        }
        if !room {
            return Next::Wait(Self::LOOK);
        }
        Next::Submit { again }
    }

    /// Call when the picture went to the encoder.
    pub fn sent(&mut self, now: Instant) {
        let resends = match self.picture {
            Picture::Sent { resends, .. } => resends.saturating_add(1),
            Picture::Waiting { allowed: false, .. } => {
                self.limiter.restart(now);
                0
            }
            _ => 0,
        };
        self.picture = Picture::Sent { at: now, resends };
    }
}

/// What the encoder has in hand, and how many pictures it may have. One per encoder instance.
///
/// It begins with one: a second one could just wait inside the encoder while newer ones arrive.
/// But many encoders work on several at once, and need them to keep up with a fast display. So:
///
/// - It gets a second one when it has been busy with the first nearly all the time, for `ENOUGH`
///   pictures in a row, and asks for more. That is measured against the time from one picture to
///   the next as they really come, not against the wanted frame rate. So a pause, a still screen
///   or a slow film never leads to two.
/// - When most of the pictures that went in behind another one take much longer than one alone did,
///   they only wait. Then it is back to one for a while, each time for longer, unless two were good
///   for `PROVEN`: then something else had the graphics card for a moment.
/// - With two, how long one takes alone is measured anew every `MEASURE_AGAIN`. A graphics card
///   that has slept is slow at first, and then two seem to take no longer.
///
/// The times are from the moment when the picture's turn came until it is encoded. That includes
/// the conversion of its colours, for which the graphics card may let it wait as well.
///
/// An encoder may also hold a picture back until it gets the next. So when none has come for
/// `HELD_BACK`, it may have one more, whatever else is known. But that can also have been just a
/// slow picture, such as the first one, and while it always has two nobody sees how long one takes
/// alone. So after `ENOUGH` pictures the extra one is taken away again. An encoder that does hold
/// pictures back then stops once more, gets it again and keeps it, until it gives a picture without
/// a newer one.
pub struct InFlight {
    /// The oldest first.
    inside: VecDeque<Inside>,
    /// How many it may have. More than `places` while it seems to hold some back.
    limit: usize,
    /// How many came out while it had more than `places`.
    with_more: usize,
    /// That was taken away once, and it has not shown since that it does not need it.
    tried: bool,
    /// One or two, and since when.
    places: usize,
    since: Instant,
    /// For how long there is only one place, from `since` on.
    rest: Duration,
    /// The last picture that was alone in the encoder: when it went in and how long it took.
    last_alone: Option<(Instant, Duration)>,
    /// How long the last pictures took that kept the encoder busy alone.
    alone: Vec<Duration>,
    /// One bit for each of the last pictures behind another one: it took much longer than that.
    slow: u16,
    /// When the last picture came out.
    last_out: Instant,
    watchdog: Watchdog,
    silent: bool,
    /// When the encoder last had a free place or gave something.
    alive: Instant,
}

struct Inside {
    captured_at: Instant,
    submitted: Instant,
    /// There was no other one inside when it went in.
    alone: bool,
}

impl InFlight {
    /// It gives nothing for longer than any encoder in working order takes for a picture.
    const HELD_BACK: Duration = Duration::from_millis(100);
    /// So many pictures tell something. A keyframe and what it holds up are fewer.
    const ENOUGH: usize = 8;
    /// Two were good when it went well for so long. The first rest with one is as long.
    const PROVEN: Duration = Duration::from_secs(10);
    const MEASURE_AGAIN: Duration = Duration::from_secs(30);

    pub fn new(now: Instant) -> Self {
        Self {
            inside: VecDeque::new(),
            limit: 1,
            with_more: 0,
            tried: false,
            places: 1,
            since: now,
            rest: Duration::ZERO,
            last_alone: None,
            alone: Vec::new(),
            slow: 0,
            last_out: now,
            watchdog: Watchdog::new(),
            silent: false,
            alive: now,
        }
    }

    pub fn room(&mut self, credits: u32, backlog: usize, now: Instant) -> bool {
        if !should_encode(credits, backlog) {
            return false;
        }
        let held_back = self.inside.back().is_some_and(|newest| {
            let since = newest.submitted.max(self.last_out);
            now.saturating_duration_since(since) >= Self::HELD_BACK
        });
        if held_back {
            self.limit = self.inside.len() + 1;
        } else if self.places == 1
            && self.inside.len() == 1
            && self.alone.len() >= Self::ENOUGH
            && now.saturating_duration_since(self.since) >= self.rest
        {
            self.give_places(2, now);
        }
        self.inside.len() < self.limit
    }

    /// How many pictures it may have.
    pub fn limit(&self) -> usize {
        self.limit
    }

    fn give_places(&mut self, places: usize, now: Instant) {
        (self.places, self.limit, self.since) = (places, places, now);
        self.slow = 0;
    }

    pub fn submitted(&mut self, captured_at: Instant, now: Instant) {
        let alone = self.inside.is_empty();
        if self.places == 1
            && let Some((at, took)) = self.last_alone.take()
        {
            // Three quarters, because the loop may notice a free place a little late.
            if took * 4 >= now.saturating_duration_since(at) * 3 {
                self.alone.push(took);
                let old = self.alone.len().saturating_sub(Self::ENOUGH);
                self.alone.drain(..old);
            } else {
                self.alone.clear();
            }
        }
        self.inside.push_back(Inside {
            captured_at,
            submitted: now,
            alone,
        });
        let long_ago = now.saturating_duration_since(self.since) >= Self::MEASURE_AGAIN;
        if self.places == 2 && !alone && long_ago {
            self.rest = Duration::ZERO;
            self.alone.clear();
            self.give_places(1, now);
        }
        self.silent = self.watchdog.submitted(now);
    }

    /// The encoder gave the picture that was captured then. Returns how long that took.
    pub fn came_out(&mut self, captured_at: Instant, now: Instant) -> Option<Duration> {
        (self.alive, self.last_out) = (now, now);
        self.silent = false;
        // A new one, so that it is noticed too when the encoder stops later.
        self.watchdog = Watchdog::new();
        // Pictures come out in order. What went in before this one was left out.
        let place = self
            .inside
            .iter()
            .position(|picture| picture.captured_at == captured_at);
        let count = (place.unwrap_or(0) + 1).min(self.inside.len());
        let picture = self.inside.drain(..count).next_back()?;
        let took = now.saturating_duration_since(picture.submitted);
        if picture.alone {
            self.last_alone = Some((picture.submitted, took));
        } else {
            self.compare(took, now);
        }
        if self.inside.len() < self.places {
            (self.limit, self.with_more, self.tried) = (self.places, 0, false);
        } else if self.limit > self.places && !self.tried {
            self.with_more += 1;
            if self.with_more >= Self::ENOUGH {
                (self.limit, self.with_more, self.tried) = (self.places, 0, true);
            }
        }
        Some(took)
    }

    /// Goes back to one place when the pictures behind another one only wait there.
    fn compare(&mut self, took: Duration, now: Instant) {
        let Some(alone) = percentile(&self.alone, 50) else {
            return;
        };
        self.slow = self.slow << 1 | u16::from(took * 5 > alone * 7);
        if (self.slow.count_ones() as usize) < Self::ENOUGH {
            return;
        }
        let good = now.saturating_duration_since(self.since) >= Self::PROVEN;
        self.rest = match good {
            true => Duration::from_secs(1),
            false => (self.rest * 2).clamp(Self::PROVEN, REMEMBERED),
        };
        self.give_places(1, now);
    }

    /// True when the encoder takes nothing or gives nothing.
    pub fn stalled(&mut self, credits: u32, now: Instant) -> bool {
        if credits > 0 {
            self.alive = now;
        }
        self.silent || now.saturating_duration_since(self.alive) >= STALL_TIME
    }
}

/// Why a frame from an encoder must not reach the viewer. None when it may.
pub fn unplayable(first: bool, key: bool, parameter_sets: bool) -> Option<&'static str> {
    if key && !parameter_sets {
        return Some("the encoder gave a keyframe without parameter sets");
    }
    (first && !key).then_some("the encoder did not start with a keyframe")
}

/// Whether an encoder opened for one frame rate cannot serve another. It spends the bitrate as if
/// frames came at the rate it was opened with.
pub fn needs_new_encoder(opened_fps: u32, fps: u32) -> bool {
    fps > opened_fps || fps.saturating_mul(2) < opened_fps
}

/// The mouse buttons that are down because of us, by the numbers the browser uses.
#[derive(Default)]
pub struct HeldButtons([bool; 5]);

impl HeldButtons {
    /// True when this changes something. A release for a button that is not held must not reach
    /// Windows: it would end a press the user makes on the PC itself.
    pub fn change(&mut self, button: u8, down: bool) -> bool {
        self.0
            .get_mut(usize::from(button))
            .is_some_and(|held| std::mem::replace(held, down) != down)
    }

    pub fn all(&self) -> Vec<u8> {
        (0..).zip(self.0).filter(|b| b.1).map(|b| b.0).collect()
    }
}

/// A part of the desktop in pixels. As in Windows, `right` and `bottom` are the first ones outside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Turns a position on a display, 0 to 65535 in both directions, into the position on the whole
/// desktop that `SendInput` wants. Windows divides the desktop into 65536 steps and rounds down,
/// so this aims at the middle of the pixel.
pub fn to_virtual_desktop(x: u16, y: u16, display: Rect, desktop: Rect) -> (i32, i32) {
    let one = |norm: u16, (from, to): (i32, i32), (desktop_from, desktop_to): (i32, i32)| {
        let size = f64::from(desktop_to) - f64::from(desktop_from);
        if size < 1.0 {
            return 0;
        }
        let last = (f64::from(to) - f64::from(from) - 1.0).max(0.0);
        let pixel = f64::from(from) + f64::from(norm) / 65535.0 * last;
        let place = (pixel - f64::from(desktop_from) + 0.5) * 65536.0 / size;
        place.round().clamp(0.0, 65535.0) as i32
    };
    (
        one(
            x,
            (display.left, display.right),
            (desktop.left, desktop.right),
        ),
        one(
            y,
            (display.top, display.bottom),
            (desktop.top, desktop.bottom),
        ),
    )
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
    fn the_encoder_buffer_holds_half_a_second_in_bytes() {
        // As on the first real PC, where 20,000,000 gave 59 Mbit/s and this 40.
        assert_eq!(buffer_size(40_000_000), 2_500_000);
        // Never none at all.
        assert_eq!(buffer_size(1), 1);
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
    fn graphics_work_goes_first_as_far_as_windows_allows() {
        use GraphicsClass::{AboveNormal, High};
        const NO: u32 = 0xC000_0061;
        let ask = |allowed: &[GraphicsClass], device| {
            let mut asked = vec![];
            let words = graphics_priority(
                |class| {
                    asked.push(class);
                    allowed.contains(&class).then_some(()).ok_or(NO)
                },
                || device,
            );
            (words, asked)
        };
        assert_eq!(
            ask(&[High, AboveNormal], Ok(())),
            ("high".into(), vec![High])
        );
        let both = vec![High, AboveNormal];
        assert_eq!(
            ask(&[AboveNormal], Ok(())),
            (
                "above normal (refused: high 0xC0000061)".into(),
                both.clone()
            )
        );
        let none = "normal (refused: high 0xC0000061, above normal 0xC0000061, device 0x80070005)";
        assert_eq!(ask(&[], Err(0x8007_0005)), (none.into(), both));
        assert_eq!(
            ask(&[High], Err(0x8007_0005)).0,
            "high (refused: device 0x80070005)"
        );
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
    fn auto_changes_the_capture_method_and_a_fixed_choice_does_not() {
        let mut order = CaptureOrder::new(CaptureChoice::Auto.methods().into());
        assert_eq!(order.method(), Method::Wgc);
        assert!(order.failed(), "the other one is new");
        assert_eq!(order.method(), Method::Dxgi);
        assert!(!order.failed(), "both have failed");
        assert_eq!(order.method(), Method::Wgc);
        assert!(!order.failed());
        assert_eq!(order.method(), Method::Dxgi);
        for (choice, method) in [
            (CaptureChoice::Wgc, Method::Wgc),
            (CaptureChoice::Dxgi, Method::Dxgi),
        ] {
            let mut order = CaptureOrder::new(choice.methods().into());
            assert_eq!(order.method(), method);
            assert!(!order.failed());
            assert_eq!(order.method(), method);
        }
    }

    const HARD_H265: EncoderKind = EncoderKind {
        codec: H265,
        software: false,
    };
    const HARD_H264: EncoderKind = EncoderKind {
        codec: H264,
        software: false,
    };
    const SOFT_H264: EncoderKind = EncoderKind {
        codec: H264,
        software: true,
    };
    const ALL: [EncoderKind; 3] = [HARD_H265, HARD_H264, SOFT_H264];

    #[test]
    fn encoders_are_tried_down_to_software() {
        assert_eq!(encoders_for(H265, Some(H264)), ALL);
        assert_eq!(encoders_for(H264, None), ALL[1..]);
        assert_eq!(encoders_for(H265, None), ALL[..1]);
        let tried = |gave_pictures| {
            let mut steps = EncoderSteps::new(ALL.into());
            let mut tried = vec![steps.kind()];
            while steps.failed(gave_pictures) {
                tried.push(steps.kind());
                assert!(tried.len() < 20, "never gives up");
            }
            tried
        };
        assert_eq!(tried(false), ALL, "no time for a second try");
        assert_eq!(tried(true), ALL.map(|kind| [kind; 2]).concat());
    }

    #[test]
    fn an_encoder_that_worked_for_long_gets_a_new_try() {
        let mut steps = EncoderSteps::new(ALL[1..].into());
        assert!(steps.failed(true) && steps.failed(true));
        assert_eq!(steps.kind(), SOFT_H264);
        for hour in 0..5 {
            assert!(steps.failed(true), "one failure in hour {hour}");
            assert_eq!(steps.kind(), SOFT_H264, "hardware stays out");
            steps.worked();
        }
    }

    /// A PC with these displays that has found out nothing yet.
    fn known(parts: &str, now: Instant) -> Known {
        let mut known = Known::default();
        starts(&mut known, parts, now);
        known
    }

    fn starts(known: &mut Known, parts: &str, now: Instant) {
        let hardware = Hardware {
            card: "a".into(),
            all: parts.into(),
        };
        known.check(&hardware, now);
    }

    /// In which order encoders are tried on card "a", and why not as usual.
    fn encoders(known: &Known, ways: &[EncoderKind]) -> (Vec<EncoderKind>, String) {
        let (order, why) = known.order("a", ways);
        (order, why.map_or("", |(_, reason)| reason).into())
    }

    #[test]
    fn what_failed_is_tried_last() {
        let t0 = Instant::now();
        let mut known = known("one display", t0);
        assert_eq!(encoders(&known, &ALL), (ALL.into(), "".into()));
        known.failed("a", HARD_H265, "silent", t0);
        let order = [HARD_H264, SOFT_H264, HARD_H265];
        assert_eq!(encoders(&known, &ALL), (order.into(), "silent".into()));
        known.failed("a", HARD_H264, "busy", t0 + ms(1));
        let order = [SOFT_H264, HARD_H265, HARD_H264];
        assert_eq!(encoders(&known, &ALL), (order.into(), "busy".into()));
        // All have failed: the turn of the one that had none for the longest time.
        known.failed("a", SOFT_H264, "too large", t0 + ms(2));
        assert_eq!(encoders(&known, &ALL), (ALL.into(), "".into()));
        known.failed("a", HARD_H265, "still silent", t0 + ms(3));
        let order = [HARD_H264, SOFT_H264, HARD_H265];
        assert_eq!(encoders(&known, &ALL).0, order);
        // A viewer is told only what concerns it.
        assert_eq!(encoders(&known, &ALL[1..]), (ALL[1..].into(), "".into()));
        assert_eq!(encoders(&known, &ALL[..1]), (ALL[..1].into(), "".into()));
        // It works, so it is as good as ever.
        known.worked("a", HARD_H265);
        assert_eq!(encoders(&known, &ALL).0, ALL);

        // The same for ways of capturing, and each card has its own.
        let methods = CaptureChoice::Auto.methods();
        known.failed("a", Method::Wgc, "no picture", t0 + ms(4));
        let (order, why) = known.order("a", methods);
        assert_eq!(order, [Method::Dxgi, Method::Wgc]);
        assert_eq!(why, Some((t0 + ms(4), "no picture")));
        assert_eq!(known.order("b", methods), (methods.into(), None));
        assert_eq!(known.order("b", &ALL), (ALL.into(), None));
    }

    #[test]
    fn what_failed_is_forgotten_after_five_minutes_or_with_the_hardware() {
        let (t0, five) = (Instant::now(), Duration::from_secs(300));
        let mut known = known("one display", t0);
        known.failed("a", HARD_H265, "silent", t0);
        known.failed("a", HARD_H264, "silent", t0 + ms(2000));
        starts(&mut known, "one display", t0 + five - ms(1));
        assert_eq!(encoders(&known, &ALL).0[0], SOFT_H264);
        starts(&mut known, "one display", t0 + five);
        assert_eq!(encoders(&known, &ALL).0, [HARD_H265, SOFT_H264, HARD_H264]);
        // It failed again, which counts from then on.
        known.failed("a", HARD_H264, "still silent", t0 + five);
        starts(&mut known, "one display", t0 + 2 * five - ms(1));
        assert_eq!(encoders(&known, &ALL).0, [HARD_H265, SOFT_H264, HARD_H264]);
        starts(&mut known, "one display", t0 + 2 * five);
        assert_eq!(encoders(&known, &ALL).0, ALL);

        known.failed("a", HARD_H265, "silent", t0 + 2 * five);
        starts(&mut known, "two displays", t0 + 2 * five + ms(1));
        assert_eq!(encoders(&known, &ALL).0, ALL);
    }

    #[test]
    fn an_encoder_that_does_not_open_in_time_has_failed() {
        let t0 = Instant::now();
        let mut known = known("one display", t0);
        known.opening("a", HARD_H265, t0);
        // The next stream comes too soon to tell.
        starts(&mut known, "one display", t0 + ms(2000));
        assert_eq!(encoders(&known, &ALL).0, ALL);
        known.opening("a", HARD_H265, t0 + ms(2000));
        known.opened("a", HARD_H265, t0 + ms(2000), t0 + ms(2100));
        starts(&mut known, "one display", t0 + ms(4000));
        let order = [HARD_H264, SOFT_H264, HARD_H265];
        let why = "opening the encoder took too long";
        assert_eq!(encoders(&known, &ALL), (order.into(), why.into()));
        // That it returns at last does not make it better.
        known.opened("a", HARD_H265, t0, t0 + ms(5000));
        starts(&mut known, "one display", t0 + ms(6000));
        assert_eq!(encoders(&known, &ALL).0, order);
        // It counts from when it began.
        starts(&mut known, "one display", t0 + REMEMBERED);
        assert_eq!(encoders(&known, &ALL).0, ALL);
        // One that has returned leaves nothing behind.
        known.opening("a", HARD_H265, t0 + REMEMBERED);
        known.opened("a", HARD_H265, t0 + REMEMBERED, t0 + REMEMBERED + ms(2400));
        let later = t0 + REMEMBERED + ms(60_000);
        starts(&mut known, "one display", later);
        assert_eq!(encoders(&known, &ALL).0, ALL);

        // It returns before the next stream starts. Unless a picture follows, that one must not
        // begin with it.
        for works in [false, true] {
            known.opening("a", HARD_H265, later);
            known.opened("a", HARD_H265, later, later + STALL_TIME);
            if works {
                known.worked("a", HARD_H265);
            }
            starts(&mut known, "one display", later + ms(4000));
            let expected = if works { ALL } else { order };
            assert_eq!(encoders(&known, &ALL).0, expected);
        }
        // One that returns after another stream has got it to work changes nothing.
        known.opening("a", HARD_H265, later);
        starts(&mut known, "one display", later + ms(4000));
        known.worked("a", HARD_H265);
        known.opened("a", HARD_H265, later, later + ms(5000));
        assert_eq!(encoders(&known, &ALL).0, ALL);
    }

    #[test]
    fn an_encoder_that_loses_the_device_twice_has_failed() {
        let (t0, five) = (Instant::now(), Duration::from_secs(300));
        let mut known = known("one display", t0);
        // Before its first picture it is not to blame, or it certainly is.
        assert!(!known.blame("a", HARD_H265, Blame::None, t0));
        assert!(!known.blame("a", HARD_H265, Blame::None, t0));
        assert_eq!(encoders(&known, &ALL).0, ALL);
        assert!(known.blame("a", HARD_H265, Blame::Sure, t0));
        let order = [HARD_H264, SOFT_H264, HARD_H265];
        assert_eq!(encoders(&known, &ALL), (order.into(), DEVICE_LOST.into()));

        // After pictures the second time decides. That it gives some again changes nothing.
        let t1 = t0 + five;
        let soon = Blame::Maybe(t1);
        assert!(!known.blame("a", HARD_H265, soon, t1 + ms(1)));
        known.worked("a", HARD_H265);
        assert!(!known.blame("a", HARD_H264, soon, t1 + ms(2)), "another");
        assert!(!known.blame("b", HARD_H265, soon, t1 + ms(2)), "another");
        assert_eq!(encoders(&known, &ALL).0, ALL);
        assert!(known.blame("a", HARD_H265, soon, t1 + five - ms(1)));
        assert_eq!(encoders(&known, &ALL).0[2], HARD_H265);

        // Neither a loss long after it was opened counts, nor one long after the first.
        let t2 = t1 + 2 * five;
        for i in 0..5 {
            let at = t2 + ms(i);
            assert!(!known.blame("a", HARD_H265, Blame::Maybe(at - five), at));
        }
        for i in 0..5 {
            let at = t2 + i as u32 * five;
            assert!(!known.blame("a", HARD_H265, Blame::Maybe(at), at));
        }
    }

    #[test]
    fn after_three_lost_devices_there_is_none_for_a_minute() {
        let (t0, minute) = (Instant::now(), Duration::from_secs(60));
        let mut known = known("one display", t0);
        assert_eq!(known.pause(t0), None);
        known.device_lost(t0);
        known.device_lost(t0 + ms(1000));
        assert_eq!(known.pause(t0 + ms(1000)), None);
        known.device_lost(t0 + ms(2000));
        // Neither a display that comes or goes nor time that others need ends it.
        starts(&mut known, "two displays", t0 + ms(2000));
        let text = |known: &Known, after| known.pause(t0 + ms(after)).unwrap_or_default();
        let all = text(&known, 2000);
        assert!(all.starts_with(DEVICE_LOST), "{all}");
        assert!(all.contains("3 times"), "{all}");
        assert!(all.contains("Try again in 60 s."), "{all}");
        assert!(text(&known, 41_500).contains("in 21 s."));
        assert!(text(&known, 61_999).contains("in 1 s."));
        assert_eq!(text(&known, 62_000), "");

        // From then on it takes three new ones.
        let t1 = t0 + ms(2000) + minute;
        known.device_lost(t1);
        known.device_lost(t1);
        assert_eq!(known.pause(t1), None);
        known.device_lost(t1 + minute - ms(1));
        assert!(known.pause(t1 + minute).is_some());
        // Never more than two in a minute.
        let t2 = t1 + 3 * minute;
        for i in 0..20 {
            known.device_lost(t2 + i * minute / 2);
            assert_eq!(known.pause(t2 + i * minute / 2), None);
        }
    }

    #[test]
    fn a_device_counts_as_lost_until_it_is_closed_well() {
        let (t0, minute) = (Instant::now(), Duration::from_secs(60));
        let mut known = Known::default();
        let left = |known: &Known, now| known.too_many_lost(now);
        known.device_lost(t0);
        known.closing(t0);
        known.closing(t0);
        assert_eq!(left(&known, t0), Some((3, minute)));
        // One is well, the other was lost after a while, and the minute counts from then.
        known.closed(t0, None);
        assert_eq!(left(&known, t0), None);
        known.closed(t0, Some(t0 + ms(5000)));
        assert_eq!(left(&known, t0 + ms(5000)), None);
        known.device_lost(t0 + ms(3000));
        assert_eq!(left(&known, t0 + ms(5000)), Some((3, minute)));
        assert_eq!(left(&known, t0 + ms(65_000)), None);

        // Nothing goes wrong when it is forgotten before it is closed.
        let mut known = Known::default();
        known.closing(t0);
        known.device_lost(t0 + minute);
        known.closed(t0, None);
        known.closed(t0, None);
        known.device_lost(t0 + minute);
        assert_eq!(left(&known, t0 + minute), None);
        known.closing(t0 + minute);
        known.closed(t0 + minute, Some(t0 + minute));
        assert_eq!(left(&known, t0 + minute), Some((3, minute)));
    }

    #[test]
    fn a_driver_that_is_only_slow_may_be_so_three_times() {
        let t0 = Instant::now();
        let mut slow = known("one display", t0);
        for _ in 0..3 {
            slow.closing(t0);
        }
        assert_eq!(slow.pause(t0), None);
        slow.closing(t0);
        let text = slow.pause(t0).unwrap();
        let begin = "The graphics driver did not respond 4 times within a minute.";
        assert!(text.starts_with(begin), "{text}");

        // With a real loss among them it is not known how many more there will be.
        let mut lost = known("one display", t0);
        lost.closing(t0);
        lost.closing(t0);
        lost.device_lost(t0);
        let text = lost.pause(t0).unwrap();
        let begin = "The graphics driver stopped working or did not respond 3 times within a";
        assert!(text.starts_with(begin), "{text}");
    }

    /// The test for H.265 runs before there is any stream.
    #[test]
    fn what_was_found_out_before_the_first_stream_is_not_forgotten() {
        let t0 = Instant::now();
        let mut known = Known::default();
        assert!(!known.blame("a", HARD_H265, Blame::Maybe(t0), t0));
        known.failed("a", HARD_H264, "silent", t0);
        starts(&mut known, "one display", t0 + ms(1000));
        assert_eq!(encoders(&known, &ALL).0, [HARD_H265, SOFT_H264, HARD_H264]);
        assert!(known.blame("a", HARD_H265, Blame::Maybe(t0), t0 + ms(2000)));
    }

    #[test]
    fn one_crash_counts_once_although_it_takes_a_closed_device_too() {
        let t0 = Instant::now();
        let at = |time| t0 + ms(time);
        let suspect = || {
            Some(Suspect {
                card: "a".into(),
                kind: HARD_H264,
                blame: Blame::Maybe(t0),
                at_once: false,
            })
        };
        // Who notices first does not matter. An encoder that opens notices nothing for a second.
        for (in_use, closed) in [(2000, 2050), (2060, 2050), (3500, 2050)] {
            let mut known = known("one display", t0);
            for crash in [0, 20_000] {
                if in_use < closed {
                    known.device_lost(at(crash + in_use));
                }
                known.lost_late(suspect(), at(crash + 1950), at(crash + closed));
                if in_use > closed {
                    known.device_lost(at(crash + in_use));
                }
            }
            assert_eq!(known.lost.len(), 2, "{in_use}");
            // It can have been the encoder in use as well, which has its own blame.
            starts(&mut known, "one display", at(30_000));
            assert_eq!(encoders(&known, &ALL).0, ALL, "{in_use}");
        }

        // Two crashes, in both orders, and a device that is being closed says nothing.
        let mut known = known("one display", t0);
        known.device_lost(at(0));
        known.closing(at(2990));
        known.lost_late(None, at(2950), at(3050));
        known.device_lost(at(5050));
        assert_eq!(known.lost.len(), 4);
    }

    #[test]
    fn an_encoder_gets_the_blame_for_what_comes_after_its_closing() {
        let t0 = Instant::now();
        let mut known = known("one display", t0);
        for (crash, order) in [(0, ALL), (20_000, [HARD_H265, SOFT_H264, HARD_H264])] {
            let suspect = Suspect {
                card: "a".into(),
                kind: HARD_H264,
                blame: Blame::Maybe(t0 + ms(crash)),
                at_once: false,
            };
            let (well, now) = (t0 + ms(crash + 1950), t0 + ms(crash + 2050));
            known.lost_late(Some(suspect), well, now);
            starts(&mut known, "one display", t0 + ms(crash + 2100));
            assert_eq!(encoders(&known, &ALL).0, order);
        }
    }

    #[test]
    fn h265_is_offered_only_with_an_encoder_for_it() {
        assert_eq!(offered_codecs(None, true), [H265, H264]);
        assert_eq!(offered_codecs(None, false), [H264]);
        assert_eq!(offered_codecs(Some(H264), true), [H264]);
        assert_eq!(offered_codecs(Some(H265), true), [H265]);
        assert_eq!(offered_codecs(Some(H265), false), []);
    }

    #[test]
    fn giving_up_on_h265_says_what_the_user_can_do() {
        let text = no_encoder_left(H265, "no hardware encoder");
        assert!(text.contains("H.265") && text.contains("H.264"), "{text}");
        assert!(text.contains("no hardware encoder"), "{text}");
        let text = no_encoder_left(H264, "MFTEnumEx failed");
        assert!(!text.contains("H.265"), "{text}");
        assert!(text.contains("MFTEnumEx failed"), "{text}");
    }

    #[test]
    fn a_flood_of_keyframe_requests_is_one_keyframe() {
        let t0 = Instant::now();
        let mut k = KeyframeRequests::new();
        assert!(!k.due(t0), "nobody asked");
        let mut keys = Vec::new();
        for i in 0..100 {
            let now = t0 + ms(i);
            k.ask(now);
            if k.due(now) {
                k.submitted(now);
                keys.push(i);
            }
        }
        assert_eq!(keys, [0], "at once, and only one");
        assert!(!k.due(t0 + ms(5000)), "the keyframe answered them all");
    }

    #[test]
    fn a_later_keyframe_request_is_served_but_not_too_often() {
        let t0 = Instant::now();
        let mut k = KeyframeRequests::new();
        k.submitted(t0);
        // The viewer cannot have seen the keyframe yet, so this is about an older loss.
        k.ask(t0 + ms(50));
        assert!(!k.due(t0 + ms(1000)));
        // This one is about the keyframe itself.
        k.ask(t0 + ms(150));
        assert!(!k.due(t0 + ms(299)));
        assert!(k.due(t0 + ms(300)));
        k.submitted(t0 + ms(300));
        // Asking on and on gives a keyframe now and then, not one per request.
        let mut keys = 0;
        for i in 300..3300 {
            k.ask(t0 + ms(i));
            if k.due(t0 + ms(i)) {
                k.submitted(t0 + ms(i));
                keys += 1;
            }
        }
        assert!((5..=10).contains(&keys), "{keys}");
    }

    #[test]
    fn pictures_go_out_at_once_while_there_is_room() {
        let t0 = Instant::now();
        let mut p = Pace::new(100);
        assert!(
            matches!(p.next(t0, true, false), Next::Wait(_)),
            "no picture"
        );
        assert!(matches!(p.next(t0, true, true), Next::Wait(_)), "nor a key");
        for i in 0..10 {
            let now = t0 + ms(i * 10);
            assert!(!p.captured(now));
            assert_eq!(p.next(now, true, false), Next::Submit { again: false });
            p.sent(now);
            assert!(matches!(p.next(now, true, false), Next::Wait(_)));
        }
    }

    #[test]
    fn only_the_newest_picture_waits_for_room() {
        let t0 = Instant::now();
        let mut p = Pace::new(100);
        p.captured(t0);
        p.sent(t0);
        let mut dropped = 0;
        for i in 1..=5 {
            let now = t0 + ms(i * 10);
            dropped += u32::from(p.captured(now));
            let Next::Wait(wait) = p.next(now, false, false) else {
                panic!("no room");
            };
            assert!(wait <= ms(1), "room must be noticed at once");
        }
        assert_eq!(dropped, 4, "each one replaced the one before");
        assert_eq!(
            p.next(t0 + ms(51), true, false),
            Next::Submit { again: false }
        );
        p.sent(t0 + ms(51));
        assert!(matches!(p.next(t0 + ms(52), true, false), Next::Wait(_)));
    }

    #[test]
    fn a_picture_over_the_frame_rate_still_comes_when_it_is_the_last() {
        let t0 = Instant::now();
        let mut p = Pace::new(50); // 20 ms
        p.start(200);
        p.captured(t0);
        p.sent(t0);
        // Too early, and no newer one follows.
        assert!(!p.captured(t0 + ms(5)));
        let Next::Wait(wait) = p.next(t0 + ms(5), true, false) else {
            panic!("over the frame rate");
        };
        assert_eq!(wait, ms(10), "two pictures of the display");
        assert_eq!(
            p.next(t0 + ms(24), true, false),
            Next::Submit { again: false }
        );
        p.sent(t0 + ms(24));
        // Too early, but a newer one follows: that one is sent, on time.
        assert!(!p.captured(t0 + ms(30)));
        assert!(matches!(p.next(t0 + ms(30), true, false), Next::Wait(_)));
        assert!(!p.captured(t0 + ms(40)), "being too early is not a drop");
        assert_eq!(
            p.next(t0 + ms(40), true, false),
            Next::Submit { again: false }
        );
        // A keyframe request does not wait for the frame rate.
        p.sent(t0 + ms(40));
        p.captured(t0 + ms(41));
        assert_eq!(
            p.next(t0 + ms(41), true, true),
            Next::Submit { again: false }
        );
    }

    #[test]
    fn a_faster_display_is_thinned_out_evenly() {
        let t0 = Instant::now();
        let mut p = Pace::new(60);
        p.start(240);
        let mut sent = Vec::new();
        for i in 0..240u64 {
            let now = t0 + Duration::from_nanos(i * 1_000_000_000 / 240);
            p.captured(now);
            if p.next(now, true, false) == (Next::Submit { again: false }) {
                p.sent(now);
                sent.push(i);
            }
        }
        assert_eq!(sent.len(), 60);
        assert!(sent.windows(2).all(|w| w[1] - w[0] == 4), "{sent:?}");
    }

    /// How a display's pictures got through `Pace` when there was always room.
    #[derive(Debug)]
    struct Paced {
        /// Pictures sent in a second.
        rate: f64,
        /// From the arrival of a picture to its sending.
        mean: Duration,
        worst: Duration,
        /// How long the very last picture waited.
        last: Duration,
    }

    /// `hz` is what the display really does, which is never quite the number it goes by. `age`
    /// says how old picture `i` is when it arrives. After `count` pictures the screen stands
    /// still.
    fn paced(fps: u32, hz: f64, count: u32, age: impl Fn(u32) -> Duration) -> Paced {
        let t0 = Instant::now();
        let mut p = Pace::new(fps);
        p.start(hz as u32);
        // They come in order, also when one is older than the time between two.
        let mut newest = t0;
        let arrivals: Vec<_> = (0..count)
            .map(|i| {
                newest = newest.max(t0 + Duration::from_secs_f64(f64::from(i) / hz) + age(i));
                newest
            })
            .collect();
        let arrival = |i: u32| arrivals[i as usize];
        let (mut waits, mut last) = (Vec::new(), None);
        for i in 0..count {
            let arrived = arrival(i);
            let next = if i + 1 < count {
                arrival(i + 1)
            } else {
                arrived + ms(1000)
            };
            p.captured(arrived);
            let mut now = arrived;
            // As the loop of a stream does it: it looks again when the wait is over.
            while now < next {
                match p.next(now, true, false) {
                    Next::Wait(wait) => now += wait.min(ms(1000)),
                    Next::Submit { again: true } => break,
                    Next::Submit { again: false } => {
                        p.sent(now);
                        waits.push(now - arrived);
                        last = (i + 1 == count).then_some(now - arrived);
                    }
                }
            }
        }
        Paced {
            rate: waits.len() as f64 / f64::from(count) * hz,
            mean: waits.iter().sum::<Duration>() / waits.len() as u32,
            worst: waits
                .iter()
                .rev()
                .skip(1)
                .max()
                .copied()
                .unwrap_or_default(),
            last: last.expect("the last picture was never sent"),
        }
    }

    /// Between 0 and 8 ms, in no order.
    fn uneven(i: u32) -> Duration {
        Duration::from_micros(u64::from(i.wrapping_mul(2_654_435_761) >> 19))
    }

    /// Between 0 and 17 ms, as WGC gives them on GitHub's machines.
    fn very_uneven(i: u32) -> Duration {
        uneven(i) * 17 / 8
    }

    /// Requested rate and true rate of the display.
    const RATES: [(u32, f64); 9] = [
        (60, 59.94),
        (60, 60.02),
        (60, 60.05),
        (60, 64.0),
        (120, 120.05),
        (60, 144.0),
        (120, 144.0),
        (30, 60.02),
        (30, 144.0),
    ];

    #[test]
    fn no_picture_waits_for_a_newer_one_that_is_about_to_come() {
        let mut bad = Vec::new();
        for (fps, hz) in RATES {
            for age in [0, 3, 8] {
                let p = paced(fps, hz, (hz * 120.0) as u32, |_| ms(age));
                let wanted = f64::from(fps).min(hz);
                if p.mean > ms(1) / 10 || p.worst > ms(1) || p.rate < wanted * 0.99 {
                    bad.push(format!("{fps} fps on {hz} Hz, age {age} ms: {p:?}"));
                }
            }
        }
        assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    }

    #[test]
    fn a_display_that_is_not_faster_loses_no_picture() {
        for (fps, hz) in RATES
            .into_iter()
            .filter(|(fps, hz)| f64::from(*fps) * 1.1 >= *hz)
        {
            let p = paced(fps, hz, (hz * 120.0) as u32, uneven);
            assert!((p.rate - hz).abs() < 0.001, "{fps} fps on {hz} Hz: {p:?}");
            assert_eq!((p.worst, p.last), (ms(0), ms(0)));
        }
    }

    #[test]
    fn a_display_that_is_hardly_faster_loses_no_picture_either() {
        // 60.0 is what the viewer wants. Two that come at the same moment count as one.
        let p = paced(60, 64.0, 64 * 120, very_uneven);
        assert!(p.rate >= 60.0, "{p:?}");
        assert_eq!(p.worst, ms(0));
        for (fps, hz) in [(60, 66.0), (30, 33.0), (120, 132.0)] {
            let p = paced(fps, hz, (hz * 120.0) as u32, uneven);
            assert!((p.rate - hz).abs() < 0.001, "{fps} fps on {hz} Hz: {p:?}");
        }
        // This one is faster.
        let p = paced(60, 75.0, 75 * 120, |_| ms(0));
        assert!((59.0..61.0).contains(&p.rate), "{p:?}");
    }

    #[test]
    fn pictures_that_arrive_unevenly_do_not_wait_either() {
        let mut bad = Vec::new();
        for (fps, hz) in RATES {
            let p = paced(fps, hz, (hz * 120.0) as u32, uneven);
            let wanted = f64::from(fps).min(hz);
            if p.mean > ms(1) / 2 || p.rate < wanted * 0.9 || p.rate > wanted * 1.1 {
                bad.push(format!("{fps} fps on {hz} Hz: {p:?}"));
            }
        }
        assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    }

    #[test]
    fn the_last_change_always_comes_and_soon() {
        for (fps, hz) in RATES {
            // More than one round of every pattern in which pictures are left out.
            for count in 100..160 {
                let p = paced(fps, hz, count, |_| ms(3));
                let limit = Duration::from_secs_f64(2.1 / hz);
                assert!(p.last <= limit, "{fps} fps on {hz} Hz, {count}: {p:?}");
            }
        }
    }

    #[test]
    fn a_still_picture_is_sent_again_ever_more_rarely() {
        let t0 = Instant::now();
        let mut p = Pace::new(100);
        p.captured(t0);
        p.sent(t0);
        let (mut now, mut gaps) = (t0, Vec::new());
        let mut last = t0;
        while gaps.len() < 8 {
            now += ms(1);
            if p.next(now, true, false) == (Next::Submit { again: true }) {
                p.sent(now);
                gaps.push((now - last).as_millis());
                last = now;
            }
        }
        assert_eq!(gaps, [35, 50, 70, 95, 120, 150, 250, 250]);
        // A keyframe request does not wait for that.
        assert_eq!(
            p.next(now + ms(1), true, true),
            Next::Submit { again: true }
        );
        // Without room nothing goes out, keyframe or not.
        assert!(matches!(p.next(now + ms(900), false, true), Next::Wait(_)));
        // A new picture starts the row again.
        p.captured(now + ms(900));
        assert_eq!(
            p.next(now + ms(900), true, false),
            Next::Submit { again: false }
        );
        p.sent(now + ms(900));
        assert_eq!(
            p.next(now + ms(935), true, false),
            Next::Submit { again: true }
        );
    }

    #[test]
    fn a_new_encoder_gets_the_last_picture_at_once() {
        let t0 = Instant::now();
        let mut p = Pace::new(100);
        p.captured(t0);
        p.sent(t0);
        // The caller asks for a keyframe because the encoder is new.
        assert_eq!(p.next(t0 + ms(1), true, true), Next::Submit { again: true });
        // After a new start of the capture its old picture is gone.
        p.start(100);
        assert!(matches!(p.next(t0 + ms(1), true, true), Next::Wait(_)));
    }

    #[test]
    fn one_picture_at_a_time_is_in_the_encoder() {
        let t0 = Instant::now();
        let mut f = InFlight::new(t0);
        assert!(f.room(3, 0, t0));
        assert!(!f.room(0, 0, t0), "the encoder takes nothing");
        assert!(!f.room(3, 2, t0), "the viewer is behind");
        f.submitted(t0, t0);
        assert!(!f.room(3, 0, t0 + ms(1)));
        assert_eq!(f.came_out(t0, t0 + ms(8)), Some(ms(8)));
        assert!(f.room(3, 0, t0 + ms(8)));

        // An encoder that only gives a picture when the next one comes must not stand still.
        f.submitted(t0 + ms(10), t0 + ms(10));
        assert!(!f.room(3, 0, t0 + ms(11)));
        assert!(!f.room(3, 0, t0 + ms(100)));
        assert!(f.room(3, 0, t0 + ms(111)));
        for i in 0..5 {
            let now = t0 + ms(120 + i * 10);
            f.submitted(now, now);
            assert!(!f.room(3, 0, now));
            let before = if i == 0 { t0 + ms(10) } else { now - ms(10) };
            assert!(f.came_out(before, now + ms(5)).is_some());
            assert!(f.room(3, 0, now + ms(5)), "and keeps its pace");
        }
    }

    /// How a made-up encoder works on several pictures.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        /// The next one has to wait inside.
        OneByOne,
        AtTheSameTime,
        /// It asks for the next one only when the last is out.
        AsksForOne,
        /// It gives a picture only when it has the next one.
        HoldsBack,
    }

    /// A stream on a clock of its own: a display with pictures, a loop that looks every
    /// millisecond, and one of these encoders.
    struct Stream {
        inside: InFlight,
        kind: Kind,
        now: Instant,
        waiting: Option<Instant>,
        /// When each picture in the encoder was captured and when it comes out.
        encoding: VecDeque<(Instant, Instant)>,
        free: Instant,
        /// For each picture that came out: when, its age, and how many were allowed.
        out: Vec<(Instant, Duration, usize)>,
        /// How often the number of allowed pictures has changed.
        changes: usize,
    }

    /// What came of one stretch of the stream.
    #[derive(Debug)]
    struct Stretch {
        fps: f64,
        /// p95 of the time from the capture until the picture was encoded.
        age: Duration,
        /// The share of pictures that came out while two were allowed.
        two: f64,
    }

    impl Stream {
        fn new(kind: Kind) -> Self {
            let now = Instant::now();
            Self {
                inside: InFlight::new(now),
                kind,
                now,
                waiting: None,
                encoding: VecDeque::new(),
                free: now,
                out: Vec::new(),
                changes: 0,
            }
        }

        /// So many pictures, one after each `gap`. `work` says how long the encoder needs for each.
        fn show(&mut self, pictures: u32, gap: Duration, work: impl Fn(u32) -> Duration) {
            let begin = self.now;
            let end = begin + pictures * gap;
            let mut shown = 0;
            let mut submitted = 0;
            while self.now < end {
                self.now += ms(1);
                while self.encoding.front().is_some_and(|(_, at)| *at <= self.now) {
                    let held_back = self.kind == Kind::HoldsBack;
                    if held_back && self.encoding.len() == 1 {
                        break;
                    }
                    let (captured, at) = self.encoding.pop_front().unwrap();
                    let at = if held_back { self.now } else { at };
                    let before = self.inside.limit();
                    self.inside.came_out(captured, at).expect("it was inside");
                    self.changes += usize::from(self.inside.limit() != before);
                    self.out.push((at, at - captured, self.inside.limit()));
                }
                while shown < pictures && begin + shown * gap <= self.now {
                    self.waiting = Some(begin + shown * gap);
                    shown += 1;
                }
                let credits = match self.kind {
                    Kind::AsksForOne => u32::from(self.encoding.is_empty()),
                    _ => 8,
                };
                let before = self.inside.limit();
                let room = self.inside.room(credits, 0, self.now);
                self.changes += usize::from(self.inside.limit() != before);
                if let Some(captured) = self.waiting.filter(|_| room) {
                    self.waiting = None;
                    self.inside.submitted(captured, self.now);
                    let begins = match self.kind {
                        Kind::AtTheSameTime => self.now,
                        _ => self.now.max(self.free),
                    };
                    let last = self.encoding.back().map_or(self.now, |(_, at)| *at);
                    self.free = (begins + work(submitted)).max(last);
                    self.encoding.push_back((captured, self.free));
                    submitted += 1;
                }
            }
        }

        /// The pictures that came out in the last so many seconds.
        fn last(&self, seconds: u32) -> Stretch {
            let from = self.now - Duration::from_secs(seconds.into());
            let out: Vec<_> = self.out.iter().filter(|(at, ..)| *at > from).collect();
            let ages: Vec<_> = out.iter().map(|(_, age, _)| *age).collect();
            let two = out.iter().filter(|(.., limit)| *limit == 2).count();
            Stretch {
                fps: out.len() as f64 / f64::from(seconds),
                age: percentile(&ages, 95).unwrap_or_default(),
                two: two as f64 / out.len() as f64,
            }
        }
    }

    /// 120 pictures a second.
    const FAST: Duration = Duration::from_micros(8333);

    fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    #[test]
    fn an_encoder_that_works_on_two_pictures_at_once_gets_two() {
        let fast = [7500, 8500, 9000, 10_000, 14_000, 16_000].map(|work| (120, work));
        for (fps, work) in fast
            .into_iter()
            .chain([(60, 18_000), (240, 4000), (240, 6500)])
        {
            let mut s = Stream::new(Kind::AtTheSameTime);
            s.show(fps * 10, Duration::from_secs(1) / fps, |_| us(work));
            let last = s.last(9);
            assert!(last.fps > f64::from(fps) * 0.98, "{work} us: {last:?}");
            assert!(last.age < us(work + 1500), "{work} us: {last:?}");
            assert!(last.two > 0.95, "{work} us: {last:?}");
            assert!(s.changes < 6, "{work} us: {} changes", s.changes);
        }
    }

    #[test]
    fn an_encoder_that_works_on_one_after_the_other_keeps_one() {
        for work in [8500, 9000, 10_000, 14_000, 50_000, 60_000] {
            let mut s = Stream::new(Kind::OneByOne);
            s.show(72_000, FAST, |_| us(work));
            // Ten minutes. A second one inside only adds to the age.
            assert!(s.changes <= 16, "{work} us: {} changes", s.changes);
            let all = s.last(600);
            assert!(all.two < 0.02, "{work} us: {all:?}");
            // It waited for its turn at most, never for that of another one as well.
            assert!(all.age < us(work + 8333 + 1500), "{work} us: {all:?}");
        }
        // One that asks for no second picture never gets two either.
        let mut s = Stream::new(Kind::AsksForOne);
        s.show(1200, FAST, |_| us(9000));
        assert_eq!(s.changes, 0);
    }

    #[test]
    fn an_encoder_with_time_to_spare_keeps_one() {
        for kind in [Kind::AtTheSameTime, Kind::OneByOne] {
            // At first too, a keyframe now and then, and a single slow picture.
            let mut s = Stream::new(kind);
            s.show(2400, FAST, |i| match i {
                0 | 700 | 701 => ms(30),
                1000 => ms(90),
                _ => ms(5),
            });
            assert_eq!(s.changes, 0, "{kind:?}");

            // A film with 24 pictures a second on the same display.
            s.show(240, us(41_667), |_| ms(20));
            assert_eq!(s.changes, 0, "{kind:?}");

            // A screen that stands still, on which the card slows down.
            s.show(100, ms(150), |_| ms(25));
            s.show(3, FAST, |_| ms(25));
            s.show(100, ms(150), |_| ms(25));
            assert_eq!(s.changes, 0, "{kind:?}");
        }
    }

    #[test]
    fn a_change_of_the_frame_rate_needs_no_other_rule() {
        // Busy at 120 pictures a second, idle at 60, and back.
        let mut s = Stream::new(Kind::AtTheSameTime);
        s.show(600, FAST, |_| ms(10));
        assert!(s.last(4).fps > 118.0, "{:?}", s.last(4));
        s.show(300, us(16_667), |_| ms(10));
        s.show(600, FAST, |_| ms(10));
        assert!(s.last(4).fps > 118.0, "{:?}", s.last(4));
        assert!(s.changes < 6, "{} changes", s.changes);

        let mut s = Stream::new(Kind::OneByOne);
        s.show(300, us(16_667), |_| ms(10));
        assert_eq!(s.changes, 0);
        s.show(1200, FAST, |_| ms(10));
        assert!(s.last(9).two < 0.05, "{:?}", s.last(9));
        s.show(300, us(16_667), |_| ms(10));
        assert!(s.last(4).age < ms(12), "{:?}", s.last(4));
    }

    #[test]
    fn a_slow_moment_does_not_take_the_second_picture_away_for_long() {
        // Something else needs the card for a fifth of a second, again and again.
        let mut s = Stream::new(Kind::AtTheSameTime);
        for _ in 0..10 {
            s.show(2400, FAST, |i| if i > 2376 { ms(25) } else { ms(9) });
        }
        let last = s.last(190);
        assert!(last.fps > 116.0, "{last:?}");
        // One slow picture, or a keyframe, is not enough.
        let mut s = Stream::new(Kind::AtTheSameTime);
        s.show(1200, FAST, |_| ms(9));
        let before = s.changes;
        s.show(200, FAST, |i| if i % 100 == 50 { ms(40) } else { ms(9) });
        assert_eq!(s.changes, before);

        // Something stops for a quarter of a second. The encoder gets more meanwhile, in case it
        // holds pictures back, but no longer than that.
        for stop in [250, 112, 112] {
            s.show(300, FAST, |i| ms(if i == 50 { stop } else { 14 }));
            assert!(s.inside.limit() <= 2, "{}", s.inside.limit());
        }

        // The card gets slower for good, as in a game that has just begun.
        let mut s = Stream::new(Kind::AtTheSameTime);
        s.show(1200, FAST, |_| ms(9));
        s.show(3600, FAST, |_| ms(15));
        assert!(s.last(9).fps > 118.0, "{:?}", s.last(9));
    }

    #[test]
    fn a_second_picture_that_only_waits_is_found_out_later_too() {
        // The first pictures are slow, because the card has slept. So two of them take no longer
        // than one did at first.
        let mut s = Stream::new(Kind::OneByOne);
        s.show(7200, FAST, |i| if i < 12 { ms(16) } else { ms(9) });
        let last = s.last(20);
        assert!(last.two < 0.05, "{last:?}");
    }

    /// The first pictures after the start, or after the card has slept, take so long that the
    /// encoder seems to hold them back.
    #[test]
    fn a_slow_first_picture_changes_nothing_for_long() {
        for first in [105, 130, 250, 600] {
            for kind in [Kind::OneByOne, Kind::AsksForOne, Kind::AtTheSameTime] {
                let mut s = Stream::new(kind);
                for _ in 0..3 {
                    s.show(1200, FAST, |i| ms(if i == 0 { first } else { 10 }));
                    let last = s.last(9);
                    let good = match kind {
                        Kind::AtTheSameTime => last.fps > 118.0 && last.two > 0.95,
                        _ => last.age < us(19_900) && last.two < 0.05,
                    };
                    assert!(good, "{first} ms, {kind:?}: {last:?}");
                    s.show(20, ms(150), |_| ms(25));
                }
            }
        }
    }

    #[test]
    fn an_encoder_that_holds_pictures_back_keeps_its_pace() {
        for first in [5, 130] {
            let mut s = Stream::new(Kind::HoldsBack);
            s.show(7200, FAST, |i| ms(if i == 0 { first } else { 5 }));
            assert!(s.last(50).fps > 119.0, "{first} ms: {:?}", s.last(50));
            let gaps = s.out.windows(2).map(|two| two[1].0 - two[0].0);
            let long = gaps.filter(|gap| *gap > ms(50)).count();
            // Once it is tried whether it does so.
            assert!(long <= 1, "{first} ms: {long} times");
        }
    }

    #[test]
    fn an_encoder_may_leave_pictures_out() {
        let t0 = Instant::now();
        let mut f = InFlight::new(t0);
        f.submitted(t0, t0);
        f.submitted(t0 + ms(100), t0 + ms(100));
        assert_eq!(f.came_out(t0 + ms(100), t0 + ms(105)), Some(ms(5)));
        assert!(
            f.room(1, 0, t0 + ms(105)),
            "the first will not come any more"
        );
        assert_eq!(f.came_out(t0, t0 + ms(106)), None);
    }

    #[test]
    fn a_silent_encoder_is_noticed() {
        // It takes pictures and gives none.
        let t0 = Instant::now();
        let mut f = InFlight::new(t0);
        let stalled = (1..100u64).map(|i| t0 + ms(i * 50)).find(|&now| {
            if f.room(1, 0, now) {
                f.submitted(now, now);
            }
            f.stalled(1, now)
        });
        let after = stalled.expect("never noticed") - t0;
        assert!(after >= ms(2500) && after <= ms(3500), "{after:?}");

        // It takes no picture.
        let mut f = InFlight::new(t0);
        assert!(!f.stalled(0, t0 + ms(100)));
        assert!(!f.stalled(0, t0 + ms(2400)));
        assert!(f.stalled(0, t0 + ms(2700)));

        // It worked and then stops.
        let mut f = InFlight::new(t0);
        for i in 0..100 {
            f.submitted(t0 + ms(i * 10), t0 + ms(i * 10));
            f.came_out(t0 + ms(i * 10), t0 + ms(i * 10 + 5));
            assert!(!f.stalled(1, t0 + ms(i * 10 + 5)));
        }
        let t1 = t0 + ms(1000);
        assert!(!f.stalled(0, t1));
        assert!(f.stalled(0, t1 + ms(2600)));
    }

    #[test]
    fn a_working_encoder_is_never_called_silent() {
        let t0 = Instant::now();
        // A slow one: 300 ms per picture, no credit in between.
        let mut f = InFlight::new(t0);
        for i in 0..50 {
            let now = t0 + ms(i * 300);
            assert!(!f.stalled(1, now));
            f.submitted(now, now);
            assert!(!f.stalled(0, now + ms(150)));
            f.came_out(now, now + ms(299));
        }
        // The viewer is behind for a minute, so nothing is submitted.
        let t1 = t0 + ms(15_000);
        assert!((0..60).all(|s| !f.stalled(1, t1 + ms(s * 1000))));
    }

    #[test]
    fn a_stream_starts_with_a_complete_keyframe() {
        assert_eq!(unplayable(true, true, true), None);
        assert_eq!(unplayable(false, false, false), None);
        assert_eq!(unplayable(false, true, true), None);
        assert!(unplayable(true, false, false).is_some());
        assert!(unplayable(true, true, false).is_some());
        assert!(unplayable(false, true, false).is_some());
    }

    #[test]
    fn a_large_change_of_the_frame_rate_needs_a_new_encoder() {
        // The rate control divides the bitrate by the rate it was opened with.
        assert!(!needs_new_encoder(60, 60));
        assert!(!needs_new_encoder(60, 30));
        assert!(needs_new_encoder(60, 61));
        assert!(needs_new_encoder(60, 29));
        assert!(!needs_new_encoder(u32::MAX, u32::MAX));
    }

    #[test]
    fn only_held_buttons_are_released() {
        let mut held = HeldButtons::default();
        assert!(!held.change(0, false), "was never pressed");
        assert!(held.change(0, true));
        assert!(!held.change(0, true), "already down");
        assert!(held.change(4, true));
        assert!(!held.change(5, true), "there is no such button");
        assert!(!held.change(255, false));
        assert_eq!(held.all(), [0, 4]);
        assert!(held.change(0, false));
        assert!(!held.change(0, false));
        assert_eq!(held.all(), [4]);
    }

    #[test]
    fn mouse_positions_become_virtual_desktop_coordinates() {
        let rect = |left, top, width, height| Rect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        };
        // The pixel Windows puts the pointer on for one of these coordinates.
        let pixel =
            |at: i32, lo: i32, size: i32| lo + ((i64::from(at) * i64::from(size)) >> 16) as i32;

        // One display is the whole desktop.
        let only = rect(0, 0, 2560, 1440);
        let (x, y) = to_virtual_desktop(0, 0, only, only);
        assert!((0..65536 / 2560).contains(&x) && (0..65536 / 1440).contains(&y));
        let (x, y) = to_virtual_desktop(65535, 65535, only, only);
        assert!((65536 - 65536 / 2560..65536).contains(&x), "{x}");
        assert!((65536 - 65536 / 1440..65536).contains(&y), "{y}");

        // A second one to its left starts where the desktop starts.
        let left = rect(-1920, 0, 1920, 1080);
        let both = rect(-1920, 0, 4480, 1440);
        let (x, _) = to_virtual_desktop(0, 0, left, both);
        assert!((0..65536 / 4480).contains(&x), "{x}");

        // Corners and middle reach exactly their pixel, wherever the display is.
        for (display, desktop) in [
            (only, only),
            (left, both),
            (only, both),
            (rect(2560, -700, 1080, 1920), rect(-1366, -700, 5006, 2140)),
            (rect(0, 0, 1366, 768), rect(0, 0, 1366, 768)),
            (rect(0, 0, 7680, 4320), rect(-7680, -4320, 30720, 12960)),
            (rect(5, 5, 1, 1), rect(5, 5, 1, 1)),
        ] {
            for (nx, ny) in [
                (0, 0),
                (65535, 0),
                (0, 65535),
                (65535, 65535),
                (32768, 32768),
            ] {
                let (x, y) = to_virtual_desktop(nx, ny, display, desktop);
                assert!((0..=65535).contains(&x) && (0..=65535).contains(&y));
                let want = |n: u16, lo: i32, hi: i32| {
                    f64::from(lo) + f64::from(n) / 65535.0 * f64::from(hi - lo - 1)
                };
                let near = |found: i32, want: f64| (f64::from(found) - want).abs() <= 0.5001;
                let (px, py) = (
                    pixel(x, desktop.left, desktop.right - desktop.left),
                    pixel(y, desktop.top, desktop.bottom - desktop.top),
                );
                assert!(near(px, want(nx, display.left, display.right)), "{px}");
                assert!(near(py, want(ny, display.top, display.bottom)), "{py}");
            }
        }
        // A desktop that is gone must not panic.
        let nothing = rect(0, 0, 0, 0);
        assert_eq!(to_virtual_desktop(9, 9, nothing, nothing), (0, 0));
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
