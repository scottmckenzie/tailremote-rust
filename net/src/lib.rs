#![forbid(unsafe_code)]

pub mod assets;
pub mod auth;
pub mod http;

pub use assets::{Asset, asset};
pub use auth::Auth;
pub use http::{HttpError, Request, Response, read_request, serve};
