#![no_main]

use libfuzzer_sys::fuzz_target;

// Everything here takes bytes straight from the network and must never panic.
fuzz_target!(|data: &[u8]| {
    let _ = protocol::input::parse_input(data);
    let _ = protocol::api::parse_offer(data);
    let _ = protocol::api::parse_stream_update(data);
});
