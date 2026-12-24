//! Runs real sessions against a second `str0m` peer over loopback sockets.
use net::FakePlatform;
use net::rtc::{SessionConfig, SessionHandle, start};
use protocol::api::StreamUpdate;
use protocol::input::InputMessage;
use protocol::media::{
    DisplayInfo, EncodedFrame, FrameSink, InputSink, Platform, StreamSettings, VideoCodec,
    VideoStats, VideoStream, has_parameter_sets,
};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::media::{Direction, KeyframeRequestKind, MediaData, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, Input, Output, Rtc, RtcError};

static VIDEO: &[u8] = include_bytes!("../testdata/fake.h264");

const MS: Duration = Duration::from_millis(1);

// ---- The viewer: what the browser does, as far as the host can tell.

struct Viewer {
    rtc: Rtc,
    socket: UdpSocket,
    pending: Option<SdpPendingOffer>,
    video: Mid,
    audio: Mid,
    input: ChannelId,
    mouse: ChannelId,
    open: Vec<ChannelId>,
    frames: Vec<MediaData>,
    audio_packets: usize,
    texts: Vec<String>,
    largest_datagram: usize,
    /// Where the host is.
    host: Option<SocketAddr>,
    host_hung_up: bool,
    /// Answers connection checks, but never gets as far as encryption.
    only_checks: bool,
    last_check: Vec<u8>,
}

impl Viewer {
    fn new(codecs: &[VideoCodec]) -> (Viewer, String) {
        Viewer::with_media(codecs, true)
    }

    fn with_media(codecs: &[VideoCodec], want_video: bool) -> (Viewer, String) {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // Bandwidth probes can exceed the default buffer when the machine is busy.
        socket2::SockRef::from(&socket)
            .set_recv_buffer_size(1 << 20)
            .unwrap();
        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_opus(true, false)
            .enable_vp8(true)
            .enable_h264(codecs.contains(&VideoCodec::H264))
            .enable_h265(codecs.contains(&VideoCodec::H265))
            .set_extension(5, Extension::PlayoutDelay)
            .build(Instant::now());
        let candidate = Candidate::host(socket.local_addr().unwrap(), "udp").unwrap();
        rtc.add_local_candidate(candidate);
        let mut change = rtc.sdp_api();
        let audio = change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let video = if want_video {
            change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None)
        } else {
            audio
        };
        let input = change.add_channel("input".into());
        let mouse = change.add_channel_with_config(ChannelConfig {
            label: "mouse".into(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..Default::default()
        });
        let (offer, pending) = change.apply().unwrap();
        let viewer = Viewer {
            rtc,
            socket,
            pending: Some(pending),
            video,
            audio,
            input,
            mouse,
            open: vec![],
            frames: vec![],
            audio_packets: 0,
            texts: vec![],
            largest_datagram: 0,
            host: None,
            host_hung_up: false,
            only_checks: false,
            last_check: vec![],
        };
        (viewer, offer.to_sdp_string())
    }

    fn accept(&mut self, answer: &str) {
        let answer = SdpAnswer::from_sdp_string(answer).unwrap();
        let pending = self.pending.take().unwrap();
        self.rtc.sdp_api().accept_answer(pending, answer).unwrap();
    }

    /// Runs until `done` holds, or gives up after `limit` and returns false.
    fn run_until(&mut self, limit: Duration, mut done: impl FnMut(&Viewer) -> bool) -> bool {
        let end = Instant::now() + limit;
        let mut buf = [0; 2048];
        loop {
            let due = self.drain();
            if done(self) {
                return true;
            }
            let now = Instant::now();
            if now >= end {
                return false;
            }
            // `done` may look at the host, so wake up often even if nothing arrives.
            let wait = due.min(end).min(now + 5 * MS).max(now + MS / 10) - now;
            self.socket.set_read_timeout(Some(wait)).unwrap();
            let received = self.socket.recv_from(&mut buf);
            let now = Instant::now();
            match received {
                Ok((n, source)) => {
                    self.largest_datagram = self.largest_datagram.max(n);
                    let destination = self.socket.local_addr().unwrap();
                    let r = Receive::new(Protocol::Udp, source, destination, &buf[..n]).unwrap();
                    self.rtc.handle_input(Input::Receive(now, r)).unwrap();
                }
                Err(_) => self.rtc.handle_input(Input::Timeout(now)).unwrap(),
            }
        }
    }

    fn run_for(&mut self, time: Duration) {
        self.run_until(time, |_| false);
    }

