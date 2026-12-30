// The Windows side of a stream: the real screen, encoders and mouse for the logic in stream.rs.
//
// Threads of one stream:
// - "video-watch" is started by `start_video`. It holds the wish to stay awake and the fast
//   timer (`Awake`), starts "video", and then only waits. It is the one that reports a failure,
//   also when "video" hangs in a driver call or crashes. It never calls the driver itself.
// - "video" does the work: it waits for pictures, converts them and gives them to the encoder.
//   It makes and owns everything of Direct3D: the device, the capture, the converter and the
//   encoder. It drops them when the display changes, and all of them at the end.
// - "encoder" belongs to the encoder (encode.rs). It takes the encoded frames and passes them to
//   the `FrameSink`. It uses the device too, which Direct3D locks (`display::multithread`).
// - The session's thread calls `start_video`, and afterwards it sends the frames. Every picture
//   passes through this one, "video" and "encoder", so all three have a higher priority.
// - Windows has a thread of its own that says when WGC has a picture (capture/wgc.rs).
//
// The end: dropping the stream sets a flag and waits for "video-watch". "video" sees the flag
// within 10 ms, unless it is just opening or closing something, and drops its things. Those have
// time limits of their own, with helper threads that are left behind when a driver no longer
// responds. "video-watch" waits one second for all that, gives the timer and the wish back and
// ends, so this is the longest that dropping takes. If "video" itself hangs, it is left behind
// with what it owns, and no frame of it reaches the viewer any more.

use crate::capture::dxgi::Dxgi;
use crate::capture::wgc::Wgc;
use crate::capture::{Capture, Captured};
use crate::convert::Converter;
use crate::display::{Display, create_device, displays, place};
use crate::encode::{Encoder, EncoderConfig};
use crate::mouse::{self, Mouse};
use crate::policy::{
    Blame, CaptureChoice, DEVICE_LOST, EncoderKind, Hardware, Known, Method, Rect, Suspect,
    offered_codecs,
};
use crate::stream::{self, Closing, Coder, Device, Machine, OpenError, Screen, Seen, Setup};
use crate::sys::{
    finish_within, left_behind, let_go_of_closed, raise_graphics, raise_this_thread,
    removed_reason, wide,
};
use protocol::media::{
    DisplayInfo, EncodedFrame, FrameSink, InputSink, Platform, StreamSettings, VideoCodec,
    VideoStream,
};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
use windows::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetProcessInformation,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SC_MONITORPOWER, SendNotifyMessageW, WM_SYSCOMMAND,
};
use windows::core::PWSTR;

/// When mouse or keyboard were used so shortly ago, the display is taken to be on. It goes to
/// sleep after minutes without input.
const JUST_USED: Duration = Duration::from_secs(30);
/// How long the test for H.265 may take when the program starts.
const H265_LIMIT: Duration = Duration::from_secs(10);

/// This PC: its displays, its encoders and its mouse.
pub struct WindowsPlatform {
    capture: CaptureChoice,
    codecs: Vec<VideoCodec>,
    no_h265: Option<String>,
    /// What the streams so far found out.
    known: Arc<Mutex<Known>>,
}

impl WindowsPlatform {
    /// `codec` is the only format to offer, if given. Opens an H.265 encoder to see whether that
    /// works, which can take a second.
    pub fn new(capture: CaptureChoice, codec: Option<VideoCodec>) -> Self {
        let known = Arc::default();
        let no_h265 = match codec {
            Some(VideoCodec::H264) => None,
            _ => try_h265(&known).err(),
        };
        Self {
            capture,
            codecs: offered_codecs(codec, no_h265.is_none()),
            no_h265,
            known,
        }
    }

    /// Why H.265 is not offered although it was not ruled out.
    pub fn no_h265(&self) -> Option<&str> {
        self.no_h265.as_deref()
    }
}

