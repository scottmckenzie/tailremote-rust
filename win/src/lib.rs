#![deny(clippy::undocumented_unsafe_blocks)]

// Everything except `policy` needs Windows APIs; `policy` stays portable so it tests on Linux.
pub mod policy;
