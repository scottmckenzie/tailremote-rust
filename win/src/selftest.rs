// `tailremote selftest`: tries every part of the video path on this PC and reports how it went.
//
// The report must never tell what is on the screen or whose PC it is. Of captured pictures it
// has only the number, the size and the times, and everything that is converted and encoded is
// a generated pattern.
//
// Threads: the caller's thread only writes the report. Every check runs on a thread of its own
// with a time limit and is left behind when it passes that. The capture check starts one more
// thread for the window it films.

use crate::capture::dxgi::Dxgi;
use crate::capture::wgc::Wgc;
use crate::capture::{Capture, Captured};
use crate::convert::{Converter, create_texture, describe, staging_texture, texture_desc};
use crate::display::{Display, create_device, displays, has_video_support};
use crate::encode::{Encoder, EncoderConfig, Trial, buffer_size};
use crate::policy::{
    BARS, Encoding, Output, Pattern, Works, bt709, check_outputs, closing_line, enough_bits,
    filler, percentile, without_paths,
};
use crate::sys::failed;
use protocol::media::{VideoCodec, has_parameter_sets};
use std::fmt::{self, Display as Text};
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, GdiFlush, GetDC, ReleaseDC,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, UnregisterClassW, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Error, Interface, PCWSTR, w};

const LIST_LIMIT: Duration = Duration::from_secs(10);
const CAPTURE_TIME: Duration = Duration::from_secs(3);
/// How long to wait for a first frame while nothing moves.
const STILL_TIME: Duration = Duration::from_millis(500);
const CAPTURE_LIMIT: Duration = Duration::from_secs(15);
const CONVERT_LIMIT: Duration = Duration::from_secs(10);
const ENCODE_LIMIT: Duration = Duration::from_secs(35);
/// Rounding on the card may differ by one step from ours, and its filter by another.
const COLOUR_TOLERANCE: u8 = 2;

const FRAMES: usize = 240;
/// The frames that must be keyframes: the first, and one in the middle that is asked for.
const KEYS: [usize; 2] = [0, FRAMES / 2];
const BITRATE: u32 = 40_000_000;
const MAX_FPS: u32 = 120;
/// Time for all frames together. Only a slow software encoder comes near it.
const SUBMIT_LIMIT: Duration = Duration::from_secs(20);
const CREDIT_LIMIT: Duration = Duration::from_secs(2);
/// How many frames more to give an encoder that seems to hold some back.
const EXTRA: usize = 4;

/// Runs all checks. True when at least one capture method and one hardware encoder passed.
///
/// Call it once, at the end of the program's life: it changes how crashes are shown.
pub fn run_selftest(report: &mut dyn Write) -> bool {
    note_crashes();
    let mut report = Report {
        out: report,
        started: Instant::now(),
    };
    report.line(&format!(
        "tailremote {} selftest",
        env!("CARGO_PKG_VERSION")
    ));
    report.line(&windows_version());
    let found = report.check("list of displays", LIST_LIMIT, list_displays);

    let mut captured = false;
    let mut encoders = Vec::new();
    let mut compared = Vec::new();
    for target in found.map_or(Vec::new(), |f| f.0) {
        let id = target.id.clone();
        for method in [Method::Wgc, Method::Dxgi] {
            let target = target.clone();
            let result = report.check(
                &format!("capture {} on {id}", method.name()),
                CAPTURE_LIMIT,
                move |log| check_capture(&target, method, log),
            );
            captured |= result.is_some();
        }
        let copy = target.clone();
        report.check(&format!("conversion on {id}"), CONVERT_LIMIT, move |log| {
            check_conversion(&copy, log)
        });
        for codec in [VideoCodec::H265, VideoCodec::H264] {
            let passed = first_that_passes(&mut report, &target, codec, false);
            encoders.push(Encoding {
                name: format!("{} on {id}", codec.as_str()),
                wanted_fps: rates(codec, target.refresh)[0],
                works: passed.as_ref().map(|(run, _)| Works {
                    fps: run.fps,
                    fresh: run.trial.fresh_textures,
                }),
            });
            if let Some((run, encoded)) = passed.filter(|_| !compared.contains(&codec)) {
                compared.push(codec);
                compare_buffer_sizes(&mut report, &target, run, &encoded);
            }
        }
        first_that_passes(&mut report, &target, VideoCodec::H264, true);
    }
    let (passed, line) = closing_line(captured, &encoders);
    report.line(&line);
    passed
}