impl Platform for WindowsPlatform {
    fn device_name(&self) -> String {
        // A DNS name has at most 63 characters.
        let mut name = [0u16; 256];
        let mut length = name.len() as u32;
        let buffer = PWSTR(name.as_mut_ptr());
        // SAFETY: the buffer is a live local and `length` is its true length.
        match unsafe { GetComputerNameExW(ComputerNameDnsHostname, Some(buffer), &mut length) } {
            Ok(()) => wide(&name),
            Err(_) => "Windows PC".into(),
        }
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        displays().into_iter().map(|d| d.info).collect()
    }

    fn codecs(&self) -> Vec<VideoCodec> {
        self.codecs.clone()
    }

    fn start_video(
        &self,
        settings: StreamSettings,
        sink: Arc<dyn FrameSink>,
    ) -> Result<Box<dyn VideoStream>, String> {
        let display = settings.display_id.clone();
        // Asked here, because the stream begins with an input event of its own.
        let awake = mouse::last_used().is_some_and(|ago| ago < JUST_USED);
        // The caller is the session's thread, which later sends the pictures.
        raise_this_thread();
        let machine = move || {
            raise_this_thread();
            Pc {
                display,
                awake,
                listed: None,
            }
        };
        let known = self.known.clone();
        stream::start(settings, self.capture, known, sink, Awake::new, machine)
    }

    fn input(&self, display_id: &str) -> Result<Box<dyn InputSink>, String> {
        Ok(Box::new(Mouse::new(display_id)?))
    }
}

/// Whether a hardware encoder for H.265 opens on a card that drives a display. A device that is
/// lost by that counts like one of a stream.
fn try_h265(known: &Arc<Mutex<Known>>) -> Result<(), String> {
    let (result, tried) = mpsc::channel();
    let known = known.clone();
    let work = move || {
        let paused = || {
            let known = known.lock().unwrap_or_else(PoisonError::into_inner);
            known.pause(Instant::now()).is_some()
        };
        let mut last = Err("no display is connected".to_string());
        for display in displays() {
            if paused() {
                break;
            }
            last = create_device(&display.adapter).and_then(|device| {
                let (left_before, begun) = (left_behind(), Instant::now());
                let closing = Closing::begin(&known, device.clone());
                let config = EncoderConfig {
                    device,
                    codec: VideoCodec::H265,
                    software: false,
                    width: 1280,
                    height: 720,
                    fps: 60,
                    bitrate: 10_000_000,
                };
                let opened = Encoder::open(config, Box::new(|_| {})).map(drop);
                let suspect = Suspect {
                    card: display.card(),
                    kind: EncoderKind {
                        codec: VideoCodec::H265,
                        software: false,
                    },
                    blame: Blame::Maybe(begun),
                    at_once: true,
                };
                match closing.end(left_behind() > left_before, Some(suspect)) {
                    true => Err(DEVICE_LOST.into()),
                    false => opened,
                }
            });
            if last.is_ok() {
                break;
            }
        }
        let _ = result.send(last);
    };
    // A driver that hangs here would do so with a viewer too.
    finish_within(H265_LIMIT, "h265-test", work);
    tried
        .try_recv()
        .unwrap_or_else(|_| Err("the graphics driver does not respond".into()))
}

/// Keeps the PC and its display from going to sleep, and Windows' timer at 1 ms instead of up to
/// 16 ms, as long as it exists. Drop it on the thread that made it: Windows ties the wish to stay
/// awake to the thread.
struct Awake {
    timer: bool,
}

impl Awake {
    fn new() -> Self {
        wake_display();
        // Windows 11 may ignore the timer wish of a program whose window is hidden. This says
        // that it must not. It stays set: without such a wish it means nothing.
        let honour = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: the pseudo handle of this process is always valid, and pointer and size are
        // those of a live local of the type that belongs to this class. Older Windows versions
        // refuse it and have no need of it.
        let _ = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const honour).cast(),
                size_of_val(&honour) as u32,
            )
        };
        // SAFETY: a plain call; `drop` balances it.
        let timer = unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR;
        // SAFETY: a plain call. It fails only for flags that do not exist.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)
        };
        Self { timer }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: a plain call. Alone, this flag takes the wish back.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        if self.timer {
            // SAFETY: balances the timeBeginPeriod in `new`.
            unsafe { timeEndPeriod(1) };
        }
    }
}

