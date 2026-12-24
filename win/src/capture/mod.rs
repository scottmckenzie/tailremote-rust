// Two ways to capture a display. Windows Graphics Capture is the first choice; desktop
// duplication is the other one when that gives nothing.

pub mod dxgi;
pub mod wgc;

use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

pub enum Captured {
    Frame {
        /// BGRA. Its content is only valid until the next call of `next` or until the capture is
        /// dropped, whichever comes first; after that Windows draws a newer picture into it.
        /// Commands that read it, such as `Converter::convert`, must be queued before then.
        texture: ID3D11Texture2D,
        /// When Windows finished putting the picture together, or when it was taken in the one
        /// case where Windows gives no time: duplication's first frame.
        captured_at: Instant,
    },
    /// Nothing new. Can come before the wait is over, for example when only the mouse moved.
    Nothing,
    /// The display changed its size or the graphics device was lost. Drop this capture and open
    /// a new one with a new entry from `displays`.
    Recreate,
}

/// Captures one display. Use it from the thread that opened it.
///
/// Dropping it ends the capture. That takes at most a second even when Windows or the driver no
/// longer responds.
pub trait Capture {
    /// The newest picture that `next` has not returned yet, waiting at most `wait` for one.
    /// Older ones are thrown away.
    fn next(&mut self, wait: Duration) -> Result<Captured, String>;

    /// Whether the mouse pointer is drawn into the picture.
    fn set_cursor(&mut self, show: bool);

    /// "wgc" or "dxgi".
    fn name(&self) -> &'static str;
}

/// How long dropping a capture may take.
const STOP_LIMIT: Duration = Duration::from_secs(1);
