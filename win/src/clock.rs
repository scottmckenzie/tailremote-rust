// Windows stamps captured frames with its performance counter; the rest of the program uses
// `Instant`.

use crate::policy::instant_from_qpc;
use std::sync::OnceLock;
use std::time::Instant;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// The moment of a performance counter reading.
pub fn from_qpc(ticks: i64) -> Instant {
    instant_from_qpc(ticks, counter(), frequency(), Instant::now())
}

/// The moment of a `SystemRelativeTime`, which is the performance counter in units of 100 ns.
pub fn from_system_relative(time: i64) -> Instant {
    const UNITS: i64 = 10_000_000;
    let now = i128::from(counter()) * i128::from(UNITS) / i128::from(frequency());
    let now = i64::try_from(now).unwrap_or(i64::MAX);
    instant_from_qpc(time, now, UNITS, Instant::now())
}

fn counter() -> i64 {
    let mut ticks = 0;
    // SAFETY: the pointer is to a live local. It cannot fail on Windows XP or later.
    let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
    ticks
}

/// Ticks per second; fixed when Windows starts.
fn frequency() -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut ticks = 0;
        // SAFETY: as in `counter`.
        let _ = unsafe { QueryPerformanceFrequency(&mut ticks) };
        ticks.max(1)
    })
}