/// Switches the display on if it is asleep, which the wish of `Awake` alone does not do. The
/// same as upstream's `wakeDisplay`. Nobody waits for it here: a display that is on must not
/// lose time, and one that needs a second gives its first picture then.
fn wake_display() {
    // Minus one is "on".
    let (command, on) = (WPARAM(SC_MONITORPOWER as usize), LPARAM(-1));
    // SAFETY: a message without pointers. The call does not wait for the windows of other
    // threads, and this thread has none.
    let _ = unsafe { SendNotifyMessageW(HWND_BROADCAST, WM_SYSCOMMAND, command, on) };
    mouse::nudge();
}

struct Pc {
    display: String,
    awake: bool,
    /// The displays as `hardware` found them. The first `open` follows at once and uses them.
    listed: Option<Vec<Display>>,
}

impl Machine for Pc {
    type Screen = PcScreen;

    fn hardware(&mut self) -> Hardware {
        let displays = displays();
        let card = displays.iter().find(|d| d.info.id == self.display);
        let line = |d: &Display| {
            let (id, w, h) = (&d.info.id, d.info.pixel_width, d.info.pixel_height);
            format!("{id} {w}x{h} {}", d.card())
        };
        let hardware = Hardware {
            card: card.map_or(String::new(), Display::card),
            all: displays.iter().map(line).collect::<Vec<_>>().join(", "),
        };
        self.listed = Some(displays);
        hardware
    }

    fn awake(&self) -> bool {
        self.awake
    }

    fn left_behind(&self) -> usize {
        left_behind()
    }

    fn open(
        &mut self,
        method: Method,
        show_cursor: bool,
    ) -> Result<PcScreen, OpenError<ID3D11Device>> {
        let error = |reason| OpenError {
            reason,
            capture: false,
            device: None,
        };
        let gone = || error(format!("{} is gone", self.display));
        // Looked up again each time: after a change everything about it can be different.
        let displays = self.listed.take().unwrap_or_else(displays);
        let display = displays.into_iter().find(|d| d.info.id == self.display);
        let display = display.ok_or_else(gone)?;
        let place = place(display.monitor).ok_or_else(gone)?;
        let device = create_device(&display.adapter).map_err(error)?;
        let priority = raise_graphics(&device);
        // When this returns an error, everything that it made on the device is closed.
        open_on(&display, place, &device, priority, method, show_cursor).map_err(
            |(reason, capture)| OpenError {
                reason,
                capture,
                device: Some(device),
            },
        )
    }
}

/// An error also says whether it was the way of capturing that failed.
fn open_on(
    display: &Display,
    place: (String, Rect),
    device: &ID3D11Device,
    graphics_priority: String,
    method: Method,
    show_cursor: bool,
) -> Result<PcScreen, (String, bool)> {
    // Encoders take only even sizes. The converter scales away the odd row or column.
    let size = (
        (display.info.pixel_width & !1).max(2),
        (display.info.pixel_height & !1).max(2),
    );
    let converter = Converter::new(device, size.0, size.1).map_err(|e| (e, false))?;
    let capture: Box<dyn Capture> = match method {
        Method::Wgc => Box::new(Wgc::open(display, device, show_cursor).map_err(|e| (e, true))?),
        Method::Dxgi => Box::new(Dxgi::open(display, device).map_err(|e| (e, true))?),
    };
    Ok(PcScreen {
        capture,
        newest: None,
        nv12: None,
        converter,
        device: device.clone(),
        monitor: display.monitor,
        place,
        size,
        refresh_rate: display.info.refresh_rate,
        graphics_priority,
        #[cfg(test)]
        steps: tests::Steps::default(),
    })
}

