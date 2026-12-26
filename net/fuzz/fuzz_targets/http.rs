#![no_main]

use std::io::{BufReader, Cursor};
use std::net::SocketAddr;

use libfuzzer_sys::fuzz_target;

// The file itself, so that only `httparse` is built with the sanitizers. It uses nothing else.
#[allow(dead_code)]
#[path = "../../src/http.rs"]
mod http;

// Whatever a client sends, parsing must not panic or hand back an oversized body.
fuzz_target!(|data: &[u8]| {
    let a = SocketAddr::from(([127, 0, 0, 1], 1));
    // A tiny buffer exercises requests that arrive in many pieces.
    let mut readers: [Box<dyn std::io::BufRead>; 2] = [
        Box::new(Cursor::new(data)),
        Box::new(BufReader::with_capacity(7, Cursor::new(data))),
    ];
    for r in readers.iter_mut() {
        // Like a kept-alive connection: several requests from the same bytes.
        for _ in 0..8 {
            match http::read_request(r, a, a) {
                Ok(Some(req)) => assert!(req.body.len() <= 256 * 1024),
                Ok(None) | Err(_) => break,
            }
        }
    }
});
