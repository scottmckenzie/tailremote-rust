#![forbid(unsafe_code)]

pub mod assets;
pub mod auth;
#[cfg(feature = "fake")]
pub mod fake;
pub mod http;
pub mod routes;
pub mod rtc;

pub use assets::{Asset, asset};
pub use auth::Auth;
#[cfg(feature = "fake")]
pub use fake::FakePlatform;
pub use http::{HttpError, Request, Response, read_request, serve};
pub use routes::{Formats, Router, SessionReport, router};
pub use rtc::{
    DelayReport, NetworkReport, Percentiles, SessionConfig, SessionHandle, can_make_certificate,
};

#[cfg(test)]
#[path = "../tests/common/patience.rs"]
mod patience;
