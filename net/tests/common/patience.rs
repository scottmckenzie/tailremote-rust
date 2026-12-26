//! The one limit for everything the tests wait for. The unit tests of `net` include this file too.
use std::time::Duration;

/// How long to wait for something that must happen. The wait ends as soon as it has happened, so
/// this only keeps a broken program from hanging the tests. It demands no speed: CI runs under
/// Wine on a slow machine that other jobs share. If the program would end the wait by itself, as
/// a viewer timeout does, that time must be longer than this, or the test proves nothing.
pub const PATIENCE: Duration = Duration::from_secs(30);
