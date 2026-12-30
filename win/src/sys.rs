// What every Windows module needs: start-up, error texts and waiting with a limit.
//
// COM: `join_mta` takes one reference on the process's multithreaded apartment and keeps it until
// the process ends. No thread initialises COM itself, so there is nothing to balance per thread:
// a plain thread belongs to that apartment for as long as it exists. The reference is never given
// back because a thread left behind by `finish_within` may still use COM objects.

use crate::policy::{GraphicsClass, graphics_priority, without_paths};
use std::cell::Cell;
use std::sync::{Once, OnceLock, mpsc};
use std::time::Duration;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
    D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
};
use windows::Win32::Foundation::{
    FreeLibrary, HANDLE, NTSTATUS, STATUS_CONTROL_C_EXIT, STATUS_ENTRYPOINT_NOT_FOUND,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, IDXGIDevice,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_INC_BASE_PRIORITY_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows::Win32::System::Com::{
    APTTYPE, APTTYPE_MTA, APTTYPEQUALIFIER, CoGetApartmentType, CoIncrementMTAUsage,
};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Diagnostics::Debug::{
    FORMAT_MESSAGE_FROM_HMODULE, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_SEARCH_SYSTEM32,
    LoadLibraryExW,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, SetThreadPriority,
    THREAD_PRIORITY_ABOVE_NORMAL, TerminateProcess,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::{BOOL, Error, HRESULT, Interface, Owned, PCWSTR, PWSTR, s, w};

/// How long the end of the program waits until the mouse buttons are up.
const LIFT_LIMIT: Duration = Duration::from_secs(1);

/// Call once when the program starts, before anything asks Windows about displays or windows, or
/// uses a graphics driver.
pub fn init() {
    static CONSOLE: Once = Once::new();
    CONSOLE.call_once(|| {
        // SAFETY: the function never goes away. Without a console, where this can fail, there is
        // no Ctrl+C either.
        let _ = unsafe { SetConsoleCtrlHandler(Some(console_ends), true) };
    });
    // Without this Windows reports scaled sizes for displays with a scale above 100%.
    // SAFETY: takes a constant and touches no memory of ours.
    let result =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // It fails when the awareness is already set, which leaves nothing to do.
    let _ = result;
}

/// Windows calls this on a thread of its own when someone presses Ctrl+C or closes the console. Its
/// own answer would be a normal exit, see `end`.
unsafe extern "system" fn console_ends(_event: u32) -> BOOL {
    end(STATUS_CONTROL_C_EXIT.0 as u32)
}

/// Ends the program at once, with no mouse button held down.
pub fn exit(code: u8) -> ! {
    end(code.into())
}

/// A normal exit runs the clean-up code of the graphics drivers, which can wait forever for a
/// driver thread that was left behind.
fn end(code: u32) -> ! {
    // Not on this thread: another one may hang while it presses a button, and nothing here may
    // wait for that. The lock is kept, so that no viewer presses one again.
    finish_within(LIFT_LIMIT, "lift-buttons", || {
        std::mem::forget(crate::mouse::lift_all());
    });
    // SAFETY: the pseudo handle of this process is always valid and needs no closing.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), code) };
    std::process::exit(code as i32)
}

/// Makes sure the calling thread is in the multithreaded apartment, so COM pointers can go from
/// thread to thread without marshalling.
pub(crate) fn join_mta() -> Result<(), String> {
    static MTA: OnceLock<Result<(), String>> = OnceLock::new();
    MTA.get_or_init(|| {
        // SAFETY: no arguments. The cookie is dropped on purpose; see the top of this file.
        match unsafe { CoIncrementMTAUsage() } {
            Ok(_) => Ok(()),
            Err(e) => Err(failed("CoIncrementMTAUsage", &e)),
        }
    })
    .clone()?;
    let mut kind = APTTYPE::default();
    let mut qualifier = APTTYPEQUALIFIER::default();
    // SAFETY: both pointers are to live local variables of the right type.
    unsafe { CoGetApartmentType(&mut kind, &mut qualifier) }
        .map_err(|e| failed("CoGetApartmentType", &e))?;
    if kind == APTTYPE_MTA {
        Ok(())
    } else {
        Err("called on a thread that is in a single-threaded COM apartment".into())
    }
}

/// Text for a failed call: its name, the HRESULT and what Windows says about it.
pub(crate) fn failed(call: &str, error: &Error) -> String {
    let code = error.code();
    let mut text = error.message();
    if text.trim().is_empty() {
        text = media_foundation_message(code);
    }
    // Error texts end up in reports that people send around. Some also have line breaks inside.
    let text = without_paths(&text);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = if text.is_empty() {
        "(Windows has no message for this code)"
    } else {
        &text
    };
    format!("{call} failed: 0x{:08X} {text}", code.0)
}

/// Windows keeps the messages for Media Foundation's codes in a DLL of their own.
fn media_foundation_message(code: HRESULT) -> String {
    // SAFETY: a constant name, and loading as data runs no code from the file.
    let Ok(module) = (unsafe {
        LoadLibraryExW(
            w!("mferror.dll"),
            None,
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }) else {
        return String::new();
    };
    let mut buffer = [0u16; 512];
    // SAFETY: `module` is loaded until the FreeLibrary below, the buffer is ours and its true
    // length is given, and IGNORE_INSERTS means no argument list is read.
    let length = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_IGNORE_INSERTS,
            Some(module.0),
            code.0 as u32,
            0,
            PWSTR(buffer.as_mut_ptr()),
            buffer.len() as u32,
            None,
        )
    };
    // SAFETY: balances the LoadLibraryExW above; nothing points into the module any more.
    let _ = unsafe { FreeLibrary(module) };
    String::from_utf16_lossy(&buffer[..(length as usize).min(buffer.len())])
}

/// True when the graphics device is gone and everything made from it must be made again.
pub(crate) fn device_lost(error: &Error) -> bool {
    matches!(
        error.code(),
        DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
    )
}

/// Why the driver has given this device up, if it has. Nothing brings the device back then. A
/// display that is gone, changed or asleep does not do that.
pub(crate) fn removed_reason(device: &ID3D11Device) -> Option<Error> {
    // SAFETY: a plain call on a live interface.
    unsafe { device.GetDeviceRemovedReason() }.err()
}

/// Call when everything that used this device is closed. Direct3D may put off the end of such
/// objects until the next `Flush`, and the pipeline holds what was drawn with last. Without this a
/// closed duplication could stand in the way of the next one as long as the device exists.
pub(crate) fn let_go_of_closed(device: &ID3D11Device) {
    // SAFETY: plain calls on live interfaces, and nobody draws with the device any more.
    unsafe {
        if let Ok(context) = device.GetImmediateContext() {
            context.ClearState();
            context.Flush();
        }
    }
}

/// Lets this thread run before those of normal priority, such as the game's that is being played.
/// Only for a thread that every picture passes through and that does little for each. Upstream
/// does the same with its one thread for capture and encoder. Not the whole process: an encoder in
/// software has threads of its own, and with so much work they would slow the game down.
pub(crate) fn raise_this_thread() {
    // SAFETY: the pseudo handle of this thread is always valid. When it fails, the thread has its
    // normal priority, which only matters on a busy PC.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
}

/// Lets the graphics card do the work of this program and this device before that of others, such
/// as the game's that is being played. Capture, conversion and encoder are little work for it, but
/// each waits for its turn. Gives the words for the report: Windows can refuse it.
pub(crate) fn raise_graphics(device: &ID3D11Device) -> String {
    /// The highest there is within a class.
    const FIRST: i32 = 7;
    static PRIVILEGE: Once = Once::new();
    PRIVILEGE.call_once(|| {
        // Without administrator rights there is none to turn on. Windows then says so below.
        let _ = use_priority_privilege();
    });
    let ask = |class| {
        let class = match class {
            GraphicsClass::High => D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
            GraphicsClass::AboveNormal => D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
        };
        let status = set_graphics_class(class);
        status.ok().map_err(|_| status.0 as u32)
    };
    let first = || {
        let device: IDXGIDevice = device.cast()?;
        // SAFETY: a plain call on a live interface.
        unsafe { device.SetGPUThreadPriority(FIRST) }
    };
    graphics_priority(ask, || first().map_err(|e| e.code().0 as u32))
}

/// Looked up, because Wine does not have it and could then not run the program.
fn set_graphics_class(class: D3DKMT_SCHEDULINGPRIORITYCLASS) -> NTSTATUS {
    type Set = unsafe extern "system" fn(HANDLE, D3DKMT_SCHEDULINGPRIORITYCLASS) -> NTSTATUS;
    // SAFETY: constant names, and the program itself needs gdi32.dll, so it stays loaded.
    let found = unsafe {
        GetModuleHandleW(w!("gdi32.dll"))
            .ok()
            .and_then(|gdi32| GetProcAddress(gdi32, s!("D3DKMTSetProcessSchedulingPriorityClass")))
    };
    let Some(found) = found else {
        return STATUS_ENTRYPOINT_NOT_FOUND;
    };
    // SAFETY: this is the function's type as Microsoft documents it.
    let set: Set = unsafe { std::mem::transmute(found) };
    // SAFETY: the pseudo handle of this process is always valid.
    unsafe { set(GetCurrentProcess(), class) }
}

/// Turns on the right to raise priorities, which an administrator has but which is off at first.
fn use_priority_privilege() -> windows::core::Result<()> {
    let mut token = HANDLE::default();
    let mut wanted = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Attributes: SE_PRIVILEGE_ENABLED,
            ..Default::default()
        }],
    };
    let right = &mut wanted.Privileges[0].Luid;
    // SAFETY: the pointers are to live locals, and the count is that of the array. The token is
    // closed once, by `Owned`.
    unsafe {
        LookupPrivilegeValueW(PCWSTR::null(), SE_INC_BASE_PRIORITY_NAME, right)?;
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token)?;
        let token = Owned::new(token);
        AdjustTokenPrivileges(*token, false, Some(&wanted), 0, None, None)
    }
}

