// One video stream from start to end: what to open, when to encode, and what to do when
// something fails. It has no Windows calls, so it tests on Linux. `pipeline.rs` gives it the
// real screen, and its first lines say which threads there are.

use crate::policy::{
    Blame, CaptureChoice, CaptureOrder, DEVICE_LOST, EncoderKind, EncoderSteps, FIRST_PICTURE,
    HANG_TIME, Hardware, InFlight, KeyframeRequests, Known, LATE_TIME, Method, Next, Pace,
    STALL_TIME, Suspect, encoders_for, needs_new_encoder, no_encoder_left, should_encode,
    unplayable,
};
use protocol::media::{
    EncodedFrame, FrameSink, StreamSettings, VideoCodec, VideoStats, VideoStream,
    has_parameter_sets,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// So many failures in a row end the stream. "In a row" means without a picture in between.
const MOST_FAILURES: u32 = 15;
/// The web client drops a connection that shows nothing for four seconds, and a reason that comes
/// later reaches nobody. So without any picture there is no new try that would take longer.
const NO_PICTURE: Duration = Duration::from_millis(3500);
/// A viewer that leaves after so long without a picture from the encoder has seen that it does
/// not work. One that works needs a few hundredths of a second.
const SUSPICIOUS: Duration = Duration::from_secs(1);
/// Pause before another try. The first try after a picture comes at once.
const PAUSE: Duration = Duration::from_millis(300);
/// How often to look whether the display is still there and as large as before.
const LOOK: Duration = Duration::from_secs(1);
/// The longest wait for a picture. Nothing interrupts it, so everything else waits as well: a
/// keyframe request, a new bitrate and the end of the stream.
const LONGEST_WAIT: Duration = Duration::from_millis(10);
/// An encoder that has worked for so long starts with a clean record when it fails.
const GOOD_WHILE: Duration = Duration::from_secs(60);
/// The video thread must make a step in this time, `STUCK` times over, or a driver call hangs.
/// Counted in checks and not by the clock, because a PC that was asleep is not stuck. Opening an
/// encoder can take a second or two, and closing a broken one takes up to three.
const CHECK: Duration = Duration::from_millis(500);
const STUCK: u32 = 20;
/// The same before the first picture, see `NO_PICTURE`.
const STUCK_AT_FIRST: u32 = 6;
/// How long dropping a stream waits for the video thread. It normally needs a few milliseconds.
const STOP_LIMIT: Duration = Duration::from_secs(1);
/// How often to look at a device that is not in use any more.
const LOOK_BEHIND: Duration = Duration::from_millis(100);

/// Opens the screen, again and again if need be. Lives on the video thread.
pub trait Machine {
    type Screen: Screen;
    /// Asked once, before the first `open`.
    fn hardware(&mut self) -> Hardware;
    /// Whether the display was on for sure when the stream started. One that has to wake up
    /// gives no picture at first, and that says nothing about the way of capturing.
    fn awake(&self) -> bool;
    /// The clock for `Known`. The tests let it jump.
    fn now(&self) -> Instant {
        Instant::now()
    }
    /// How many times so far closing something on this thread took so long that it was left behind.
    fn left_behind(&self) -> usize;
    fn open(
        &mut self,
        method: Method,
        show_cursor: bool,
    ) -> Result<Self::Screen, OpenError<<Self::Screen as Screen>::Device>>;
}

pub struct OpenError<D> {
    pub reason: String,
    /// The way of capturing failed, so another one may work. False when nothing else would help,
    /// for example because the display is gone.
    pub capture: bool,
    /// The graphics device if one was made. Nothing uses it any more.
    pub device: Option<D>,
}

/// A graphics device. It can still be asked when the screen is closed.
pub trait Device: Send + 'static {
    /// Whether the driver has given it up. Everything that uses it fails then.
    fn lost(&self) -> bool;
    /// Call when everything that uses it is closed. Direct3D may keep that until then.
    fn release(&self);
    /// The clock for `Known`, as in `Machine`.
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// One display that is being captured. It keeps the newest picture.
pub trait Screen {
    type Coder: Coder;
    type Device: Device;
    /// What pictures have after `prepare`. Even numbers.
    fn size(&self) -> (u32, u32);
    fn refresh_rate(&self) -> u32;
    /// How far ahead of other programs' the work on its graphics card goes, for the report.
    fn graphics_priority(&self) -> String;
    /// The newest picture that was not returned yet, waiting at most `wait` for one.
    fn next(&mut self, wait: Duration) -> Result<Seen, String>;
    fn set_cursor(&mut self, show: bool);
    /// Whether the display is gone or has changed its place or size. Not every way of capturing
    /// says so by itself.
    fn moved(&self) -> bool;
    fn device(&self) -> Self::Device;
    fn lost(&self) -> bool {
        self.device().lost()
    }
    fn open_coder(
        &self,
        setup: Setup,
        on_frame: Box<dyn Fn(EncodedFrame) + Send>,
    ) -> Result<Self::Coder, String>;
    /// Brings the newest picture into the form the encoder takes, if that is not done yet.
    fn prepare(&mut self) -> Result<(), String>;
    /// Gives the last prepared picture to the encoder, also more than once.
    fn submit(
        &mut self,
        coder: &Self::Coder,
        captured_at: Instant,
        key: bool,
    ) -> Result<(), String>;
}

pub enum Seen {
    /// A new picture, captured then.
    Picture(Instant),
    Nothing,
    /// The screen has to be opened again.
    Recreate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub codec: VideoCodec,
    pub software: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

/// An open encoder. Nothing comes out of it any more once it is dropped.
pub trait Coder {
    /// How many pictures it takes right now.
    fn credits(&self) -> u32;
    fn error(&self) -> Option<String>;
    fn set_bitrate(&self, bps: u32);
    fn name(&self) -> &str;
}

/// Starts a stream and returns at once: whatever goes wrong later reaches `FrameSink::failed`.
///
/// `known` is what earlier streams found out about this PC. `hold` runs before anything is
/// opened, and what it returns is dropped at the very end, on the same thread. `machine` runs on
/// the video thread.
pub fn start<M, H>(
    settings: StreamSettings,
    capture: CaptureChoice,
    known: Arc<Mutex<Known>>,
    sink: Arc<dyn FrameSink>,
    hold: impl FnOnce() -> H + Send + 'static,
    machine: impl FnOnce() -> M + Send + 'static,
) -> Result<Box<dyn VideoStream>, String>
where
    M: Machine + 'static,
{
    let wishes = Wishes {
        bitrate: settings.start_bitrate,
        fps: settings.fps,
        show_cursor: settings.show_cursor,
        key: None,
    };
    let control = Arc::new(Control {
        shared: Mutex::new(Shared {
            wishes,
            stats: VideoStats::default(),
            ended: None,
        }),
        changed: Condvar::new(),
        stop: AtomicBool::new(false),
        steps: AtomicU64::new(0),
    });
    let watched = control.clone();
    let watch = std::thread::Builder::new()
        .name("video-watch".into())
        .spawn(move || {
            let _hold = hold();
            let (control, frames) = (watched.clone(), sink.clone());
            let video = std::thread::Builder::new()
                .name("video".into())
                .spawn(move || {
                    let ended = Ended(control.clone());
                    let mut machine = machine();
                    let hardware = machine.hardware();
                    lock(&known).check(&hardware, machine.now());
                    let kinds = encoders_for(settings.codec, settings.fallback);
                    let film = Film {
                        awake: machine.awake(),
                        machine,
                        control,
                        sink: frames,
                        known,
                        card: hardware.card,
                        methods: capture.methods(),
                        capture: CaptureOrder::new(capture.methods().into()),
                        encoders: EncoderSteps::new(kinds.clone()),
                        kinds,
                        good: false,
                        blame: Blame::None,
                        keys: KeyframeRequests::new(),
                        pace: Pace::new(wishes.fps),
                        wishes,
                        failures: 0,
                        shown: false,
                        begun: Instant::now(),
                        tried: Instant::now(),
                        recreated: false,
                    };
                    let result = film.run();
                    ended.0.end(result);
                });
            let reason = match video {
                Ok(_) => watched.wait_for_the_end(),
                Err(e) => Some(format!("Cannot start the video thread: {e}")),
            };
            // Whatever the end was, no frame may follow it.
            watched.stop();
            if let Some(reason) = reason {
                sink.failed(reason);
            }
            watched.wait_until_ended(STOP_LIMIT);
        })
        .map_err(|e| format!("cannot start the video thread: {e}"))?;
    Ok(Box::new(Stream {
        control,
        watch: Some(watch),
    }))
}

struct Stream {
    control: Arc<Control>,
    watch: Option<JoinHandle<()>>,
}

impl VideoStream for Stream {
    fn request_keyframe(&self) {
        self.control.lock().wishes.key = Some(Instant::now());
    }

    fn set_bitrate(&self, bps: u32) {
        self.control.lock().wishes.bitrate = bps;
    }

    fn set_fps(&self, fps: u32) {
        self.control.lock().wishes.fps = fps;
    }

    fn set_show_cursor(&self, show: bool) {
        self.control.lock().wishes.show_cursor = show;
    }

    fn stats(&self) -> VideoStats {
        self.control.lock().stats.clone()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.control.stop();
        if let Some(watch) = self.watch.take() {
            // It waits for nothing longer than STOP_LIMIT once the stop is set.
            let _ = watch.join();
        }
    }
}

/// What the stream's owner, the watch thread, the video thread and the encoder's thread share.
struct Control {
    shared: Mutex<Shared>,
    /// For `stop` and `Shared::ended`.
    changed: Condvar,
    stop: AtomicBool,
    /// Grows as long as the video thread gets on.
    steps: AtomicU64,
}

struct Shared {
    wishes: Wishes,
    stats: VideoStats,
    /// How the video thread ended. The error is for the viewer.
    ended: Option<Result<(), String>>,
}

/// What the viewer wants now.
#[derive(Clone, Copy)]
struct Wishes {
    bitrate: u32,
    fps: u32,
    show_cursor: bool,
    /// When a keyframe was last asked for, until the video thread has seen it.
    key: Option<Instant>,
}

impl Control {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self) {
        // Under the lock, so that nobody who is about to wait misses it.
        let _shared = self.lock();
        self.stop.store(true, Ordering::Relaxed);
        self.changed.notify_all();
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn step(&self) {
        self.steps.fetch_add(1, Ordering::Relaxed);
    }

    fn end(&self, result: Result<(), String>) {
        self.lock().ended.get_or_insert(result);
        self.changed.notify_all();
    }

    /// Returns early when the stream is stopped.
    fn pause(&self, time: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), time, |_| !self.stopped());
    }

    fn wait_until_ended(&self, limit: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), limit, |shared| shared.ended.is_none());
    }

    /// Waits until the stream is stopped, which gives None, or has failed.
    fn wait_for_the_end(&self) -> Option<String> {
        let mut shared = self.lock();
        let (mut steps, mut without) = (0, 0);
        loop {
            if self.stopped() {
                return None;
            }
            if let Some(ended) = &shared.ended {
                return ended.clone().err();
            }
            let (guard, wait) = self
                .changed
                .wait_timeout(shared, CHECK)
                .unwrap_or_else(PoisonError::into_inner);
            shared = guard;
            if !wait.timed_out() {
                continue;
            }
            let now = self.steps.load(Ordering::Relaxed);
            without = if now == steps { without + 1 } else { 0 };
            steps = now;
            let most = match shared.stats.frames_encoded {
                0 => STUCK_AT_FIRST,
                _ => STUCK,
            };
            if without >= most {
                return Some("Windows or the graphics driver does not respond".into());
            }
        }
    }
}