/// One way to run an encoder.
#[derive(Clone, Copy)]
struct Run {
    codec: VideoCodec,
    software: bool,
    fps: u32,
    trial: Trial,
}

impl Run {
    fn name(&self) -> String {
        let (codec, fps) = (self.codec.as_str(), self.fps);
        match (self.software, self.trial.fresh_textures) {
            (true, _) => format!("{codec} software encoder at {fps} fps"),
            (_, false) => format!("{codec} hardware encoder at {fps} fps with allocator textures"),
            (_, true) => format!("{codec} hardware encoder at {fps} fps with fresh textures"),
        }
    }
}

/// The frame rates to try: the one the program would use, and for H.264 also 60. Its levels limit
/// the pixels per second, and an encoder that keeps to them is not broken.
fn rates(codec: VideoCodec, refresh: u32) -> Vec<u32> {
    let full = refresh.clamp(1, MAX_FPS);
    if codec == VideoCodec::H264 && full > 60 {
        vec![full, 60]
    } else {
        vec![full]
    }
}

/// Checks an encoder the way the program uses it, and only when that fails in other ways, to
/// learn why. The first way that passes ends it.
fn first_that_passes(
    report: &mut Report,
    target: &Target,
    codec: VideoCodec,
    software: bool,
) -> Option<(Run, Encoded)> {
    // The software encoder takes no textures.
    let textures: &[bool] = if software { &[false] } else { &[false, true] };
    for fps in rates(codec, target.refresh) {
        for &fresh_textures in textures {
            let run = Run {
                codec,
                software,
                fps,
                trial: Trial {
                    fresh_textures,
                    ..Trial::default()
                },
            };
            let copy = target.clone();
            let passed = report.check(
                &format!("{} on {}", run.name(), target.id),
                ENCODE_LIMIT,
                move |log| check_encoder(&copy, run, log),
            );
            if let Some(encoded) = passed {
                return Some((run, encoded));
            }
        }
    }
    None
}

/// Repeats the run that passed with the other reading of the buffer size and shows both. Only a
/// measurement: it says neither PASS nor FAIL.
fn compare_buffer_sizes(report: &mut Report, target: &Target, run: Run, bits: &Encoded) {
    let mut other = run;
    other.trial.buffer_in_bytes = true;
    let name = format!(
        "buffer size comparison with {} on {}",
        run.codec.as_str(),
        target.id
    );
    let copy = target.clone();
    let bytes = report.run(&name, ENCODE_LIMIT, move |log| {
        check_encoder(&copy, other, log)
    });
    report.line(&format!("MEASURED {name}:"));
    let size = buffer_size(BITRATE, false);
    report.line(&format!(
        "  {size:8} (half the bitrate): {}",
        bits.figures()
    ));
    let bytes = bytes.map_or_else(|e| format!("no result: {e}"), |b| b.figures());
    let size = buffer_size(BITRATE, true);
    report.line(&format!("  {size:8} (half a second in bytes): {bytes}"));
}

/// Crashes on any thread that are not in the report yet.
static CRASHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Collects crashes for the report. Replaces the usual message, which has a path of the PC that
/// this program was built on.
fn note_crashes() {
    std::panic::set_hook(Box::new(|info| {
        let place = info.location().map_or(String::new(), |l| {
            let file = l.file().rsplit(['/', '\\']).next().unwrap_or_default();
            format!(" at {file}:{}", l.line())
        });
        let text = without_paths(info.payload_as_str().unwrap_or("no reason given"));
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        let crash = format!("thread \"{thread}\" crashed{place}: {text}");
        // For the case that the thread that writes the report is the one that crashed. Not
        // `eprintln`, which crashes itself when there is no console.
        let _ = writeln!(std::io::stderr(), "{crash}");
        CRASHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(crash);
    }));
}

struct Report<'a> {
    out: &'a mut dyn Write,
    started: Instant,
}

