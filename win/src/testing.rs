// What the tests of the Windows parts share.

use std::io::Write;
use std::sync::{Mutex, MutexGuard, PoisonError};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::core::{s, w};

/// For tests that use what the PC has only once: the front of the screen, the mouse, desktop
/// duplication, and under Wine the wish to stay awake. Also gives them true pixel sizes.
pub fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    crate::init();
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether this is Wine, which cannot capture the screen and has no NV12 textures.
pub fn is_wine() -> bool {
    // SAFETY: constant names, and ntdll.dll is in every process for as long as it runs. Only
    // Wine's has this function, and it is not called here.
    unsafe {
        GetModuleHandleW(w!("ntdll.dll"))
            .is_ok_and(|ntdll| GetProcAddress(ntdll, s!("wine_get_version")).is_some())
    }
}

/// Says that this machine cannot do a test. The test harness has no word for that and counts the
/// test as passed, so tools/test-checks.sh looks for this line. It goes past the harness, which
/// hides what a passing test prints.
pub fn skipped(test: &str, reason: &str) {
    say(&format!("SKIPPED {test}: {reason}"));
}

/// Prints a line past the test harness, in one piece because other tests print too.
pub fn say(line: &str) {
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}