/// Makes sure the watch thread hears of the end when the video thread panics.
struct Ended(Arc<Control>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.end(Err("The video stopped unexpectedly".into()));
    }
}

/// The video thread's work.
struct Film<M> {
    machine: M,
    control: Arc<Control>,
    sink: Arc<dyn FrameSink>,
    known: Arc<Mutex<Known>>,
    /// The graphics card, for `known`.
    card: String,
    /// The display is on: it was from the beginning, or there was a picture of it.
    awake: bool,
    /// What there is to choose from, the best first.
    methods: &'static [Method],
    kinds: Vec<EncoderKind>,
    /// What was chosen, see `choose`.
    capture: CaptureOrder,
    encoders: EncoderSteps,
    /// The screen that was open last gave the viewer a picture.
    good: bool,
    /// What the encoder would have to do with it if the device were lost now.
    blame: Blame,
    keys: KeyframeRequests,
    pace: Pace,
    wishes: Wishes,
    /// In a row, see `MOST_FAILURES`.
    failures: u32,
    /// The viewer got a picture.
    shown: bool,
    begun: Instant,
    /// When the present try began, see `NO_PICTURE`.
    tried: Instant,
    /// The screen that was open before had to be opened again and gave no picture.
    recreated: bool,
}

/// Why the screen that was open is not filmed any longer.
enum Cut {
    Stopped,
    /// The display is gone or has another size. Normal, unless it goes on like that.
    Changed,
    Failed {
        reason: String,
        /// There is something else that has not been tried yet.
        untried: bool,
    },
    /// Nothing is left to try.
    GiveUp(String),
}

