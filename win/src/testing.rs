// What the tests share.

use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(windows)]
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(windows)]
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
#[cfg(windows)]
use windows::core::{s, w};

/// For tests that use what the PC has only once: the front of the screen, the mouse, desktop
/// duplication, and under Wine the wish to stay awake. Also for those that have little time for a
/// question to the graphics driver. Also gives them true pixel sizes.
#[cfg(windows)]
pub fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    crate::init();
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether this is Wine, which cannot capture the screen and has no NV12 textures.
#[cfg(windows)]
pub fn is_wine() -> bool {
    // SAFETY: constant names, and ntdll.dll is in every process for as long as it runs. Only
    // Wine's has this function, and it is not called here.
    unsafe {
        GetModuleHandleW(w!("ntdll.dll"))
            .is_ok_and(|ntdll| GetProcAddress(ntdll, s!("wine_get_version")).is_some())
    }
}

#[cfg(not(windows))]
pub fn is_wine() -> bool {
    false
}

/// Says that this machine cannot do a test. The test harness has no word for that and counts the
/// test as passed, so tools/test-checks.sh looks for this line. It goes past the harness, which
/// hides what a passing test prints.
#[cfg(windows)]
pub fn skipped(test: &str, reason: &str) {
    say(&format!("SKIPPED {test}: {reason}"));
}

/// Call before something is tried again that has to happen in time and did not. Only in Wine: its
/// job runs on a slow machine, where that is no fault yet, beside all the other tests. Everywhere
/// else the first failure counts, or a fault that shows only now and then would pass.
/// tools/test-checks.sh looks for this line, so that it is seen although the test passes. Not for
/// what must never happen: once is a fault then, in Wine too.
pub fn second_try(test: &str, failed: &str) {
    say(&format!("SECOND TRY {test}: {}", failed.replace('\n', " ")));
}

/// Runs a whole test like that.
pub fn in_two_tries(test: &str, body: impl Fn()) {
    if !is_wine() {
        return body();
    }
    if let Err(panic) = catch_unwind(AssertUnwindSafe(&body)) {
        let text = panic.downcast_ref::<String>().map(String::as_str);
        let text = text.or(panic.downcast_ref::<&str>().copied());
        second_try(test, text.unwrap_or("it failed"));
        body();
    }
}

/// Prints a line past the test harness, in one piece because other tests print too.
pub fn say(line: &str) {
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}