    fn drain(&mut self) -> Instant {
        loop {
            let output = match self.rtc.poll_output() {
                // How `str0m` reports a host that hangs up before the data
                // channels are ready.
                Err(RtcError::Sctp(_)) => return Instant::now(),
                output => output.unwrap(),
            };
            match output {
                Output::Timeout(t) => return t,
                Output::Transmit(t) => {
                    self.host = Some(t.destination);
                    // Encryption starts with a 20 or more.
                    let check = t.contents[0] < 2;
                    if check {
                        self.last_check = t.contents.to_vec();
                    }
                    if check || !self.only_checks {
                        // A host that has gone away is not the viewer's problem.
                        let _ = self.socket.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(Event::Closed) => self.host_hung_up = true,
                Output::Event(Event::MediaData(m)) if m.mid == self.video => self.frames.push(m),
                Output::Event(Event::MediaData(_)) => self.audio_packets += 1,
                Output::Event(Event::ChannelOpen(id, _)) => self.open.push(id),
                Output::Event(Event::ChannelData(d)) if !d.binary => {
                    assert_eq!(d.id, self.input);
                    self.texts.push(String::from_utf8(d.data).unwrap());
                }
                Output::Event(_) => {}
            }
        }
    }

    fn send(&mut self, channel: ChannelId, binary: bool, data: &[u8]) {
        let mut channel = self.rtc.channel(channel).expect("channel is open");
        assert!(channel.write(binary, data).unwrap());
        self.drain();
    }

    /// Runs until both channels are open and some video has arrived.
    fn settle(&mut self) {
        let ready = self.run_until(3000 * MS, |v| v.open.len() == 2 && !v.frames.is_empty());
        assert!(ready, "no video within 3 s");
    }

    /// Runs until the last frame is about 10 after a keyframe, so that the next
    /// one in the video is still 800 ms away.
    fn settle_after_keyframe(&mut self) {
        self.settle();
        let ok = self.run_until(2500 * MS, |v| {
            let last_key = v.frames.iter().rposition(|f| f.is_keyframe());
            last_key.is_some_and(|i| (10..=20).contains(&(v.frames.len() - i)))
        });
        assert!(ok, "no quiet spot after a keyframe");
    }

    fn keyframe_within(&mut self, limit: Duration) -> bool {
        let seen = self.frames.len();
        self.run_until(limit, |v| v.frames[seen..].iter().any(|f| f.is_keyframe()))
    }
}

// ---- Platforms

/// Hands everything to the fake source and keeps the sink for the test to look at.
struct Spy {
    fake: FakePlatform,
    sink: Mutex<Option<Arc<dyn FrameSink>>>,
}

impl Spy {
    fn new() -> Arc<Spy> {
        Arc::new(Spy {
            fake: FakePlatform::new(VIDEO, 60),
            sink: Mutex::new(None),
        })
    }

    fn backlog(&self) -> usize {
        self.sink.lock().unwrap().as_ref().unwrap().backlog()
    }
}

impl Platform for Spy {
    fn device_name(&self) -> String {
        self.fake.device_name()
    }
    fn displays(&self) -> Vec<DisplayInfo> {
        self.fake.displays()
    }
    fn codecs(&self) -> Vec<VideoCodec> {
        self.fake.codecs()
    }
    fn start_video(
        &self,
        s: StreamSettings,
        sink: Arc<dyn FrameSink>,
    ) -> Result<Box<dyn VideoStream>, String> {
        *self.sink.lock().unwrap() = Some(sink.clone());
        self.fake.start_video(s, sink)
    }
    fn input(&self, display_id: &str) -> Result<Box<dyn InputSink>, String> {
        self.fake.input(display_id)
    }
}

/// Sends only the frames the test gives it, and records what it is told.
#[derive(Default)]
struct Manual {
    sink: Mutex<Option<Arc<dyn FrameSink>>>,
    told: Arc<Mutex<Vec<String>>>,
    releases: Arc<AtomicUsize>,
    panic_on_input: bool,
    refuse_video: bool,
    /// How long `set_fps` holds up the session thread.
    slow_fps: Duration,
}

impl Manual {
    fn sink(&self) -> Option<Arc<dyn FrameSink>> {
        self.sink.lock().unwrap().clone()
    }

    fn told(&self) -> Vec<String> {
        self.told.lock().unwrap().clone()
    }

    fn releases(&self) -> usize {
        self.releases.load(Ordering::SeqCst)
    }
}

struct ManualStream {
    told: Arc<Mutex<Vec<String>>>,
    slow_fps: Duration,
}

impl ManualStream {
    fn note(&self, what: String) {
        self.told.lock().unwrap().push(what);
    }
}

impl VideoStream for ManualStream {
    fn request_keyframe(&self) {
        self.note("keyframe".into());
    }
    fn set_bitrate(&self, bps: u32) {
        self.note(format!("bitrate {bps}"));
    }
    fn set_fps(&self, fps: u32) {
        self.note(format!("fps {fps}"));
        std::thread::sleep(self.slow_fps);
    }
    fn set_show_cursor(&self, show: bool) {
        self.note(format!("cursor {show}"));
    }
    fn stats(&self) -> VideoStats {
        VideoStats {
            backend: "manual".into(),
            frames_encoded: 7,
            ..Default::default()
        }
    }
}

impl Drop for ManualStream {
    fn drop(&mut self) {
        self.note("stopped".into());
    }
}

struct ManualInput {
    releases: Arc<AtomicUsize>,
    panics: bool,
}

impl InputSink for ManualInput {
    fn handle(&mut self, _: &InputMessage) {
        assert!(!self.panics, "this input sink panics on purpose");
    }
    fn release_all(&mut self) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
}

impl Platform for Manual {
    fn device_name(&self) -> String {
        "manual".into()
    }
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![]
    }
    fn codecs(&self) -> Vec<VideoCodec> {
        vec![VideoCodec::H265, VideoCodec::H264]
    }
    fn start_video(
        &self,
        s: StreamSettings,
        sink: Arc<dyn FrameSink>,
    ) -> Result<Box<dyn VideoStream>, String> {
        if self.refuse_video {
            return Err("no encoder".into());
        }
        self.told.lock().unwrap().push(format!(
            "start {} fallback {:?} fps {} bitrate {} cursor {}",
            s.codec.as_str(),
            s.fallback,
            s.fps,
            s.start_bitrate,
            s.show_cursor
        ));
        *self.sink.lock().unwrap() = Some(sink);
        Ok(Box::new(ManualStream {
            told: self.told.clone(),
            slow_fps: self.slow_fps,
        }))
    }
    fn input(&self, display_id: &str) -> Result<Box<dyn InputSink>, String> {
        if display_id != "FAKE1" {
            return Err("no such display".into());
        }
        Ok(Box::new(ManualInput {
            releases: self.releases.clone(),
            panics: self.panic_on_input,
        }))
    }
}

// ---- Helpers

fn config() -> SessionConfig {
    SessionConfig {
        id: "s1".into(),
        client_id: "c1".into(),
        local_ip: Ipv4Addr::LOCALHOST.into(),
        settings: StreamSettings {
            display_id: "FAKE1".into(),
            codec: VideoCodec::H264,
            fallback: None,
            fps: 60,
            start_bitrate: 4_000_000,
            show_cursor: false,
        },
        max_bitrate: 20_000_000,
        viewer_timeout: Duration::from_secs(3),
    }
}

fn connect_with(c: SessionConfig, p: Arc<dyn Platform>) -> (SessionHandle, Viewer) {
    let (mut viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let (session, answer) = start(&offer, c, p).unwrap();
    viewer.accept(&answer);
    (session, viewer)
}

fn connect(p: Arc<dyn Platform>) -> (SessionHandle, Viewer) {
    connect_with(config(), p)
}

/// Connects to a `Manual` platform and waits until it was asked for video.
fn connect_manual(p: &Arc<Manual>) -> (SessionHandle, Viewer, Arc<dyn FrameSink>) {
    let (session, mut viewer) = connect(p.clone());
    let ready = viewer.run_until(3000 * MS, |v| v.open.len() == 2 && p.sink().is_some());
    assert!(ready, "not connected within 3 s");
    let sink = p.sink().unwrap();
    (session, viewer, sink)
}

fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while !done() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(MS);
    }
    true
}

