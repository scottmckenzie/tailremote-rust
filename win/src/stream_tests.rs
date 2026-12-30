// A made-up PC whose screen and encoders fail in every way the real ones can.

use super::*;
use crate::patience::PATIENCE;
use crate::policy::Method::{Dxgi, Wgc};
use crate::testing::{in_two_tries, is_wine, second_try};
use protocol::media::VideoCodec::{H264, H265};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex, Weak};

const SETS_AND_KEY: [u8; 18] = [
    0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1, 1, 1,
];
const SETS_AND_KEY_H265: [u8; 20] = [
    0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1,
];
const KEY_ALONE: [u8; 5] = [0, 0, 1, 0x65, 1];
const NO_KEY: [u8; 5] = [0, 0, 1, 0x41, 1];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoder {
    Works,
    /// The same, but it works on several pictures at the same time.
    Overlaps,
    WontOpen,
    /// Takes pictures and gives nothing.
    Silent,
    /// Never asks for a picture.
    AsksForNothing,
    KeyWithoutSets,
    /// Gives a picture only when it gets the next one.
    HoldsOneBack,
    /// Reports an error after its first picture.
    Breaks,
    /// Its first picture ends the graphics driver.
    KillsDevice,
    /// Gives three pictures, and the last of them ends the graphics driver.
    KillsDeviceLater,
    /// Opens, and that ends the graphics driver.
    KillsDeviceOpening,
    /// The same, and then it does not open.
    KillsDeviceWontOpen,
    /// Opening it does not return.
    HangsOpening,
}

/// H.265 in hardware, H.264 in hardware and H.264 in software.
type Encoders = [Encoder; 3];

fn software_works_and_hardware(does: Encoder) -> Encoders {
    [does, does, Encoder::Works]
}

/// What else can end the graphics driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Killer {
    /// Opening the capture, which fails then.
    Opening,
    /// The same, but nobody says so.
    Opened,
    Converting,
    /// Closing an encoder.
    Closing,
    /// The same, but it takes until the test sets `over`.
    ClosingSlowly,
    /// The encoder does not close and is left behind, and that ends the driver after `LATE`.
    EncoderLeftBehind,
    /// Closing the capture.
    ClosingCapture,
    CaptureLeftBehind,
    /// Everything closes well, and the driver stops working `HANGS_FOR` later.
    AfterClosing,
    /// The capture does not open, and what is left behind of it ends the driver.
    OpeningLeftBehind,
}

/// More than it takes to open the screen again.
const LATE: Duration = Duration::from_millis(50);
/// So long Windows waits for a graphics card that hangs, by the clock for `Known`.
const HANGS_FOR: Duration = Duration::from_secs(2);

/// How the PC behaves. Tests change it while the stream runs.
struct Pc {
    wont_open: Vec<Method>,
    /// These open but give no picture.
    blank: Vec<Method>,
    /// These open, but asking for a picture is an error.
    fails: Vec<Method>,
    /// So many times WGC wants to be opened again.
    recreates: u32,
    /// The display may have been asleep when the stream started.
    asleep: bool,
    /// How far the clock for `Known` has jumped.
    later: Duration,
    /// Displays and graphics cards.
    parts: &'static str,
    refresh_rate: u32,
    /// How old a picture is when it arrives.
    age: Duration,
    /// Time between two pictures. None: the screen shows its first picture for ever.
    moving: Option<Duration>,
    encoder: Encoders,
    /// How long it takes to open each of them.
    open_time: [Duration; 3],
    /// How long it takes to close one that never gave a picture.
    close_time: Duration,
    encode_time: Duration,
    /// The display is not there. A capture that is open just gives no more pictures.
    unplugged: bool,
    killer: Option<Killer>,
    /// `next` does not return while this is set.
    hangs: bool,
    /// The test is over, and the encoders that hang return.
    over: bool,
    panics: bool,

    /// The graphics devices that are not lost.
    devices: Vec<Weak<Card>>,
    /// Those that are, and perhaps nobody has noticed.
    gone: Vec<Weak<Card>>,
    /// When the driver will stop working because of this device, by the clock for `Known`.
    dying: Vec<(Instant, Arc<Card>)>,
    /// When one was lost, by the clock for `Known`.
    losses: Vec<Instant>,
    /// What was left behind so far, and how much of that will still end the driver.
    left_behind: usize,
    pending: usize,
    /// When that ends the driver, for each that has not done so yet.
    due: Vec<Instant>,

    // What the stream did.
    closed: u32,
    opened: Vec<Method>,
    encoders: Vec<Setup>,
    /// How many pictures were in the encoder after each `submit`.
    inside: Vec<u32>,
    /// How long each new picture waited before it went to the encoder.
    waits: Vec<Duration>,
    /// The last calls of `set_bitrate` and `set_cursor`.
    bitrate: u32,
    cursor: bool,
}

impl Pc {
    fn now(&self) -> Instant {
        Instant::now() + self.later
    }

    /// The graphics driver stops working. Every device is lost and stays so.
    fn crash(&mut self) {
        self.crash_at(self.now());
    }

    fn crash_at(&mut self, at: Instant) {
        let hit: Vec<_> = self.devices.drain(..).filter_map(|d| d.upgrade()).collect();
        let mut used = 0;
        for card in &hit {
            card.lost.store(true, Ordering::SeqCst);
            used += usize::from(!card.closed.load(Ordering::SeqCst));
            self.gone.push(Arc::downgrade(card));
        }
        // A closed one that is hit as well does not make it a second crash.
        let losses = used.max(usize::from(!hit.is_empty()));
        self.losses.extend(std::iter::repeat_n(at, losses));
    }

    /// What was left behind ends the driver when its time has come. On a slow machine its thread can
    /// come much later. Without this the stream would have made more devices by then than it does
    /// when it can know of the first crash.
    fn crash_if_due(&mut self) {
        let now = Instant::now();
        for _ in self.due.extract_if(.., |at| *at <= now).collect::<Vec<_>>() {
            self.crash();
        }
    }

    /// What was to happen until now happens.
    fn pass(&mut self) {
        self.crash_if_due();
        let now = self.now();
        for (at, card) in self
            .dying
            .extract_if(.., |(at, _)| *at <= now)
            .collect::<Vec<_>>()
        {
            if !card.lost.load(Ordering::SeqCst) {
                self.crash_at(at);
            }
        }
    }

    /// Nobody has a device but those who wait whether something still happens to it.
    fn is_quiet(&mut self) -> bool {
        self.pass();
        self.gone.retain(|card| card.strong_count() > 0);
        let closed = |card: Arc<Card>| card.closed.load(Ordering::SeqCst);
        let mut left = self.devices.iter().filter_map(Weak::upgrade);
        self.pending == 0 && self.gone.is_empty() && left.all(closed)
    }

    /// Windows stops the whole PC when this is more than five.
    fn most_lost_in_a_minute(&self) -> usize {
        let minute = Duration::from_secs(60);
        let from = |first: &Instant| {
            let after = self.losses.iter().filter(|at| *at >= first);
            after.take_while(|at| **at - *first < minute).count()
        };
        self.losses.iter().map(from).max().unwrap_or(0)
    }
}

/// Something that uses this device is left behind, and that ends the driver a little later.
fn leave_behind(pc: &Arc<Mutex<Pc>>, device: &FakeDevice) {
    device.card.unclosed.store(true, Ordering::SeqCst);
    {
        let mut pc = lock(pc);
        pc.left_behind += 1;
        pc.pending += 1;
        pc.due.push(Instant::now() + LATE);
    }
    let (pc, device) = (pc.clone(), device.clone());
    std::thread::spawn(move || {
        std::thread::sleep(LATE);
        let mut pc = lock(&pc);
        pc.crash_if_due();
        pc.pending -= 1;
        // Until now it has the device.
        drop(device);
    });
}

struct FakeMachine(Arc<Mutex<Pc>>);

#[derive(Default)]
struct Card {
    lost: AtomicBool,
    /// Nothing uses it any more.
    closed: AtomicBool,
    /// Something that uses it was left behind.
    unclosed: AtomicBool,
}

#[derive(Clone)]
struct FakeDevice {
    pc: Arc<Mutex<Pc>>,
    card: Arc<Card>,
}

impl Device for FakeDevice {
    fn lost(&self) -> bool {
        lock(&self.pc).pass();
        self.card.lost.load(Ordering::SeqCst)
    }

    fn release(&self) {
        // What is not closed may hold the driver's lock.
        assert!(!self.card.unclosed.load(Ordering::SeqCst));
        let mut pc = lock(&self.pc);
        self.card.closed.store(true, Ordering::SeqCst);
        if pc.killer == Some(Killer::AfterClosing) {
            let at = pc.now() + HANGS_FOR;
            pc.dying.push((at, self.card.clone()));
        }
    }

    fn now(&self) -> Instant {
        lock(&self.pc).now()
    }
}

struct FakeScreen {
    pc: Arc<Mutex<Pc>>,
    method: Method,
    given: u32,
    next: Instant,
    /// When the newest picture came, until it goes to the encoder.
    came: Option<Instant>,
    device: FakeDevice,
}

