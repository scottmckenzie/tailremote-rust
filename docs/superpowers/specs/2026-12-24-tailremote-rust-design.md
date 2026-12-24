# TailRemote in Rust: Windows game-streaming host

Status: draft, awaiting approval
Source studied: LewisOrton/tailremote at `f35f252` (v2.4.0), AGPL-3.0

Items marked **(call)** were chosen by Claude, not by Scott, and are open to change.

## Intent

A small, memory-safe remote desktop host for a Windows PC with an AMD graphics
card, fast enough to play games on from a browser on another device.

- Scott wants Rust for its memory safety, over C and C++.
- Existing Rust alternatives (Glass, Fernsicht, Dalker) are 7 to 106 MB on
  Linux and 9 to 18 MB on Windows. Small size is a main reason to build this.
- TailRemote is small and fast, but has no mouse capture or gamepad support, so
  a plain port would not be enough for many games.

## Goals

1. Stream the desktop and games to TailRemote's web client.
2. Playable input: keyboard, mouse, captured mouse, gamepads.
3. System sound.
4. Access over the LAN, including from outside through WireGuard. Scott uses
   WireGuard, not Tailscale.
5. A Windows installer.
6. A small download. Target: installer of 3 MB or less **(call)**, revisited
   once stage 1 gives a real number.

## Not in this version

Clipboard sync, file transfer, a settings window, virtual displays, remote
unlock, a self-updater, Wake-on-LAN, HDR, Tailscale support, HTTPS, macOS and
Linux hosts, a native client. Leaving out HDR, Tailscale and HTTPS are calls;
Scott asked for LAN to be the default, not for Tailscale to be removed.

## What would make this a failure

- Noticeably slower than the original on the same PC.
- `unsafe` code spread through the parts that read network data.
- Growing to the size of the alternatives.

## Constraints

- The project must be AGPL-3.0 and credit TailRemote, since it is a derived work.
- Upstream takes no outside pull requests. This is a separate project, and
  upstream changes are carried over by hand.
- Development happens on a Linux machine with no Windows and an Intel GPU.
  Capture, AMD encoding, input and the installer can only be tested on Scott's PC.

## Approaches considered

| | Trade-off | Outcome |
|---|---|---|
| A. New Rust host using `str0m` for WebRTC | Safe network code from the start. `str0m`'s latency and size are unproven here. | **Picked by Scott** |
| B. Replace the C++ gradually, C engine last | Always works, but network code stays in C longest and the build stays mixed. | Rejected |
| C. Translate everything, including the 13k-line C engine | Probably the smallest result. Most work, and WebRTC bugs become ours. | Rejected |

## Structure

One Cargo workspace **(call)**:

| Crate | Job | `unsafe` |
|---|---|---|
| `protocol` | Parse and build input messages and JSON bodies | forbidden |
| `net` | HTTP server, access checks, WebRTC session, pacing | forbidden |
| `opus-enc` | Opus encoder, ported from `shared/TailOpus.c` | forbidden |
| `win` | Capture, encoding, sound, input, gamepads, tray, firewall | allowed, each block explained |
| `host` | The program: startup, settings, wiring | forbidden |

`win` offers safe types to the rest. Third-party crates may contain `unsafe`;
the rule covers our own code.

All crates except `win` and `host` build and test on Linux.

### Video

1. Capture with Windows Graphics Capture, falling back to DXGI Desktop
   Duplication, as upstream does. Stage 1 measures both on real games.
2. Convert to NV12 on the GPU, using BT.709, which upstream selects for AMD.
3. Encode H.265 or H.264 with the AMD hardware encoder through Media
   Foundation, in low-latency mode with no B-frames.
4. Hand frames to `str0m`, with bitrate driven by its bandwidth estimate.

Rules:
- Never queue old frames. If the encoder or network is behind, drop to the newest.
- If the hardware encoder accepts frames but produces nothing (a failure
  upstream had to handle on AMD), restart it, then switch H.265 to H.264.