fn frame(codec: VideoCodec, data: Vec<u8>, captured_at: Instant) -> EncodedFrame {
    EncodedFrame {
        codec,
        data,
        key: true,
        captured_at,
        encoded_at: Instant::now(),
    }
}

/// An IDR slice of `len` bytes behind parameter sets.
fn picture(len: usize) -> Vec<u8> {
    let mut d = vec![
        0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 1, 2, 0, 0, 0, 1, 0x65,
    ];
    d.resize(d.len() + len, 0xAB);
    d
}

// ---- Tests

#[test]
fn streams_video() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    assert_eq!((session.id(), session.client_id()), ("s1", "c1"));
    viewer.run_for(3000 * MS);

    assert!(viewer.frames.len() >= 100, "{} frames", viewer.frames.len());
    let first = &viewer.frames[0];
    assert!(first.is_keyframe());
    assert!(has_parameter_sets(VideoCodec::H264, &first.data));
    for f in &viewer.frames {
        assert_eq!(f.ext_vals.play_delay_min, Some(MediaTime::ZERO));
        assert_eq!(f.ext_vals.play_delay_max, Some(MediaTime::ZERO));
        assert!(f.contiguous);
    }
    assert!(viewer.frames.windows(2).all(|w| w[0].time < w[1].time));
    assert!(
        viewer.largest_datagram <= 1200,
        "{}",
        viewer.largest_datagram
    );
    assert!(
        viewer.largest_datagram > 1000,
        "packets are needlessly small"
    );

    let delay = session.delay();
    let frames = viewer.frames.len() as u64;
    for p in [delay.encode, delay.send, delay.total] {
        assert!(p.count >= frames && p.count <= frames + 5, "{}", p.count);
        assert!(p.p50_ms <= p.p95_ms && p.p95_ms <= p.p99_ms && p.p99_ms <= p.max_ms);
    }
    assert!(delay.total.max_ms >= delay.send.max_ms);
    assert!(delay.estimate_bps >= 1_000_000, "{}", delay.estimate_bps);
    let stats = session.video_stats();
    assert!(stats.frames_encoded >= frames);
    assert_eq!((stats.width, stats.height), (640, 360));
    assert_eq!(stats.error, "");
    assert!(session.alive());
    // Shown by `cargo test -- --nocapture`, for the report.
    println!(
        "encode {:?}\nsend {:?}\ntotal {:?}",
        delay.encode, delay.send, delay.total
    );
    println!(
        "estimate {} bps, largest {}",
        delay.estimate_bps, viewer.largest_datagram
    );
}