impl<M: Machine> Film<M> {
    /// Ends when the stream is stopped, or with the reason why there can be no video.
    fn run(mut self) -> Result<(), String> {
        // That it does not begin with the best shows in the figures, and this is why.
        if let Some(reason) = self.choose() {
            self.control.lock().stats.error = format!("{reason} (in an earlier session)");
        }
        while !self.control.stopped() {
            self.control.step();
            self.may_make_a_device()?;
            // The picture is interrupted anyway, so this may lead back to something better. After
            // a failure without a picture the row goes on instead.
            if std::mem::take(&mut self.good) {
                self.choose();
            }
            let method = self.capture.method();
            let left_before = self.machine.left_behind();
            let cut = match self.machine.open(method, self.wishes.show_cursor) {
                Ok(mut screen) => {
                    {
                        let stats = &mut self.control.lock().stats;
                        stats.capture = method.as_str().into();
                        stats.graphics_priority = screen.graphics_priority();
                    }
                    let mut encoder = None;
                    self.blame = Blame::None;
                    let cut = self.film(&mut screen, &mut encoder);
                    self.close(screen, encoder, left_before, cut)
                }
                Err(e) => {
                    if let Some(device) = e.device {
                        let left = self.machine.left_behind() > left_before;
                        Closing::begin(&self.known, device).end(left, None);
                    }
                    Cut::Failed {
                        untried: e.capture && self.capture_failed(&e.reason),
                        reason: e.reason,
                    }
                }
            };
            self.control.lock().stats.capture.clear();
            // Tells the viewer more than the reason of the last failure.
            self.may_make_a_device()?;
            match cut {
                Cut::Stopped => break,
                Cut::GiveUp(reason) => return Err(reason),
                Cut::Failed { reason, untried } => self.failure(reason, untried)?,
                Cut::Changed if self.failures == 0 => self.failures = 1,
                Cut::Changed => self.failure("The display keeps changing".into(), false)?,
            }
        }
        Ok(())
    }