struct FakeCoder {
    pc: Arc<Mutex<Pc>>,
    device: FakeDevice,
    kind: Encoder,
    inside: Arc<AtomicU32>,
    broken: Arc<AtomicBool>,
    /// When each was captured and submitted, and whether it is to be a keyframe.
    pictures: mpsc::Sender<(Instant, Instant, bool)>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Machine for FakeMachine {
    type Screen = FakeScreen;

    fn hardware(&mut self) -> Hardware {
        Hardware {
            card: "one card".into(),
            all: lock(&self.0).parts.into(),
        }
    }

    fn awake(&self) -> bool {
        !lock(&self.0).asleep
    }

    fn now(&self) -> Instant {
        lock(&self.0).now()
    }

    fn left_behind(&self) -> usize {
        lock(&self.0).left_behind
    }

    fn open(
        &mut self,
        method: Method,
        show_cursor: bool,
    ) -> Result<FakeScreen, OpenError<FakeDevice>> {
        let mut pc = lock(&self.0);
        pc.opened.push(method);
        let error = |reason: &str, capture, device| {
            Err(OpenError {
                reason: reason.into(),
                capture,
                device,
            })
        };
        if pc.unplugged {
            return error("DISPLAY1 is gone", false, None);
        }
        pc.crash_if_due();
        let card = Arc::new(Card::default());
        pc.devices.push(Arc::downgrade(&card));
        let device = FakeDevice {
            pc: self.0.clone(),
            card,
        };
        if let Some(Killer::Opening | Killer::Opened) = pc.killer {
            pc.crash();
        }
        if pc.killer == Some(Killer::Opening) {
            return error("the device was removed", true, Some(device));
        }
        if pc.killer == Some(Killer::OpeningLeftBehind) {
            drop(pc);
            leave_behind(&self.0, &device);
            return error("this way of capturing is broken", true, Some(device));
        }
        if pc.wont_open.contains(&method) {
            return error("this way of capturing is broken", true, Some(device));
        }
        pc.cursor = show_cursor;
        Ok(FakeScreen {
            pc: self.0.clone(),
            method,
            given: 0,
            next: Instant::now(),
            came: None,
            device,
        })
    }
}

impl Drop for FakeScreen {
    fn drop(&mut self) {
        let killer = lock(&self.pc).killer;
        match killer {
            Some(Killer::ClosingCapture) => lock(&self.pc).crash(),
            Some(Killer::CaptureLeftBehind) => leave_behind(&self.pc, &self.device),
            _ => {}
        }
    }
}

impl Screen for FakeScreen {
    type Coder = FakeCoder;
    type Device = FakeDevice;

    fn size(&self) -> (u32, u32) {
        (1280, 720)
    }

    fn refresh_rate(&self) -> u32 {
        lock(&self.pc).refresh_rate
    }

    fn graphics_priority(&self) -> String {
        "as the test says".into()
    }

    fn next(&mut self, wait: Duration) -> Result<Seen, String> {
        while lock(&self.pc).hangs {
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.lost() {
            return Ok(Seen::Recreate);
        }
        let (moving, blank, age) = {
            let mut pc = lock(&self.pc);
            assert!(!pc.panics, "this is part of the test");
            if pc.fails.contains(&self.method) {
                return Err("the capture broke".into());
            }
            if pc.recreates > 0 && self.method == Wgc {
                pc.recreates -= 1;
                return Ok(Seen::Recreate);
            }
            let blank = pc.unplugged || pc.blank.contains(&self.method);
            (pc.moving, blank, pc.age)
        };
        let still = self.given > 0 && moving.is_none();
        let left = self.next.saturating_duration_since(Instant::now());
        if blank || still || left > wait {
            std::thread::sleep(wait);
            return Ok(Seen::Nothing);
        }
        std::thread::sleep(left);
        self.given += 1;
        let now = Instant::now();
        // By the clock, as a display does it, but nothing is made up for after a pause.
        self.next = (self.next + moving.unwrap_or_default()).max(now);
        self.came = Some(now);
        Ok(Seen::Picture(now - age))
    }

    fn set_cursor(&mut self, show: bool) {
        lock(&self.pc).cursor = show;
    }

    fn moved(&self) -> bool {
        lock(&self.pc).unplugged
    }

    fn device(&self) -> FakeDevice {
        self.device.clone()
    }

    fn open_coder(
        &self,
        setup: Setup,
        on_frame: Box<dyn Fn(EncodedFrame) + Send>,
    ) -> Result<FakeCoder, String> {
        let (kind, open_time, encode_time) = {
            let mut pc = lock(&self.pc);
            pc.encoders.push(setup);
            pc.bitrate = setup.bitrate;
            let which = match (setup.codec, setup.software) {
                (H265, false) => 0,
                (H264, false) => 1,
                (H264, true) => 2,
                (H265, true) => panic!("there is none on Windows"),
            };
            (pc.encoder[which], pc.open_time[which], pc.encode_time)
        };
        std::thread::sleep(open_time);
        if self.lost() {
            return Err("the device was removed".into());
        }
        while kind == Encoder::HangsOpening && !lock(&self.pc).over {
            std::thread::sleep(Duration::from_millis(50));
        }
        if matches!(kind, Encoder::WontOpen | Encoder::HangsOpening) {
            return Err("there is no such encoder".into());
        }
        if let Encoder::KillsDeviceOpening | Encoder::KillsDeviceWontOpen = kind {
            lock(&self.pc).crash();
        }
        if kind == Encoder::KillsDeviceWontOpen {
            return Err("the device was removed".into());
        }
        let (pictures, waiting) = mpsc::channel::<(Instant, Instant, bool)>();
        let inside = Arc::new(AtomicU32::new(0));
        let broken = Arc::new(AtomicBool::new(false));
        let (taken, breaks, pc) = (inside.clone(), broken.clone(), self.pc.clone());
        std::thread::spawn(move || {
            let mut held = None;
            let mut given = 0;
            for (captured_at, submitted, key) in waiting {
                std::thread::sleep(match kind {
                    Encoder::Overlaps => encode_time.saturating_sub(submitted.elapsed()),
                    _ => encode_time,
                });
                let picture = (captured_at, key);
                let (captured_at, key) = match kind {
                    Encoder::Silent => continue,
                    Encoder::HoldsOneBack => match held.replace(picture) {
                        Some(older) => older,
                        None => continue,
                    },
                    _ => picture,
                };
                let data: &[u8] = match (key, kind) {
                    (true, Encoder::KeyWithoutSets) => &KEY_ALONE,
                    (true, _) if setup.codec == H265 => &SETS_AND_KEY_H265,
                    (true, _) => &SETS_AND_KEY,
                    (false, _) => &NO_KEY,
                };
                taken.fetch_sub(1, Ordering::SeqCst);
                on_frame(EncodedFrame {
                    codec: setup.codec,
                    data: data.to_vec(),
                    key,
                    captured_at,
                    encoded_at: Instant::now(),
                });
                given += 1;
                if kind == Encoder::Breaks {
                    breaks.store(true, Ordering::SeqCst);
                }
                if kind == Encoder::KillsDeviceLater && given == 3 {
                    lock(&pc).crash();
                    break;
                }
            }
        });
        Ok(FakeCoder {
            pc: self.pc.clone(),
            device: self.device.clone(),
            kind,
            inside,
            broken,
            pictures,
        })
    }

    fn prepare(&mut self) -> Result<(), String> {
        assert!(self.given > 0, "no picture yet");
        let mut pc = lock(&self.pc);
        if pc.killer == Some(Killer::Converting) {
            pc.crash();
            return Err("the device was removed".into());
        }
        Ok(())
    }

    fn submit(&mut self, coder: &FakeCoder, captured_at: Instant, key: bool) -> Result<(), String> {
        if coder.kind == Encoder::KillsDevice {
            lock(&self.pc).crash();
        }
        if self.lost() {
            return Err("the device was removed".into());
        }
        let before = coder.inside.fetch_add(1, Ordering::SeqCst);
        {
            let mut pc = lock(&self.pc);
            pc.inside.push(before + 1);
            pc.waits.extend(self.came.take().map(|came| came.elapsed()));
        }
        coder
            .pictures
            .send((captured_at, Instant::now(), key))
            .map_err(|_| "the encoder is gone".into())
    }
}

impl Drop for FakeCoder {
    fn drop(&mut self) {
        let (killer, time) = {
            let mut pc = lock(&self.pc);
            pc.closed += 1;
            (pc.killer, pc.close_time)
        };
        if self.kind == Encoder::Silent {
            std::thread::sleep(time);
        }
        while killer == Some(Killer::ClosingSlowly) && !lock(&self.pc).over {
            std::thread::sleep(Duration::from_millis(5));
        }
        match killer {
            // What is lost already gives the graphics card nothing more to do.
            Some(Killer::Closing | Killer::ClosingSlowly) if !self.device.lost() => {
                lock(&self.pc).crash();
            }
            Some(Killer::EncoderLeftBehind) => leave_behind(&self.pc, &self.device),
            _ => {}
        }
    }
}

impl Coder for FakeCoder {
    fn credits(&self) -> u32 {
        if self.kind == Encoder::AsksForNothing {
            return 0;
        }
        8u32.saturating_sub(self.inside.load(Ordering::SeqCst))
    }

    fn error(&self) -> Option<String> {
        self.broken
            .load(Ordering::SeqCst)
            .then(|| "the encoder broke".into())
    }

    fn set_bitrate(&self, bps: u32) {
        lock(&self.pc).bitrate = bps;
    }

    fn name(&self) -> &str {
        "made up"
    }
}

/// The viewer's side.
#[derive(Default)]
struct Viewer {
    got: Mutex<Got>,
    changed: Condvar,
    backlog: AtomicUsize,
    /// How many of the holds from `hold` exist.
    holds: Arc<AtomicUsize>,
}

#[derive(Default)]
struct Got {
    /// Codec, keyframe, capture time, arrival.
    frames: Vec<(VideoCodec, bool, Instant, Instant)>,
    failed: Vec<String>,
}

impl FrameSink for Viewer {
    fn frame(&self, f: EncodedFrame) {
        let sets = protocol::media::has_parameter_sets(f.codec, &f.data);
        let mut got = lock(&self.got);
        // Not an assertion: a panic here would end the made-up encoder's thread and no test.
        if f.key && !sets {
            got.failed
                .push("got a keyframe without parameter sets".into());
        }
        got.frames
            .push((f.codec, f.key, f.captured_at, Instant::now()));
        self.changed.notify_all();
    }