impl Report<'_> {
    /// Flushed every time, so the last line is there even when the PC stops working.
    fn line(&mut self, text: &str) {
        let time = self.started.elapsed().as_secs_f64();
        // The caller knows when its file cannot be written; the checks go on regardless.
        let _ = writeln!(self.out, "{time:6.1}s {text}");
        let _ = self.out.flush();
    }

    /// Runs one check and says PASS or FAIL. None when it failed.
    fn check<T: Text + Send + 'static>(
        &mut self,
        name: &str,
        limit: Duration,
        body: impl FnOnce(&Log<T>) -> Result<T, String> + Send + 'static,
    ) -> Option<T> {
        let result = self.run(name, limit, body);
        match &result {
            Ok(text) => self.line(&format!("PASS {name}: {text}")),
            Err(text) => self.line(&format!("FAIL {name}: {text}")),
        }
        result.ok()
    }

    /// Runs `body` on its own thread and leaves it behind after `limit`.
    fn run<T: Send + 'static>(
        &mut self,
        name: &str,
        limit: Duration,
        body: impl FnOnce(&Log<T>) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        self.line(&format!("starting {name}"));
        let (sender, news) = mpsc::channel();
        let started = std::thread::Builder::new()
            .name("check".into())
            .spawn(move || {
                let log = Log(sender);
                let result = catch_unwind(AssertUnwindSafe(|| body(&log)))
                    .unwrap_or_else(|_| Err("the check crashed, see above".into()));
                let _ = log.0.send(News::Done(result));
            });
        let result = match started {
            Err(e) => Err(format!("cannot start a thread: {e}")),
            Ok(_) => {
                let deadline = Instant::now() + limit;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match news.recv_timeout(left) {
                        Ok(News::Line(text)) => self.line(&format!("  {text}")),
                        // The thread is not joined: its end runs clean-up code of the driver,
                        // which could block.
                        Ok(News::Done(result)) => break result,
                        Err(RecvTimeoutError::Disconnected) => {
                            break Err("the check ended without a result".into());
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            break Err(format!(
                                "not finished after {} s, so Windows or the driver does not respond",
                                limit.as_secs()
                            ));
                        }
                    }
                }
            }
        };
        let crashes = std::mem::take(&mut *CRASHES.lock().unwrap_or_else(PoisonError::into_inner));
        for crash in crashes {
            self.line(&format!("  {crash}"));
        }
        result
    }
}

enum News<T> {
    Line(String),
    Done(Result<T, String>),
}

/// Extra lines from a running check.
struct Log<T>(mpsc::Sender<News<T>>);

impl<T> Log<T> {
    fn line(&self, text: String) {
        // After a timeout nobody listens any more.
        let _ = self.0.send(News::Line(text));
    }
}

/// What a check needs to know about a display. It looks the display up again itself because the
/// Windows objects belong to the thread that got them.
#[derive(Clone)]
struct Target {
    id: String,
    width: u32,
    height: u32,
    refresh: u32,
}

impl Target {
    fn new(d: &Display) -> Self {
        Self {
            id: d.info.id.clone(),
            // Video needs even sizes.
            width: d.info.pixel_width & !1,
            height: d.info.pixel_height & !1,
            refresh: d.info.refresh_rate,
        }
    }
}

/// What the list of displays gives to the other checks.
struct Found(Vec<Target>);

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} found", self.0.len())
    }
}

fn list_displays(log: &Log<Found>) -> Result<Found, String> {
    let found = displays();
    for d in &found {
        log.line(describe_display(d));
        // A device that cannot be made at all is for the checks to report.
        if create_device(&d.adapter).is_ok_and(|device| !has_video_support(&device)) {
            log.line(format!(
                "{}: this card has no video support, so there is no hardware encoding on it",
                d.info.id
            ));
        }
    }
    if found.is_empty() {
        return Err("Windows reports none".into());
    }
    Ok(Found(found.iter().map(Target::new).collect()))
}

fn find(id: &str) -> Result<Display, String> {
    displays()
        .into_iter()
        .find(|d| d.info.id == id)
        .ok_or_else(|| format!("{id} is gone"))
}

fn windows_version() -> String {
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: the pointer is to a live local with its size filled in. Unlike GetVersionEx it tells
    // the truth to programs without a manifest.
    let status = unsafe { RtlGetVersion(&mut info) };
    if status.is_err() {
        return format!("Windows version unknown: RtlGetVersion 0x{:08X}", status.0);
    }
    // Windows 11 still calls itself 10.0.
    let name = match (info.dwMajorVersion, info.dwBuildNumber) {
        (10, 22000..) => "11",
        (10, _) => "10",
        _ => "",
    };
    format!(
        "Windows {name} ({}.{}.{})",
        info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
    )
}

