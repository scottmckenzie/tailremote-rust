// `tailremote flash`: a full-screen window that turns black or white on each left button press.
// The click-delay script (tools/click-latency.js) watches the streamed picture of it, so the
// window must change as soon as the press reaches it and do nothing else: no animation, no
// double-click handling (a second press of a double click is a press too). Its one timer repaints
// the present colour for a short while after the start and then ends, so that nothing happens
// while a delay is measured.

use crate::sys::failed;
use std::cell::Cell;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, EndPaint, FillRect, GdiFlush, GetStockObject, HBRUSH, InvalidateRect,
    PAINTSTRUCT, UpdateWindow, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, HWND_TOPMOST, KillTimer, MSG, PostQuitMessage, RegisterClassW, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SetCursor, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, UnregisterClassW, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_TOPMOST,
    WS_POPUP,
};
use windows::core::{Error, PCWSTR, w};

#[cfg(test)]
use std::sync::atomic::{AtomicU32, Ordering};

const CLASS: PCWSTR = w!("tailremote-flash");

// On real Windows the first paint is sometimes lost: WM_PAINT runs, and the window still shows
// what was on the screen before it, until something invalidates it again. Nothing would. So the
// window repaints itself, 2 s long, which holds whether the paint came before the desktop had
// the window's surface or was dropped for another passing reason. A repaint in the same colour
// changes no pixel.
const REPAINT_TIMER: usize = 1;
const REPAINT_EVERY_MS: u32 = 100;
const REPAINTS: u32 = 20;

/// How many presses have changed the colour. The tests count with it.
#[cfg(test)]
static PRESSES: AtomicU32 = AtomicU32::new(0);
/// How often the window was painted, for a test that cannot find the colour to say.
#[cfg(test)]
static PAINTS: AtomicU32 = AtomicU32::new(0);
/// How often the timer repainted.
#[cfg(test)]
static TICKS: AtomicU32 = AtomicU32::new(0);
/// What the first and the latest paint got from Windows.
#[cfg(test)]
static PAINTED: std::sync::Mutex<[String; 2]> =
    std::sync::Mutex::new([String::new(), String::new()]);

thread_local! {
    // The window belongs to the thread that runs `run_flash`, and so does this.
    static WHITE: Cell<bool> = const { Cell::new(false) };
    static REPAINTED: Cell<u32> = const { Cell::new(0) };
}

/// Opens the window and serves it until Esc is pressed.
pub fn run_flash() -> Result<(), String> {
    // SAFETY: no name means this program, which stays loaded.
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| failed("GetModuleHandleW", &e))?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: the struct is a live local, its name is a constant and `window_proc` never goes away.
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(failed("RegisterClassW", &Error::from_thread()));
    }
    WHITE.set(false);
    REPAINTED.set(0);
    #[cfg(test)]
    {
        PRESSES.store(0, Ordering::SeqCst);
        PAINTS.store(0, Ordering::SeqCst);
        TICKS.store(0, Ordering::SeqCst);
        *PAINTED.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    }
    let result = serve(instance.into());
    // SAFETY: this thread made the class, and its window is gone.
    let _ = unsafe { UnregisterClassW(CLASS, Some(instance.into())) };
    result
}

