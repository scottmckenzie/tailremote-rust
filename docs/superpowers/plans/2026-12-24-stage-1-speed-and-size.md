# Stage 1: Speed and Size Test Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Windows program that streams the desktop to TailRemote's web client, plus the measurements that decide whether the project continues.

**Architecture:** Windows captures the screen, converts it to NV12 on the GPU and encodes it with the AMD hardware encoder. One session thread owns the UDP socket and `str0m`, and sends each frame as it arrives. A small threaded HTTP server serves the client and starts sessions. Everything except the Windows code runs and is tested on Linux against a fake video source.

**Tech Stack:** Rust 2024 edition, `str0m` 0.26 (`wincrypto`), `windows` 0.62, `mio` 1, `httparse` 1.10, `serde_json` 1, `cargo-xwin`.

**Spec:** `docs/superpowers/specs/2026-12-24-tailremote-rust-design.md`

Stages 2 and 3 get their own plans after Task 11. Its result can change the network layer they build on.

## Global Constraints

- Licence AGPL-3.0, crediting TailRemote (LewisOrton/tailremote at `f35f252`).
- `#![forbid(unsafe_code)]` in `protocol`, `net` and `host`. In `win`, every `unsafe` block has a `// SAFETY:` comment, enforced with `#![deny(clippy::undocumented_unsafe_blocks)]`.
- No async runtime. No C in the build.
- Never queue old frames. If the encoder or network is behind, drop to the newest, always before encoding: an encoded frame cannot be dropped without breaking the ones after it.
- WebRTC packets 1200 bytes or less. Default port 7445. One active viewer.
- Encoder: BT.709, low-latency mode, no B-frames.
- Exact dependency pins: `str0m = "=0.26.0"` with `default-features = false`; feature `wincrypto` on Windows, `rust-crypto` elsewhere. `windows = "0.62"`, the version `str0m-wincrypto` uses.
- `web/` stays byte-identical to upstream in this stage.
- Commands: use `~/.cargo/bin/cargo` (rustup), not `/usr/bin/cargo`, which has no Windows target. Run independent checks at the same time. Build with `--profile quick` except when measuring size: full LTO takes over 3 minutes on this 4-core machine.

## Decisions this plan adds to the spec

1. **Mouse move and click arrive in stage 1.** The spec puts input in stage 2, but one pass mark is click-to-screen delay, which needs a click. Only messages `0x01` to `0x03` are handled.
2. **`mio` waits on the socket.** The session thread must wake for a new frame, a packet or a timer. `mio` does all three on one thread with safe code.
3. **`bwe().set_bitrate` asks for twice the bitrate limit.** `str0m` sends at 1.1 times its bandwidth estimate, so asking for only the video bitrate would slow large frames.
4. **Passcode, `Host` and `Origin` checks wait for stage 2.** A 128-bit one-time token and a `SameSite=Strict` cookie protect this test build.
5. **Not ported from upstream:** its guards against crashes inside Windows Graphics Capture (they need C), HDR tone-mapping and GDI capture. HDR must be off for the tests.

## Already measured

A throwaway `str0m` 0.26.0 test on Linux (two peers, simulated loss-free link with 0.5 ms delay, 120 fps, 45 to 50 Mbps, 18 s of video):

- Last packet of a frame left within 0.06 ms for 95% of frames, 18 ms at worst.
- Playout delay is off in `str0m`'s default extension map. With `set_extension(5, Extension::PlayoutDelay)` it was negotiated and received.
- The RTP timestamp passed to `write` appears unchanged in the outgoing packet header, so sending time can be measured per frame.
- Largest datagram: 1170 bytes.
- Linux program size, compressed with `xz -9e`: 1.70 MB with `opt-level = 3` and `str0m`'s Rust crypto, 0.58 MB with `opt-level = "s"` and no crypto. The Windows build is closer to the second, because Windows supplies the crypto. Upstream's web files add about 0.14 MB.

This says nothing about real networks or Windows.

## Review Focus

1. **A browser closes or loses Wi-Fi mid-stream.** Windows reports this as a UDP "connection reset" on the next read. The session must carry on or end cleanly, and the host must accept the next viewer. (Task 5)
2. **The socket's send buffer fills during a large keyframe.** The packet must be sent later, not lost and not treated as an error. (Task 5)
3. **The page is reloaded.** The one-time token is spent, but the cookie must still work and the new session must replace the old one. (Tasks 4 and 6)
4. **The screen is still.** No new frames arrive, but a viewer who joins must get a picture, and the client must not decide that the stream has died. (Tasks 2 and 9)
5. **A malformed or oversized request arrives from the network.** It must get an error or be disconnected, without stopping the host or using unbounded memory. (Tasks 3 and 4)

## Files

| Path | Responsibility |
|---|---|
| `Cargo.toml`, `rust-toolchain.toml`, `LICENSE`, `NOTICE` | Workspace, build profiles, licence and credit |
| `web/` | Upstream's client, unmodified |
| `protocol/src/media.rs` | Types and traits shared by `net`, `win` and `host` |
| `protocol/src/input.rs` | Input message parser |
| `protocol/src/api.rs` | JSON request and response bodies |
| `net/build.rs`, `net/src/assets.rs` | Compress and embed `web/` |
| `net/src/http.rs` | HTTP/1.1 parsing, limits, connection threads |
| `net/src/auth.rs` | One-time token and cookie |
| `net/src/routes.rs` | Endpoints |
| `net/src/rtc/{session,rtp,latency,bitrate}.rs` | Session thread, packet header reading, delay histogram, bitrate choice |
| `net/src/fake.rs` | Fake video source (cargo feature `fake`) |
| `win/src/policy.rs` | Pure decision logic, tested on Linux |
| `win/src/{display,clock,convert,encode,pipeline,mouse}.rs`, `win/src/capture/{mod,wgc,dxgi}.rs` | Windows video and mouse |
| `win/src/{selftest,flash}.rs` | PC checks and the click-test window |
| `host/src/main.rs` | Command line, wiring, report file |
| `tests/*.test.mjs` | Upstream's `codec-sdp` and `input-sender` client tests |
| `tools/chrome-smoke.mjs`, `tools/click-latency.js`, `tools/size.sh` | Browser check, delay test, size check |
| `docs/stage-1-test.md` | Instructions for the PC tests |