impl Device for ID3D11Device {
    fn lost(&self) -> bool {
        removed_reason(self).is_some()
    }

    fn release(&self) {
        let_go_of_closed(self);
    }
}

/// One display with the device, the capture and the converter for it.
struct PcScreen {
    capture: Box<dyn Capture>,
    /// The newest picture, until it is converted. The capture keeps its content as long as it
    /// has given no newer one.
    newest: Option<ID3D11Texture2D>,
    /// The last converted picture. Belongs to the converter.
    nv12: Option<ID3D11Texture2D>,
    converter: Converter,
    device: ID3D11Device,
    monitor: HMONITOR,
    /// Id and place of the display when it was opened.
    place: (String, Rect),
    size: (u32, u32),
    refresh_rate: u32,
    graphics_priority: String,
    #[cfg(test)]
    steps: tests::Steps,
}

impl Screen for PcScreen {
    type Coder = Encoder;
    type Device = ID3D11Device;

    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn refresh_rate(&self) -> u32 {
        self.refresh_rate
    }

    fn graphics_priority(&self) -> String {
        self.graphics_priority.clone()
    }

    fn next(&mut self, wait: Duration) -> Result<Seen, String> {
        Ok(match self.capture.next(wait)? {
            Captured::Frame {
                texture,
                captured_at,
            } => {
                self.newest = Some(texture);
                #[cfg(test)]
                self.steps.came(captured_at);
                Seen::Picture(captured_at)
            }
            Captured::Nothing => Seen::Nothing,
            Captured::Recreate => Seen::Recreate,
        })
    }

    fn set_cursor(&mut self, show: bool) {
        self.capture.set_cursor(show);
    }

    fn moved(&self) -> bool {
        place(self.monitor).as_ref() != Some(&self.place)
    }

    fn device(&self) -> ID3D11Device {
        self.device.clone()
    }

    fn open_coder(
        &self,
        setup: Setup,
        on_frame: Box<dyn Fn(EncodedFrame) + Send>,
    ) -> Result<Encoder, String> {
        let config = EncoderConfig {
            device: self.device.clone(),
            codec: setup.codec,
            software: setup.software,
            width: setup.width,
            height: setup.height,
            fps: setup.fps,
            bitrate: setup.bitrate,
        };
        #[cfg(test)]
        let begin = Instant::now();
        let encoder = Encoder::open(config, on_frame)?;
        #[cfg(test)]
        tests::encoder_opened(begin.elapsed());
        Ok(encoder)
    }

    fn prepare(&mut self) -> Result<(), String> {
        if let Some(picture) = &self.newest {
            #[cfg(test)]
            self.steps.wait_ended();
            self.nv12 = Some(self.converter.convert(picture)?.clone());
            self.newest = None;
        }
        Ok(())
    }

    fn submit(&mut self, coder: &Encoder, captured_at: Instant, key: bool) -> Result<(), String> {
        let nv12 = self.nv12.as_ref().ok_or("there is no picture yet")?;
        coder.submit(nv12, captured_at, key)?;
        #[cfg(test)]
        self.steps.submitted(captured_at);
        Ok(())
    }
}

impl Coder for Encoder {
    fn credits(&self) -> u32 {
        self.credits()
    }

    fn error(&self) -> Option<String> {
        self.error()
    }

    fn set_bitrate(&self, bps: u32) {
        self.set_bitrate(bps);
    }

    fn name(&self) -> &str {
        self.name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patience::PATIENCE;
    use crate::policy::percentile;
    use crate::selftest::Animation;
    use crate::testing::{in_two_tries, is_wine, one_at_a_time, say, skipped};
    use protocol::media::has_parameter_sets;
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    use windows::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };

    /// Where the milliseconds of each new picture went, in the order in which they passed.
    /// Only the films of the real screen write here, one at a time.
    static FILMED: Mutex<Filmed> = Mutex::new(Filmed {
        opening: Duration::ZERO,
        came: 0,
        passed: Vec::new(),
    });