    /// Closes the encoder and then the screen, and notes when the device is lost, which closing them
    /// can do as well. `left_before` is `Machine::left_behind` from before the screen was opened.
    fn close(
        &mut self,
        screen: M::Screen,
        encoder: Option<Encoding<<M::Screen as Screen>::Coder>>,
        left_before: usize,
        cut: Cut,
    ) -> Cut {
        // Before anything is closed, because that can take seconds and the viewer may be back
        // before.
        if screen.lost() {
            let cut = self.device_lost();
            drop(encoder);
            return cut;
        }
        let closing = Closing::begin(&self.known, screen.device());
        let left = self.machine.left_behind();
        drop(encoder);
        if screen.lost() {
            let cut = self.device_lost();
            closing.forget();
            return cut;
        }
        let encoder_left = self.machine.left_behind() > left;
        drop(screen);
        let left = self.machine.left_behind() > left_before;
        // What did not close is the likely reason. If all did, it can have been the encoder too,
        // but only later: the device was well after its closing.
        let suspect = (encoder_left || !left).then(|| Suspect {
            card: self.card.clone(),
            kind: self.encoders.kind(),
            blame: self.blame,
            at_once: encoder_left,
        });
        let lost = closing.end(left, suspect);
        match cut {
            // Tells more than that the display has changed.
            Cut::Changed if lost => Cut::Failed {
                reason: DEVICE_LOST.into(),
                untried: false,
            },
            cut => cut,
        }
    }

    /// The error is for the viewer: too many devices were lost, by this stream or others.
    fn may_make_a_device(&self) -> Result<(), String> {
        let pause = lock(&self.known).pause(self.machine.now());
        let Some(reason) = pause else {
            return Ok(());
        };
        self.control.lock().stats.error.clone_from(&reason);
        Err(reason)
    }