---

### Task 1: Workspace, toolchain and shared types

**Files:**
- Create: root files above, `protocol/`, `net/`, `win/`, `host/` crate skeletons, `web/`, `protocol/src/media.rs`, `protocol/src/input.rs`

**Interfaces — Produces** (`protocol::media`):

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec { H264, H265 }                    // as_str(): "H264" / "H265"
pub struct EncodedFrame {
    pub codec: VideoCodec, pub data: Vec<u8>,         // Annex B
    pub key: bool, pub captured_at: Instant, pub encoded_at: Instant,
}
pub struct DisplayInfo {
    pub id: String, pub name: String, pub width: u32, pub height: u32,
    pub pixel_width: u32, pub pixel_height: u32, pub refresh_rate: u32,
    pub primary: bool, pub gpu: String,
}
pub struct StreamSettings {
    pub display_id: String, pub codec: VideoCodec, pub fallback: Option<VideoCodec>,
    pub fps: u32, pub start_bitrate: u32, pub show_cursor: bool,
}
#[derive(Clone, Default)]
pub struct VideoStats {
    pub backend: String, pub hardware: bool, pub capture: String, pub frames_encoded: u64, pub frames_dropped: u64,
    pub width: u32, pub height: u32, pub target_bitrate: u32, pub fps: u32,
    pub encode_seconds: f64, pub error: String,
}
pub trait FrameSink: Send + Sync {
    fn frame(&self, frame: EncodedFrame);
    fn backlog(&self) -> usize;                       // frames given but not fully sent
    fn failed(&self, reason: String);                 // video stopped for good
}
pub trait VideoStream: Send {                         // dropping it stops the video
    fn request_keyframe(&self);
    fn set_bitrate(&self, bps: u32);
    fn set_fps(&self, fps: u32);
    fn set_show_cursor(&self, show: bool);
    fn stats(&self) -> VideoStats;
}
pub trait InputSink: Send { fn handle(&mut self, m: &InputMessage); fn release_all(&mut self); }
pub trait Platform: Send + Sync {
    fn device_name(&self) -> String;
    fn displays(&self) -> Vec<DisplayInfo>;
    fn codecs(&self) -> Vec<VideoCodec>;              // best first
    fn start_video(&self, s: StreamSettings, sink: Arc<dyn FrameSink>)
        -> Result<Box<dyn VideoStream>, String>;
    fn input(&self, display_id: &str) -> Result<Box<dyn InputSink>, String>;
}
/// True when a keyframe carries its own parameter sets.
pub fn has_parameter_sets(codec: VideoCodec, annex_b: &[u8]) -> bool;

// protocol::input (Task 3 adds the parser)
#[derive(Clone, Debug, PartialEq)]
pub enum InputMessage {
    MouseMove { x: u16, y: u16, seq: u32 },
    MouseButton { button: u8, down: bool, x: u16, y: u16, seq: u32 },
}
```

- [ ] **Step 1: Ask Scott to install the tools.** This account has no `sudo`. `cargo-xwin` downloads Microsoft's CRT and Windows SDK, and its README says using it means accepting Microsoft's licence, so Scott must agree to that first.

```bash
sudo apt install lld clang llvm g++      # linker for cargo-xwin; g++ only for fuzzing
curl -sSf https://sh.rustup.rs | RUSTUP_INIT_SKIP_PATH_CHECK=yes sh -s -- -y --no-modify-path --default-toolchain none
```

Chrome is also needed for Task 7 (`google-chrome-stable`): Chromium builds often lack H.264.

- [ ] **Step 2: Create the workspace.** `git init`; `.gitignore` with `/target`, `/dist` and `.claude/`; `rust-toolchain.toml` with channel `1.93.1`, components `clippy` and `rustfmt`, target `x86_64-pc-windows-msvc`. Copy `LICENSE` and `web/` from upstream at `f35f252`. `NOTICE` names the upstream project, commit and licence. Then `~/.cargo/bin/cargo install --locked cargo-xwin@0.25.0 cargo-fuzz` and `~/.cargo/bin/rustup toolchain install nightly --profile minimal` (fuzzing needs nightly).

Profiles:

```toml
[profile.release]
opt-level = "s"
lto = "fat"
codegen-units = 1
strip = true        # panic stays "unwind": one bad connection must not stop the host

[profile.quick]
inherits = "release"
lto = false
codegen-units = 16
```

In `win/Cargo.toml` the `windows` dependency sits under `[target.'cfg(windows)'.dependencies]`, and every module except `policy` is `#[cfg(windows)]`, so `cargo test -p win` works on Linux.

- [ ] **Step 3: Write the failing test** in `protocol/src/media.rs`

```rust
#[test]
fn parameter_sets() {
    use VideoCodec::*;
    // H.264: SPS (7), PPS (8), IDR (5), with 4-byte and 3-byte start codes
    assert!(has_parameter_sets(H264, &[0,0,0,1,0x67,1, 0,0,1,0x68,1, 0,0,1,0x65,1]));
    assert!(!has_parameter_sets(H264, &[0,0,0,1,0x65,1]));
    // H.265: VPS (32), SPS (33), PPS (34), IDR (19); type is (byte >> 1) & 0x3f
    assert!(has_parameter_sets(H265, &[0,0,0,1,0x40,1, 0,0,1,0x42,1, 0,0,1,0x44,1, 0,0,1,0x26,1]));
    assert!(!has_parameter_sets(H265, &[0,0,1,0x42,1, 0,0,1,0x44,1]));
    assert!(!has_parameter_sets(H264, &[]));
}
```