    struct Filmed {
        /// How long the encoder took to open.
        opening: Duration,
        /// How many pictures the capture gave. Not all of them pass.
        came: usize,
        passed: Vec<Passed>,
    }

    struct Passed {
        captured_at: Instant,
        /// Its age when it came.
        age: Duration,
        /// How long it then waited, for its turn or for the encoder.
        wait: Duration,
        /// Conversion and the call of the encoder.
        hand_over: Duration,
        submitted: Instant,
    }

    pub(super) fn encoder_opened(time: Duration) {
        FILMED.lock().unwrap().opening = time;
    }

    /// The times of the newest picture.
    #[derive(Default)]
    pub(super) struct Steps {
        came: Option<(Instant, Instant)>,
        wait_ended: Option<Instant>,
    }

    impl Steps {
        pub(super) fn came(&mut self, captured_at: Instant) {
            self.came = Some((captured_at, Instant::now()));
            FILMED.lock().unwrap().came += 1;
        }

        pub(super) fn wait_ended(&mut self) {
            self.wait_ended = Some(Instant::now());
        }

        pub(super) fn submitted(&mut self, captured_at: Instant) {
            let (came, ended) = (self.came.take(), self.wait_ended.take());
            // A picture that is sent again has another time and passed long ago.
            let Some(((captured, came), ended)) = came.zip(ended) else {
                return;
            };
            if captured == captured_at {
                let now = Instant::now();
                FILMED.lock().unwrap().passed.push(Passed {
                    captured_at,
                    age: came.saturating_duration_since(captured),
                    wait: ended - came,
                    hand_over: now - ended,
                    submitted: now,
                });
            }
        }
    }

    /// "p50/p95" in milliseconds.
    fn half_and_most(times: &[Duration]) -> String {
        let ms = |p| percentile(times, p).unwrap_or_default().as_secs_f64() * 1000.0;
        format!("{:.1}/{:.1}", ms(50), ms(95))
    }

    #[derive(Default)]
    struct Viewer {
        got: Mutex<Got>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct Got {
        frames: Vec<Frame>,
        failed: Vec<String>,
    }

    struct Frame {
        /// It came on a thread with a higher priority.
        raised: bool,
        key: bool,
        sets: bool,
        captured_at: Instant,
        encoded_at: Instant,
    }

    impl Viewer {
        fn lock(&self) -> MutexGuard<'_, Got> {
            self.got.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn wait(&self, what: &str, done: impl Fn(&Got) -> bool) {
            let (got, end) = self
                .changed
                .wait_timeout_while(self.lock(), PATIENCE, |got| !done(got))
                .unwrap();
            assert!(!end.timed_out(), "{what}: never, failed: {:?}", got.failed);
        }

        fn wait_for_keyframe(&self, number: usize) {
            let keys = |got: &Got| got.frames.iter().filter(|f| f.key).count();
            self.wait("keyframe", |got| {
                assert_eq!(got.failed, [""; 0]);
                keys(got) >= number
            });
        }
    }

    impl FrameSink for Viewer {
        fn frame(&self, f: EncodedFrame) {
            self.lock().frames.push(Frame {
                raised: is_raised(),
                key: f.key,
                sets: has_parameter_sets(f.codec, &f.data),
                captured_at: f.captured_at,
                encoded_at: f.encoded_at,
            });
            self.changed.notify_all();
        }

        fn backlog(&self) -> usize {
            0
        }

        fn failed(&self, reason: String) {
            self.lock().failed.push(reason);
            self.changed.notify_all();
        }
    }

    fn is_raised() -> bool {
        // SAFETY: the pseudo handle of this thread is always valid.
        let priority = unsafe { GetThreadPriority(GetCurrentThread()) };
        priority == THREAD_PRIORITY_ABOVE_NORMAL.0
    }