    /// Decides from what is known now in which order to try what there is. Returns why that does
    /// not begin with the best.
    fn choose(&mut self) -> Option<String> {
        let mut known = lock(&self.known);
        known.forget(self.machine.now());
        let (methods, no_method) = known.order(&self.card, self.methods);
        let (kinds, no_encoder) = known.order(&self.card, &self.kinds);
        self.capture = CaptureOrder::new(methods);
        self.encoders = EncoderSteps::new(kinds);
        let why = no_method.into_iter().chain(no_encoder);
        why.max_by_key(|(at, _)| *at)
            .map(|(_, reason)| reason.into())
    }

    /// Counts a failure and pauses before the same is tried again. An error means that it was
    /// one too many.
    fn failure(&mut self, reason: String, untried: bool) -> Result<(), String> {
        self.failures += 1;
        self.control.lock().stats.error.clone_from(&reason);
        if !untried {
            let too_late = !self.shown && self.begun.elapsed() + self.tried.elapsed() > NO_PICTURE;
            if too_late || self.failures >= MOST_FAILURES {
                return Err(reason);
            }
            if self.failures > 1 {
                self.control.pause(PAUSE);
            }
        }
        self.tried = Instant::now();
        Ok(())
    }

    /// The way of capturing does not work. True when there is another one to try.
    fn capture_failed(&mut self, reason: &str) -> bool {
        if self.awake {
            let (method, now) = (self.capture.method(), self.machine.now());
            lock(&self.known).failed(&self.card, method, reason, now);
        }
        self.capture.failed()
    }

    /// Captures and encodes until something about the screen has to change. When the device is
    /// lost, what this returns does not matter: `run` looks for that itself.
    fn film(
        &mut self,
        screen: &mut M::Screen,
        encoder: &mut Option<Encoding<<M::Screen as Screen>::Coder>>,
    ) -> Cut {
        self.pace.start(screen.refresh_rate());
        let mut captured_at = Instant::now();
        let mut looked = captured_at;
        // Whether the first picture has come, and when the wait for it began.
        let (mut seen, mut waiting) = (false, None);
        loop {
            if self.control.stopped() {
                if let Some(silent) = encoder
                    && !silent.works()
                    && silent.waited >= SUSPICIOUS
                {
                    let reason = "the encoder gave no picture until the viewer left";
                    self.remember(self.encoders.kind(), reason);
                }
                return Cut::Stopped;
            }
            self.control.step();
            let now = Instant::now();
            self.take_wishes(screen);
            if now.saturating_duration_since(looked) >= LOOK {
                looked = now;
                if screen.moved() {
                    return Cut::Changed;
                }
            }

            // The bitrate is for this many frames a second, and the display gives no more.
            let fps = self.wishes.fps.min(screen.refresh_rate()).max(1);
            if encoder
                .as_ref()
                .is_some_and(|e| needs_new_encoder(e.fps, fps))
            {
                *encoder = None;
                self.control.step();
            }
            // Opened before the first picture is there, so that it does not wait for this.
            let running = match encoder {
                Some(running) => running,
                None => {
                    // The capture did that, or closing the encoder before.
                    if screen.lost() {
                        return Cut::Changed;
                    }
                    // Something else can end the driver while it opens, so once proves nothing. If
                    // it does not open and the device is not lost, that does.
                    self.blame = Blame::Maybe(self.machine.now());
                    match self.open_encoder(screen, fps) {
                        Ok(running) => {
                            self.blame = Blame::Maybe(running.opened);
                            *encoder = Some(running);
                        }
                        Err(reason) => {
                            if let Some(cut) = self.encoder_failed(screen, false, reason) {
                                return cut;
                            }
                        }
                    }
                    if screen.lost() {
                        return Cut::Changed;
                    }
                    // That can take seconds, so `now` is long past. The encoder must not be
                    // blamed for that time.
                    continue;
                }
            };
            let backlog = self.sink.backlog();
            running.watch(now, seen && should_encode(1, backlog));
            let works = running.works();
            if works {
                self.failures = 0;
                (self.shown, self.good) = (true, true);
                if !std::mem::replace(&mut running.noted, true) {
                    lock(&self.known).worked(&self.card, self.encoders.kind());
                }
                if self.machine.now().saturating_duration_since(running.opened) >= GOOD_WHILE {
                    self.encoders.worked();
                }
            }
            self.blame = match works {
                true => Blame::Maybe(running.opened),
                false if running.fresh => Blame::None,
                false => Blame::Sure,
            };
            if let Some(reason) = running.problem(now) {
                // Remembered before it is closed, because that can take longer than the viewer
                // waits.
                if let Some(cut) = self.encoder_failed(screen, works, reason) {
                    return cut;
                }
                *encoder = None;
                continue;
            }
            running.set_bitrate(self.wishes.bitrate);

            let room = running.room(backlog, now);
            let key = running.fresh || self.keys.due(now);
            let wait = match self.pace.next(now, room, key) {
                Next::Submit { again } => {
                    if let Err(reason) = screen.prepare() {
                        return self.capture_broke(screen, seen, reason);
                    }
                    if !works {
                        self.blame = Blame::Sure;
                    }
                    let at = if again { now } else { captured_at };
                    if let Err(reason) = running.submit(screen, at, now, key) {
                        if let Some(cut) = self.encoder_failed(screen, works, reason) {
                            return cut;
                        }
                        *encoder = None;
                        continue;
                    }
                    self.pace.sent(now);
                    if key {
                        self.keys.submitted(now);
                    }
                    continue;
                }
                Next::Wait(wait) => wait.min(LONGEST_WAIT),
            };

            let since = *waiting.get_or_insert(now);
            match screen.next(wait) {
                Ok(Seen::Picture(at)) => {
                    seen = true;
                    self.awake = true;
                    self.recreated = false;
                    captured_at = at;
                    if self.pace.captured(Instant::now()) {
                        self.control.lock().stats.frames_dropped += 1;
                    }
                }
                Ok(Seen::Nothing) if !seen && since.elapsed() >= FIRST_PICTURE => {
                    let reason = format!("{} gave no picture of the screen", self.method());
                    return self.capture_broke(screen, seen, reason);
                }
                Ok(Seen::Nothing) => {}
                Ok(Seen::Recreate) if screen.lost() => return Cut::Changed,
                // Once is normal: the display has just changed.
                Ok(Seen::Recreate) if seen || !std::mem::replace(&mut self.recreated, true) => {
                    return Cut::Changed;
                }
                Ok(Seen::Recreate) => {
                    let reason = format!("{} starts again and again", self.method());
                    return self.capture_broke(screen, seen, reason);
                }
                Err(reason) => return self.capture_broke(screen, seen, reason),
            }
        }
    }