fn describe_display(d: &Display) -> String {
    let i = &d.info;
    format!(
        "{}: {}x{} at {} Hz{}, HDR {}, {}, driver {}",
        i.id,
        i.pixel_width,
        i.pixel_height,
        i.refresh_rate,
        if i.primary { ", primary" } else { "" },
        d.hdr()
            .map_or("unknown", |on| if on { "on" } else { "off" }),
        without_paths(&i.gpu),
        driver_version(&d.adapter),
    )
}

fn driver_version(adapter: &IDXGIAdapter1) -> String {
    // SAFETY: the pointer is to a constant interface id.
    match unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) } {
        Ok(v) => {
            let part = |shift: u32| (v >> shift) & 0xffff;
            format!("{}.{}.{}.{}", part(48), part(32), part(16), part(0))
        }
        Err(e) => format!("unknown ({})", failed("CheckInterfaceSupport", &e)),
    }
}

fn ms(time: Option<Duration>) -> String {
    time.map_or("-".into(), |t| {
        format!("{:.1} ms", t.as_secs_f64() * 1000.0)
    })
}

/// Drops something that must not take long and says so when it does.
fn close<T>(log: &Log<T>, what: &str, value: impl Sized) {
    let started = Instant::now();
    drop(value);
    let took = started.elapsed();
    if took > Duration::from_millis(500) {
        log.line(format!("closing the {what} took {}", ms(Some(took))));
    }
}

#[derive(Clone, Copy)]
enum Method {
    Wgc,
    Dxgi,
}

impl Method {
    fn name(self) -> &'static str {
        match self {
            Method::Wgc => "wgc",
            Method::Dxgi => "dxgi",
        }
    }

    fn open(self, id: &str, log: &Log<String>) -> Result<Opened, String> {
        let display = find(id)?;
        let device = create_device(&display.adapter)?;
        Ok(match self {
            Method::Wgc => {
                let wgc = Wgc::open(&display, &device, false)?;
                for refusal in wgc.refused() {
                    log.line(format!("not available: {refusal}"));
                }
                Opened::Wgc(wgc)
            }
            Method::Dxgi => Opened::Dxgi(Dxgi::open(&display, &device)?),
        })
    }
}

enum Opened {
    Wgc(Wgc),
    Dxgi(Dxgi),
}

impl Opened {
    fn next(&mut self, wait: Duration) -> Result<Captured, String> {
        match self {
            Opened::Wgc(c) => c.next(wait),
            Opened::Dxgi(c) => c.next(wait),
        }
    }

    /// Closes the capture. For duplication, tells first what Windows said about its first frame.
    fn close(self, log: &Log<String>, when: &str) {
        if let Opened::Dxgi(dxgi) = &self {
            log.line(match dxgi.first() {
                Some(first) => format!(
                    "first acquired frame {when}: present time zero: {}, AccumulatedFrames {}",
                    yes_no(first.present_time_zero),
                    first.accumulated_frames
                ),
                None => format!("first acquired frame {when}: none came"),
            });
        }
        close(log, "capture", self);
    }
}

fn yes_no(yes: bool) -> &'static str {
    if yes { "yes" } else { "no" }
}

/// Looks at duplication's first frame while nothing moves. The test window would hide what
/// happens then. Only for information, so an error here is no failure.
fn look_at_still_desktop(target: &Target, log: &Log<String>) {
    // Let the console finish drawing the line before this one.
    std::thread::sleep(STILL_TIME);
    let looked = Method::Dxgi.open(&target.id, log).and_then(|mut capture| {
        let result = capture.next(STILL_TIME);
        capture.close(log, "without the test window");
        result.map(drop)
    });
    if let Err(e) = looked {
        log.line(format!("without the test window: {e}"));
    }
}