- Software encoding is a last resort, and the status page says when it is in use.

### WebRTC

- `str0m` with its `wincrypto` feature, so Windows supplies the crypto.
- One thread owns the UDP socket and the session. No async runtime **(call)**.
- One active viewer. A new viewer replaces the old one, which is told
  `session-replaced`, matching upstream's behaviour.
- To check in stage 1: whether `str0m` sends the playout-delay header, which
  tells browsers to minimise buffering. If not, add it.

### Sound

WASAPI loopback, encoded as Opus stereo. The encoder is ported to Rust so the
build needs no C, and tested on Linux against the original C code.

### Web server and client

- A small threaded HTTP/1.1 server using `httparse` and `serde_json` **(call)**.
- Web files are a copy of upstream's `web/`, embedded in the program compressed.
- Endpoints kept with upstream's request and response formats:

| Endpoint | Purpose |
|---|---|
| `GET /`, `GET /display/{id}`, static files | The client |
| `GET /api/status`, `GET /api/device` | Host, display and session details |
| `POST /api/auth` | LAN passcode |
| `POST /api/offer` | Start a session |
| `GET /api/sessions/{id}/stats` | Statistics |
| `POST /api/sessions/{id}/stream`, `/audio`, `/display` | Change a session |
| `DELETE /api/sessions/{id}` | End a session |
| `GET`, `POST /api/control-state` | Reports whether the caller is viewing; `POST` ends the caller's session |

- Everything else under `/api/` returns 404 with a JSON error.
- `/api/status` gains a `features` list. The client hides controls for features
  the host lacks. This is a change to our copy of the client.

### Input

Upstream messages `0x01` to `0x08` are kept byte for byte. New messages start at
`0x40` to stay clear of future upstream ones **(call)**. All are little-endian.

| Tag | Message | Fields |
|---|---|---|
| `0x40` | Captured mouse move | seq u32, total x i32, total y i32 |
| `0x41` | Gamepad state | slot u8, connected u8, seq u32, buttons u16, triggers 2×u8, sticks 4×i16 |
| `0x42` | Capture on/off | on u8 |
| `0x43` | Captured mouse button | button u8, down u8 |

- `0x40` and `0x41` use the existing `mouse` channel, which does not resend lost
  packets. `0x42` and `0x43` use the reliable `input` channel.
- `0x40` sends running totals, not differences, so a lost packet corrects itself
  on the next one. Totals reset on `0x42`.
- `0x41` sends the full state on every change, and every 100 ms while connected,
  so a lost button release cannot stick.
- `0x43` exists because upstream's button messages also move the cursor to an
  absolute position, which would jerk the view in a game.
- Up to four gamepads, mapped to virtual Xbox 360 controllers. Rumble is left out.
- When a session ends or drops, all keys, buttons and gamepads are released.
- In captured mode the client asks for the host cursor to be drawn in the video,
  using the existing `showCursor` stream option, so game menus stay usable.
- The client gets a capture-mouse button. Esc releases it, as browsers require.

Gamepads need the ViGEmBus driver on the PC. The installer does not include it;
the host detects it and links to its download page. ViGEmBus was archived in
November 2023 (last release v1.22.0), so it gets no more fixes. Glass still uses
it. Stage 2 starts by confirming it works on the PC; if not, gamepads are dropped
from this version and the rest goes ahead.

### Access and security

LAN access is the default and only mode **(call)**.

- The default port is 7445 **(call)**, changeable in the settings file. The original
  uses 7443, 7444 and 17581, so both can be installed for side-by-side tests.
- The host listens on all network adapters. The Windows firewall rule accepts
  only private address ranges, so WireGuard clients on another subnet can connect
  while internet addresses cannot. It applies to every Windows network type,
  because a WireGuard adapter may be classed as Public.
- The WebRTC address offered to the viewer is the local address its HTTP
  connection arrived on. That works on the LAN, with WireGuard on the router and
  with WireGuard on the PC. Upstream guesses from the subnet instead.