    fn method(&self) -> &'static str {
        self.capture.method().as_str()
    }

    /// There will be no more pictures from this screen. If there never was one, the way of
    /// capturing is to blame, unless the device is gone.
    fn capture_broke(&mut self, screen: &M::Screen, seen: bool, reason: String) -> Cut {
        Cut::Failed {
            untried: !seen && !screen.lost() && self.capture_failed(&reason),
            reason,
        }
    }

    fn take_wishes(&mut self, screen: &mut M::Screen) {
        let new = {
            let mut shared = self.control.lock();
            shared.stats.fps = shared.wishes.fps;
            shared.stats.target_bitrate = shared.wishes.bitrate;
            let key = shared.wishes.key.take();
            Wishes {
                key,
                ..shared.wishes
            }
        };
        if new.show_cursor != self.wishes.show_cursor {
            screen.set_cursor(new.show_cursor);
        }
        if new.fps != self.wishes.fps {
            self.pace.set_fps(new.fps);
        }
        if let Some(asked) = new.key {
            self.keys.ask(asked);
        }
        self.wishes = new;
    }

    /// The encoder did not open or stopped working. None: go on with the next one.
    fn encoder_failed(&mut self, screen: &M::Screen, worked: bool, reason: String) -> Option<Cut> {
        if screen.lost() {
            return Some(Cut::Changed);
        }
        // `blame` stays if the encoder does, because its error can come before the loss shows.
        let kind = self.encoders.kind();
        let left = self.encoders.failed(worked);
        if !left || self.encoders.kind() != kind {
            self.remember(kind, &reason);
            self.blame = Blame::None;
        }
        if !left {
            return Some(self.no_encoder_left(&reason));
        }
        self.failure(reason, !worked).err().map(Cut::GiveUp)
    }

    /// The device is gone, and everything on it. Goes on with the next encoder if this one is the
    /// likely reason.
    fn device_lost(&mut self) -> Cut {
        let (kind, now) = (self.encoders.kind(), self.machine.now());
        let failed = {
            let mut known = lock(&self.known);
            known.device_lost(now);
            known.blame(&self.card, kind, self.blame, now)
        };
        if failed && !self.encoders.failed(false) {
            return self.no_encoder_left(DEVICE_LOST);
        }
        Cut::Failed {
            reason: DEVICE_LOST.into(),
            untried: failed,
        }
    }

    fn no_encoder_left(&self, reason: &str) -> Cut {
        let codec = match self.encoders.plays(VideoCodec::H264) {
            true => VideoCodec::H264,
            false => VideoCodec::H265,
        };
        Cut::GiveUp(no_encoder_left(codec, reason))
    }

    /// The stream is done with this encoder.
    fn remember(&self, kind: EncoderKind, reason: &str) {
        let now = self.machine.now();
        lock(&self.known).failed(&self.card, kind, reason, now);
    }

    fn open_encoder(
        &self,
        screen: &M::Screen,
        fps: u32,
    ) -> Result<Encoding<<M::Screen as Screen>::Coder>, String> {
        let (width, height) = screen.size();
        let kind = self.encoders.kind();
        let EncoderKind { codec, software } = kind;
        let setup = Setup {
            codec,
            software,
            width,
            height,
            fps,
            bitrate: self.wishes.bitrate,
        };
        let opened = Instant::now();
        let work = Arc::new(Mutex::new(Work {
            inside: InFlight::new(opened),
            works: false,
            problem: None,
        }));
        let on_frame = {
            let (work, control, sink) = (work.clone(), self.control.clone(), self.sink.clone());
            move |frame| deliver(frame, &work, &control, &*sink)
        };
        let since = self.machine.now();
        lock(&self.known).opening(&self.card, kind, since);
        let coder = screen.open_coder(setup, Box::new(on_frame));
        lock(&self.known).opened(&self.card, kind, since, self.machine.now());
        let coder = coder?;
        let now = Instant::now();
        lock(&work).inside = InFlight::new(now);
        {
            let stats = &mut self.control.lock().stats;
            stats.backend = coder.name().into();
            stats.hardware = !setup.software;
            stats.codec = Some(setup.codec);
            (stats.width, stats.height) = (width, height);
        }
        Ok(Encoding {
            coder,
            work,
            control: self.control.clone(),
            fps,
            bitrate: setup.bitrate,
            opened: self.machine.now(),
            waited: Duration::ZERO,
            watched: now,
            fresh: true,
            noted: false,
        })
    }
}