fn check_capture(target: &Target, method: Method, log: &Log<String>) -> Result<String, String> {
    if let Method::Dxgi = method {
        look_at_still_desktop(target, log);
    }
    let window = Animation::start(target.id.clone())?;
    let mut started = Instant::now();
    let mut capture = match (method, method.open(&target.id, log)) {
        // Windows allows a program one duplication per display, and the one from before may not
        // be released yet.
        (Method::Dxgi, Err(e)) => {
            log.line(format!("trying once more after: {e}"));
            std::thread::sleep(Duration::from_secs(1));
            started = Instant::now();
            method.open(&target.id, log)?
        }
        (_, opened) => opened?,
    };
    let mut ages = Vec::new();
    let (mut first, mut last) = (None, None);
    let (mut empty, mut reopened) = (0, 0);
    let mut size = (0, 0);
    while started.elapsed() < CAPTURE_TIME {
        match capture.next(Duration::from_millis(100))? {
            Captured::Frame {
                texture,
                captured_at,
            } => {
                let now = Instant::now();
                ages.push(now.saturating_duration_since(captured_at));
                first.get_or_insert(now);
                last = Some(now);
                let desc = describe(&texture);
                size = (desc.Width, desc.Height);
            }
            Captured::Nothing => empty += 1,
            Captured::Recreate => {
                reopened += 1;
                if reopened > 5 {
                    return Err("the capture asks to be opened again and again".into());
                }
                capture.close(log, "with the test window");
                // The display may be in the middle of a change.
                std::thread::sleep(Duration::from_millis(300));
                capture = method.open(&target.id, log)?;
            }
        }
    }
    capture.close(log, "with the test window");
    close(log, "window", window);
    log.line(format!(
        "{empty} waits without a frame, opened again {reopened} times"
    ));
    let (Some(first), Some(last)) = (first, last) else {
        return Err(format!("no frame in {} s", CAPTURE_TIME.as_secs()));
    };
    let seconds = (last - first).as_secs_f64();
    let rate = if seconds > 0.0 {
        (ages.len() - 1) as f64 / seconds
    } else {
        0.0
    };
    Ok(format!(
        "{} frames of {}x{}, {rate:.1} per second on a {} Hz display, age p50 {} p95 {}, first after {}",
        ages.len(),
        size.0,
        size.1,
        target.refresh,
        ms(percentile(&ages, 50)),
        ms(percentile(&ages, 95)),
        ms(Some(first - started)),
    ))
}

/// A small window that changes with every refresh of the display, so there is something to
/// capture. Closes when dropped.
struct Animation {
    stop: Arc<AtomicBool>,
    stopped: mpsc::Receiver<()>,
}

impl Animation {
    fn start(id: String) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, is_ready) = mpsc::channel();
        let (done, stopped) = mpsc::channel::<()>();
        let stop_flag = stop.clone();
        std::thread::Builder::new()
            .name("window".into())
            .spawn(move || {
                if let Err(e) = animate(&id, &ready, &stop_flag) {
                    let _ = ready.send(Err(e));
                }
                drop(done);
            })
            .map_err(|e| format!("cannot start the window thread: {e}"))?;
        let window = Self { stop, stopped };
        is_ready
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "the test window did not open within 5 s")??;
        Ok(window)
    }
}

impl Drop for Animation {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Ends when the thread drops its end, or after the limit.
        let _ = self.stopped.recv_timeout(Duration::from_secs(1));
    }
}