    fn backlog(&self) -> usize {
        self.backlog.load(Ordering::SeqCst)
    }

    fn failed(&self, reason: String) {
        lock(&self.got).failed.push(reason);
        self.changed.notify_all();
    }
}

impl Viewer {
    fn wait(&self, what: &str, done: impl Fn(&Got) -> bool) {
        let got = lock(&self.got);
        let (got, end) = self
            .changed
            .wait_timeout_while(got, PATIENCE, |got| !done(got))
            .unwrap();
        assert!(!end.timed_out(), "{what}: never, failed: {:?}", got.failed);
    }

    fn frames(&self) -> usize {
        lock(&self.got).frames.len()
    }

    fn keys(&self) -> usize {
        lock(&self.got).frames.iter().filter(|f| f.1).count()
    }

    fn wait_for_frames(&self, more: usize) {
        let want = self.frames() + more;
        self.wait("frames", |got| got.frames.len() >= want);
    }

    fn wait_for_keyframes(&self, number: usize) {
        self.wait("keyframe", |got| {
            got.frames.iter().filter(|f| f.1).count() >= number
        });
    }

    fn wait_for_failure(&self) -> String {
        self.wait("failure", |got| !got.failed.is_empty());
        lock(&self.got).failed[0].clone()
    }
}

struct Hold(Arc<AtomicUsize>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Test {
    pc: Arc<Mutex<Pc>>,
    viewer: Arc<Viewer>,
    capture: CaptureChoice,
    codec: VideoCodec,
    fallback: Option<VideoCodec>,
    fps: u32,
    known: Arc<Mutex<Known>>,
}

/// Nobody goes on waiting for the made-up driver: what hangs returns, and the threads that look
/// after closed devices see that their time has passed.
impl Drop for Test {
    fn drop(&mut self) {
        let mut pc = lock(&self.pc);
        pc.over = true;
        pc.later += HANG_TIME;
    }
}

impl Test {
    /// A PC where everything works and the screen moves.
    fn new() -> Self {
        Self {
            pc: Arc::new(Mutex::new(Pc {
                wont_open: Vec::new(),
                blank: Vec::new(),
                fails: Vec::new(),
                recreates: 0,
                asleep: false,
                later: Duration::ZERO,
                parts: "one display",
                refresh_rate: 200,
                age: Duration::ZERO,
                moving: Some(Duration::from_millis(10)),
                encoder: [Encoder::Works; 3],
                open_time: [Duration::ZERO; 3],
                close_time: Duration::ZERO,
                encode_time: Duration::ZERO,
                unplugged: false,
                killer: None,
                hangs: false,
                over: false,
                panics: false,
                devices: Vec::new(),
                gone: Vec::new(),
                dying: Vec::new(),
                losses: Vec::new(),
                left_behind: 0,
                pending: 0,
                due: Vec::new(),
                closed: 0,
                opened: Vec::new(),
                encoders: Vec::new(),
                inside: Vec::new(),
                waits: Vec::new(),
                bitrate: 0,
                cursor: false,
            })),
            viewer: Arc::default(),
            capture: CaptureChoice::Auto,
            codec: H264,
            fallback: None,
            fps: 100,
            known: Arc::default(),
        }
    }

    fn pc(&self) -> std::sync::MutexGuard<'_, Pc> {
        lock(&self.pc)
    }

    fn start(&self) -> Box<dyn VideoStream> {
        let settings = StreamSettings {
            display_id: "DISPLAY1".into(),
            codec: self.codec,
            fallback: self.fallback,
            fps: self.fps,
            start_bitrate: 5_000_000,
            show_cursor: true,
        };
        let holds = self.viewer.holds.clone();
        let hold = move || {
            holds.fetch_add(1, Ordering::SeqCst);
            Hold(holds)
        };
        let pc = self.pc.clone();
        start(
            settings,
            self.capture,
            self.known.clone(),
            self.viewer.clone(),
            hold,
            move || FakeMachine(pc),
        )
        .unwrap()
    }

    /// The encoders opened so far, as codec and software.
    fn encoders(&self) -> Vec<(VideoCodec, bool)> {
        let encoders = &self.pc().encoders;
        encoders.iter().map(|e| (e.codec, e.software)).collect()
    }
}

/// Waits until what was left behind has done its harm and the streams have noted that.
fn settle(t: &Test) {
    wait_until("nobody closes a device any more", || {
        t.pc().is_quiet() && !lock(&t.known).is_closing()
    });
}

/// Waits until `done` is true, for what no callback tells.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "{what}: never");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_stream_starts_with_a_keyframe_and_stops_when_dropped() {
    let t = Test::new();
    let stream = t.start();
    t.viewer.wait_for_frames(20);
    assert_eq!(t.viewer.keys(), 1);
    assert!(lock(&t.viewer.got).frames[0].1, "the first is the keyframe");
    assert_eq!(t.viewer.holds.load(Ordering::SeqCst), 1);
    let s = stream.stats();
    assert_eq!((s.backend.as_str(), s.capture.as_str()), ("made up", "wgc"));
    assert_eq!((s.hardware, s.codec), (true, Some(H264)));
    assert_eq!((s.width, s.height), (1280, 720));
    assert_eq!((s.fps, s.target_bitrate), (100, 5_000_000));
    assert!(s.at_once >= 1 && s.error.is_empty(), "{}", s.error);
    assert_eq!(s.graphics_priority, "as the test says");
    assert!(s.frames_encoded >= 20 && s.encode_seconds >= 0.0);
    // None on a machine that has the time.
    assert!(s.frames_dropped < s.frames_encoded);