#[test]
fn answers_audio_without_sending() {
    let (mut viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let (_session, answer) = start(&offer, config(), Spy::new()).unwrap();
    let audio = answer
        .split("m=")
        .find(|s| s.starts_with("audio"))
        .expect("an audio line");
    assert!(!audio.starts_with("audio 0 "), "refused: {audio}");
    assert!(audio.contains("opus/48000/2"), "{audio}");
    assert!(audio.contains("a=sendonly"), "{audio}");
    viewer.accept(&answer);
    viewer.settle();
    viewer.run_for(500 * MS);
    assert_eq!(viewer.audio_packets, 0);
    assert!(
        viewer
            .rtc
            .media(viewer.audio)
            .unwrap()
            .direction()
            .is_receiving()
    );
}

#[test]
fn answer_offers_only_the_given_address() {
    let (_viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let (_session, answer) = start(&offer, config(), Spy::new()).unwrap();
    let candidates: Vec<&str> = answer
        .lines()
        .filter(|l| l.starts_with("a=candidate"))
        .collect();
    assert_eq!(candidates.len(), 1, "{candidates:?}");
    assert!(candidates[0].contains(" 127.0.0.1 "), "{candidates:?}");
}

#[test]
fn accepts_an_offer_that_hides_its_addresses() {
    // Browsers replace local addresses with random .local names.
    let (mut viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let hidden: String = offer
        .lines()
        .map(|l| match l.starts_with("a=candidate") {
            true => {
                "a=candidate:1 1 udp 2113937151 3f2a.local 50000 typ host generation 0\r\n".into()
            }
            false => format!("{l}\r\n"),
        })
        .collect();
    assert!(hidden.contains(".local"));
    let (_session, answer) = start(&hidden, config(), Spy::new()).unwrap();
    viewer.accept(&answer);
    viewer.settle();
}

#[test]
fn keyframe_on_request() {
    let (_session, mut viewer) = connect(Spy::new());

    viewer.settle_after_keyframe();
    assert!(
        !viewer.keyframe_within(200 * MS),
        "a keyframe nobody asked for"
    );

    viewer.settle_after_keyframe();
    let mut writer = viewer.rtc.writer(viewer.video).unwrap();
    writer
        .request_keyframe(None, KeyframeRequestKind::Pli)
        .unwrap();
    assert!(viewer.keyframe_within(200 * MS), "none after a PLI");

    viewer.settle_after_keyframe();
    viewer.send(viewer.input, false, b"request-keyframe");
    assert!(viewer.keyframe_within(200 * MS), "none after the text");
}

#[test]
fn clicks_reach_input() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    let (input, mouse) = (viewer.input, viewer.mouse);
    let moved = [1, 0, 0x34, 0x12, 0x78, 0x56, 1, 0, 0, 0];
    viewer.send(mouse, true, &moved);
    assert!(viewer.run_until(1000 * MS, |_| spy.fake.inputs().len() == 1));

    viewer.send(input, true, &[2, 0, 1, 5, 0, 6, 0, 2, 0, 0, 0]);
    // Button 9 does not exist, the next is cut short, and texts are not input.
    viewer.send(input, true, &[2, 0, 9, 5, 0, 6, 0, 3, 0, 0, 0]);
    viewer.send(input, true, &[2, 0, 1]);
    viewer.send(input, false, b"video-ready");
    viewer.send(input, false, &moved);
    viewer.send(input, true, &[3, 0, 1, 5, 0, 6, 0, 4, 0, 0, 0]);
    assert!(viewer.run_until(1000 * MS, |_| spy.fake.inputs().len() >= 3));
    let button = |down, seq| InputMessage::MouseButton {
        button: 1,
        down,
        x: 5,
        y: 6,
        seq,
    };
    let first = InputMessage::MouseMove {
        x: 0x1234,
        y: 0x5678,
        seq: 1,
    };
    assert_eq!(
        spy.fake.inputs(),
        [first, button(true, 2), button(false, 4)]
    );
    assert!(session.alive());
    assert_eq!(spy.fake.releases(), 0);
}

#[test]
fn replace_tells_viewer() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    std::thread::scope(|s| {
        let closing = s.spawn(|| session.close(Some("session-replaced")));
        assert!(viewer.run_until(1000 * MS, |v| !v.texts.is_empty()));
        assert_eq!(viewer.texts, ["session-replaced"]);
        assert!(viewer.run_until(1000 * MS, |_| closing.is_finished()));
    });
    assert!(!session.alive());
    assert!(wait_for(1000 * MS, || spy.fake.releases() == 1));
}

/// The text stops the old page from reconnecting and taking the session back.
#[test]
fn text_arrives_although_the_thread_was_busy() {
    let manual = Arc::new(Manual {
        slow_fps: 100 * MS,
        ..Default::default()
    });
    let (session, mut viewer, sink) = connect_manual(&manual);
    session.update(StreamUpdate {
        fps: Some(30),
        max_bitrate: None,
        show_cursor: None,
    });
    assert!(wait_for(1000 * MS, || manual.told().last().unwrap() == "fps 30"));
    // Gives up waiting while the thread is still busy.
    session.close(Some("session-replaced"));
    assert_eq!(manual.releases(), 0, "the thread was not busy");
    // Neither of these may overtake the text.
    sink.failed("the display is gone".into());
    drop(session);
    assert!(viewer.run_until(1000 * MS, |v| v.host_hung_up));
    assert_eq!(viewer.texts, ["session-replaced"]);
}

#[test]
fn close_is_quick_and_repeatable() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    // Nobody runs the viewer now, so the text is never acknowledged.
    let began = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| session.close(Some("session-replaced")));
        }
    });
    assert!(began.elapsed() < 500 * MS, "{:?}", began.elapsed());
    assert!(!session.alive());
    // The source lets go of its sink when it stops.
    let sink = spy.sink.lock().unwrap().clone().unwrap();
    assert!(wait_for(1000 * MS, || Arc::strong_count(&sink) == 2));
    let began = Instant::now();
    session.close(None);
    session.close(Some("session-replaced"));
    assert!(began.elapsed() < 50 * MS, "{:?}", began.elapsed());
    assert!(viewer.run_until(1000 * MS, |v| v.host_hung_up));
    // The figures outlive the session, and no longer move.
    let (frames, sent) = (
        session.video_stats().frames_encoded,
        session.delay().total.count,
    );
    assert!(frames > 0 && sent > 0);
    std::thread::sleep(100 * MS);
    assert_eq!(session.video_stats().frames_encoded, frames);
    assert_eq!(session.delay().total.count, sent);
    assert_eq!(spy.fake.releases(), 1);
}

