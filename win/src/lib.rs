#![deny(clippy::undocumented_unsafe_blocks)]

// Everything except `policy`, `checks` and `stream` needs Windows APIs. Those three test on Linux
// too.
#[cfg(windows)]
pub mod capture;
pub mod checks;
#[cfg(windows)]
pub mod clock;
#[cfg(windows)]
pub mod convert;
#[cfg(windows)]
pub mod display;
#[cfg(windows)]
pub mod encode;
#[cfg(windows)]
pub mod flash;
#[cfg(windows)]
pub mod mouse;
#[cfg(windows)]
pub mod pipeline;
pub mod policy;
#[cfg(windows)]
pub mod selftest;
pub mod stream;
#[cfg(windows)]
mod sys;
#[cfg(all(test, windows))]
mod testing;

// The one time limit of all tests.
#[cfg(test)]
#[path = "../../net/tests/common/patience.rs"]
mod patience;

#[cfg(windows)]
pub use pipeline::WindowsPlatform;
#[cfg(windows)]
pub use sys::{exit, init};