fn serve(instance: HINSTANCE) -> Result<(), String> {
    // The program is DPI-aware (`init`), so these are real pixels.
    // SAFETY: plain calls without arguments that point anywhere.
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    // SAFETY: the class is registered and nothing is passed that has to outlive the call.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            CLASS,
            w!("tailremote flash"),
            WS_POPUP,
            0,
            0,
            width,
            height,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .map_err(|e| failed("CreateWindowExW", &e))?;
    // SAFETY: the window is ours and these calls run on its thread. Windows may refuse the
    // foreground or the focus; the window is still on top then, and the user can click it.
    unsafe {
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(Some(window));
        let _ = UpdateWindow(window);
        // Without a timer the window is as good as before, so a refusal is no error.
        SetTimer(Some(window), REPAINT_TIMER, REPAINT_EVERY_MS, None);
    }
    let mut message = MSG::default();
    loop {
        // SAFETY: `message` is a live local, filled before it is used.
        match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
            0 => return Ok(()),
            -1 => return Err(failed("GetMessageW", &Error::from_thread())),
            _ => {
                // SAFETY: the message was just filled in by GetMessageW.
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

/// Paints the whole window now, inside the present message, and not when the queue happens to
/// be empty.
fn repaint(window: HWND) {
    // SAFETY: plain calls on a window of this thread.
    unsafe {
        let _ = InvalidateRect(Some(window), None, false);
        let _ = UpdateWindow(window);
    }
}

/// For the tests: what Windows made of one paint, read before the paint ends.
#[cfg(test)]
fn record(context: HDC, filled: i32, paint: &PAINTSTRUCT, area: &RECT) {
    // SAFETY: the context is the live one of this paint.
    let pixel = unsafe { GetPixel(context, area.right / 2, area.bottom / 2) }.0;
    let what = format!(
        "BeginPaint {}, FillRect {filled}, rcPaint {:?}, pixel after the fill {pixel:08x}",
        if context.0.is_null() { "failed" } else { "ok" },
        paint.rcPaint,
    );
    let mut painted = PAINTED.lock().unwrap_or_else(|e| e.into_inner());
    if painted[0].is_empty() {
        painted[0] = what.clone();
    }
    painted[1] = what;
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_LBUTTONDOWN => {
            WHITE.set(!WHITE.get());
            #[cfg(test)]
            PRESSES.fetch_add(1, Ordering::SeqCst);
            repaint(window);
            LRESULT(0)
        }
        // Timer messages wait until no input is queued, so a press is never held up by one.
        WM_TIMER if wparam.0 == REPAINT_TIMER => {
            repaint(window);
            REPAINTED.set(REPAINTED.get() + 1);
            #[cfg(test)]
            TICKS.fetch_add(1, Ordering::SeqCst);
            if REPAINTED.get() >= REPAINTS {
                // SAFETY: the timer of our own window.
                let _ = unsafe { KillTimer(Some(window), REPAINT_TIMER) };
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let mut area = RECT::default();
            // SAFETY: the window is ours; `paint` and `area` are live locals, and the device
            // context is given back by EndPaint. A stock brush is not ours to delete.
            unsafe {
                let context = BeginPaint(window, &mut paint);
                let _ = GetClientRect(window, &mut area);
                let stock = if WHITE.get() {
                    WHITE_BRUSH
                } else {
                    BLACK_BRUSH
                };
                let _filled = FillRect(context, &area, HBRUSH(GetStockObject(stock).0));
                #[cfg(test)]
                record(context, _filled, &paint, &area);
                let _ = EndPaint(window, &paint);
                // GDI collects commands; the desktop must see them now.
                let _ = GdiFlush();
            }
            // Counted when done, so that a test that sees the count can read the colour.
            #[cfg(test)]
            PAINTS.fetch_add(1, Ordering::SeqCst);
            LRESULT(0)
        }
        // The whole window is painted in WM_PAINT. Erasing first would flash.
        WM_ERASEBKGND => LRESULT(1),
        // The pointer would sit in the spot that is measured.
        WM_SETCURSOR => {
            // SAFETY: no cursor means none is shown.
            let _ = unsafe { SetCursor(None) };
            LRESULT(1)
        }
        WM_KEYDOWN if wparam.0 == usize::from(VK_ESCAPE.0) => {
            // SAFETY: the window is ours and this is its thread.
            let _ = unsafe { DestroyWindow(window) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends the loop of this thread.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: passes on exactly what Windows gave us.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
use windows::Win32::Graphics::Gdi::{GetPixel, HDC};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patience::PATIENCE;
    use crate::testing::one_at_a_time;
    use std::io::Write as _;
    use std::sync::{MutexGuard, PoisonError};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        BITSPIXEL, GetClipBox, GetDC, GetDeviceCaps, GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY,
        MONITORINFO, MonitorFromPoint, ReleaseDC,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindowLongW,
        GetWindowRect, IsWindow, IsWindowVisible, PostMessageW, SendMessageW, WS_EX_TOPMOST,
        WindowFromPoint,
    };

    const BLACK: u32 = 0x0000_0000;
    const WHITE_PIXEL: u32 = 0x00FF_FFFF;

    struct Flash {
        thread: Option<JoinHandle<Result<(), String>>>,
        window: HWND,
        /// Flash windows share a class name and the press counter.
        _turn: MutexGuard<'static, ()>,
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < PATIENCE, "gave up waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    impl Flash {
        fn start() -> Flash {
            let turn = one_at_a_time();
            let thread = thread::spawn(run_flash);
            let mut window = HWND::default();
            wait_for("the window", || {
                assert!(
                    !thread.is_finished(),
                    "run_flash ended before its window was there"
                );
                // SAFETY: a constant class name and no title.
                window = unsafe { FindWindowW(CLASS, PCWSTR::null()) }.unwrap_or_default();
                // SAFETY: a plain call; a stale handle only gives false.
                !window.0.is_null() && unsafe { IsWindowVisible(window) }.as_bool()
            });
            Flash {
                thread: Some(thread),
                window,
                _turn: turn,
            }
        }

        fn rect(&self) -> RECT {
            let mut rect = RECT::default();
            // SAFETY: `rect` is a live local.
            unsafe { GetWindowRect(self.window, &mut rect) }.expect("GetWindowRect");
            rect
        }

        fn centre(&self) -> (i32, i32) {
            let rect = self.rect();
            ((rect.right - rect.left) / 2, (rect.bottom - rect.top) / 2)
        }

        /// The colour the window shows at (x, y), read back from the window.
        fn pixel(&self, x: i32, y: i32) -> u32 {
            // SAFETY: the context is released after its one use.
            unsafe {
                let context = GetDC(Some(self.window));
                let colour = GetPixel(context, x, y).0;
                ReleaseDC(Some(self.window), context);
                colour
            }
        }

        fn press(&self) {
            let (x, y) = self.centre();
            let at = LPARAM((y as isize) << 16 | (x as isize & 0xFFFF));
            // SAFETY: a plain call on a window of this program.
            unsafe { PostMessageW(Some(self.window), WM_LBUTTONDOWN, WPARAM(1), at) }
                .expect("PostMessageW");
        }

        fn wait_for_pixel(&self, x: i32, y: i32, colour: u32) {
            let start = Instant::now();
            loop {
                let read = self.pixel(x, y);
                if read == colour {
                    return;
                }
                assert!(
                    start.elapsed() < PATIENCE,
                    "gave up waiting for the colour {colour:06x} at {x},{y}; {}",
                    self.state(x, y, read)
                );
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn wait_for_centre(&self, colour: u32) {
            let (x, y) = self.centre();
            self.wait_for_pixel(x, y, colour);
        }

        /// Everything that could tell why a colour is not the one expected. `ffffffff` is
        /// CLR_INVALID: GetPixel could not read, for one because (x, y) is outside the clip box.
        fn state(&self, x: i32, y: i32, read: u32) -> String {
            let window = self.window;
            let (mut frame, mut client, mut clip) = Default::default();
            let mut cloaked = 0u32;
            let mut class = [0u16; 64];
            let painted = PAINTED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            // SAFETY: every pointer is to a live local of the size that is passed, each device
            // context is released after its use, and the rest are plain calls.
            unsafe {
                let _ = GetWindowRect(window, &mut frame);
                let _ = GetClientRect(window, &mut client);
                let context = GetDC(Some(window));
                let region = GetClipBox(context, &mut clip).0;
                let corner = GetPixel(context, 0, 0).0;
                ReleaseDC(Some(window), context);
                let screen = GetDC(None);
                let shown = GetPixel(screen, frame.left + x, frame.top + y).0;
                let depth = GetDeviceCaps(Some(screen), BITSPIXEL);
                ReleaseDC(None, screen);
                let cloak = DwmGetWindowAttribute(
                    window,
                    DWMWA_CLOAKED,
                    (&raw mut cloaked).cast(),
                    size_of::<u32>() as u32,
                );
                let top = WindowFromPoint(POINT {
                    x: frame.left + x,
                    y: frame.top + y,
                });
                let length = GetClassNameW(top, &mut class).max(0) as usize;
                format!(
                    "last read from the window {read:08x} (at 0,0: {corner:08x}), from the screen \
                     {shown:08x} at {depth} bits; window {frame:?}, client {client:?}, clip box \
                     {clip:?} (region type {region}); in front: {}, visible: {}, cloaked: \
                     {cloaked} ({}), window at that point: {} '{}'; painted {} times, {} presses, \
                     {} repaints by the timer; first paint: {}; latest paint: {}",
                    GetForegroundWindow() == window,
                    IsWindowVisible(window).as_bool(),
                    cloak.map_or_else(|e| format!("error {:08x}", e.code().0), |()| "ok".into()),
                    if top == window { "ours" } else { "another" },
                    String::from_utf16_lossy(&class[..length]),
                    PAINTS.load(Ordering::SeqCst),
                    PRESSES.load(Ordering::SeqCst),
                    TICKS.load(Ordering::SeqCst),
                    painted[0],
                    painted[1],
                )
            }
        }

        /// Esc, then the end of `run_flash`.
        fn escape(mut self) -> Result<(), String> {
            // SAFETY: a plain call on a window of this program.
            unsafe {
                PostMessageW(
                    Some(self.window),
                    WM_KEYDOWN,
                    WPARAM(usize::from(VK_ESCAPE.0)),
                    LPARAM(0),
                )
            }
            .expect("PostMessageW");
            let thread = self.thread.take().expect("one escape");
            wait_for("the end of run_flash", || thread.is_finished());
            thread.join().expect("run_flash panicked")
        }
    }

    impl Drop for Flash {
        fn drop(&mut self) {
            // A failed test must not leave the window for the next one.
            if let Some(thread) = self.thread.take() {
                // SAFETY: a plain call on a window of this program.
                let _ = unsafe {
                    PostMessageW(
                        Some(self.window),
                        WM_KEYDOWN,
                        WPARAM(usize::from(VK_ESCAPE.0)),
                        LPARAM(0),
                    )
                };
                let start = Instant::now();
                while !thread.is_finished() && start.elapsed() < PATIENCE {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    #[test]
    fn covers_the_primary_display_in_front() {
        let flash = Flash::start();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a live local with its size set.
        let ok = unsafe {
            let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            GetMonitorInfoW(monitor, &mut info)
        };
        assert!(ok.as_bool(), "GetMonitorInfoW");
        let rect = flash.rect();
        let same = |a: RECT, b: RECT| {
            (a.left, a.top, a.right, a.bottom) == (b.left, b.top, b.right, b.bottom)
        };
        assert!(
            same(rect, info.rcMonitor),
            "{rect:?} is not {:?}",
            info.rcMonitor
        );
        let mut client = RECT::default();
        // SAFETY: `client` is a live local.
        unsafe { GetClientRect(flash.window, &mut client) }.expect("GetClientRect");
        assert_eq!(
            (client.right, client.bottom),
            (rect.right - rect.left, rect.bottom - rect.top)
        );
        // SAFETY: plain calls on a window of this program.
        let style = unsafe { GetWindowLongW(flash.window, GWL_EXSTYLE) } as u32;
        assert_ne!(style & WS_EX_TOPMOST.0, 0, "not topmost");
        // The thread takes the front and the focus after it has shown the window.
        wait_for("the window in front", || {
            // SAFETY: a plain call.
            unsafe { GetForegroundWindow() == flash.window }
        });
        flash.escape().expect("run_flash");
    }

    #[test]
    fn starts_black() {
        let flash = Flash::start();
        let rect = flash.rect();
        flash.wait_for_centre(BLACK);
        // The first paint may come after the window is shown.
        flash.wait_for_pixel(0, 0, BLACK);
        flash.wait_for_pixel(
            rect.right - rect.left - 1,
            rect.bottom - rect.top - 1,
            BLACK,
        );
        flash.escape().expect("run_flash");
    }

    /// Losing the first paint happens now and then, so one start proves nothing. All starts are
    /// tried, and the counts are written past the test harness, which keeps what tests print.
    /// On every `AGAIN`th start the colour is read once more a little later, because a picture
    /// can also be lost after it was right.
    #[test]
    fn every_start_is_black() {
        const AGAIN: u32 = 8;
        const LATER: Duration = Duration::from_millis(300);
        let began = Instant::now();
        let (mut starts, mut late, mut lost, mut never) = (0, 0, 0, 0);
        let mut first = None;
        while began.elapsed() < Duration::from_secs(10) {
            let flash = Flash::start();
            wait_for("the first paint", || PAINTS.load(Ordering::SeqCst) > 0);
            let (x, y) = flash.centre();
            let mut read = flash.pixel(x, y);
            starts += 1;
            if read != BLACK {
                late += 1;
            } else if starts % AGAIN == 0 {
                thread::sleep(LATER);
                read = flash.pixel(x, y);
                lost += u32::from(read != BLACK);
            }
            if read != BLACK {
                first.get_or_insert_with(|| flash.state(x, y, read));
                // Longer than the repaints last.
                let end = Instant::now() + Duration::from_secs(3);
                while flash.pixel(x, y) != BLACK && Instant::now() < end {
                    thread::sleep(Duration::from_millis(5));
                }
                if flash.pixel(x, y) != BLACK {
                    never += 1;
                }
            }
            flash.escape().expect("run_flash");
        }
        let counts = format!(
            "flash starts: {starts}, not black after the first paint: {late}, lost later: {lost}, \
             never black: {never}"
        );
        let _ = writeln!(std::io::stderr(), "{counts}");
        if let Some(state) = &first {
            let _ = writeln!(
                std::io::stderr(),
                "flash starts, the first that was not: {state}"
            );
        }
        assert_eq!(never, 0, "{counts}; the first: {first:?}");
    }

    /// A repaint during a measurement would put a frame into the stream that no press asked for.
    #[test]
    fn the_repaints_end() {
        let flash = Flash::start();
        wait_for("the repaints", || TICKS.load(Ordering::SeqCst) == REPAINTS);
        thread::sleep(Duration::from_millis(u64::from(3 * REPAINT_EVERY_MS)));
        assert_eq!(TICKS.load(Ordering::SeqCst), REPAINTS);
        flash.escape().expect("run_flash");
    }

    #[test]
    fn each_press_changes_the_colour() {
        let flash = Flash::start();
        flash.wait_for_centre(BLACK);
        for round in 1..=3 {
            flash.press();
            flash.wait_for_centre(WHITE_PIXEL);
            flash.press();
            flash.wait_for_centre(BLACK);
            assert_eq!(PRESSES.load(Ordering::SeqCst), round * 2);
        }
        flash.escape().expect("run_flash");
    }

    #[test]
    fn two_presses_at_once_are_two_changes() {
        let flash = Flash::start();
        flash.wait_for_centre(BLACK);
        // Both are in the queue before the window can take the first: a double click.
        flash.press();
        flash.press();
        wait_for("both presses", || PRESSES.load(Ordering::SeqCst) == 2);
        flash.wait_for_centre(BLACK);
        // And it goes on from there.
        flash.press();
        flash.wait_for_centre(WHITE_PIXEL);
        assert_eq!(PRESSES.load(Ordering::SeqCst), 3);
        flash.escape().expect("run_flash");
    }

    #[test]
    fn the_pointer_is_hidden() {
        let flash = Flash::start();
        // SAFETY: a plain call on a window of this program; it is answered by the window's thread.
        let answer = unsafe { SendMessageW(flash.window, WM_SETCURSOR, None, Some(LPARAM(0))) };
        assert_eq!(answer.0, 1, "WM_SETCURSOR is not handled");
        flash.escape().expect("run_flash");
    }

    #[test]
    fn escape_ends_it_and_it_can_start_again() {
        let flash = Flash::start();
        let window = flash.window;
        flash.escape().expect("run_flash");
        // SAFETY: a plain call; a destroyed handle only gives false.
        let there = unsafe { IsWindow(Some(window)) }.as_bool();
        assert!(!there, "the window is still there");
        // The class is gone with it, so a second run registers it again.
        Flash::start().escape().expect("second run");
    }
}