#[test]
fn viewer_hanging_up_ends_it_at_once() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    viewer.rtc.close().unwrap();
    viewer.drain();
    // Well before the 3 s viewer timeout.
    assert!(wait_for(500 * MS, || !session.alive()));
    assert_eq!(spy.fake.releases(), 1);
    // A source may complain while it is being stopped.
    let sink = spy.sink.lock().unwrap().clone().unwrap();
    sink.failed("too late to matter".into());
    assert_eq!(session.video_stats().error, "");
}

/// A page that is reloaded at the wrong moment.
#[test]
fn viewer_hanging_up_while_connecting_is_no_error() {
    let spy = Spy::new();
    let (mut viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    // Makes the host set up the data channels, which leaves it waiting for a
    // reply that never comes.
    let offer = offer.replace("a=setup:actpass", "a=setup:passive");
    let (session, answer) = start(&offer, config(), spy.clone()).unwrap();
    viewer.accept(&answer);
    assert!(viewer.run_until(3000 * MS, |v| v.rtc.is_connected()));
    assert!(viewer.open.is_empty());
    viewer.rtc.close().unwrap();
    viewer.drain();
    assert!(wait_for(500 * MS, || !session.alive()));
    assert_eq!(session.video_stats().error, "");
    assert_eq!(spy.fake.releases(), 1);
}

#[test]
fn viewer_vanishes() {
    let spy = Spy::new();
    let mut c = config();
    c.viewer_timeout = Duration::from_secs(1);
    let (session, mut viewer) = connect_with(c, spy.clone());
    viewer.settle();
    // Longer than the timeout: a viewer that keeps talking stays connected.
    viewer.run_for(1200 * MS);
    assert!(session.alive());
    // Someone else's packets do not stand in for the viewer's.
    let host = viewer.host.unwrap();
    drop(viewer);
    let stranger = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut rtp = [0; 40];
    rtp[..2].copy_from_slice(&[0x80, 96]);
    assert!(wait_for(2000 * MS, || {
        // Fails once the host has closed its port.
        let _ = stranger.send_to(&rtp, host);
        !session.alive()
    }));
    assert_eq!(spy.fake.releases(), 1);

    let (_session, mut viewer) = connect(spy.clone());
    viewer.settle();
    assert!(viewer.run_until(1000 * MS, |v| v.frames.len() >= 10));
}

#[test]
fn viewer_that_never_connects() {
    let manual = Arc::new(Manual::default());
    let mut c = config();
    c.viewer_timeout = 300 * MS;
    let (_viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let (session, _) = start(&offer, c, manual.clone()).unwrap();
    assert!(session.alive());
    assert!(wait_for(1000 * MS, || !session.alive()));
    assert_eq!(manual.releases(), 1);
    assert!(manual.told().is_empty(), "video ran without a viewer");
}

#[test]
fn viewer_that_gets_stuck_connecting() {
    let manual = Arc::new(Manual::default());
    let mut c = config();
    c.viewer_timeout = 500 * MS;
    let (session, mut viewer) = connect_with(c, manual.clone());
    viewer.only_checks = true;
    viewer.run_for(200 * MS);
    assert!(session.alive());
    // Valid packets keep coming, but they do not buy it more time.
    assert!(wait_for(1500 * MS, || {
        let host = viewer.host.unwrap();
        let _ = viewer.socket.send_to(&viewer.last_check, host);
        !session.alive()
    }));
    assert!(manual.told().is_empty(), "video ran without a viewer");
}

#[test]
fn estimate_sets_the_bitrate() {
    let spy = Spy::new();
    let mut c = config();
    c.max_bitrate = 200_000_000;
    let (session, mut viewer) = connect_with(c, spy.clone());
    // It starts at 20 Mbit/s and moves on once the viewer reports back.
    let ok = viewer.run_until(4000 * MS, |_| {
        let estimate = session.delay().estimate_bps as f64;
        let bitrate = f64::from(session.video_stats().target_bitrate);
        (estimate / 20e6 - 1.0).abs() > 0.1 && (bitrate / (estimate * 0.9) - 1.0).abs() < 0.05
    });
    let bitrate = session.video_stats().target_bitrate;
    assert!(ok, "{bitrate} from {}", session.delay().estimate_bps);
}

#[test]
fn backlog_counts_unsent_frames() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    session.pause_sending(true);
    assert!(viewer.run_until(1000 * MS, |_| spy.backlog() == 2));
    let before = session.video_stats();
    viewer.run_for(300 * MS);
    let after = session.video_stats();
    assert_eq!(
        spy.backlog(),
        2,
        "the source must not send into a full backlog"
    );
    assert_eq!(after.frames_encoded, before.frames_encoded);
    assert!(after.frames_dropped >= before.frames_dropped + 10);

    session.pause_sending(false);
    let seen = viewer.frames.len();
    assert!(viewer.run_until(1000 * MS, |v| v.frames.len() >= seen + 20));
    assert!(
        viewer.frames.iter().all(|f| f.contiguous),
        "a packet was lost"
    );
    assert!(viewer.run_until(1000 * MS, |_| spy.backlog() == 0));
    // The host waits for the viewer's packets again.
    let input = viewer.input;
    viewer.send(input, true, &[2, 0, 1, 5, 0, 6, 0, 2, 0, 0, 0]);
    assert!(viewer.run_until(500 * MS, |_| spy.fake.inputs().len() == 1));
}

#[test]
fn goes_on_by_itself_after_a_full_socket() {
    let manual = Arc::new(Manual::default());
    let (session, mut viewer, sink) = connect_manual(&manual);
    let data = picture(5000);
    let seen = viewer.frames.len();
    for _ in 0..20 {
        session.fill_socket_once();
        sink.frame(frame(VideoCodec::H264, data.clone(), Instant::now()));
        // The viewer stays silent, so nothing but the socket wakes the thread.
        assert!(wait_for(500 * MS, || sink.backlog() == 0), "still asleep");
    }
    assert!(viewer.run_until(2000 * MS, |v| v.frames.len() == seen + 20));
    assert!(
        viewer
            .frames
            .iter()
            .all(|f| f.contiguous && f.data[..] == data[..])
    );
}

#[test]
fn frames_without_packets_leave_the_backlog() {
    let manual = Arc::new(Manual::default());
    let (session, mut viewer, sink) = connect_manual(&manual);
    // Nothing at all, and a lone delimiter: neither produces a packet.
    for data in [vec![], vec![0, 0, 0, 1, 9, 0x10]] {
        sink.frame(frame(VideoCodec::H264, data, Instant::now()));
    }
    assert!(wait_for(500 * MS, || sink.backlog() == 0));

    let now = Instant::now();
    for _ in 0..3 {
        sink.frame(frame(VideoCodec::H264, picture(5000), now));
    }
    sink.frame(frame(VideoCodec::H264, picture(5000), now - 50 * MS));
    assert!(viewer.run_until(1000 * MS, |v| v.frames.len() == 4));
    assert!(viewer.frames.windows(2).all(|w| w[0].time < w[1].time));
    assert!(viewer.run_until(500 * MS, |_| sink.backlog() == 0));
    assert_eq!(session.delay().total.count, 4);
}

#[test]
fn a_huge_frame_arrives_whole() {
    let manual = Arc::new(Manual::default());
    let (_session, mut viewer, sink) = connect_manual(&manual);
    let data = picture(400_000);
    sink.frame(frame(VideoCodec::H264, data.clone(), Instant::now()));
    assert_eq!(sink.backlog(), 1);
    assert!(viewer.run_until(2000 * MS, |v| !v.frames.is_empty()));
    assert_eq!(viewer.frames[0].data[..], data[..]);
    assert!(
        viewer.largest_datagram <= 1200,
        "{}",
        viewer.largest_datagram
    );
    assert!(viewer.run_until(500 * MS, |_| sink.backlog() == 0));
}

#[test]
fn updates_reach_encoder() {
    let manual = Arc::new(Manual::default());
    let update = |fps, max_bitrate, show_cursor| StreamUpdate {
        fps,
        max_bitrate,
        show_cursor,
    };
    let (mut viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let (session, answer) = start(&offer, config(), manual.clone()).unwrap();
    // Before the video starts, a change goes into its settings.
    session.update(update(Some(30), Some(2_000_000), Some(true)));
    std::thread::sleep(20 * MS);
    viewer.accept(&answer);
    assert!(viewer.run_until(3000 * MS, |_| manual.sink().is_some()));
    assert_eq!(
        manual.told()[0],
        "start H264 fallback None fps 30 bitrate 2000000 cursor true"
    );
    // A cap below the lowest bitrate the estimate can ask for, so that from here
    // on only the updates change anything.
    session.update(update(None, Some(200_000), None));
    let capped = |_: &Viewer| manual.told().last().unwrap() == "bitrate 200000";
    assert!(viewer.run_until(1000 * MS, capped));
    let seen = manual.told().len();
    // 2% less is ignored when it comes from the estimate, but a cap is a promise.
    session.update(update(Some(90), Some(196_000), Some(false)));
    let told = || manual.told()[seen..].to_vec();
    assert!(viewer.run_until(1000 * MS, |_| told().len() >= 3));
    assert_eq!(told(), ["fps 90", "cursor false", "bitrate 196000"]);
    session.update(update(None, None, None));
    viewer.run_for(100 * MS);
    assert_eq!(told().len(), 3, "{:?}", told());
}

#[test]
fn failure_is_kept() {
    let manual = Arc::new(Manual::default());
    let (session, _viewer, sink) = connect_manual(&manual);
    sink.failed("the GPU is gone".into());
    sink.failed("a later reason".into());
    assert!(wait_for(1000 * MS, || !session.alive()));
    let stats = session.video_stats();
    assert_eq!(stats.error, "the GPU is gone");
    assert_eq!(
        (stats.backend.as_str(), stats.frames_encoded),
        ("manual", 7)
    );
    assert_eq!(manual.releases(), 1);
    assert!(wait_for(1000 * MS, || manual.told().last().unwrap() == "stopped"));
}

#[test]
fn video_that_does_not_start_ends_it() {
    let manual = Arc::new(Manual {
        refuse_video: true,
        ..Default::default()
    });
    let (session, mut viewer) = connect(manual.clone());
    assert!(viewer.run_until(3000 * MS, |_| !session.alive()));
    assert_eq!(session.video_stats().error, "no encoder");
    assert_eq!(manual.releases(), 1);
}

#[test]
fn codec_the_viewer_lacks_ends_it() {
    let manual = Arc::new(Manual::default());
    let (session, _viewer, sink) = connect_manual(&manual);
    sink.frame(frame(VideoCodec::H265, picture(100), Instant::now()));
    assert!(wait_for(1000 * MS, || !session.alive()));
    let error = session.video_stats().error;
    assert!(error.contains("H265"), "{error}");
    assert!(wait_for(1000 * MS, || sink.backlog() == 0));
}

#[test]
fn panic_releases_input() {
    let manual = Arc::new(Manual {
        panic_on_input: true,
        ..Default::default()
    });
    let (session, mut viewer, sink) = connect_manual(&manual);
    let input = viewer.input;
    viewer.send(input, true, &[2, 0, 1, 5, 0, 6, 0, 2, 0, 0, 0]);
    assert!(viewer.run_until(1000 * MS, |_| !session.alive()));
    assert_eq!(manual.releases(), 1);
    assert_ne!(session.video_stats().error, "");
    assert!(wait_for(1000 * MS, || manual.told().last().unwrap() == "stopped"));
    // The video may still be handing over frames.
    sink.frame(frame(VideoCodec::H264, picture(100), Instant::now()));
    assert!(wait_for(1000 * MS, || sink.backlog() == 0));
    session.close(Some("session-replaced"));
}

#[test]
fn dropping_the_handle_ends_it() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    drop(session);
    assert!(wait_for(1000 * MS, || spy.fake.releases() == 1));
}

#[test]
fn falls_back_to_the_codec_the_viewer_has() {
    let ask = |codec, fallback| {
        let mut c = config();
        c.settings.codec = codec;
        c.settings.fallback = fallback;
        c
    };
    use VideoCodec::*;
    let start_line = |viewer_has: &[VideoCodec], c: SessionConfig| {
        let manual = Arc::new(Manual::default());
        let (mut viewer, offer) = Viewer::new(viewer_has);
        let (_session, answer) = start(&offer, c, manual.clone()).unwrap();
        viewer.accept(&answer);
        assert!(viewer.run_until(3000 * MS, |_| manual.sink().is_some()));
        manual.told()[0].clone()
    };
    let line = start_line(&[H264], ask(H265, Some(H264)));
    assert!(line.starts_with("start H264 fallback None"), "{line}");
    let line = start_line(&[H264, H265], ask(H265, Some(H264)));
    assert!(line.starts_with("start H265 fallback Some(H264)"), "{line}");
    // A fallback the viewer cannot play must not reach the encoder.
    let line = start_line(&[H265], ask(H265, Some(H264)));
    assert!(line.starts_with("start H265 fallback None"), "{line}");
}

#[test]
fn bad_offers_leave_nothing_behind() {
    let manual = Arc::new(Manual::default());
    let refused = |offer: &str, c: SessionConfig| {
        let error = start(offer, c, manual.clone()).map(|_| ()).unwrap_err();
        assert!(!error.is_empty());
        // A running thread would still hold the platform.
        assert_eq!(Arc::strong_count(&manual), 1, "{error}");
        error
    };
    refused("", config());
    refused("not an offer", config());
    let (_v, no_video) = Viewer::with_media(&[VideoCodec::H264], false);
    refused(&no_video, config());
    let (_v, vp8_only) = Viewer::new(&[]);
    refused(&vp8_only, config());
    let (_v, good) = Viewer::new(&[VideoCodec::H264]);
    // The viewer would send video, not receive it.
    refused(&good.replace("a=recvonly", "a=sendonly"), config());
    let mut c = config();
    c.settings.codec = VideoCodec::H265;
    let error = refused(&good, c);
    assert!(error.contains("H265"), "{error}");
    let mut c = config();
    c.settings.display_id = "OTHER".into();
    assert_eq!(refused(&good, c), "no such display");
    let mut c = config();
    // An address this machine does not have.
    c.local_ip = Ipv4Addr::new(192, 0, 2, 1).into();
    refused(&good, c);
    assert_eq!(manual.releases(), 0);
}

/// Seconds of CPU time used by the thread called `name`.
#[cfg(target_os = "linux")]
fn cpu_seconds(name: &str) -> f64 {
    for task in std::fs::read_dir("/proc/self/task").unwrap() {
        let dir = task.unwrap().path();
        let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        if comm.trim() == name {
            // Nanoseconds on the CPU, then waiting, then the number of turns.
            let line = std::fs::read_to_string(dir.join("schedstat")).unwrap();
            return line.split(' ').next().unwrap().parse::<f64>().unwrap() / 1e9;
        }
    }
    panic!("no thread called {name}");
}

#[cfg(target_os = "linux")]
#[test]
fn sleeps_when_idle() {
    let mut c = config();
    c.id = "cpu".into();
    let (session, mut viewer) = connect_with(c, Spy::new());
    viewer.settle();
    // Past the bandwidth probes that follow the connection.
    viewer.run_for(1000 * MS);
    let (began, before) = (Instant::now(), cpu_seconds("rtc-cpu"));
    viewer.run_for(2000 * MS);
    let share = (cpu_seconds("rtc-cpu") - before) / began.elapsed().as_secs_f64();
    println!(
        "session thread: {:.2}% of one core at 60 fps",
        share * 100.0
    );
    assert!(share < 0.5, "{:.0}% of a core", share * 100.0);

    // Held-back sends must not turn into a busy loop either.
    session.pause_sending(true);
    viewer.run_for(100 * MS);
    let (began, before) = (Instant::now(), cpu_seconds("rtc-cpu"));
    viewer.run_for(500 * MS);
    let share = (cpu_seconds("rtc-cpu") - before) / began.elapsed().as_secs_f64();
    println!(
        "session thread: {:.2}% of one core while blocked",
        share * 100.0
    );
    assert!(share < 0.10, "{:.0}% of a core", share * 100.0);
}