    fn settings(display_id: &str) -> StreamSettings {
        StreamSettings {
            display_id: display_id.into(),
            codec: VideoCodec::H264,
            fallback: None,
            fps: 60,
            start_bitrate: 8_000_000,
            show_cursor: true,
        }
    }

    /// Screen, converter, encoder, all of it real. The stream starts on a desktop where nothing
    /// moves by our doing, then a window moves, then it closes again.
    fn film_the_screen(capture: CaptureChoice, name: &str) {
        if is_wine() {
            skipped(
                &format!("films_the_screen_with_{name}"),
                "Wine has no screen capture and no NV12 textures",
            );
            return;
        }
        let _turn = one_at_a_time();
        let platform = WindowsPlatform::new(capture, Some(VideoCodec::H264));
        let displays = platform.displays();
        let display = displays.first().expect("this machine has no display");
        let viewer = Arc::new(Viewer::default());
        let begin = Instant::now();
        let stream = platform
            .start_video(settings(&display.id), viewer.clone())
            .unwrap();
        viewer.wait_for_keyframe(1);
        let first = begin.elapsed();
        assert!(viewer.lock().frames[0].key, "the first frame is a keyframe");

        let window = Animation::start(display.id.clone()).unwrap();
        // Longer than the time in which the first keyframe answers all requests.
        std::thread::sleep(Duration::from_millis(500));
        let before = viewer.lock().frames.len();
        {
            let mut film = FILMED.lock().unwrap();
            film.came = 0;
            film.passed.clear();
        }
        let filmed = Instant::now();
        std::thread::sleep(Duration::from_secs(3));
        let (rate, whole, encoding) = {
            let got = viewer.lock();
            let new = &got.frames[before..];
            let rate = new.len() as f64 / filmed.elapsed().as_secs_f64();
            let whole: Vec<_> = new.iter().map(|f| f.encoded_at - f.captured_at).collect();
            let passed = &FILMED.lock().unwrap().passed;
            let encoding: Vec<_> = new
                .iter()
                .filter_map(|f| {
                    let p = passed.iter().find(|p| p.captured_at == f.captured_at)?;
                    Some(f.encoded_at.saturating_duration_since(p.submitted))
                })
                .collect();
            (rate, half_and_most(&whole), encoding)
        };
        let steps = {
            let film = FILMED.lock().unwrap();
            let passed = &film.passed;
            let times = |f: fn(&Passed) -> Duration| {
                half_and_most(&passed.iter().map(f).collect::<Vec<_>>())
            };
            format!(
                "{} new pictures ({} came from the capture, {} were left out), age when they \
                 came {}, wait for the encoder {}, conversion and hand-over {}, encoding {}",
                passed.len(),
                film.came,
                film.came.saturating_sub(passed.len()),
                times(|p| p.age),
                times(|p| p.wait),
                times(|p| p.hand_over),
                half_and_most(&encoding),
            )
        };
        for _ in 0..50 {
            stream.request_keyframe();
        }
        viewer.wait_for_keyframe(2);

        drop(window);
        std::thread::sleep(Duration::from_millis(500));
        stream.request_keyframe();
        viewer.wait_for_keyframe(3);

        let stats = stream.stats();
        assert_eq!(stats.capture, name);
        // What Windows allows depends on the account, so any answer is right.
        let priority = &stats.graphics_priority;
        let known = ["high", "above normal", "normal"];
        assert!(known.iter().any(|k| priority.starts_with(k)), "{priority}");
        println!("graphics priority {priority}");
        assert_eq!(stats.codec, Some(VideoCodec::H264));
        assert!(!stats.backend.is_empty());
        // Without a hardware encoder there is a reason why, and that is not lost.
        assert!(stats.hardware || !stats.error.is_empty());
        assert_eq!(
            (stats.width, stats.height),
            (display.pixel_width & !1, display.pixel_height & !1)
        );

        let begin = Instant::now();
        drop(stream);
        let stopped = begin.elapsed();
        let frames = viewer.lock().frames.len();
        std::thread::sleep(Duration::from_millis(200));
        let got = viewer.lock();
        assert_eq!(got.frames.len(), frames, "a frame after the end");
        assert_eq!(got.failed, [""; 0]);
        assert!(got.frames.iter().all(|f| f.sets || !f.key));
        assert!(got.frames.iter().all(|f| f.raised), "the encoder's thread");
        assert!(rate > 5.0, "only {rate:.1} frames per second");
        say(&format!(
            "video chain {name}: {rate:.1} frames per second, capture to encoded {whole} ms \
             (p50/p95), of these: {steps}; encoder opened in {:.0} ms, first frame after {:.0} \
             ms, stopped in {:.0} ms, {} dropped, {} ({})",
            FILMED.lock().unwrap().opening.as_secs_f64() * 1000.0,
            first.as_secs_f64() * 1000.0,
            stopped.as_secs_f64() * 1000.0,
            stats.frames_dropped,
            stats.backend,
            if stats.hardware {
                "hardware"
            } else {
                &stats.error
            },
        ));
    }