/// The device of a screen that is being closed. Closing it can end the driver, so it counts as lost
/// until that is ruled out.
pub(crate) struct Closing<D> {
    known: Arc<Mutex<Known>>,
    device: D,
    since: Instant,
}

impl<D: Device> Closing<D> {
    pub fn begin(known: &Arc<Mutex<Known>>, device: D) -> Self {
        let since = device.now();
        lock(known).closing(since);
        Self {
            known: known.clone(),
            device,
            since,
        }
    }

    /// Call when the device was lost and that is counted already, or when it is well.
    fn forget(&self) {
        lock(&self.known).closed(self.since, None);
    }

    /// Call when everything is closed. `left`: something took too long and was left behind. True if
    /// the device is lost by now. If not, a thread goes on looking at it, because nobody else may
    /// have the device any more: for `HANG_TIME` if something was left behind, which counts as lost
    /// so long, otherwise for `LATE_TIME`. A viewer that comes back does not wait for that.
    pub fn end(self, left: bool, suspect: Option<Suspect>) -> bool {
        if !left {
            self.device.release();
        }
        if self.device.lost() {
            self.count_loss(suspect.filter(|s| s.at_once));
            return true;
        }
        if !left {
            lock(&self.known).closed(self.since, None);
        }
        let until = self.device.now() + if left { HANG_TIME } else { LATE_TIME };
        // If there can be no thread, what was left behind counts as lost for a minute.
        let _ = std::thread::Builder::new()
            .name("after-closing".into())
            .spawn(move || {
                let mut well = self.since;
                loop {
                    let now = self.device.now();
                    match (self.device.lost(), left) {
                        (true, true) => return self.count_loss(suspect),
                        (true, false) => {
                            return lock(&self.known).lost_late(suspect, well, now);
                        }
                        (false, true) if now >= until => return self.forget(),
                        (false, false) if now >= until => return,
                        (false, _) => well = now,
                    }
                    std::thread::sleep(LOOK_BEHIND);
                }
            });
        false
    }