    drop(stream);
    assert_eq!(t.viewer.holds.load(Ordering::SeqCst), 0);
    let frames = t.viewer.frames();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(t.viewer.frames(), frames, "a frame after the end");
    assert!(lock(&t.viewer.got).failed.is_empty());
    let pc = t.pc();
    assert_eq!((pc.opened.len(), pc.encoders.len()), (1, 1));
}

#[test]
fn a_flood_of_requests_gives_one_keyframe() {
    let t = Test::new();
    let stream = t.start();
    t.viewer.wait_for_frames(1);
    // Later than what the first keyframe answers.
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(t.viewer.keys(), 1);
    for _ in 0..200 {
        stream.request_keyframe();
    }
    t.viewer.wait_for_keyframes(2);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(t.viewer.keys(), 2);
}

#[test]
fn a_still_screen_is_sent_again_and_gives_a_keyframe_when_asked() {
    let t = Test::new();
    t.pc().moving = None;
    let stream = t.start();
    t.viewer.wait_for_frames(8);
    {
        let got = lock(&t.viewer.got);
        assert!(got.frames.windows(2).all(|f| f[0].2 < f[1].2), "times rise");
        let gap = got.frames[7].3 - got.frames[6].3;
        assert!(gap >= Duration::from_millis(140), "ever more rarely");
    }
    assert_eq!(t.viewer.keys(), 1);
    stream.request_keyframe();
    t.viewer.wait_for_keyframes(2);
    assert_eq!(t.pc().opened, [Wgc]);
}

#[test]
fn auto_moves_to_duplication() {
    type Break = fn(&mut Pc);
    let ways: [(&str, Break, &[Method]); 4] = [
        ("does not open", |pc| pc.wont_open = vec![Wgc], &[Wgc, Dxgi]),
        ("shows nothing", |pc| pc.blank = vec![Wgc], &[Wgc, Dxgi]),
        ("opens and fails", |pc| pc.fails = vec![Wgc], &[Wgc, Dxgi]),
        // The first time can be a display that has just changed.
        (
            "wants to start again",
            |pc| pc.recreates = u32::MAX,
            &[Wgc, Wgc, Dxgi],
        ),
    ];
    for (what, break_it, opened) in ways {
        let t = Test::new();
        break_it(&mut t.pc());
        let stream = t.start();
        t.viewer.wait_for_frames(3);
        assert_eq!(t.pc().opened, opened, "{what}");
        let s = stream.stats();
        assert_eq!(s.capture, "dxgi");
        assert!(!s.error.is_empty(), "the reason is not lost");
        // The next viewer does not have to wait for it again.
        drop(stream);
        t.pc().opened.clear();
        let stream = t.start();
        t.viewer.wait_for_frames(3);
        assert_eq!(t.pc().opened, [Dxgi], "{what}");
        let known = stream.stats().error;
        assert!(known.contains(&s.error), "{what}: {known}");
        // With another display everything can be different.
        drop(stream);
        t.pc().opened.clear();
        t.pc().parts = "another display";
        let _stream = t.start();
        t.viewer.wait_for_frames(3);
        assert_eq!(t.pc().opened, opened, "{what}");
    }
}

#[test]
fn a_display_that_changes_now_and_then_is_no_reason_for_another_method() {
    let t = Test::new();
    t.pc().recreates = 1;
    let _stream = t.start();
    t.viewer.wait_for_frames(3);
    for screens in [4, 6, 8] {
        // The screen that is open, and the next one before its first picture.
        t.pc().recreates = 2;
        wait_until("two new screens", || t.pc().opened.len() >= screens);
        t.viewer.wait_for_frames(3);
    }
    assert_eq!(t.pc().opened, [Wgc; 8]);
}

#[test]
fn a_fixed_capture_method_stays_and_its_failure_is_told() {
    for shows_nothing in [false, true] {
        let mut t = Test::new();
        t.capture = CaptureChoice::Dxgi;
        if shows_nothing {
            t.pc().blank = vec![Dxgi];
        } else {
            t.pc().wont_open = vec![Dxgi];
        }
        let stream = t.start();
        let reason = t.viewer.wait_for_failure();
        let opened = t.pc().opened.clone();
        assert!(opened.iter().all(|method| *method == Dxgi));
        // The viewer waits four seconds for its first picture. There is no time to find out
        // twice that nothing comes.
        if shows_nothing {
            assert_eq!(reason, "dxgi gave no picture of the screen");
            assert_eq!(opened.len(), 1);
        } else {
            assert_eq!(reason, "this way of capturing is broken");
            assert!((2..15).contains(&opened.len()), "{}", opened.len());
        }
        drop(stream);
        assert_eq!(lock(&t.viewer.got).failed.len(), 1);
        assert_eq!(t.viewer.holds.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn a_picture_goes_to_the_encoder_when_it_comes() {
    // What GitHub's machines have: 64 Hz, and pictures that are old when they come.
    let mut t = Test::new();
    t.fps = 60;
    {
        let mut pc = t.pc();
        (pc.refresh_rate, pc.age) = (64, Duration::from_millis(8));
        pc.moving = Some(Duration::from_micros(15_625));
    }
    let stream = t.start();
    t.viewer.wait_for_frames(120);
    drop(stream);
    let mut waits = t.pc().waits.clone();
    waits.sort();
    let half = waits[waits.len() / 2];
    assert!(half < Duration::from_millis(2), "{half:?}");
}

#[test]
fn a_fast_display_does_not_give_more_than_the_viewer_wants() {
    let t = Test::new();
    t.pc().moving = Some(Duration::from_millis(5));
    let _stream = t.start();
    t.viewer.wait_for_frames(200);
    let got = lock(&t.viewer.got);
    let took = got.frames[190].2 - got.frames[10].2;
    assert!(took > Duration::from_millis(1700), "{took:?}");
}

/// A client as it is in the browser: it connects anew when no picture comes, and waits longer
/// each time. Returns on which connection there was one, and None when it gave up.
fn connections_until_a_picture(t: &Test) -> Option<usize> {
    for (i, seconds) in [4, 6, 8].into_iter().enumerate() {
        let stream = t.start();
        let got = lock(&t.viewer.got);
        let time = Duration::from_secs(seconds);
        let (got, _) = t
            .viewer
            .changed
            .wait_timeout_while(got, time, |got| got.frames.is_empty())
            .unwrap();
        let picture = !got.frames.is_empty();
        drop(got);
        drop(stream);
        if picture {
            return Some(i + 1);
        }
        // The stream has moved the mouse.
        t.pc().asleep = false;
    }
    None
}

/// Runs these on so many threads. Returns those that went wrong, and how.
///
/// Not all at once: Windows starts and ends threads one after the other. In Wine that takes about
/// 1 ms each time, and much longer on the slow machine of the Wine job. When 185 made-up PCs began
/// together there, with three or four threads each, some threads waited for more than a minute to
/// start or end, and tests that look at the clock failed.
fn side_by_side<R: Fn() -> Option<String> + Sync>(threads: usize, runs: &[R]) -> Vec<(&R, String)> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut bad = Vec::new();
        while let Some(run) = runs.get(next.fetch_add(1, Ordering::SeqCst)) {
            bad.extend(run().map(|how| (run, how)));
        }
        bad
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        let bad = workers.into_iter().map(|worker| worker.join().unwrap());
        bad.flatten().collect()
    })
}

/// The same for runs in which something has to happen in time. In Wine, see `second_try`, what goes
/// wrong runs again, one after the other when all the others have ended, and only what goes wrong
/// then too is returned. But if much goes wrong, all of that counts at once: a second try of each
/// would take longer than the whole program may, and then nobody would be told which they were.
fn run_in_time<R: Fn() -> Option<String> + Sync>(
    test: &str,
    threads: usize,
    runs: &[R],
) -> Vec<String> {
    const MOST: usize = 10;
    let bad = side_by_side(threads, runs);
    let again = is_wine() && bad.len() <= MOST;
    let result = bad.into_iter().map(|(run, how)| {
        if !again {
            return Some(how);
        }
        second_try(test, &how);
        run()
    });
    result.flatten().collect()
}

/// These have failed in an earlier stream, the first of them the longest ago.
fn remember(t: &Test, failed: &[(VideoCodec, bool)]) {
    let mut machine = FakeMachine(t.pc.clone());
    let hardware = machine.hardware();
    let mut known = lock(&t.known);
    known.check(&hardware, machine.now());
    for &(codec, software) in failed {
        let kind = EncoderKind { codec, software };
        known.failed(&hardware.card, kind, "it broke", machine.now());
    }
}

#[test]
fn a_picture_comes_within_three_connections_wherever_one_encoder_works() {
    const KINDS: [Encoder; 4] = [
        Encoder::Works,
        Encoder::WontOpen,
        Encoder::Silent,
        Encoder::HangsOpening,
    ];
    const ALL: [(VideoCodec, bool); 3] = [(H265, false), (H264, false), (H264, true)];
    let mut runs = Vec::new();
    for kinds in (0..64).map(|i| [KINDS[i / 16], KINDS[i / 4 % 4], KINDS[i % 4]]) {
        if !kinds.contains(&Encoder::Works) {
            continue;
        }
        for (failed, wgc_works) in [(0, true), (0, false), (2, true), (3, true), (3, false)] {
            runs.push(move || {
                let mut t = Test::new();
                (t.codec, t.fallback) = (H265, Some(H264));
                {
                    let mut pc = t.pc();
                    pc.encoder = kinds;
                    pc.open_time = [Duration::from_millis(200); 3];
                    // Only the first picture of a desktop that stands still.
                    pc.moving = None;
                    if !wgc_works {
                        (pc.blank, pc.asleep) = (vec![Wgc], true);
                    }
                }
                remember(&t, &ALL[..failed]);
                let needed = connections_until_a_picture(&t);
                needed.is_none().then(|| {
                    let tried = t.encoders();
                    format!("{kinds:?}, {failed} remembered, WGC works: {wgc_works}: {tried:?}")
                })
            });
        }
    }
    let count = runs.len();
    // Most of them only wait.
    let name = "a_picture_comes_within_three_connections_wherever_one_encoder_works";
    let bad = run_in_time(name, 32, &runs);
    assert!(
        bad.is_empty(),
        "{} of {count}:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

#[test]
fn hardware_that_opens_slowly_is_used_if_the_viewer_can_wait_for_it() {
    // The stream ends when nothing moves for this long at first.
    let in_time = CHECK * STUCK_AT_FIRST;
    let mut runs = Vec::new();
    for ms in [1100, 2600, 3300, 3600, 4500, 5500] {
        for codec in [H265, H264] {
            runs.push(move || {
                let mut t = Test::new();
                (t.codec, t.fallback) = (codec, (codec == H265).then_some(H264));
                let slow = Duration::from_millis(ms);
                t.pc().open_time = [slow, slow, Duration::from_millis(100)];
                let needed = connections_until_a_picture(&t);
                let tried = t.encoders();
                let hardware = needed == Some(1) && tried == [(codec, false)];
                let good = needed.is_some() && (hardware || slow > in_time);
                (!good).then(|| format!("{codec:?} in {ms} ms: {needed:?}, {tried:?}"))
            });
        }
    }
    let name = "hardware_that_opens_slowly_is_used_if_the_viewer_can_wait_for_it";
    let bad = run_in_time(name, 12, &runs);
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
}

#[test]
fn opening_slowly_is_not_the_same_as_giving_no_picture() {
    // The encoder is opened anew while there is a picture for it, which it gets at once. The
    // viewer leaves before anything can come out.
    let mut t = Test::new();
    t.fps = 20;
    let stream = t.start();
    t.viewer.wait_for_frames(3);
    t.pc().open_time[1] = Duration::from_millis(1300);
    t.pc().encoder[1] = Encoder::Silent;
    stream.set_fps(100);
    wait_until("the new encoder", || t.pc().encoders.len() == 2);
    let before = t.pc().inside.len();
    wait_until("a picture in it", || t.pc().inside.len() > before);
    std::thread::sleep(Duration::from_millis(60));
    drop(stream);
    let _stream = t.start();
    wait_until("the next stream", || t.encoders().len() == 3);
    assert_eq!(t.encoders()[2], (H264, false));
}

#[test]
fn a_stream_that_opens_the_screen_again_may_return_to_the_better_encoder() {
    let (hardware, software) = ((H264, false), (H264, true));
    // One that breaks after its first picture gets a second try.
    for (broken, tries) in [(Encoder::WontOpen, 1), (Encoder::Breaks, 2)] {
        let t = Test::new();
        t.pc().encoder = software_works_and_hardware(broken);
        let stream = t.start();
        let in_software = || {
            let stats = stream.stats();
            !stats.hardware && stats.backend == "made up"
        };
        wait_until("software", in_software);
        t.viewer.wait_for_frames(3);
        t.pc().encoder = [Encoder::Works; 3];
        // Returns the encoder that is opened for the new screen.
        let new_screen = || {
            let before = t.encoders().len();
            t.pc().crash();
            wait_until("a new encoder", || t.encoders().len() > before);
            t.viewer.wait_for_frames(3);
            assert_eq!(t.encoders().len(), before + 1);
            t.encoders()[before]
        };
        assert_eq!(t.encoders().len(), tries + 1);
        assert_eq!(new_screen(), software, "too soon after {broken:?}");
        t.pc().later = Duration::from_secs(300);
        t.viewer.wait_for_frames(10);
        assert_eq!(t.encoders().len(), tries + 2, "never in a running picture");
        assert_eq!(new_screen(), hardware);
        assert!(stream.stats().hardware);
    }
}

#[test]
fn before_a_stream_gives_up_it_tries_what_failed_earlier() {
    let mut t = Test::new();
    (t.codec, t.fallback) = (H265, Some(H264));
    t.pc().encoder = [Encoder::WontOpen; 3];
    let stream = t.start();
    let reason = t.viewer.wait_for_failure();
    assert!(reason.contains("No video encoder works"), "{reason}");
    drop(stream);
    t.pc().encoders.clear();
    lock(&t.viewer.got).failed.clear();
    // All of them are known to fail now, and still do. That H.265 comes last does not mean that
    // this viewer can play nothing else.
    remember(&t, &[(H265, false)]);
    let stream = t.start();
    let reason = t.viewer.wait_for_failure();
    assert!(reason.contains("No video encoder works"), "{reason}");
    assert_eq!(t.encoders(), [(H264, false), (H264, true), (H265, false)]);
    drop(stream);
    t.pc().encoder[0] = Encoder::Works;
    let stream = t.start();
    wait_until("video", || stream.stats().frames_encoded >= 1);
    assert_eq!(stream.stats().codec, Some(H265));
}

#[test]
fn encoders_that_worked_an_hour_ago_and_are_silent_now_cost_no_more() {
    let mut t = Test::new();
    for codec in [H264, H265] {
        t.codec = codec;
        let _stream = t.start();
        t.viewer.wait_for_frames(3);
    }
    t.fallback = Some(H264);
    t.pc().encoder = software_works_and_hardware(Encoder::Silent);
    t.pc().close_time = Duration::from_secs(2);
    lock(&t.viewer.got).frames.clear();
    let needed = connections_until_a_picture(&t);
    assert!(needed.is_some_and(|n| n <= 2), "{needed:?}");
}

#[test]
fn a_viewer_is_told_only_about_what_its_stream_passes_over() {
    let mut t = Test::new();
    t.pc().encoder[0] = Encoder::WontOpen;
    t.pc().wont_open = vec![Wgc];
    (t.codec, t.fallback) = (H265, Some(H264));
    let told = |t: &Test| {
        let stream = t.start();
        wait_until("video", || stream.stats().frames_encoded >= 1);
        stream.stats().error
    };
    assert_eq!(told(&t), "there is no such encoder");
    // Nobody is told of WGC who does not use it, and with H.264 there was no problem.
    t.capture = CaptureChoice::Dxgi;
    assert_eq!(told(&t), "there is no such encoder (in an earlier session)");
    (t.codec, t.fallback) = (H264, None);
    assert_eq!(told(&t), "");
    t.capture = CaptureChoice::Auto;
    let why = "this way of capturing is broken (in an earlier session)";
    assert_eq!(told(&t), why);
}

#[test]
fn a_blocked_network_is_not_the_encoders_fault() {
    let t = Test::new();
    let stream = t.start();
    t.viewer.wait_for_frames(3);
    t.viewer.backlog.store(5, Ordering::SeqCst);
    t.pc().crash();
    wait_until("the new encoder", || t.encoders().len() >= 2);
    // Longer than an encoder may be silent.
    std::thread::sleep(STALL_TIME + Duration::from_millis(700));
    assert_eq!(t.encoders(), [(H264, false); 2]);
    assert!(lock(&t.viewer.got).failed.is_empty());
    t.viewer.backlog.store(0, Ordering::SeqCst);
    t.viewer.wait_for_frames(3);
    assert!(stream.stats().hardware);

    // Nor does it say anything when the viewer leaves meanwhile.
    t.viewer.backlog.store(5, Ordering::SeqCst);
    t.pc().later = Duration::from_secs(3600);
    t.pc().crash();
    wait_until("the new encoder", || t.encoders().len() >= 3);
    std::thread::sleep(Duration::from_millis(1500));
    drop(stream);
    t.viewer.backlog.store(0, Ordering::SeqCst);
    let stream = t.start();
    wait_until("video", || stream.stats().frames_encoded >= 1);
    assert_eq!(t.encoders(), [(H264, false); 4]);
}

#[test]
fn a_silent_encoder_costs_a_client_one_connection_at_most() {
    let runs = [(H265, true), (H265, false), (H264, true), (H264, false)];
    let runs = runs.map(|(codec, moving)| {
        std::thread::spawn(move || {
            let mut t = Test::new();
            t.codec = codec;
            t.fallback = (codec == H265).then_some(H264);
            t.pc().open_time = [Duration::from_millis(300); 3];
            if !moving {
                t.pc().moving = None;
            }
            t.pc().encoder = software_works_and_hardware(Encoder::Silent);
            // The second round is a client that comes when all of it is just forgotten.
            for round in 1..=2 {
                t.pc().encoders.clear();
                lock(&t.viewer.got).frames.clear();
                let needed = connections_until_a_picture(&t);
                let first = t.encoders()[0];
                assert_eq!(first, (codec, false), "the better way, round {round}");
                assert!(
                    needed.is_some_and(|n| n <= 2),
                    "{codec:?}, moving {moving}, round {round}: {needed:?}"
                );
                // From now on there is nothing to find out.
                t.pc().encoders.clear();
                let stream = t.start();
                t.viewer.wait_for_frames(3);
                assert_eq!(t.encoders(), [(H264, true)]);
                assert!(!stream.stats().error.is_empty(), "why it is in software");
                drop(stream);
                t.pc().later += Duration::from_secs(300);
            }
        })
    });
    for run in runs {
        run.join().unwrap();
    }
}

#[test]
fn a_failure_that_passes_does_not_decide_for_long() {
    // The first viewer comes while another program has the encoder and WGC gives nothing.
    let t = Test::new();
    {
        let mut pc = t.pc();
        pc.blank = vec![Wgc];
        pc.encoder = software_works_and_hardware(Encoder::WontOpen);
    }
    let running = t.start();
    t.viewer.wait_for_frames(3);
    {
        let mut pc = t.pc();
        (pc.blank, pc.encoder) = (Vec::new(), [Encoder::Works; 3]);
        pc.opened.clear();
        pc.encoders.clear();
        pc.later = Duration::from_secs(200);
    }
    // Both streams have the same viewer, so its pictures do not tell them apart.
    let stream = t.start();
    wait_until("video", || stream.stats().frames_encoded >= 3);
    drop(stream);
    assert_eq!(
        (t.encoders(), t.pc().opened.clone()),
        (vec![(H264, true)], vec![Dxgi])
    );

    t.pc().later = Duration::from_secs(310);
    t.pc().opened.clear();
    t.pc().encoders.clear();
    // The first viewer's stream goes on as it is.
    t.viewer.wait_for_frames(20);
    assert_eq!((t.encoders().len(), t.pc().opened.len()), (0, 0));
    let s = running.stats();
    assert_eq!((s.hardware, s.capture.as_str()), (false, "dxgi"));

    let stream = t.start();
    wait_until("video", || stream.stats().frames_encoded >= 3);
    assert_eq!(
        (t.encoders(), t.pc().opened.clone()),
        (vec![(H264, false)], vec![Wgc])
    );
    assert_eq!(stream.stats().error, "");
}

#[test]
fn a_display_that_has_to_wake_up_says_nothing_about_the_capture() {
    let t = Test::new();
    t.pc().asleep = true;
    t.pc().blank = vec![Wgc];
    let first_method = |t: &Test| {
        t.pc().opened.clear();
        let stream = t.start();
        t.viewer.wait_for_frames(3);
        drop(stream);
        t.pc().opened[0]
    };
    assert_eq!(first_method(&t), Wgc);
    // The viewer of the first stream has moved the mouse, so the display is on.
    t.pc().asleep = false;
    assert_eq!(first_method(&t), Wgc, "the first time was no proof");
    assert_eq!(first_method(&t), Dxgi, "the second was");

    // After a picture the display is on, whatever it was before.
    let t = Test::new();
    t.pc().asleep = true;
    let stream = t.start();
    t.viewer.wait_for_frames(3);
    {
        let mut pc = t.pc();
        (pc.wont_open, pc.recreates) = (vec![Wgc], 1);
    }
    wait_until("the other method", || stream.stats().capture == "dxgi");
    drop(stream);
    assert_eq!(first_method(&t), Dxgi);
}

#[test]
fn a_viewer_that_leaves_shows_that_an_encoder_is_silent() {
    for waits in [false, true] {
        let t = Test::new();
        t.pc().encoder = software_works_and_hardware(Encoder::Silent);
        let stream = t.start();
        wait_until("a picture in the encoder", || !t.pc().inside.is_empty());
        if waits {
            std::thread::sleep(Duration::from_millis(1500));
        }
        drop(stream);
        t.pc().encoders.clear();
        let _stream = t.start();
        wait_until("an encoder", || !t.encoders().is_empty());
        assert_eq!(t.encoders()[0], (H264, waits), "waited: {waits}");
    }
}

#[test]
fn a_silent_encoder_is_known_before_it_is_closed() {
    // Closing one can take so long that the viewer is gone by then.
    let t = Test::new();
    t.pc().encoder = software_works_and_hardware(Encoder::Silent);
    t.pc().close_time = Duration::from_secs(4);
    let stream = t.start();
    wait_until("the end of the encoder", || t.pc().closed == 1);
    drop(stream);
    t.pc().encoders.clear();
    let _stream = t.start();
    t.viewer.wait_for_frames(1);
    assert_eq!(t.encoders(), [(H264, true)]);
}

#[test]
fn without_a_hardware_encoder_software_follows_quickly() {
    let mut t = Test::new();
    (t.codec, t.fallback) = (H265, Some(H264));
    t.pc().encoder = software_works_and_hardware(Encoder::WontOpen);
    let begin = Instant::now();
    let stream = t.start();
    t.viewer.wait_for_frames(3);
    assert!(begin.elapsed() < PATIENCE / 2);
    assert_eq!(t.encoders(), [(H265, false), (H264, false), (H264, true)]);
    let s = stream.stats();
    assert_eq!((s.hardware, s.codec), (false, Some(H264)));
    assert_eq!(s.error, "there is no such encoder");
    assert_eq!(t.pc().opened, [Wgc], "the capture stayed open");
}

#[test]
fn a_viewer_that_only_plays_h265_is_told_why_it_gets_nothing() {
    let mut t = Test::new();
    t.codec = H265;
    t.pc().encoder = [Encoder::WontOpen; 3];
    let stream = t.start();
    let reason = t.viewer.wait_for_failure();
    assert!(reason.contains("cannot encode H.265"), "{reason}");
    assert_eq!(t.encoders(), [(H265, false)]);
    // For this viewer there is nothing else, so it is worth another try the next time.
    drop(stream);
    t.pc().encoder = [Encoder::Works; 3];
    let stream = t.start();
    t.viewer.wait_for_frames(3);
    drop(stream);
    // Now it is known to work, for a viewer with a choice as well.
    t.fallback = Some(H264);
    let stream = t.start();
    wait_until("video", || stream.stats().frames_encoded >= 1);
    assert_eq!(stream.stats().codec, Some(H265));
}

#[test]
fn encoders_that_stop_working_are_replaced() {
    for bad in [
        Encoder::Silent,
        Encoder::AsksForNothing,
        Encoder::KeyWithoutSets,
        Encoder::Breaks,
        Encoder::KillsDevice,
    ] {
        let t = Test::new();
        t.pc().encoder = software_works_and_hardware(bad);
        let stream = t.start();
        t.viewer.wait("software", |_| {
            let s = stream.stats();
            !s.hardware && s.frames_encoded >= 5
        });
        // Only one that has worked is tried twice.
        let tries: &[_] = match bad {
            Encoder::Breaks => &[(H264, false), (H264, false), (H264, true)],
            _ => &[(H264, false), (H264, true)],
        };
        assert_eq!(t.encoders(), tries);
        assert!(!stream.stats().error.is_empty());
        assert!(lock(&t.viewer.got).failed.is_empty());
        let restarts = if bad == Encoder::Breaks { 3 } else { 1 };
        assert_eq!(
            t.viewer.keys(),
            restarts,
            "every new encoder starts with one"
        );
    }
}

#[test]
fn an_encoder_that_holds_a_picture_back_keeps_its_pace() {
    let t = Test::new();
    t.pc().encoder = [Encoder::HoldsOneBack; 3];
    let _stream = t.start();
    t.viewer.wait_for_frames(60);
    let got = lock(&t.viewer.got);
    let took = got.frames[59].3 - got.frames[9].3;
    // One in 100 ms if every picture had to wait for the pause.
    assert!(took < Duration::from_millis(50 * 80), "{took:?}");
}

#[test]
fn an_encoder_that_works_on_two_pictures_at_once_keeps_up_with_a_fast_display() {
    let name = "an_encoder_that_works_on_two_pictures_at_once_keeps_up_with_a_fast_display";
    in_two_tries(name, two_pictures_at_once_keep_up);
}

fn two_pictures_at_once_keep_up() {
    let mut t = Test::new();
    t.fps = 120;
    {
        let mut pc = t.pc();
        pc.refresh_rate = 120;
        pc.moving = Some(Duration::from_secs(1) / 120);
        pc.encoder = [Encoder::Overlaps; 3];
        // One after the other these are 111 a second, however fast this machine is.
        pc.encode_time = Duration::from_millis(9);
    }
    let stream = t.start();
    // A machine that does other things too may need several tries for one good second.
    let mut tries = Vec::new();
    let mut told = false;
    while tries.last().is_none_or(|fps| *fps < 115.0) {
        assert!(tries.len() < 30, "{tries:?}");
        let (from, before) = (Instant::now(), t.viewer.frames());
        std::thread::sleep(Duration::from_secs(1));
        tries.push((t.viewer.frames() - before) as f64 / from.elapsed().as_secs_f64());
        told |= stream.stats().at_once == 2;
    }
    assert!(told, "the statistics do not say that it had two");
}

#[test]
fn nothing_queues_behind_a_slow_encoder_or_viewer() {
    let t = Test::new();
    t.pc().encode_time = Duration::from_millis(50);
    let stream = t.start();
    // It gets a second one for about eight pictures, to see whether it works on both, and for as
    // many when the first one was slow, see `InFlight`.
    t.viewer.wait_for_frames(120);
    assert_eq!(stream.stats().at_once, 1);
    {
        let inside = &t.pc().inside;
        let alone = inside.iter().filter(|n| **n == 1).count();
        // A machine that is busy with other things may lose a tenth of a second now and then.
        assert!(alone * 4 >= inside.len() * 3, "{inside:?}");
    }
    assert!(stream.stats().frames_dropped > 0);

    // A viewer that takes nothing: one frame may still come out of the encoder.
    t.viewer.backlog.store(2, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(200));
    let frames = t.viewer.frames();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(t.viewer.frames(), frames);
    let resumed = Instant::now();
    t.viewer.backlog.store(0, Ordering::SeqCst);
    t.viewer.wait_for_frames(1);
    let next = lock(&t.viewer.got).frames[frames].2;
    let age = resumed.saturating_duration_since(next);
    assert!(age < Duration::from_millis(350), "an old picture: {age:?}");

    // The encoder has just got a picture when the stream ends. That one must not come out.
    let given = t.pc().inside.len();
    wait_until("another picture", || t.pc().inside.len() > given);
    drop(stream);
    let frames = t.viewer.frames();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(t.viewer.frames(), frames, "a frame after the end");
}

#[test]
fn a_driver_that_crashes_once_an_hour_keeps_its_encoder() {
    let t = Test::new();
    let stream = t.start();
    // More often than the stream puts up with in a row. There is always video in between.
    for keys in 1..=17 {
        t.viewer.wait_for_keyframes(keys);
        t.viewer.wait_for_frames(5);
        if keys < 17 {
            t.pc().later += Duration::from_secs(3600);
            t.pc().crash();
        }
    }
    assert_eq!(t.pc().opened, [Wgc; 17]);
    let hardware = [(H264, false); 17];
    assert_eq!(t.encoders(), hardware, "it is not to blame");
    assert!(stream.stats().hardware);

    // Nor is it when that happens to the viewer of each hour right at the beginning.
    drop(stream);
    t.pc().encoders.clear();
    for _ in 0..5 {
        t.pc().later += Duration::from_secs(3600);
        let _stream = t.start();
        t.viewer.wait_for_frames(3);
        t.pc().crash();
        t.viewer.wait_for_keyframes(t.viewer.keys() + 1);
    }
    assert_eq!(t.encoders(), [(H264, false); 10]);
}

/// What a viewer reads when no device may be made for a while.
const WAIT: &str = "Try again in";

/// Lets the viewer connect. Returns the encoders that were opened for it and, if it did not get a
/// lasting picture, what it was told.
fn connect(t: &Test) -> (Vec<(VideoCodec, bool)>, Option<String>) {
    t.pc().encoders.clear();
    lock(&t.viewer.got).failed.clear();
    let screens = t.pc().opened.len();
    let begin = Instant::now();
    let stream = t.start();
    let lasts = || stream.stats().frames_encoded >= 20;
    let failed = || lock(&t.viewer.got).failed.first().cloned();
    wait_until("a picture or a reason", || lasts() || failed().is_some());
    let failed = failed();
    if let Some(reason) = failed.as_ref().filter(|r| r.contains(WAIT)) {
        assert_eq!(&stream.stats().error, reason, "for the host's status");
        let at_once = t.pc().opened.len() == screens;
        let in_time = begin.elapsed() < NO_PICTURE;
        assert!(in_time || !at_once, "the viewer is gone by then");
    }
    drop(stream);
    (t.encoders(), failed)
}

fn assert_waits(told: Option<String>) {
    let told = told.expect("the stream goes on");
    assert!(told.contains("The graphics driver"), "{told}");
    assert!(told.contains(WAIT), "{told}");
}

/// A viewer for this format, which plays H.264 as well.
fn viewer_for(codec: VideoCodec) -> Test {
    let mut t = Test::new();
    (t.codec, t.fallback) = (codec, (codec == H265).then_some(H264));
    t
}

#[test]
fn an_encoder_that_ends_the_driver_twice_makes_way_for_the_next() {
    const H265_HARD: (VideoCodec, bool) = (H265, false);
    const HARD: (VideoCodec, bool) = (H264, false);
    const SOFT: (VideoCodec, bool) = (H264, true);
    let later = Encoder::KillsDeviceLater;
    for (kills, returns) in [
        (later, false),
        (later, true),
        (Encoder::KillsDeviceOpening, false),
        (Encoder::KillsDeviceOpening, true),
        (Encoder::KillsDeviceWontOpen, false),
        (Encoder::KillsDeviceWontOpen, true),
    ] {
        for (codec, encoder, opened) in [
            (
                H264,
                software_works_and_hardware(kills),
                &[HARD, HARD, SOFT][..],
            ),
            (
                H265,
                [kills, Encoder::Works, Encoder::Works],
                &[H265_HARD, H265_HARD, HARD],
            ),
        ] {
            let what = format!("{kills:?}, {codec:?}, returns: {returns}");
            let t = viewer_for(codec);
            let stream = if returns {
                t.pc().encoder = software_works_and_hardware(Encoder::WontOpen);
                let stream = t.start();
                t.viewer.wait_for_frames(3);
                assert!(!stream.stats().hardware);
                let mut pc = t.pc();
                pc.encoders.clear();
                pc.encoder = encoder;
                // The display gets another size.
                (pc.later, pc.recreates) = (Duration::from_secs(310), 1);
                stream
            } else {
                t.pc().encoder = encoder;
                t.start()
            };
            wait_until(&what, || t.encoders().len() >= opened.len());
            t.viewer.wait_for_frames(20);
            assert_eq!(t.encoders(), opened, "{what}");
            assert_eq!(t.pc().losses.len(), 2, "{what}");
            let s = stream.stats();
            assert_eq!(s.error, "The graphics driver stopped working");
            drop(stream);
            // The next viewer begins with what works.
            assert_eq!(connect(&t), (vec![opened[2]], None), "{what}");
        }
    }

    // Where there is no next one, the driver is not ended a third time.
    let mut t = Test::new();
    (t.codec, t.pc().encoder) = (H265, [later; 3]);
    let (opened, told) = connect(&t);
    assert_eq!(opened, [H265_HARD, H265_HARD]);
    let told = told.expect("the stream goes on");
    assert!(told.contains("cannot encode H.265"), "{told}");
}

#[test]
fn a_viewer_with_two_bad_encoders_gets_a_picture_after_the_minute() {
    for returns in [false, true] {
        let t = viewer_for(H265);
        t.pc().encoder = software_works_and_hardware(Encoder::WontOpen);
        if returns {
            let _stream = t.start();
            t.viewer.wait_for_frames(3);
            t.pc().later = Duration::from_secs(310);
        }
        t.pc().encoder = software_works_and_hardware(Encoder::KillsDeviceLater);
        let (opened, told) = connect(&t);
        assert_eq!(opened, [(H265, false), (H265, false), (H264, false)]);
        assert_waits(told);
        for _ in 0..10 {
            t.pc().later += Duration::from_secs(5);
            let (opened, told) = connect(&t);
            assert_eq!(opened, [], "no device in this minute");
            assert_waits(told);
        }
        t.pc().later += Duration::from_secs(10);
        assert_eq!(connect(&t), (vec![(H264, false), (H264, true)], None));
        assert_eq!(connect(&t), (vec![(H264, true)], None));
        assert_eq!(t.pc().most_lost_in_a_minute(), 3);
    }
}

#[test]
fn the_driver_is_never_lost_more_than_three_times_in_a_minute() {
    // It is the same everywhere, and Linux has the time for a quarter of an hour. These start
    // threads all the time, see `side_by_side`.
    let (minutes, threads) = if cfg!(windows) { (4, 8) } else { (15, 24) };
    let every = |encoder| (None, [encoder; 3]);
    let killer = |killer| (Some(killer), [Encoder::Works; 3]);
    let mut runs = Vec::new();
    for (killer, encoder) in [
        every(Encoder::KillsDeviceLater),
        every(Encoder::KillsDevice),
        every(Encoder::KillsDeviceOpening),
        every(Encoder::KillsDeviceWontOpen),
        killer(Killer::Opening),
        killer(Killer::Opened),
        killer(Killer::Converting),
        killer(Killer::Closing),
        killer(Killer::EncoderLeftBehind),
        killer(Killer::ClosingCapture),
        killer(Killer::CaptureLeftBehind),
        killer(Killer::AfterClosing),
        killer(Killer::OpeningLeftBehind),
    ] {
        for codec in [H264, H265] {
            runs.push(move || {
                let what = format!("{killer:?}, {encoder:?}, {codec:?}");
                let t = viewer_for(codec);
                {
                    let mut pc = t.pc();
                    (pc.killer, pc.encoder) = (killer, encoder);
                }
                let mut refused: usize = 0;
                // A viewer that tries again every seven seconds.
                for _ in 0..minutes * 60 / 7 {
                    let before = t.pc().opened.len();
                    let (_, told) = connect(&t);
                    settle(&t);
                    if t.pc().opened.len() == before {
                        assert!(told.is_some());
                        refused += 1;
                    }
                    // Also the viewer of the third loss, whatever else ended its stream.
                    let now = t.pc().now();
                    let paused = lock(&t.known).pause(now).is_some();
                    if paused && told.is_some() {
                        assert_waits(told);
                    }
                    // Meanwhile the driver may stop working over what is closed.
                    t.pc().later += HANGS_FOR;
                    settle(&t);
                    t.pc().later += Duration::from_secs(7) - HANGS_FOR;
                }
                let pc = t.pc();
                let most = pc.most_lost_in_a_minute();
                // Three, and it is not given up for ever either.
                let good = most == 3 && pc.losses.len() >= 2 * minutes && refused >= 3 * minutes;
                let lost = pc.losses.len();
                (!good).then(|| {
                    format!("{what}: {most} in a minute, {lost} in all, {refused} refused")
                })
            });
        }
    }
    // No second try: once is too often.
    let bad = side_by_side(threads, &runs);
    let bad: Vec<_> = bad.into_iter().map(|(_, how)| how).collect();
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
}

#[test]
fn a_second_stream_can_only_add_the_device_it_has() {
    let t = Test::new();
    t.pc().encoder = [Encoder::KillsDeviceLater; 3];
    let _streams = [t.start(), t.start()];
    t.viewer.wait("both ends", |got| got.failed.len() == 2);
    let lost = t.pc().losses.len();
    assert!((3..=4).contains(&lost), "{lost}");
}

#[test]
fn a_lost_device_that_no_encoder_had_to_do_with_leaves_the_hardware_in() {
    for killer in [
        Killer::Opening,
        Killer::Opened,
        Killer::Converting,
        Killer::OpeningLeftBehind,
    ] {
        let t = Test::new();
        t.pc().killer = Some(killer);
        let (_, told) = connect(&t);
        assert_waits(told);
        settle(&t);
        assert_eq!(t.pc().losses.len(), 3, "{killer:?}");
        t.pc().killer = None;
        t.pc().later = Duration::from_secs(61);
        assert_eq!(connect(&t), (vec![(H264, false)], None), "{killer:?}");
    }
}

#[test]
fn a_loss_that_the_stream_has_no_time_to_notice_counts_as_well() {
    let t = Test::new();
    t.pc().killer = Some(Killer::Closing);
    let hardware = (vec![(H264, false)], None);
    // The viewer leaves, and only then the driver stops working.
    assert_eq!(connect(&t), hardware);
    assert_eq!(connect(&t), hardware);
    assert_eq!(connect(&t), (vec![(H264, true)], None), "the next encoder");
    assert_waits(connect(&t).1);
    // Another display does not make the driver better.
    t.pc().parts = "another display";
    assert_waits(connect(&t).1);

    // An encoder reports an error, and the driver stops working only then. The next encoder has
    // nothing to do with that.
    for (bad, tries) in [(Encoder::Breaks, 2), (Encoder::KeyWithoutSets, 1)] {
        let t = Test::new();
        {
            let mut pc = t.pc();
            pc.encoder = software_works_and_hardware(bad);
            pc.killer = Some(Killer::Closing);
        }
        let mut opened = vec![(H264, false); tries];
        opened.push((H264, true));
        assert_eq!(connect(&t), (opened, None), "{bad:?}");
    }
}

#[test]
fn closing_the_capture_can_end_the_driver_three_times_a_minute_at_most() {
    for killer in [Killer::ClosingCapture, Killer::CaptureLeftBehind] {
        // What was left behind ends the driver while the next encoder is open, which gets the
        // blame then. Otherwise no encoder has to do with it.
        let hardware = |opened: &[(VideoCodec, bool)]| {
            killer == Killer::CaptureLeftBehind || opened.iter().all(|e| *e == (H264, false))
        };
        // Viewers that come one right after the other.
        let t = Test::new();
        t.pc().killer = Some(killer);
        for viewer in 0..12 {
            let (opened, told) = connect(&t);
            if viewer < 3 {
                assert!(hardware(&opened), "{opened:?}");
                let refused = told.is_some() && killer == Killer::ClosingCapture;
                assert!(!refused, "viewer {viewer}: {told:?}");
            } else {
                assert_eq!(opened, [], "{killer:?}, viewer {viewer}");
                assert_waits(told);
            }
        }
        settle(&t);
        assert_eq!(t.pc().losses.len(), 3, "{killer:?}");
        // The minute counts from the loss.
        t.pc().later = Duration::from_secs(50);
        assert_waits(connect(&t).1);
        t.pc().killer = None;
        t.pc().later = Duration::from_secs(62);
        let (opened, told) = connect(&t);
        assert!(told.is_none() && hardware(&opened), "{opened:?}, {told:?}");

        // One viewer, and a display that changes again and again.
        let t = Test::new();
        t.pc().killer = Some(killer);
        let stream = t.start();
        let failed = || lock(&t.viewer.got).failed.first().cloned();
        for change in 1..=12 {
            let before = t.viewer.frames();
            wait_until("a picture or a reason", || {
                t.viewer.frames() >= before + 3 || failed().is_some()
            });
            if failed().is_some() {
                break;
            }
            t.pc().recreates = 1;
            wait_until("the screen is opened again or not", || {
                t.pc().opened.len() > change || failed().is_some()
            });
            let error = stream.stats().error;
            let told = error.starts_with("The graphics driver stopped working");
            assert!(told || killer == Killer::CaptureLeftBehind, "'{error}'");
        }
        assert_waits(failed());
        drop(stream);
        settle(&t);
        assert_eq!(t.pc().losses.len(), 3, "{killer:?}");
        assert!(hardware(&t.encoders()));
    }
}

#[test]
fn an_encoder_that_ends_the_driver_after_it_was_closed_is_passed_over() {
    for killer in [Killer::EncoderLeftBehind, Killer::AfterClosing] {
        let t = Test::new();
        t.pc().killer = Some(killer);
        for software in [false, false, true] {
            assert_eq!(connect(&t), (vec![(H264, software)], None), "{killer:?}");
            t.pc().later += HANGS_FOR;
            settle(&t);
        }
        assert_waits(connect(&t).1);
        assert_eq!(t.pc().losses.len(), 3, "{killer:?}");
    }
}

/// The device of the viewer before is still being looked at then, and one crash of the driver
/// takes both.
#[test]
fn a_viewer_that_comes_back_at_once_has_as_many_tries_as_any_other() {
    let (hard265, hard264, soft) = ((H265, false), (H264, false), (H264, true));
    let t = viewer_for(H265);
    assert_eq!(connect(&t), (vec![hard265], None));
    {
        let mut pc = t.pc();
        pc.encoder = software_works_and_hardware(Encoder::KillsDevice);
        // So that whoever looks at the other device has noticed it before the next crash.
        pc.open_time = [Duration::from_millis(400); 3];
    }
    assert_eq!(connect(&t), (vec![hard265, hard264, soft], None));
    assert_eq!(t.pc().losses.len(), 2);

    // Another program ends the driver, and the encoder has nothing to do with it.
    let t = Test::new();
    assert_eq!(connect(&t), (vec![hard264], None));
    t.pc().open_time[1] = Duration::from_millis(400);
    t.pc().encoders.clear();
    let stream = t.start();
    wait_until("it opens", || t.pc().encoders.len() == 1);
    t.pc().crash();
    t.viewer.wait_for_frames(20);
    drop(stream);
    assert_eq!(t.encoders(), [hard264; 2]);
    assert_eq!(connect(&t), (vec![hard264], None));
}

#[test]
fn a_device_counts_while_its_encoder_closes() {
    let t = Test::new();
    t.pc().killer = Some(Killer::ClosingSlowly);
    // The viewers come back before it is closed.
    for _ in 0..4 {
        assert_eq!(connect(&t).1, None);
    }
    assert!(t.pc().losses.is_empty());
    let (opened, told) = connect(&t);
    assert_eq!(opened, []);
    assert!(told.as_ref().is_some_and(|t| t.contains("did not respond")));
    assert_waits(told);
    t.pc().over = true;
    settle(&t);
    assert_eq!(t.pc().losses.len(), 4);
    assert_waits(connect(&t).1);
}

#[test]
fn an_encoder_that_ended_the_driver_is_known_before_it_is_closed() {
    let t = Test::new();
    {
        let mut pc = t.pc();
        pc.encoder = software_works_and_hardware(Encoder::KillsDevice);
        pc.killer = Some(Killer::ClosingSlowly);
    }
    let stream = t.start();
    wait_until("it is being closed", || t.pc().closed == 1);
    let begin = Instant::now();
    drop(stream);
    assert!(begin.elapsed() < Duration::from_secs(5));
    t.pc().killer = None;
    assert_eq!(connect(&t), (vec![(H264, true)], None));
    t.pc().over = true;
    settle(&t);
    assert_eq!(t.pc().losses.len(), 1);
}

/// What closes slowly but does no harm is forgotten.
#[test]
fn what_was_left_behind_and_does_not_end_the_driver_keeps_no_viewer_away_for_long() {
    let t = Test::new();
    for left in [false, true] {
        for _ in 0..4 {
            let now = t.pc().now();
            assert_eq!(lock(&t.known).pause(now), None);
            let stream = t.start();
            t.viewer.wait_for_frames(3);
            t.pc().left_behind += usize::from(left);
            drop(stream);
        }
        let now = t.pc().now();
        assert_eq!(lock(&t.known).pause(now).is_some(), left);
    }
    assert_waits(connect(&t).1);
    t.pc().later = HANG_TIME;
    settle(&t);
    assert_eq!(connect(&t), (vec![(H264, false)], None));
    assert!(t.pc().losses.is_empty());
}

/// Another program ends the driver, for example, or a new driver is installed.
#[test]
fn one_crash_while_an_encoder_opens_leaves_the_hardware_in() {
    let t = Test::new();
    t.pc().open_time[1] = Duration::from_secs(1);
    let stream = t.start();
    wait_until("it opens", || t.pc().encoders.len() == 1);
    t.pc().crash();
    t.viewer.wait_for_frames(3);
    assert_eq!(t.encoders(), [(H264, false); 2]);
    drop(stream);
    assert_eq!(connect(&t), (vec![(H264, false)], None));
    assert_eq!(t.pc().losses.len(), 1);
}

#[test]
fn a_device_that_is_lost_before_the_first_picture_says_nothing_about_the_encoder() {
    let t = Test::new();
    t.pc().blank = vec![Wgc];
    let stream = t.start();
    wait_until("an encoder", || !stream.stats().backend.is_empty());
    {
        let mut pc = t.pc();
        pc.blank = Vec::new();
        pc.crash();
    }
    t.viewer.wait_for_frames(3);
    assert_eq!(t.encoders(), [(H264, false); 2]);
    assert!(stream.stats().hardware);
}

#[test]
fn an_unplugged_display_is_noticed_and_may_come_back() {
    let t = Test::new();
    let _stream = t.start();
    t.viewer.wait_for_frames(5);
    t.pc().unplugged = true;
    wait_until("the display is looked for", || t.pc().opened.len() >= 3);
    t.pc().unplugged = false;
    t.viewer.wait_for_frames(5);
    t.pc().unplugged = true;
    let gone = Instant::now();
    assert_eq!(t.viewer.wait_for_failure(), "DISPLAY1 is gone");
    assert!(gone.elapsed() >= Duration::from_secs(2), "too impatient");
}

#[test]
fn wishes_reach_the_encoder_and_the_capture() {
    let t = Test::new();
    let stream = t.start();
    t.viewer.wait_for_frames(1);
    assert!(t.pc().cursor);
    stream.set_bitrate(1_234_567);
    stream.set_show_cursor(false);
    wait_until("bitrate", || t.pc().bitrate == 1_234_567);
    wait_until("cursor", || !t.pc().cursor);
    // Half the rate is no reason for a new encoder, less is.
    stream.set_fps(50);
    wait_until("rate", || stream.stats().fps == 50);
    t.viewer.wait_for_frames(3);
    assert_eq!(t.pc().encoders.len(), 1);
    stream.set_fps(20);
    wait_until("new encoder", || t.pc().encoders.len() == 2);
    t.viewer.wait_for_keyframes(2);
    // The display shows 200 pictures a second, so more makes no sense for the encoder.
    stream.set_fps(1000);
    wait_until("new encoder", || t.pc().encoders.len() == 3);
    let rates: Vec<u32> = t.pc().encoders.iter().map(|e| e.fps).collect();
    assert_eq!(rates, [100, 20, 200]);
    assert_eq!(t.pc().encoders[2].bitrate, 1_234_567);
    assert_eq!(t.pc().opened, [Wgc]);
}

#[test]
fn a_driver_that_never_returns_ends_the_stream_but_not_the_program() {
    let t = Test::new();
    let stream = t.start();
    t.viewer.wait_for_frames(1);
    t.pc().hangs = true;
    // Dropping does not wait for it.
    let second = Test::new();
    let other = second.start();
    second.viewer.wait_for_frames(1);
    second.pc().hangs = true;
    std::thread::sleep(Duration::from_millis(50));
    let begin = Instant::now();
    drop(other);
    assert!(begin.elapsed() < Duration::from_secs(5));
    assert_eq!(second.viewer.holds.load(Ordering::SeqCst), 0);
    assert!(lock(&second.viewer.got).failed.is_empty());
    second.pc().hangs = false;

    let reason = t.viewer.wait_for_failure();
    assert!(reason.contains("does not respond"), "{reason}");
    drop(stream);
    assert_eq!(t.viewer.holds.load(Ordering::SeqCst), 0);
    // The driver wakes up after all: nothing may follow.
    let frames = t.viewer.frames();
    t.pc().hangs = false;
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(t.viewer.frames(), frames);
    assert_eq!(lock(&t.viewer.got).failed.len(), 1);
}

#[test]
fn a_driver_that_hangs_at_once_is_told_while_the_viewer_still_waits() {
    let t = Test::new();
    t.pc().hangs = true;
    let begin = Instant::now();
    let _stream = t.start();
    let reason = t.viewer.wait_for_failure();
    let took = begin.elapsed();
    t.pc().hangs = false;
    assert!(reason.contains("does not respond"), "{reason}");
    // Not the ten seconds that it may take later.
    assert!(took < Duration::from_secs(8), "{took:?}");
}

#[test]
fn a_crash_in_the_video_thread_is_told() {
    let t = Test::new();
    let stream = t.start();
    t.viewer.wait_for_frames(1);
    t.pc().panics = true;
    let reason = t.viewer.wait_for_failure();
    assert!(reason.contains("unexpectedly"), "{reason}");
    drop(stream);
    assert_eq!(t.viewer.holds.load(Ordering::SeqCst), 0);
}