- WebRTC packets stay at 1200 bytes or less, to fit inside a WireGuard tunnel.
- Access needs a generated passcode, then a session cookie, with a constant-time
  comparison and a per-address limit on wrong attempts, as upstream does.
- State-changing requests must have a matching `Origin`. The `Host` must be an IP
  address, this PC's name, or a name listed in the settings file, which blocks
  DNS rebinding.

The page is plain HTTP. WireGuard encrypts it between the viewer and the tunnel's
end; beyond that, and on the LAN itself, the passcode and WebRTC setup are
readable by anyone who can intercept traffic. Use trusted networks only.

Effect of plain HTTP on games, from MDN's compatibility data:

| Browser feature | On plain HTTP |
|---|---|
| Mouse capture | Works |
| Gamepads | No HTTPS requirement listed, but Fernsicht reports some browsers have one. Checked in stage 2. |
| Sending Alt+Tab, Esc and the Windows key to the host | Not available (Chrome and Edge only, HTTPS only) |
| Lowest-delay mouse events (`pointerrawupdate`) | Not available in Chrome 142 or later; normal mouse events are used |

HTTPS with Scott's own certificate can be added later to lift these limits.

Network parsers get size limits and fuzz tests.

### Tray icon and installer

With no settings window, a tray icon covers the essentials **(call)**: open the
client, copy the link, show or change the passcode, turn access on or off, view
the log, quit.

Installer, built with NSIS from Linux **(call)**:
- Installs to Program Files, asking for administrator approval once.
- Adds a firewall rule for this program and an uninstall entry.
- Starts the host at sign-in, with a checkbox to turn that off.
- Installing over an older version upgrades it and keeps settings.
- Uninstalling removes the firewall rule.
- It is unsigned, so Windows SmartScreen will warn. Signing needs a paid
  certificate and can come later.

### Known limits of this version

- The host runs as a normal program, not a service. It cannot show the sign-in,
  lock or UAC screens, and is unavailable until someone signs in.
- Windows blocks its input to games that run as administrator.
- Exclusive full-screen games may not capture well. Borderless is recommended.
- Anti-cheat software may reject simulated input or virtual controllers.
- Browsers keep shortcuts such as Ctrl+W, and the system keys listed above.

## Stages

**Stage 1: speed and size test.** Capture, AMD encoding, `str0m`, and just enough
HTTP to show video in the client, protected by a one-time token. Tested on the
LAN and through WireGuard. Decide whether to continue:

| Check | Pass mark (call) |
|---|---|
| Frame rate | 1440p at 120 fps, or the display's limit, for 10 minutes in a game |
| Host delay, capture to send | 95% of frames within 10 ms |
| Click-to-screen delay | Within 5 ms of the original TailRemote on the same PC |
| Program size, compressed | 2 MB or less, leaving room for the rest |

If delay fails, tune `str0m`'s pacing or port upstream's pacer and bandwidth
estimator. If that fails too, return to the approach decision.

**Stage 2: playable.** All input, sound, LAN access, tray icon. Done when
a mouse-and-keyboard game and a gamepad game are both playable.

**Stage 3: installer.** Done when install, upgrade, sign-in start and uninstall
all work on the PC.

## Testing

- On Linux: unit tests for parsing, access checks, input state and gamepad
  mapping; fuzzing; the Opus comparison; upstream's `input-sender` and
  `codec-sdp` client tests; a Chrome session against a fake video source.
- On the PC: a `selftest` command that checks capture, each encoder, sound,
  input and ViGEmBus, and writes one report file to send back.
- CI in `.github/workflows/`, actions pinned to commit hashes, docs-only changes
  skipped. It runs the Linux tests and builds the Windows installer.

## Left to the builder

Exact crate versions, thread layout inside `win`, log format, settings file
format, tray artwork, and how Windows builds are produced on Linux (starting
point: the MSVC target through `cargo-xwin`; not installed here yet).

The final product name is open. `tailremote-rust` is a working name.