    #[test]
    fn films_the_screen_with_wgc() {
        film_the_screen(CaptureChoice::Wgc, "wgc");
    }

    #[test]
    fn films_the_screen_with_dxgi() {
        film_the_screen(CaptureChoice::Dxgi, "dxgi");
    }

    #[test]
    fn a_display_that_is_not_there_is_a_failure_with_a_reason() {
        // The stream needs the list of displays and waits 3 s for it. In Wine that takes 0.2 s of
        // processor time, which a slow machine may not have for it beside the other tests.
        let name = "a_display_that_is_not_there_is_a_failure_with_a_reason";
        in_two_tries(name, look_for_a_display_that_is_not_there);
    }

    fn look_for_a_display_that_is_not_there() {
        let _turn = one_at_a_time();
        let platform = WindowsPlatform::new(CaptureChoice::Auto, Some(VideoCodec::H264));
        // A first try that came too late has left a thread behind that still asks for the list. It
        // began earlier, so it is done when this is, and does not slow the second try down.
        platform.displays();
        let viewer = Arc::new(Viewer::default());
        // Another thread than that of the tests, which may be a raised one already.
        let settings = settings("DISPLAY99");
        let stream = std::thread::scope(|s| {
            let start = || {
                assert!(!is_raised());
                let stream = platform.start_video(settings, viewer.clone());
                assert!(is_raised(), "this thread also sends the pictures");
                stream
            };
            s.spawn(start).join().unwrap().unwrap()
        });
        viewer.wait("failure", |got| !got.failed.is_empty());
        assert_eq!(viewer.lock().failed, ["DISPLAY99 is gone"]);
        assert_eq!(stream.stats().error, "DISPLAY99 is gone");
        assert!(platform.input("DISPLAY99").is_err());
    }

    #[test]
    fn this_pc_has_a_name_a_display_and_h264() {
        let _turn = one_at_a_time();
        let platform = WindowsPlatform::new(CaptureChoice::Auto, None);
        let name = platform.device_name();
        assert!(!name.is_empty() && !name.contains('\0'), "{name:?}");
        assert!(!platform.displays().is_empty());
        let codecs = platform.codecs();
        assert_eq!(codecs.last(), Some(&VideoCodec::H264));
        let h265 = codecs.contains(&VideoCodec::H265);
        assert_ne!(h265, platform.no_h265().is_some_and(|why| !why.is_empty()));
    }

    #[test]
    fn a_stream_keeps_the_pc_awake() {
        let _turn = one_at_a_time();
        let all = ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;
        // SAFETY: a plain call. It returns the wish that this thread had before.
        let wish = |new| unsafe { SetThreadExecutionState(new) };
        wish(ES_CONTINUOUS);
        let awake = Awake::new();
        assert!(awake.timer, "timeBeginPeriod refused 1 ms");
        assert_eq!(wish(all), all);
        drop(awake);
        assert_eq!(wish(ES_CONTINUOUS), ES_CONTINUOUS);
    }
}