const WINDOW_CLASS: PCWSTR = w!("tailremote-selftest");
const WINDOW: (i32, i32) = (320, 180);
const BLOCK: i32 = 60;

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: passes on exactly what Windows gave us.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// The window thread. It makes the window, serves its messages and draws, because Windows ties
/// all of that to one thread.
fn animate(
    id: &str,
    ready: &mpsc::Sender<Result<(), String>>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let display = find(id)?;
    // SAFETY: no name means this program, which stays loaded.
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| failed("GetModuleHandleW", &e))?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };
    // SAFETY: the struct is a live local, its name is a constant and `window_proc` never goes away.
    if unsafe { RegisterClassW(&class) } == 0 {
        let error = Error::from_thread();
        // Left over from a window thread that did not end in time.
        if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
            return Err(failed("RegisterClassW", &error));
        }
    }
    // SAFETY: the class is registered and nothing is passed that has to outlive the call.
    let window = unsafe {
        CreateWindowExW(
            // On top, but without taking the keyboard or a place in the taskbar.
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            WINDOW_CLASS,
            w!("tailremote selftest"),
            WS_POPUP,
            display.bounds.left + 40,
            display.bounds.top + 40,
            WINDOW.0,
            WINDOW.1,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(|e| failed("CreateWindowExW", &e))?;
    // SAFETY: the window is ours. The result only tells whether it was visible before.
    let _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
    let mut step = 0;
    let mut announced = false;
    while !stop.load(Ordering::Relaxed) {
        let mut message = MSG::default();
        // SAFETY: `message` is a live local, filled before it is dispatched, and the window
        // belongs to this thread.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
        draw(window, step);
        step += 1;
        if !announced {
            announced = true;
            let _ = ready.send(Ok(()));
        }
        // SAFETY: a plain call on a live interface.
        if unsafe { display.output.WaitForVBlank() }.is_err() {
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    // SAFETY: the window and the class are ours, and this is the thread that made them.
    unsafe {
        let _ = DestroyWindow(window);
        let _ = UnregisterClassW(WINDOW_CLASS, Some(instance.into()));
    }
    Ok(())
}

/// A light block that slides over a dark window.
fn draw(window: HWND, step: i32) {
    const DARK: COLORREF = COLORREF(0x0040_3020);
    const LIGHT: COLORREF = COLORREF(0x0000_C0F0);
    let left = step * 4 % (WINDOW.0 - BLOCK);
    // Three parts side by side: painting one over the other would flicker.
    let parts = [
        (0, left, DARK),
        (left, left + BLOCK, LIGHT),
        (left + BLOCK, WINDOW.0, DARK),
    ];
    // SAFETY: the window belongs to this thread. The device context and each brush are released
    // here, after their last use, and FillRect only reads the live local rectangle.
    unsafe {
        let context = GetDC(Some(window));
        for (left, right, colour) in parts {
            let area = RECT {
                left,
                top: 0,
                right,
                bottom: WINDOW.1,
            };
            let brush = CreateSolidBrush(colour);
            FillRect(context, &area, brush);
            let _ = DeleteObject(brush.into());
        }
        ReleaseDC(Some(window), context);
        // GDI collects commands; the desktop must see them before the next refresh.
        let _ = GdiFlush();
    }
}

/// The generated picture on the graphics card.
struct Picture {
    pattern: Pattern,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    width: u32,
}

impl Picture {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, String> {
        let pattern = Pattern::new(width, height);
        let texture = create_texture(
            device,
            &texture_desc(
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ),
        )?;
        // SAFETY: a plain call on a live interface.
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| failed("GetImmediateContext", &e))?;
        let picture = Self {
            pattern,
            context,
            texture,
            width,
        };
        picture.upload(&picture.pattern.base(), 0, height);
        Ok(picture)
    }

    /// Replaces the moving part.
    fn show(&self, frame: usize) {
        let (top, rows) = self.pattern.strip_rows();
        self.upload(self.pattern.strip(frame), top, rows);
    }

    fn upload(&self, pixels: &[u8], top: u32, rows: u32) {
        let row = self.width * 4;
        assert!(pixels.len() >= row as usize * rows as usize);
        let area = D3D11_BOX {
            left: 0,
            top,
            front: 0,
            right: self.width,
            bottom: top + rows,
            back: 1,
        };
        // SAFETY: the area lies inside the texture, and `pixels` has `rows` rows of `row` bytes,
        // checked above. Direct3D copies them before returning.
        unsafe {
            self.context.UpdateSubresource(
                &self.texture,
                0,
                Some(&area),
                pixels.as_ptr().cast(),
                row,
                0,
            );
        }
    }
}

fn check_conversion(target: &Target, log: &Log<String>) -> Result<String, String> {
    let (width, height) = (target.width, target.height);
    let device = create_device(&find(&target.id)?.adapter)?;
    let picture = Picture::new(&device, width, height)?;
    let mut converter = Converter::new(&device, width, height)?;
    let nv12 = converter.convert(&picture.texture)?;
    let staging = staging_texture(&device, width, height)?;
    let context = &picture.context;
    // SAFETY: both textures belong to this device and have the same size, format and level.
    unsafe { context.CopyResource(&staging, nv12) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: a staging texture made for reading; `mapped` is a live local.
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| failed("Map", &e))?;
    let pitch = mapped.RowPitch as usize;
    let found: Vec<[u8; 3]> = (0..BARS.len())
        .map(|bar| {
            let (x, y) = picture.pattern.bar_centre(bar);
            let (x, y) = (x as usize, y as usize);
            let chroma = pitch * (height as usize + y / 2) + x;
            // SAFETY: mapped NV12 is height rows of luma, then height / 2 rows of chroma pairs,
            // each `pitch` bytes long. The bar's centre is inside the picture and x is even, so
            // all three bytes are inside that memory.
            unsafe {
                let start = mapped.pData.cast::<u8>().cast_const();
                [
                    start.add(pitch * y + x).read(),
                    start.add(chroma).read(),
                    start.add(chroma + 1).read(),
                ]
            }
        })
        .collect();
    // SAFETY: balances the Map above; `mapped` is not used any more.
    unsafe { context.Unmap(&staging, 0) };

    let mut difference = 0;
    for (rgb, found) in BARS.into_iter().zip(found) {
        let expected = bt709(rgb);
        log.line(format!(
            "RGB {rgb:?}: expected YCbCr {expected:?}, found {found:?}"
        ));
        for (e, f) in expected.into_iter().zip(found) {
            difference = difference.max(e.abs_diff(f));
        }
    }
    if difference > COLOUR_TOLERANCE {
        return Err(format!(
            "colours are off by up to {difference} steps of 255"
        ));
    }
    Ok(format!(
        "{width}x{height}, largest colour difference {difference} of 255"
    ))
}

/// One encoder output.
struct Got {
    captured_at: Instant,
    encoded_at: Instant,
    key: bool,
    parameter_sets: bool,
    bytes: usize,
    /// How many of the bytes only fill up the bitrate.
    filler: usize,
    /// The first bytes, to see what is wrong when it is not a proper stream.
    head: Vec<u8>,
}

/// What one run of an encoder showed.
struct Encoded {
    summary: String,
    megabits: f64,
    first_bytes: usize,
    largest_later: usize,
    p50: Option<Duration>,
    p95: Option<Duration>,
    /// As the driver reports it.
    reported_buffer: Result<u32, String>,
}

impl fmt::Display for Encoded {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

impl Encoded {
    /// For comparing two runs.
    fn figures(&self) -> String {
        format!(
            "{:.1} Mbit/s, first keyframe {} kB, largest later frame {} kB, p50 {}, p95 {}, {}",
            self.megabits,
            self.first_bytes / 1000,
            self.largest_later / 1000,
            ms(self.p50),
            ms(self.p95),
            match &self.reported_buffer {
                Ok(size) => format!("driver reports buffer size {size}"),
                Err(e) => format!("driver does not report its buffer size ({e})"),
            }
        )
    }
}

fn check_encoder(target: &Target, run: Run, log: &Log<Encoded>) -> Result<Encoded, String> {
    let (width, height) = (target.width, target.height);
    let Run {
        codec,
        software,
        fps,
        trial,
    } = run;
    let device = create_device(&find(&target.id)?.adapter)?;
    let picture = Picture::new(&device, width, height)?;
    let mut converter = Converter::new(&device, width, height)?;

    let got: Arc<Mutex<Vec<Got>>> = Arc::default();
    let sink = got.clone();
    let config = EncoderConfig {
        device,
        codec,
        software,
        width,
        height,
        fps,
        bitrate: BITRATE,
    };
    let encoder = Encoder::open_trial(
        config,
        trial,
        Box::new(move |f| {
            let head = &f.data[..f.data.len().min(4096)];
            let got = Got {
                captured_at: f.captured_at,
                encoded_at: f.encoded_at,
                key: f.key,
                parameter_sets: f.key && has_parameter_sets(codec, head),
                bytes: f.data.len(),
                filler: filler(codec, &f.data),
                head: head[..head.len().min(16)].to_vec(),
            };
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(got);
        }),
    )?;
    log.line(format!("encoder: {}", without_paths(encoder.name())));
    log.line(format!("profile: {}", encoder.profile()));
    let refused = encoder.refused();
    for refusal in &refused {
        log.line(format!("refused setting: {refusal}"));
    }

    let count = || got.lock().unwrap_or_else(PoisonError::into_inner).len();
    let mut submitted = Vec::new();
    let interval = Duration::from_secs(1) / fps;
    let started = Instant::now();
    let mut submit = |frame: usize, submitted: &mut Vec<Instant>| {
        let context = |e| format!("{e}; {frame} frames went in and {} came out", count());
        wait_for_credit(&encoder).map_err(context)?;
        picture.show(frame);
        let nv12 = converter.convert(&picture.texture)?;
        let now = Instant::now();
        encoder
            .submit(nv12, now, KEYS.contains(&frame))
            .map_err(context)?;
        submitted.push(now);
        Ok::<(), String>(())
    };
    for frame in 0..FRAMES {
        let due = started + interval * frame as u32;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        submit(frame, &mut submitted)?;
        if frame + 1 < FRAMES && started.elapsed() > SUBMIT_LIMIT {
            return Err(format!(
                "too slow: only {} of {FRAMES} frames in {} s",
                frame + 1,
                SUBMIT_LIMIT.as_secs()
            ));
        }
    }
    let took = started.elapsed();

    // An encoder that holds frames back only gives them up when it gets more.
    wait_for_outputs(&count);
    let mut extra = 0;
    while count() < FRAMES && extra < EXTRA {
        submit(FRAMES + extra, &mut submitted)?;
        extra += 1;
        wait_for_outputs(&count);
    }
    let error = encoder.error();
    let reported_buffer = encoder.reported_buffer_size();
    // What it only refused while running, such as a keyframe on request.
    for refusal in encoder.refused().iter().filter(|r| !refused.contains(r)) {
        log.line(format!("refused setting: {refusal}"));
    }
    close(log, "encoder", encoder);
    if let Some(error) = error {
        return Err(error);
    }

    let got = std::mem::take(&mut *got.lock().unwrap_or_else(PoisonError::into_inner));
    let frame_of = |g: &Got| submitted.iter().position(|s| *s == g.captured_at);
    // Leave out what came of the extra frames.
    let got: Vec<Got> = got
        .into_iter()
        .filter(|g| frame_of(g).is_none_or(|f| f < FRAMES))
        .collect();
    if extra > 0 && got.len() == FRAMES {
        log.line(format!("holds back {extra} frames until it gets more"));
    }
    let outputs: Vec<Output> = got
        .iter()
        .map(|g| Output {
            frame: frame_of(g),
            key: g.key,
            parameter_sets: g.parameter_sets,
        })
        .collect();
    let times: Vec<Duration> = got
        .iter()
        .map(|g| g.encoded_at.saturating_duration_since(g.captured_at))
        .collect();
    let bytes: usize = got.iter().map(|g| g.bytes).sum();
    let filler: usize = got.iter().map(|g| g.filler).sum();
    let largest = got.iter().max_by_key(|g| g.bytes);
    let keys: Vec<String> = got
        .iter()
        .zip(&outputs)
        .filter(|(g, _)| g.key)
        .map(|(g, o)| {
            let frame = o.frame.map_or("?".into(), |f| f.to_string());
            format!("{frame} ({} kB)", g.bytes / 1000)
        })
        .collect();
    log.line(format!(
        "first output is a keyframe: {}, with parameter sets: {}",
        yes_no(got.first().is_some_and(|g| g.key)),
        yes_no(got.first().is_some_and(|g| g.parameter_sets)),
    ));
    log.line(format!(
        "keyframes: {}; largest frame {} kB; longest time {}",
        if keys.is_empty() {
            "none".into()
        } else {
            keys.join(", ")
        },
        largest.map_or(0, |g| g.bytes / 1000),
        ms(percentile(&times, 100)),
    ));
    if filler > 0 {
        log.line(format!(
            "{} % of all bytes are filler",
            filler * 100 / bytes.max(1)
        ));
    }
    let megabits = bytes as f64 * 8.0 / took.as_secs_f64() / 1e6;
    let (p50, p95) = (percentile(&times, 50), percentile(&times, 95));
    let summary = format!(
        "{width}x{height} at {:.1} of {fps} frames per second, time p50 {} p95 {}, {:.1} of {} Mbit/s",
        FRAMES as f64 / took.as_secs_f64(),
        ms(p50),
        ms(p95),
        megabits,
        BITRATE / 1_000_000,
    );
    check_outputs(FRAMES, &KEYS, &outputs).map_err(|e| {
        let head = got.first().map_or(&[][..], |g| &g.head);
        format!("{e}; {summary}; the first output starts with {head:02X?}")
    })?;
    enough_bits(bytes - filler, FRAMES, BITRATE, fps).map_err(|e| format!("{e}; {summary}"))?;
    Ok(Encoded {
        summary,
        megabits,
        first_bytes: got.first().map_or(0, |g| g.bytes),
        largest_later: got.iter().skip(1).map(|g| g.bytes).max().unwrap_or(0),
        p50,
        p95,
        reported_buffer,
    })
}

fn wait_for_credit(encoder: &Encoder) -> Result<(), String> {
    let deadline = Instant::now() + CREDIT_LIMIT;
    while encoder.credits() == 0 {
        if let Some(error) = encoder.error() {
            return Err(error);
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the encoder wanted no frame for {} s",
                CREDIT_LIMIT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    Ok(())
}

/// Waits until all frames are out, or until none has come for a while.
fn wait_for_outputs(count: &dyn Fn() -> usize) {
    let mut seen = count();
    let mut since = Instant::now();
    while seen < FRAMES && since.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(5));
        let now = count();
        if now != seen {
            seen = now;
            since = Instant::now();
        }
    }
}