/// Windows strings in fixed arrays end at the first zero.
pub(crate) fn wide(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

thread_local! {
    static LEFT_BEHIND: Cell<usize> = const { Cell::new(0) };
}

/// How many times `finish_within` has left something behind that the calling thread gave it.
pub(crate) fn left_behind() -> usize {
    LEFT_BEHIND.get()
}

/// Runs `work` on a thread of its own and waits for it no longer than `limit`. When a driver has
/// stopped responding, the thread is left behind with everything it owns. True when it finished.
pub(crate) fn finish_within(
    limit: Duration,
    name: &str,
    work: impl FnOnce() + Send + 'static,
) -> bool {
    let (done, finished) = mpsc::channel::<()>();
    let started = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            work();
            drop(done);
        });
    // Nothing is ever sent: the wait ends when the thread drops its end.
    if started.is_ok() && finished.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
        LEFT_BEHIND.set(LEFT_BEHIND.get() + 1);
        return false;
    }
    started.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patience::PATIENCE;
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;
    use windows::Win32::System::Console::{CTRL_C_EVENT, GenerateConsoleCtrlEvent};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    use windows::core::s;

    /// Takes a lock of Windows that every normal exit needs, as a driver that hangs in its clean-up
    /// code does.
    fn block_a_normal_exit() {
        // SAFETY: constant names, and ntdll.dll is in every process for as long as it runs.
        let lock = unsafe {
            let ntdll = GetModuleHandleW(w!("ntdll.dll")).expect("ntdll.dll");
            GetProcAddress(ntdll, s!("RtlAcquirePebLock")).expect("RtlAcquirePebLock")
        };
        // SAFETY: the function takes no arguments and gives nothing back. This thread keeps the
        // lock for ever, and what the program does until its end works without it.
        unsafe { lock() };
    }

    /// What the test below starts as a program of its own. Like the self-test it has no `Mouse`.
    #[test]
    #[ignore = "ends the program"]
    fn ends_while_a_driver_hangs() {
        crate::init();
        // It hangs while it presses a button, among other things.
        let (locked, is_locked) = mpsc::channel();
        std::thread::spawn(move || {
            let _down = crate::mouse::lift_all();
            block_a_normal_exit();
            locked.send(()).unwrap();
            std::thread::sleep(PATIENCE * 4);
        });
        is_locked.recv().unwrap();
        println!("\nhangs");
        std::io::stdout().flush().unwrap();
        let mut way = String::new();
        std::io::stdin().read_line(&mut way).unwrap();
        if way.trim() == "exit" {
            exit(7);
        }
        // Whoever started the tests may have switched Ctrl+C off, and programs inherit that.
        // SAFETY: a plain call without pointers.
        unsafe { SetConsoleCtrlHandler(None, false) }.expect("SetConsoleCtrlHandler");
        // SAFETY: a plain call. Zero is everything on this console, which is this program.
        unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) }.expect("GenerateConsoleCtrlEvent");
        std::thread::sleep(PATIENCE * 4);
    }

    #[test]
    fn the_program_ends_although_a_driver_hangs() {
        for (way, want) in [("exit", 7), ("ctrl-c", STATUS_CONTROL_C_EXIT.0 as u32)] {
            let mut program = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sys::tests::ends_while_a_driver_hangs"])
                .args(["--ignored", "--nocapture"])
                // On a console of its own that nobody sees.
                .creation_flags(CREATE_NO_WINDOW.0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(program.stdout.take().unwrap()).lines();
            let hangs = lines.any(|line| line.unwrap() == "hangs");
            let mut input = program.stdin.take().unwrap();
            writeln!(input, "{way}").unwrap();
            let begun = Instant::now();
            let ended = loop {
                match program.try_wait().unwrap() {
                    None if begun.elapsed() < PATIENCE => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    ended => break ended,
                }
            };
            let _ = program.kill();
            assert!(hangs, "{way}: it did not come that far");
            let code = ended.and_then(|ended| ended.code());
            assert_eq!(code.map(|c| c as u32), Some(want), "{way}");
        }
    }
}