- [ ] **Step 4:** Run `cargo test -p protocol`. Expected: fails to compile, `has_parameter_sets` not found.
- [ ] **Step 5:** Implement `media.rs` and `input.rs` as in Interfaces.
- [ ] **Step 6:** Run `cargo test --workspace`, then `cargo xwin build --profile quick --target x86_64-pc-windows-msvc`. Expected: tests pass and `target/x86_64-pc-windows-msvc/quick/tailremote.exe` exists (the `host` package's binary is named `tailremote`).
- [ ] **Step 7:** Commit: `feat: workspace, shared media types and Windows cross-build`

---

### Task 2: Decision logic for capture and encoding

**Files:** Create `win/src/policy.rs` (tests in the same file)

**Interfaces — Produces:**

```rust
pub struct Watchdog;            // new(); submitted(now: Instant) -> bool (true = stalled); produced()
pub struct FrameLimiter;        // new(fps: u32); set_fps(u32); accept(captured_at: Instant) -> bool
pub fn should_encode(input_credits: u32, backlog: usize) -> bool;
pub fn still_interval(resends_since_change: u32) -> Duration;
pub enum Recovery { Restart(VideoCodec), Software, GiveUp }
pub fn next_recovery(current: VideoCodec, failures: u32, fallback: Option<VideoCodec>) -> Recovery;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureChoice { Auto, Wgc, Dxgi }           // here so the host's option parser builds on Linux
```

- [ ] **Step 1: Write the failing tests**, asserting:
  - `watchdog_needs_frames_and_time`: stalled only after at least 20 submitted frames **and** 2500 ms since the first, with no output. 100 frames in 1 s is not stalled, nor is 19 frames in 10 s. After `produced()` it never trips.
  - `limiter`: at 120 fps, 120 Hz input with ±0.5 ms jitter accepts every frame. 240 Hz input accepts every second frame. 144 Hz input over 10 s accepts between 1150 and 1205 frames. After a 1 s gap, the next frame is accepted with no burst after it.
  - `gate`: `should_encode(0, 0)` is false, `(1, 0)` and `(1, 1)` are true, `(1, 2)` is false.
  - `still_frames`: `still_interval(0..=5)` gives 35, 50, 70, 95, 120, 150 ms. `still_interval(6)` and above give 250 ms.
  - `recovery`: H.265 with fallback H.264 goes `Restart(H265)` after failure 1, `Restart(H264)` after 2. H.264 goes `Restart(H264)` after 1, `Software` after 2, `GiveUp` after 3. H.265 without a fallback gives up after 2.
- [ ] **Step 2:** Run `cargo test -p win`. Expected: compile failure.
- [ ] **Step 3:** Implement. `FrameLimiter` keeps `next_due` and accepts a frame at or after `next_due - interval / 5`. It then adds `interval` to `next_due`, or sets it to `captured_at + interval` if the frame came more than one interval late. A simulation showed that a tolerance of `interval / 10` drops frames on a jittering 120 Hz display.
- [ ] **Step 4:** Run `cargo test -p win`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(win): encoder watchdog, frame limiter and recovery rules`

---

### Task 3: Message and JSON parsing

**Files:** Modify `protocol/src/input.rs`. Create `protocol/src/api.rs`, `protocol/fuzz/` (`cargo-fuzz` target `input`, its own workspace so stable builds skip it)

**Interfaces — Produces:**

```rust
pub fn parse_input(data: &[u8]) -> Option<InputMessage>;
/// Drops moves that arrive late. Sequence 0 is always accepted.
pub struct MoveOrder;           // default(); accept(seq: u32) -> bool; saw_button(seq: u32)

pub struct Offer { pub sdp: String, pub display_id: String, pub fps: u32, pub max_bitrate: u32,
    pub codec: Option<VideoCodec>, pub preferred: Option<VideoCodec>,
    pub show_cursor: bool, pub client_id: String }
pub fn parse_offer(body: &[u8]) -> Result<Offer, String>;
pub struct StreamUpdate { pub fps: Option<u32>, pub max_bitrate: Option<u32>, pub show_cursor: Option<bool> }
pub fn parse_stream_update(body: &[u8]) -> Result<StreamUpdate, String>;
pub fn choose_codec(o: &Offer, host: &[VideoCodec]) -> VideoCodec;
pub fn status_json(name: &str, codecs: &[VideoCodec], displays: &[DisplayInfo]) -> String;
pub fn stats_json(v: &VideoStats, max_bitrate: u32) -> String;
```

- [ ] **Step 1: Write the failing tests**
  - Input layouts, little-endian. Move is 10 bytes: `01, mods u8, x u16, y u16, seq u32`. Button is 11 bytes: `02` down or `03` up, `mods u8, button u8, x u16, y u16, seq u32`. Assert exact parses, and `None` for: empty input, each length one short and one long, button 5 or higher, and tags `04`, `40`, `FF`.
  - `MoveOrder`: after 10, reject 10 and 9, accept 11. After `0xFFFF_FFFF`, accept 1. `saw_button(20)` makes 15 rejected.
  - `parse_offer`: a real client body (fields `sdp`, `displayID`, `fps`, `audio`, `showCursor`, `clientId`, `preferredCodec`, `hevcLevel`, `maxWidth`, `maxHeight`) parses. Missing or null `maxBitrateMbps` gives 50,000,000; 3 gives 3,000,000; 900 is clamped to 50 Mbps and 0 to 1 Mbps. Errors match upstream: `"Invalid JSON body"`, `"Expected an offer object"`, `"Unsupported frame rate"` (anything but 30, 60, 90, 120), `"Missing displayID"`, `"Missing sdp"`. `clientId` is trimmed and cut to 64 characters without splitting one.
  - `parse_stream_update`: the bitrate changes only when `updateBitrate` is true.
  - `choose_codec`: `codec` wins, then `preferredCodec`, then H.264. A codec the host lacks falls back to H.264, or to the host's first codec if it has no H.264.
  - `status_json` has `platform: "windows"`, `sameDevice: false`, `localSettings: false`, `screenRecording: true`, `accessibility: true`, `displayModes: false`, `virtualDisplays: false`, `codecs`, and `displays` with `id, name, width, height, pixelWidth, pixelHeight, refreshRate, primary, isVirtual: false, gpu, hdr: false`.
  - `stats_json` has upstream's names: `encoderImplementation`, `powerEfficientEncoder`, `framesEncoded`, `frameWidth`, `frameHeight`, `targetBitrate`, `maxBitrate`, `captureFps`, `hdr`, `totalEncodeTime`, `error`. `encoderImplementation` is `backend` and `powerEfficientEncoder` is `hardware`.
- [ ] **Step 2:** Run `cargo test -p protocol`. Expected: compile failure.
- [ ] **Step 3:** Implement with `serde` derives for the JSON.
- [ ] **Step 4:** Run at the same time: `cargo test -p protocol`, and `cargo +nightly fuzz run input -- -max_total_time=45` in `protocol/`. Expected: both pass with no crash.
- [ ] **Step 5:** Commit: `feat(protocol): mouse messages and session JSON`

---

### Task 4: HTTP server, token and client files

**Files:** Create `net/build.rs`, `net/src/{assets,http,auth}.rs`, `net/fuzz/` (target `http`, its own workspace)

**Interfaces — Produces:**

```rust
pub struct Request { pub method: String, pub path: String, pub query: String,
    pub headers: Vec<(String, String)>, pub body: Vec<u8>,
    pub peer: SocketAddr, pub local: SocketAddr }       // header(&self, name) -> Option<&str>, any case
pub struct Response;    // new(status), json(status, String), error(status, &str), empty(); header(k, v)
pub fn read_request(r: &mut impl BufRead, peer: SocketAddr, local: SocketAddr)
    -> Result<Option<Request>, HttpError>;             // None = closed between requests
pub fn serve(listener: TcpListener, idle: Duration, handler: Arc<dyn Fn(&Request) -> Response + Send + Sync>);
pub struct Auth;        // new() -> io::Result<(Auth, String /* token */)>
impl Auth { pub fn redeem(&self, token: &str) -> Option<String>;   // Set-Cookie value, first use only
            pub fn allowed(&self, cookie_header: Option<&str>) -> bool; }
pub fn asset(path: &str) -> Option<Asset>;  // Asset { gzip: &'static [u8], mime: &'static str }
```

- [ ] **Step 1: Write the failing tests**
  - `read_request`: a GET; a POST with a body; two requests on one connection. Errors: header block over 16 KiB gives 431, body over 256 KiB gives 413 before reading it, `Transfer-Encoding` present gives 501, two different `Content-Length` values give 400, a truncated body gives 400.
  - `serve`, over a real loopback socket: 33 open connections leave the 33rd closed at once, a connection that sends nothing is closed after `idle` (10 s in the host, 200 ms in the test), and a handler that panics leaves the server answering the next request.
  - `Auth`: the token is 32 hex characters and differs between instances. It redeems once, and the second try returns `None`. The cookie is `tailremote_session=<32 hex>; Path=/; HttpOnly; SameSite=Strict`. `allowed` finds it among other cookies and rejects a wrong value, an empty one and a prefix.
  - Assets: `/`, `/index.html` and `/display/DISPLAY1` all give `index.html`. `/app.js` is `text/javascript` and unzips to the exact file. `/../Cargo.toml` and `/nope` give `None`.
- [ ] **Step 2:** Run `cargo test -p net`. Expected: compile failure.
- [ ] **Step 3:** Implement. `build.rs` gzips every file in `web/` with `flate2` at level 9 (a build dependency only) and generates the lookup table. Use gzip, not Brotli: browsers accept Brotli only over HTTPS. Random values come from `getrandom`, comparison from `subtle::ConstantTimeEq`. All responses carry `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer` and `Cache-Control: no-store`.
- [ ] **Step 4:** Run at the same time: `cargo test -p net`, and `cargo +nightly fuzz run http -- -max_total_time=45` in `net/`. Expected: both pass.
- [ ] **Step 5:** Commit: `feat(net): HTTP server, one-time token and embedded client`

---

### Task 5: WebRTC session

**Files:**
- Create: `net/src/rtc/{mod,session,rtp,latency,bitrate}.rs`, `net/src/fake.rs`, `net/testdata/fake.h264`
- Test: `net/tests/session.rs`

**Interfaces — Produces:**

```rust
pub struct SessionConfig { pub id: String, pub client_id: String, pub local_ip: IpAddr,
    pub settings: StreamSettings, pub max_bitrate: u32,
    pub viewer_timeout: Duration }                     // 10 s in the host
pub fn start(offer_sdp: &str, c: SessionConfig, p: Arc<dyn Platform>)
    -> Result<(SessionHandle, String /* answer SDP */), String>;
impl SessionHandle {
    pub fn id(&self) -> &str;  pub fn client_id(&self) -> &str;  pub fn alive(&self) -> bool;
    pub fn video_stats(&self) -> VideoStats;  pub fn delay(&self) -> DelayReport;
    pub fn update(&self, u: StreamUpdate);
    pub fn close(&self, tell_viewer: Option<&'static str>);  // sends the text, waits up to 40 ms
    #[cfg(feature = "fake")] pub fn pause_sending(&self, pause: bool);  // sends return WouldBlock
}
#[derive(Clone, Copy, Default)]
pub struct Percentiles { pub p50_ms: f64, pub p95_ms: f64, pub p99_ms: f64, pub max_ms: f64, pub count: u64 }
#[derive(Clone, Copy, Default)]
pub struct DelayReport { pub encode: Percentiles, pub send: Percentiles, pub total: Percentiles,
    pub estimate_bps: u64 }
pub struct Histogram;   // default(); record(Duration); percentiles() -> Percentiles
pub fn last_packet_timestamp(datagram: &[u8], video_pts: &[u8]) -> Option<u32>;
pub fn encoder_bitrate(estimate_bps: u64, cap_bps: u32) -> u32;
pub fn fatal_recv_error(kind: std::io::ErrorKind) -> bool;
// feature "fake": plays a looping Annex B H.264 file split at access unit delimiters
pub struct FakePlatform; // new(h264: &'static [u8], fps: u32); inputs() -> Vec<InputMessage>; releases() -> usize
                         // one 640x360 display with id "FAKE1", H.264 only
```

`encode` is captured to encoded, `send` is encoded to last packet sent, `total` is both.

- [ ] **Step 1: Make the fake video** (240 to 400 KB is fine, committed to the repo)

```bash
ffmpeg -f lavfi -i testsrc2=size=640x360:rate=60:duration=2 -c:v libx264 -pix_fmt yuv420p \
  -profile:v high -preset veryfast -tune zerolatency -g 60 -b:v 1M \
  -bsf:v h264_metadata=aud=insert -f h264 net/testdata/fake.h264
```

- [ ] **Step 2: Write the failing unit tests**
  - `last_packet_timestamp`: returns the timestamp (bytes 4 to 7, big-endian) when byte 0's top two bits are `10`, the marker bit is set and the payload type is listed. Gives `None` for RTCP (byte 1 from 192 to 223), an unset marker, an unlisted payload type (retransmissions use their own), and under 12 bytes.
  - `Histogram`: 0.1 ms buckets up to 100 ms plus one overflow bucket, fixed memory. 95 values of 2 ms and 5 of 20 ms give p50 = 2.0 and p99 = 20.0, within 0.1.
  - `encoder_bitrate`: 90% of the estimate, never below 300,000 or above the cap.
  - `fatal_recv_error`: false for `WouldBlock`, `TimedOut`, `Interrupted` and `ConnectionReset`; true for `PermissionDenied`.
- [ ] **Step 3: Write the failing integration tests** in `net/tests/session.rs`. The viewer is a second `str0m` instance on a real loopback socket. It offers receive-only video, receive-only audio, an `input` channel and an unordered `mouse` channel with 0 retransmits. Each test finishes within 5 s.
  - `streams_video`: at least 100 frames arrive in 3 s. The first is a keyframe with parameter sets, `play_delay_max` is zero, and no datagram is over 1200 bytes.
  - `answers_audio_without_sending`: the answer accepts the audio line and no audio arrives.
  - `keyframe_on_request`: both a PLI and the text `request-keyframe` on `input` produce a keyframe within 200 ms.
  - `clicks_reach_input`: messages `01` on `mouse` and `02`, `03` on `input` reach `FakePlatform::inputs()`. A malformed message changes nothing.
  - `replace_tells_viewer`: `close(Some("session-replaced"))` delivers that text, then `alive()` is false.
  - `viewer_vanishes`: drop the viewer's socket without closing. With `viewer_timeout` at 1 s, the session ends within 2 s, `release_all` is called, and a new session then streams.
  - `backlog_counts_unsent_frames`: with `pause_sending(true)`, `backlog()` reaches 2 and the fake source skips frames. After resuming, every packet arrives and it returns to 0.
- [ ] **Step 4:** Run `cargo test -p net --features fake`. Expected: compile failure.
- [ ] **Step 5: Implement.** `Rtc` settings:

```rust
Rtc::builder()
    .clear_codecs().enable_opus(true, false).enable_h264(true).enable_h265(true)
    .set_extension(5, Extension::PlayoutDelay)
    .enable_bwe(Some(Bitrate::mbps(20))).set_bwe_smoothing(false)
    .set_send_buffer_video(4000)
```

  Rules that the tests do not fully determine:
  - Bind UDP to `(local_ip, 0)` and offer only that address. Set 1 MiB send and receive buffers with `socket2`.
  - After connecting, call `bwe().set_bitrate(Bitrate::ZERO, 2 × max_bitrate)`. Pass `encoder_bitrate` to the video only when it changes by 5% or more.
  - Drain `poll_output` to `Timeout` after every input. If the timeout is under 0.5 ms away, spin until it is due: `mio` rounds waits up to 1 ms. On `WouldBlock`, keep the packet, wait for the socket to be writable, and call `poll_output` again only once it is sent.
  - Frames arrive through a channel plus `mio::Waker`. Write each with `playout_delay(ZERO, ZERO)` and a 90 kHz timestamp from `captured_at`, choosing the payload type by `frame.codec`. For H.264, prefer `packetization-mode=1` High, then Main, then Baseline. An unnegotiated codec ends the session with an error.
  - Start the video on `Event::Connected`, not before. End the session when no packet has arrived from the viewer for `viewer_timeout`.
- [ ] **Step 6:** Run `cargo test -p net --features fake`. Expected: PASS, in under a minute.
- [ ] **Step 7:** Commit: `feat(net): WebRTC session with delay measurement`

---

### Task 6: Endpoints

**Files:** Create `net/src/routes.rs`. Test: `net/tests/routes.rs`

**Interfaces:**
- Consumes: Tasks 3, 4 and 5.
- Produces: `pub fn router(p: Arc<dyn Platform>, auth: Auth) -> Router`, with `Router::handle(&self, &Request) -> Response` and `Router::reports(&self) -> Vec<SessionReport>`: the running session, if any, and each session that ended since the last call. `pub struct SessionReport { pub id: String, pub alive: bool, pub elapsed: Duration, pub video: VideoStats, pub delay: DelayReport }`.

- [ ] **Step 1: Write the failing tests**

| Request | Expected |
|---|---|
| `GET /?token=<good>` | 200, page, `Set-Cookie` |
| The same again, with the cookie | 200, page, no new cookie |
| `GET /?token=<bad>` | 200, page, no cookie |
| Any `/api/…` without the cookie | 401, `{"error":"Authentication required.","authRequired":true}` |
| `GET /api/status` | 200, `status_json` |
| `POST /api/offer` | 200, `{"sessionID":"…","sdp":"…"}`, a 32-hex id |
| Offer for an unknown display | 404, `Display unavailable` |
| Offer from a different `clientId` | Old session gets `session-replaced` and ends |
| Offer from the same `clientId` | Old session ends without a message |
| `GET /api/sessions/{id}/stats` | 200, `stats_json` |
| `POST /api/sessions/{id}/stream` | 200, applied |
| `DELETE /api/sessions/{id}` | 200, session ends |
| Any of those three with an old id | 404, `Session closed` |
| Anything else under `/api/`, including `/audio` and `/display` | 404 with a JSON error |
| `PUT /` | 405 |

  Also `offer_uses_connection_address`: a request with `local = 127.0.0.1` gives an answer whose only candidate is `127.0.0.1`. A failed offer leaves the existing session running.
- [ ] **Step 2:** Run `cargo test -p net --features fake --test routes`. Expected: compile failure.
- [ ] **Step 3:** Implement. Start the new session before closing the old one. Set `fallback` to H.264 when the chosen codec is H.265 and the host has both.
- [ ] **Step 4:** Run the same command. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(net): session endpoints`

---

### Task 7: Host program, checked in Chrome on Linux

**Files:** Create `host/src/main.rs`, `host/src/report.rs`, `tools/chrome-smoke.mjs`

**Interfaces — Produces:** the `tailremote` binary.

```text
tailremote [--port 7445] [--capture auto|wgc|dxgi] [--codec auto|h264|h265]
tailremote selftest      (Windows, Task 8)
tailremote flash         (Windows, Task 10)
```

- [ ] **Step 1: Write the failing tests** in `host/src/main.rs` for `parse_args(&[&str]) -> Result<Command, String>`: defaults, each option, an unknown option, a port of 0 or 70000. In `report.rs`, `summary(&VideoStats, &DelayReport, elapsed: Duration) -> String` gives one line with frames per second, dropped frames, p50/p95/p99 for `encode`, `send` and `total`, the estimate in Mbps, codec, encoder and capture method.
- [ ] **Step 2: Write the browser check.** `tools/chrome-smoke.mjs` uses only Node 22: it starts headless Chrome with a temporary profile and `--remote-debugging-port=0`, opens the URL given as its argument, and uses the built-in `WebSocket` for the DevTools protocol. It passes when, within 20 s, `#screen` has `videoWidth` 640, `getVideoPlaybackQuality().totalVideoFrames` rises by 60 or more over 2 s, and no uncaught page exception was reported.
- [ ] **Step 3:** Run `cargo test -p host`. Expected: compile failure.
- [ ] **Step 4:** Implement. On Linux the host uses `FakePlatform`, through a `cfg(not(windows))` dependency so that the fake source never reaches the Windows build. On Windows, streaming, `selftest` and `flash` exit with "not built yet" until Tasks 8 to 10 add them. At startup it prints one `http://<address>:7445/?token=…` line per local IPv4 address, listing WireGuard addresses too. It listens on `0.0.0.0`. Addresses come from the `if-addrs` crate. While a session runs, `summary` goes to the console every 5 s and to `tailremote-report.txt` beside the program, with a final line covering the whole session. The 5 s lines show frames since the previous line; delays always cover the session so far.
- [ ] **Step 5:** Run `cargo test -p host`. Then start the host and run `node tools/chrome-smoke.mjs <printed URL>` using this machine's LAN address, not `127.0.0.1`. Expected: `PASS`.
- [ ] **Step 6:** Commit: `feat(host): command line, report file and Chrome check`

---

### Task 8: Windows capture, conversion and encoding, with a self-test

**Files:** Modify `host/src/main.rs` (run `selftest`), `win/src/policy.rs`. Create `win/src/{display,clock,convert,encode,selftest}.rs`, `win/src/nv12.hlsl`, `win/src/capture/{mod,wgc,dxgi}.rs`

**Interfaces:**
- Consumes: `policy.rs`, `protocol::media`.
- Produces:

```rust
pub struct Display { pub info: DisplayInfo, pub monitor: HMONITOR, pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput1, pub bounds: RECT }
pub fn displays() -> Vec<Display>;                    // id = "DISPLAY1", without the \\.\ prefix
pub enum Captured { Frame { texture: ID3D11Texture2D, captured_at: Instant }, Nothing, Recreate }
pub trait Capture { fn next(&mut self, wait: Duration) -> Result<Captured, String>;
    fn set_cursor(&mut self, show: bool);  fn name(&self) -> &'static str; }  // "wgc" / "dxgi"
pub struct Converter;   // new(&ID3D11Device, w, h); convert(&ID3D11Texture2D) -> Result<&ID3D11Texture2D, String>
pub struct Encoder;     // open(EncoderConfig, on_frame: Box<dyn Fn(EncodedFrame) + Send>) -> Result<Self, String>
impl Encoder { pub fn credits(&self) -> u32;  pub fn set_bitrate(&self, bps: u32);
    pub fn submit(&self, nv12: &ID3D11Texture2D, captured_at: Instant, key: bool) -> Result<(), String>;
    pub fn name(&self) -> &str;  pub fn error(&self) -> Option<String>; }
pub struct EncoderConfig { pub device: ID3D11Device, pub codec: VideoCodec, pub software: bool,
    pub width: u32, pub height: u32, pub fps: u32, pub bitrate: u32 }
pub fn run_selftest(report: &mut dyn Write) -> bool;
```

This code runs only on the PC. On Linux the check is that it compiles without warnings. `selftest` takes the place of unit tests.

- [ ] **Step 1: `display.rs` and `clock.rs`.** Set per-monitor-v2 DPI awareness at startup. Clock: `instant_from_qpc(ticks, now_ticks, ticks_per_second, now: Instant) -> Instant`, a pure function in `policy.rs`. Test on Linux that a tick 5 ms in the past gives `now - 5 ms`, and a future tick gives `now`.
- [ ] **Step 2: `wgc.rs`.** Free-threaded frame pool, BGRA8, 3 buffers. `SetMinUpdateInterval` to 1 ms, without which Windows can limit capture to about 60 fps. Turn off the border and the cursor. Treat all three as optional: older Windows versions lack them. A `FrameArrived` closure signals an event. `next` drains the pool, closes the older frames and keeps the newest. `captured_at` comes from `SystemRelativeTime`. A changed `ContentSize` returns `Recreate`.
- [ ] **Step 3: `dxgi.rs`.** `DuplicateOutput`, `AcquireNextFrame`, copy to an owned texture, then `ReleaseFrame` straight away. `captured_at` comes from `LastPresentTime`; a pointer-only update (zero) returns `Nothing`. `ACCESS_LOST`, device removed and a size change return `Recreate`. It does not draw the cursor in this stage.
- [ ] **Step 4: `convert.rs`.** Port upstream's SDR path (`vsMain`, `psY`, `psUV`, `mode == 0`) from `windows/host/media/DesktopColor.cpp`: BT.709, 16–235 range, left-sited chroma. Draw to the luma and chroma planes of one NV12 texture, compiled at runtime with `D3DCompile` at level 3. Call `SetMultithreadProtected(TRUE)` on the device.
- [ ] **Step 5: `encode.rs`,** following upstream's `Encoder.cpp`:
  - `MFStartup(MFSTARTUP_LITE)`. Find the encoder with `MFTEnum2`, flags hardware plus sort-and-filter, restricted to the display's adapter with `MFT_ENUM_ADAPTER_LUID`. Unlock async mode, then attach the D3D device manager.
  - Codec settings, ignoring any the driver refuses: rate control CBR; buffer size half the bitrate; mean and maximum bitrate both the target; low latency on; B-frames 0; keyframe interval `min(7200, fps × 240)` for H.265 and `fps × 4` for H.264; quality versus speed 50. Set rate control, low latency and bitrate again after `SetInputType`, which can reset them.
  - Output type first, then input. H.265 Main; for H.264 try High, Main, then Constrained Baseline. Progressive, square pixels, BT.709 matrix, primaries and transfer, nominal range 16–235.
  - Input textures come from `MFCreateVideoSampleAllocatorEx`, which reuses a texture only after the encoder releases it. Copy the converted frame in with `CopySubresourceRegion`.
  - One thread blocks in `GetEvent`: "need input" adds a credit, "have output" calls `on_frame`. Match output to `captured_at` by sample time. Sample times must always rise.
  - `software: true` uses the synchronous H.264 encoder with CPU copies.
- [ ] **Step 6: `selftest.rs`.** For each display: capture 3 s with each method while drawing a small animated window, and report frames per second and capture age. Then encode 240 frames at the display's size with H.265 and H.264 hardware and H.264 software, and report the encoder name, p50/p95 encode time, and whether the first frame is a keyframe with parameter sets. Print `PASS` or `FAIL` with the reason for each, plus Windows version, GPU, driver version, refresh rate and whether HDR is on. Write everything to `selftest-report.txt`. The whole run takes about a minute.
- [ ] **Step 7:** Run at the same time: `cargo test -p win`, and `cargo xwin clippy --workspace --target x86_64-pc-windows-msvc -- -D warnings`. Expected: PASS, no warnings.
- [ ] **Step 8:** Commit: `feat(win): capture, NV12 conversion, hardware encoding and selftest`
- [ ] **Step 9: First PC check.** Build with `--profile quick`, copy to `dist/`, and ask Scott to run `tailremote.exe selftest` and return the report. **Stop here until it shows at least one capture method and one hardware encoder passing.**

---

### Task 9: Windows video pipeline and mouse

**Files:** Create `win/src/{pipeline,mouse}.rs`; modify `win/src/{lib,policy}.rs`, `host/src/main.rs`

**Interfaces — Produces:** `pub struct WindowsPlatform` implementing `Platform`, with `WindowsPlatform::new(capture: CaptureChoice, codec: Option<VideoCodec>)`, using `CaptureChoice` from `policy.rs`.

- [ ] **Step 1: Write the failing test** in `policy.rs`: `to_virtual_desktop(x: u16, y: u16, display: Rect, desktop: Rect) -> (i32, i32)`, with `pub struct Rect { left, top, right, bottom: i32 }`. A single 2560×1440 display maps (0, 0) near 0 and (65535, 65535) near 65535. A second display at x = -1920 maps its left edge to 0. The result stays within 0 to 65535. Formula: `pixel = lo + norm × (size - 1)`, then `round((pixel - virtual_lo + 0.5) × 65536 / virtual_size)`.
- [ ] **Step 2: `pipeline.rs`.** One thread, above-normal priority, with `timeBeginPeriod(1)` held while streaming:
  1. Wait for a frame. `Auto` uses WGC and moves to DXGI if WGC fails to start or gives no frame within 2 s.
  2. Skip it unless `FrameLimiter::accept` and `should_encode` both allow it. Keep the newest skipped texture, and encode it if nothing newer arrives once there is room.
  3. Convert, submit, and update `Watchdog`.
  4. If the picture is still, submit the last one again after `still_interval`, or at once when a keyframe is requested. This is what gives a new viewer a picture on an idle desktop.
  5. On an encoder error or stall, follow `next_recovery` and force a keyframe. On `Recreate`, rebuild capture, converter and encoder. `GiveUp`, or 15 failures in a row, calls `FrameSink::failed`.
- [ ] **Step 3: `mouse.rs`.** `SendInput` with absolute, virtual-desktop moves. A button message moves first, then presses. Buttons 0 to 4 are left, middle, right, X1 and X2. Use `MoveOrder`. Track held buttons so that `release_all` lifts them, and ignore a release for a button that is not held.
- [ ] **Step 4:** Use `WindowsPlatform` in the host on Windows. `codecs()` lists H.265 only if a hardware H.265 encoder opens at 1280×720; test once at startup.
- [ ] **Step 5:** Run at the same time: `cargo test --workspace --features net/fake`, and `cargo xwin clippy --workspace --target x86_64-pc-windows-msvc -- -D warnings`. Expected: PASS.
- [ ] **Step 6:** Commit: `feat(win): video pipeline and mouse input`

---

### Task 10: Measuring tools, size check and CI

**Files:** Modify `host/src/main.rs` (run `flash`). Create `tests/*.test.mjs`, `win/src/flash.rs`, `tools/click-latency.js`, `tools/size.sh`, `docs/stage-1-test.md`, `.github/workflows/ci.yml`

- [ ] **Step 1: `flash.rs`.** `tailremote flash` opens a borderless full-screen window that switches between black and white on each left-button press and repaints immediately. Esc closes it.
- [ ] **Step 2: `tools/click-latency.js`,** pasted into the browser console on either host's viewer page. It uses only what both pages share: `#stage` and `#screen`. It sends 100 synthetic clicks to the middle of `#stage` (`mousedown` on it, `mouseup` on `window` 30 ms later), 300 to 500 ms apart at random. `requestVideoFrameCallback` plus a small canvas copy of the centre detect the change. Each delay is the frame's `presentationTime` minus the click time. It prints count, missed, p50, p95 and the raw values as JSON, and takes about 45 s. It refuses to start if the centre is neither black nor white.
- [ ] **Step 3: `tools/size.sh`** builds `--release` for Windows, then prints the program size and its `xz -9e` size. It exits with an error above 2,097,152 bytes compressed. LZMA is also what the NSIS installer will use.
- [ ] **Step 4:** Run `tools/size.sh` in the background. If it fails, use `cargo bloat --release --crates` to find the largest crates and report them to Scott before removing anything.
- [ ] **Step 5: `ci.yml`,** on pushes to `main` and pull requests, with `paths-ignore: ['**.md', 'docs/**']`, `permissions: contents: read`, and two parallel jobs. `test`: fmt check, clippy, all workspace tests, upstream's `codec-sdp` and `input-sender` tests (copied to `tests/`, where their `../web/` imports resolve) with `node --test`, and both fuzz targets for 45 s each. `windows`: install `lld clang llvm` and `cargo-xwin`, cache `~/.cache/cargo-xwin`, run `tools/size.sh`, then upload the program. Pinned actions:

```yaml
actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1        # v7.0.1
actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9           # v6.1.0
https://data.forgejo.org/forgejo/upload-artifact@cb8afe72b42edc798abfb8fcb556cf660d894245 # v5 (the github.com one refuses Forgejo)
```

- [ ] **Step 6: `docs/stage-1-test.md`:** the steps in Task 11, written for Scott, including this firewall rule for an administrator PowerShell and the command that removes it:

```powershell
New-NetFirewallRule -DisplayName "TailRemote Rust test" -Direction Inbound -Action Allow -Profile Any `
  -Program "C:\tailremote-test\tailremote.exe" -RemoteAddress 10.0.0.0/8,172.16.0.0/12,192.168.0.0/16
Remove-NetFirewallRule -DisplayName "TailRemote Rust test"
```

- [ ] **Step 7:** Run `cargo xwin clippy --workspace --target x86_64-pc-windows-msvc -- -D warnings` and `node --test tests/` at the same time. Expected: PASS.
- [ ] **Step 8:** Commit: `feat: click-delay test, size check and CI`. Creating a remote repository and pushing is Scott's decision.

---

### Task 11: Measure on the PC and decide

**Files:** Create `docs/stage-1-results.md`

Scott runs these. Same PC, viewer, browser, display and network for both programs, HDR off, 1440p at 120 Hz or the display's limit, game in borderless mode. The original TailRemote uses its Direct Network mode, so neither run goes through Tailscale.

- [ ] **Step 1: Capture method.** One minute in a game with `--capture wgc`, then one with `--capture dxgi`. Use the one with the lower p95 `total` for the rest.
- [ ] **Step 2: Endurance.** 10 minutes in a game over the LAN. This run stays long: the pass mark is 10 minutes. Send back `tailremote-report.txt`.
- [ ] **Step 3: Click delay.** With `tailremote flash` running on the PC, run `tools/click-latency.js` three times against each program, alternating between them. Only one program streams at a time.
- [ ] **Step 4: WireGuard.** From outside the LAN: connect, play for 2 minutes, send back the report. This checks that it works. The pass marks below apply to the LAN.
- [ ] **Step 5: Everyday checks.** Reload the page, turn the viewer's Wi-Fi off for 10 s, connect a second device, leave the desktop idle for 2 minutes. Each time the picture must come back or, for the first of two devices, the page must say the connection was lost.
- [ ] **Step 6: Fill in the results.**

| Check | Pass mark | Measured by |
|---|---|---|
| Frame rate | 1440p at 120 fps, or the display's limit, for 10 minutes | Step 2 report, frames per second |
| Host delay | 95% of frames within 10 ms | Step 2 report, `total` p95 |
| Click to screen | Within 5 ms of the original | Step 3, difference between the medians |
| Program size, compressed | 2 MB or less | `tools/size.sh` |

- [ ] **Step 7: Decide with Scott.**
  - All pass: write the stage 2 plan.
  - Host delay fails in `encode`: the encoder or GPU load is the cause, not `str0m`. Try raising the GPU priority and the other capture method first.
  - Host delay fails in `send`, or click delay fails: tune `str0m`'s pacing, or port upstream's pacer and bandwidth estimator, as the spec says. If that fails too, return to the approach decision.
  - Only size fails: decide whether to accept the measured size or cut dependencies.
- [ ] **Step 8:** Commit: `docs: stage 1 results`