    fn count_loss(&self, suspect: Option<Suspect>) {
        let now = self.device.now();
        let mut known = lock(&self.known);
        known.closed(self.since, Some(now));
        if let Some(s) = suspect {
            known.blame(&s.card, s.kind, s.blame, now);
        }
    }
}

/// An open encoder and what is known about it.
struct Encoding<C> {
    coder: C,
    work: Arc<Mutex<Work>>,
    control: Arc<Control>,
    fps: u32,
    bitrate: u32,
    /// By the clock for `Known`.
    opened: Instant,
    /// How long it could have given a picture: there was one to encode, and the viewer had room.
    waited: Duration,
    /// When `waited` was last looked after.
    watched: Instant,
    /// No picture was submitted yet. The first one has to become a keyframe.
    fresh: bool,
    /// That it works is in `Film::known`.
    noted: bool,
}

/// Shared with the encoder's thread.
struct Work {
    inside: InFlight,
    /// A picture came out that the viewer can play.
    works: bool,
    /// Something wrong with what came out. Nothing goes to the viewer from then on.
    problem: Option<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<C: Coder> Encoding<C> {
    fn works(&self) -> bool {
        lock(&self.work).works
    }

    /// Call each time around. `could`: it is up to the encoder that there is no picture.
    fn watch(&mut self, now: Instant, could: bool) {
        if could {
            self.waited += now.saturating_duration_since(self.watched);
        }
        self.watched = now;
    }

    /// Why this encoder has to be replaced.
    fn problem(&self, now: Instant) -> Option<String> {
        if let Some(error) = self.coder.error() {
            return Some(error);
        }
        let credits = self.coder.credits();
        let mut work = lock(&self.work);
        if work.problem.is_some() {
            return work.problem.clone();
        }
        // By the clock alone: on a screen that stands still it gets few pictures.
        if !work.works && self.waited >= STALL_TIME {
            return Some("the encoder gave no picture".into());
        }
        let stalled = work.inside.stalled(credits, now);
        stalled.then(|| "the encoder stopped giving pictures".into())
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        if bitrate != self.bitrate {
            self.bitrate = bitrate;
            self.coder.set_bitrate(bitrate);
        }
    }

    fn room(&self, backlog: usize, now: Instant) -> bool {
        let credits = self.coder.credits();
        lock(&self.work).inside.room(credits, backlog, now)
    }

    fn submit<S: Screen<Coder = C>>(
        &mut self,
        screen: &mut S,
        captured_at: Instant,
        now: Instant,
        key: bool,
    ) -> Result<(), String> {
        // Before the call, because the encoder can be faster than the return from it.
        lock(&self.work).inside.submitted(captured_at, now);
        screen.submit(&self.coder, captured_at, key)?;
        self.fresh = false;
        Ok(())
    }
}

impl<C> Drop for Encoding<C> {
    fn drop(&mut self) {
        let stats = &mut self.control.lock().stats;
        stats.backend.clear();
        stats.at_once = 0;
        stats.hardware = false;
        stats.codec = None;
    }
}

/// Passes a frame to the viewer. Runs on the encoder's thread.
fn deliver(frame: EncodedFrame, work: &Mutex<Work>, control: &Control, sink: &dyn FrameSink) {
    let (took, at_once) = {
        let mut work = lock(work);
        let took = work.inside.came_out(frame.captured_at, frame.encoded_at);
        if work.problem.is_some() || control.stopped() {
            return;
        }
        let sets = frame.key && has_parameter_sets(frame.codec, &frame.data);
        if let Some(problem) = unplayable(!work.works, frame.key, sets) {
            work.problem = Some(problem.into());
            return;
        }
        work.works = true;
        (took, work.inside.limit())
    };
    {
        let stats = &mut control.lock().stats;
        stats.frames_encoded += 1;
        stats.at_once = at_once;
        stats.encode_seconds += took.unwrap_or_default().as_secs_f64();
    }
    sink.frame(frame);
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
