#![deny(clippy::undocumented_unsafe_blocks)]

// Everything except `policy` needs Windows APIs; `policy` stays portable so it tests on Linux.
#[cfg(windows)]
pub mod capture;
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
pub mod policy;
#[cfg(windows)]
pub mod selftest;
#[cfg(windows)]
mod sys;

#[cfg(windows)]
pub use sys::{exit, init};
