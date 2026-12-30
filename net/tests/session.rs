//! Runs real sessions against a second `str0m` peer over loopback sockets.
mod common;

use common::{MS, PATIENCE, Viewer};
use net::FakePlatform;
use net::rtc::{SessionConfig, SessionHandle, start};
use protocol::api::StreamUpdate;
use protocol::input::InputMessage;
use protocol::media::{
    DisplayInfo, EncodedFrame, FrameSink, InputSink, Platform, StreamSettings, VideoCodec,
    VideoStats, VideoStream, has_parameter_sets,
};
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::media::{KeyframeRequestKind, MediaTime};
use str0m::{Output, Rtc};

static VIDEO: &[u8] = include_bytes!("../testdata/fake.h264");

// ---- Platforms

/// Hands everything to the fake source and keeps the sink for the test to look at.
struct Spy {
    fake: FakePlatform,
    sink: Mutex<Option<Arc<dyn FrameSink>>>,
}

impl Spy {
    fn new() -> Arc<Spy> {
        Spy::playing(VIDEO)
    }

    fn playing(video: &'static [u8]) -> Arc<Spy> {
        Arc::new(Spy {
            fake: FakePlatform::new(video, 60),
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
    /// While this is true, `set_fps` holds up the session thread.
    busy: Arc<AtomicBool>,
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
    busy: Arc<AtomicBool>,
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
        wait_for(|| !self.busy.load(Ordering::SeqCst));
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
        let thread = std::thread::current();
        assert!(thread.name().is_some_and(|name| name.starts_with("rtc-")));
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
            busy: self.busy.clone(),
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
        // Longer than any wait here, so that a session that ends in time did not end for this.
        viewer_timeout: 2 * PATIENCE,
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
    let ready = viewer.run_until(PATIENCE, |v| v.open.len() == 2 && p.sink().is_some());
    assert!(ready, "not connected");
    let sink = p.sink().unwrap();
    (session, viewer, sink)
}

/// Holds back everything the host sends. The session handles its messages in order, so once the
/// source has the new frame rate, the pause holds as well.
fn pause(session: &SessionHandle) {
    session.pause_sending(true);
    session.update(StreamUpdate {
        fps: Some(59),
        max_bitrate: None,
        show_cursor: None,
    });
    assert!(wait_for(|| session.video_stats().fps == 59));
}

/// Like `Viewer::run_until`, but the viewer stays silent.
fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + PATIENCE;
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

/// A video for `FakePlatform` with a keyframe at its start and no other for over two minutes.
fn one_keyframe() -> &'static [u8] {
    let mut d = vec![0, 0, 0, 1, 9, 0x10];
    d.extend(picture(100));
    for _ in 0..10_000 {
        d.extend([0, 0, 0, 1, 9, 0x30, 0, 0, 0, 1, 0x41]);
        d.extend([0xAB; 20]);
    }
    d.leak()
}

// ---- Tests

#[test]
fn this_system_can_make_a_certificate() {
    assert!(net::can_make_certificate());
}

#[test]
fn streams_video() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    assert_eq!((session.id(), session.client_id()), ("s1", "c1"));
    viewer.play(100);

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

    // The host counts a frame just after sending it, and before it sends the next, so the viewer
    // can be one ahead. How far it is behind depends on the machine, but the host cannot have sent
    // more frames than the source had made by then.
    let frames = viewer.frames.len() as u64;
    let delay = session.delay();
    let stats = session.video_stats();
    for p in [delay.encode, delay.send, delay.total] {
        assert!(
            p.count + 1 >= frames && p.count <= stats.frames_encoded,
            "{} sent, {frames} arrived, {} encoded",
            p.count,
            stats.frames_encoded
        );
        assert!(p.p50_ms <= p.p95_ms && p.p95_ms <= p.p99_ms && p.p99_ms <= p.max_ms);
    }
    assert!(delay.total.max_ms >= delay.send.max_ms);
    // How high it is depends on the machine. `estimate_sets_the_bitrate` checks its value.
    assert!(delay.estimate_bps > 0);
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
    viewer.play(30);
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

/// The source has no keyframe of its own after the first, so a later one was asked for.
#[test]
fn keyframe_on_request() {
    let (_session, mut viewer) = connect(Spy::playing(one_keyframe()));
    viewer.settle();
    viewer.play(20);
    assert_eq!(viewer.keyframes(), 1, "a keyframe nobody asked for");

    let mut writer = viewer.rtc.writer(viewer.video).unwrap();
    writer
        .request_keyframe(None, KeyframeRequestKind::Pli)
        .unwrap();
    assert!(
        viewer.run_until(PATIENCE, |v| v.keyframes() > 1),
        "none after a PLI"
    );
    viewer.play(20);
    assert_eq!(viewer.keyframes(), 2, "more than one after a PLI");

    viewer.send(viewer.input, false, b"request-keyframe");
    assert!(
        viewer.run_until(PATIENCE, |v| v.keyframes() > 2),
        "none after the text"
    );
    viewer.play(20);
    assert_eq!(viewer.keyframes(), 3, "more than one after the text");
}

#[test]
fn clicks_reach_input() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    let (input, mouse) = (viewer.input, viewer.mouse);
    let moved = [1, 0, 0x34, 0x12, 0x78, 0x56, 1, 0, 0, 0];
    viewer.send(mouse, true, &moved);
    assert!(viewer.run_until(PATIENCE, |_| spy.fake.inputs().len() == 1));

    viewer.send(input, true, &[2, 0, 1, 5, 0, 6, 0, 2, 0, 0, 0]);
    // Button 9 does not exist, the next is cut short, and texts are not input.
    viewer.send(input, true, &[2, 0, 9, 5, 0, 6, 0, 3, 0, 0, 0]);
    viewer.send(input, true, &[2, 0, 1]);
    viewer.send(input, false, b"video-ready");
    viewer.send(input, false, &moved);
    viewer.send(input, true, &[3, 0, 1, 5, 0, 6, 0, 4, 0, 0, 0]);
    assert!(viewer.run_until(PATIENCE, |_| spy.fake.inputs().len() >= 3));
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
        assert!(viewer.run_until(PATIENCE, |v| !v.texts.is_empty()));
        assert_eq!(viewer.texts, ["session-replaced"]);
        assert!(viewer.run_until(PATIENCE, |_| closing.is_finished()));
    });
    assert!(!session.alive());
    assert!(wait_for(|| spy.fake.releases() == 1));
}

/// The text stops the old page from reconnecting and taking the session back.
#[test]
fn text_arrives_although_the_thread_was_busy() {
    let manual = Arc::new(Manual::default());
    manual.busy.store(true, Ordering::SeqCst);
    let (session, mut viewer, sink) = connect_manual(&manual);
    session.update(StreamUpdate {
        fps: Some(30),
        max_bitrate: None,
        show_cursor: None,
    });
    assert!(wait_for(|| manual.told().last().unwrap() == "fps 30"));
    // Gives up waiting while the thread is still busy.
    session.close(Some("session-replaced"));
    assert_eq!(manual.releases(), 0, "waited for the thread");
    // Neither of these may overtake the text.
    sink.failed("the display is gone".into());
    drop(session);
    manual.busy.store(false, Ordering::SeqCst);
    assert!(viewer.run_until(PATIENCE, |v| v.host_hung_up));
    assert_eq!(viewer.texts, ["session-replaced"]);
}

#[test]
fn no_video_after_the_goodbye() {
    let manual = Arc::new(Manual::default());
    manual.busy.store(true, Ordering::SeqCst);
    let (session, mut viewer, sink) = connect_manual(&manual);
    session.update(StreamUpdate {
        fps: Some(30),
        max_bitrate: None,
        show_cursor: None,
    });
    assert!(wait_for(|| manual.told().last().unwrap() == "fps 30"));
    // The busy thread finds the goodbye first and the frame behind it.
    session.close(Some("session-replaced"));
    sink.frame(frame(VideoCodec::H264, picture(100), Instant::now()));
    manual.busy.store(false, Ordering::SeqCst);
    assert!(viewer.run_until(PATIENCE, |v| v.host_hung_up));
    assert_eq!(viewer.texts, ["session-replaced"]);
    assert!(viewer.frames.is_empty(), "video after the goodbye");
    // The frame that stayed behind is given up with the session.
    assert!(wait_for(|| sink.backlog() == 0));
}

#[test]
fn close_is_quick_and_repeatable() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    // Nobody runs the viewer now, so the text is never acknowledged. A close that waited for that
    // would take until the viewer timeout, a minute. This one gives up after 40 ms, and even a
    // very busy machine does not make 10 s of that.
    let began = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| session.close(Some("session-replaced")));
        }
    });
    assert!(began.elapsed() < 10_000 * MS, "{:?}", began.elapsed());
    assert!(!session.alive());
    // The source lets go of its sink when it stops.
    let sink = spy.sink.lock().unwrap().clone().unwrap();
    assert!(wait_for(|| Arc::strong_count(&sink) == 2));
    // Once it has ended there is nothing to wait for. If each of these gave up after 40 ms as
    // well, they would take 40 s.
    let began = Instant::now();
    for _ in 0..500 {
        session.close(None);
        session.close(Some("session-replaced"));
    }
    assert!(began.elapsed() < PATIENCE, "{:?}", began.elapsed());
    assert!(viewer.run_until(PATIENCE, |v| v.host_hung_up));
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
    // Long before the viewer timeout.
    assert!(wait_for(|| !session.alive()));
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
    assert!(viewer.run_until(PATIENCE, |v| v.rtc.is_connected()));
    assert!(viewer.open.is_empty());
    viewer.rtc.close().unwrap();
    viewer.drain();
    assert!(wait_for(|| !session.alive()));
    assert_eq!(session.video_stats().error, "");
    assert_eq!(spy.fake.releases(), 1);
}

/// The goodbye arrives just when the host has something to send.
#[test]
fn viewer_hanging_up_with_a_reply_due_is_no_error() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    // Two clicks and the goodbye, all in one datagram: the host has to confirm a second click at
    // once, so its reply is due when it reads the goodbye, however fast it is.
    let mut datagram = vec![];
    for down in [1, 0] {
        let mut input = viewer.rtc.channel(viewer.input).unwrap();
        let click = [2, 0, down, 5, 0, 6, 0, 2, 0, 0, 0];
        assert!(input.write(true, &click).unwrap());
        datagram.extend(encrypted(&mut viewer.rtc));
    }
    viewer.rtc.close().unwrap();
    datagram.extend(encrypted(&mut viewer.rtc));
    let host = viewer.host.unwrap();
    viewer.socket.send_to(&datagram, host).unwrap();
    assert!(wait_for(|| !session.alive()));
    assert_eq!(session.video_stats().error, "");
    assert_eq!(spy.fake.releases(), 1);
}

/// The DTLS records with data (23) and alerts (21) that `rtc` wants to send now.
fn encrypted(rtc: &mut Rtc) -> Vec<u8> {
    let mut all = vec![];
    loop {
        match rtc.poll_output().unwrap() {
            Output::Timeout(_) => return all,
            Output::Transmit(t) if matches!(t.contents[0], 21 | 23) => all.extend(&t.contents[..]),
            _ => {}
        }
    }
}

/// A viewer timeout for the next two tests, which must see one pass. The viewer has to connect
/// within it and must not be silent for that long by accident. On a very busy machine it took
/// 1 s to connect and was silent for 0.1 s.
const SHORT_TIMEOUT: Duration = Duration::from_secs(5);

// These two take the longest. Tests start in the order of their names, so the `a` in front lets
// the others run beside them.

#[test]
fn a_viewer_that_keeps_talking_stays() {
    let mut c = config();
    c.viewer_timeout = SHORT_TIMEOUT;
    let (session, mut viewer) = connect_with(c, Spy::new());
    viewer.settle();
    viewer.run_for(SHORT_TIMEOUT + 500 * MS);
    assert!(session.alive());
}

#[test]
fn a_viewer_that_vanishes_ends_it() {
    let spy = Spy::new();
    let mut c = config();
    c.viewer_timeout = SHORT_TIMEOUT;
    let (session, mut viewer) = connect_with(c, spy.clone());
    viewer.settle();
    // Someone else's packets do not stand in for the viewer's.
    let host = viewer.host.unwrap();
    drop(viewer);
    let stranger = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut rtp = [0; 40];
    rtp[..2].copy_from_slice(&[0x80, 96]);
    assert!(wait_for(|| {
        // Fails once the host has closed its port.
        let _ = stranger.send_to(&rtp, host);
        !session.alive()
    }));
    assert_eq!(spy.fake.releases(), 1);

    let (_session, mut viewer) = connect(spy.clone());
    viewer.settle();
    viewer.play(10);
}

#[test]
fn viewer_that_never_connects() {
    let manual = Arc::new(Manual::default());
    let mut c = config();
    let timeout = 300 * MS;
    c.viewer_timeout = timeout;
    let (_viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let began = Instant::now();
    let (session, _) = start(&offer, c, manual.clone()).unwrap();
    assert!(wait_for(|| !session.alive()));
    assert!(began.elapsed() >= timeout, "{:?}", began.elapsed());
    assert_eq!(manual.releases(), 1);
    assert!(manual.told().is_empty(), "video ran without a viewer");
}

#[test]
fn viewer_that_gets_stuck_connecting() {
    let manual = Arc::new(Manual::default());
    let mut c = config();
    let timeout = 1000 * MS;
    c.viewer_timeout = timeout;
    let began = Instant::now();
    let (session, mut viewer) = connect_with(c, manual.clone());
    viewer.only_checks = true;
    viewer.run_for(200 * MS);
    // Valid packets keep coming, but they do not buy it more time.
    assert!(wait_for(|| {
        let host = viewer.host.unwrap();
        let _ = viewer.socket.send_to(&viewer.last_check, host);
        !session.alive()
    }));
    assert!(began.elapsed() >= timeout, "{:?}", began.elapsed());
    assert!(manual.told().is_empty(), "video ran without a viewer");
}

#[test]
fn estimate_sets_the_bitrate() {
    let spy = Spy::new();
    let mut c = config();
    c.max_bitrate = 200_000_000;
    let (session, mut viewer) = connect_with(c, spy.clone());
    // It starts at 20 Mbit/s and moves on once the viewer reports back: up, or down to almost
    // nothing if the machine is busy. The encoder gets nine tenths, but at least 300 kbit/s.
    let ok = viewer.run_until(PATIENCE, |_| {
        let estimate = session.delay().estimate_bps as f64;
        let bitrate = f64::from(session.video_stats().target_bitrate);
        let share = (estimate * 0.9).max(300e3);
        (estimate / 20e6 - 1.0).abs() > 0.1 && (bitrate / share - 1.0).abs() < 0.05
    });
    let bitrate = session.video_stats().target_bitrate;
    assert!(ok, "{bitrate} from {}", session.delay().estimate_bps);
}

#[test]
fn backlog_counts_unsent_frames() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    pause(&session);
    assert!(viewer.run_until(PATIENCE, |_| spy.backlog() == 2));
    let before = session.video_stats();
    // By the source's own count, ten more frames would have been due.
    let skipped = |_: &Viewer| session.video_stats().frames_dropped >= before.frames_dropped + 10;
    assert!(viewer.run_until(PATIENCE, skipped), "the source went on");
    let after = session.video_stats();
    assert_eq!(
        spy.backlog(),
        2,
        "the source must not send into a full backlog"
    );
    assert_eq!(after.frames_encoded, before.frames_encoded);

    session.pause_sending(false);
    viewer.play(20);
    assert!(
        viewer.frames.iter().all(|f| f.contiguous),
        "a packet was lost"
    );
    assert!(viewer.run_until(PATIENCE, |_| spy.backlog() == 0));
    // The host waits for the viewer's packets again.
    let input = viewer.input;
    viewer.send(input, true, &[2, 0, 1, 5, 0, 6, 0, 2, 0, 0, 0]);
    assert!(viewer.run_until(PATIENCE, |_| spy.fake.inputs().len() == 1));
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
        assert!(wait_for(|| sink.backlog() == 0), "still asleep");
    }
    assert!(viewer.run_until(PATIENCE, |v| v.frames.len() == seen + 20));
    assert!(
        viewer
            .frames
            .iter()
            .all(|f| f.contiguous && f.data[..] == data[..])
    );
}

/// Windows reports "connection reset" on a later receive for every packet that a closed port
/// refused. On Linux nothing is reported, so there this only shows that a gap does no harm.
#[test]
fn a_closed_viewer_port_does_not_end_it() {
    let manual = Arc::new(Manual::default());
    let (session, mut viewer, sink) = connect_manual(&manual);
    let address = viewer.socket.local_addr().unwrap();
    // The old socket is dropped here, so its port is closed until it is bound again.
    viewer.socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let data = picture(5000);
    for _ in 0..10 {
        sink.frame(frame(VideoCodec::H264, data.clone(), Instant::now()));
        assert!(wait_for(|| sink.backlog() == 0), "the session stalled");
    }
    // Lets the refusals reach the session's socket and be read. One that comes later only makes
    // the test weaker: it never fails for it.
    std::thread::sleep(100 * MS);
    viewer.socket = UdpSocket::bind(address).unwrap();
    let seen = viewer.frames.len();
    let last = picture(4321);
    sink.frame(frame(VideoCodec::H264, last.clone(), Instant::now()));
    assert!(
        viewer.run_until(PATIENCE, |v| v.frames[seen..]
            .iter()
            .any(|f| f.data[..] == last[..])),
        "no frame after the port came back"
    );
    assert!(session.alive());
    assert_eq!(session.video_stats().error, "");
}

/// The viewer reads nothing while the session sends a lot. Whether the send buffer really fills
/// depends on the system: loopback on Windows may never say "full". Either way the session must
/// keep sending and stay up. What the viewer loses to its own full buffer is its business, but
/// the test relies on that buffer holding the first frame, which it then gets.
#[test]
fn a_flood_to_a_silent_viewer_does_not_stall_it() {
    let manual = Arc::new(Manual::default());
    let (session, mut viewer, sink) = connect_manual(&manual);
    for _ in 0..10 {
        sink.frame(frame(VideoCodec::H264, picture(200_000), Instant::now()));
        assert!(wait_for(|| sink.backlog() == 0), "the session stalled");
    }
    assert!(session.alive());
    assert_eq!(session.video_stats().error, "");
    assert!(viewer.run_until(PATIENCE, |v| !v.frames.is_empty()));
}

#[test]
fn frames_without_packets_leave_the_backlog() {
    let manual = Arc::new(Manual::default());
    let (session, mut viewer, sink) = connect_manual(&manual);
    // Nothing at all, and a lone delimiter: neither produces a packet.
    for data in [vec![], vec![0, 0, 0, 1, 9, 0x10]] {
        sink.frame(frame(VideoCodec::H264, data, Instant::now()));
    }
    assert!(wait_for(|| sink.backlog() == 0));

    let now = Instant::now();
    for _ in 0..3 {
        sink.frame(frame(VideoCodec::H264, picture(5000), now));
    }
    sink.frame(frame(VideoCodec::H264, picture(5000), now - 50 * MS));
    assert!(viewer.run_until(PATIENCE, |v| v.frames.len() == 4));
    assert!(viewer.frames.windows(2).all(|w| w[0].time < w[1].time));
    assert!(viewer.run_until(PATIENCE, |_| sink.backlog() == 0));
    assert_eq!(session.delay().total.count, 4);
}

#[test]
fn a_huge_frame_arrives_whole() {
    let manual = Arc::new(Manual::default());
    let (_session, mut viewer, sink) = connect_manual(&manual);
    let data = picture(400_000);
    sink.frame(frame(VideoCodec::H264, data.clone(), Instant::now()));
    assert_eq!(sink.backlog(), 1);
    assert!(viewer.run_until(PATIENCE, |v| !v.frames.is_empty()));
    assert_eq!(viewer.frames[0].data[..], data[..]);
    assert!(
        viewer.largest_datagram <= 1200,
        "{}",
        viewer.largest_datagram
    );
    assert!(viewer.run_until(PATIENCE, |_| sink.backlog() == 0));
}

/// Hands over a frame of `len` bytes. Returns how long it took to leave, and how long it takes at
/// least when `str0m` spreads it out: 63,000 bytes at once, the rest at 1.1 times its estimate.
/// The viewer goes on reading, or the estimate would fall.
fn time_to_leave(
    session: &SessionHandle,
    viewer: &mut Viewer,
    sink: &Arc<dyn FrameSink>,
    len: usize,
) -> [Duration; 2] {
    let before = session.delay().estimate_bps;
    let start = Instant::now();
    sink.frame(frame(VideoCodec::H264, picture(len), start));
    assert!(viewer.run_until(PATIENCE, |_| sink.backlog() == 0));
    let taken = start.elapsed();
    let estimate = before.max(session.delay().estimate_bps) as f64;
    let spread = (len - 63_000) as f64 * 8.0 / (1.1 * estimate);
    // `str0m` lets nothing wait for more than 2 s.
    [taken, Duration::from_secs_f64(spread.min(1.0))]
}

#[test]
fn a_frame_leaves_at_once_on_a_fast_network() {
    let manual = Arc::new(Manual::default());
    let mut c = config();
    // The least an encoder ever gets. So the network has room for it by any estimate, which on a
    // busy machine can fall to almost nothing.
    c.max_bitrate = 300_000;
    let (session, mut viewer) = connect_with(c, manual.clone());
    let ready = viewer.run_until(PATIENCE, |v| v.open.len() == 2 && manual.sink().is_some());
    assert!(ready, "not connected");
    let sink = manual.sink().unwrap();
    // The session first has to see that the viewer is near, and a busy machine can hold up any
    // single frame.
    let end = Instant::now() + PATIENCE;
    loop {
        viewer.run_for(100 * MS);
        let [taken, spread] = time_to_leave(&session, &mut viewer, &sink, 200_000);
        if taken < spread / 4 {
            break;
        }
        assert!(Instant::now() < end, "still {taken:?} of {spread:?}");
    }
    // But one that could be too much for a switch does not.
    viewer.run_for(100 * MS);
    let [taken, spread] = time_to_leave(&session, &mut viewer, &sink, 400_000);
    assert!(taken > spread / 2, "{taken:?} of {spread:?}");
}

/// They explain why frames leave at once or not.
#[test]
fn the_session_tells_how_fast_the_viewer_answers_and_what_is_lost() {
    let manual = Arc::new(Manual::default());
    let (session, mut viewer, sink) = connect_manual(&manual);
    let end = Instant::now() + PATIENCE;
    loop {
        let data = picture(20_000);
        sink.frame(frame(VideoCodec::H264, data, Instant::now()));
        viewer.run_for(50 * MS);
        let n = session.delay().network;
        if let (Some(reply), Some(fastest), Some(_)) = (n.reply, n.fastest, n.loss) {
            assert!(fastest <= reply && n.replies.count > 0, "{n:?}");
            break;
        }
        assert!(Instant::now() < end, "{n:?}");
    }
}

/// Otherwise the encoder would go on while old packets queue up.
#[test]
fn a_frame_stays_in_the_backlog_until_its_last_packet_has_left() {
    let manual = Arc::new(Manual::default());
    let (session, mut viewer, sink) = connect_manual(&manual);
    session.pause_sending_after(50);
    viewer.largest_datagram = 0;
    let data = picture(400_000);
    sink.frame(frame(VideoCodec::H264, data.clone(), Instant::now()));
    // Only pictures have such large packets, and this one has hundreds of them.
    assert!(viewer.run_until(PATIENCE, |v| v.largest_datagram > 1000));
    viewer.run_for(100 * MS);
    assert_eq!(sink.backlog(), 1);
    assert!(viewer.frames.is_empty());
    session.pause_sending(false);
    assert!(viewer.run_until(PATIENCE, |v| !v.frames.is_empty()));
    assert_eq!(viewer.frames[0].data[..], data[..]);
    assert!(viewer.run_until(PATIENCE, |_| sink.backlog() == 0));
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
    // Time to act on it too early. If the thread is slower, it still reads this first.
    std::thread::sleep(20 * MS);
    viewer.accept(&answer);
    assert!(viewer.run_until(PATIENCE, |_| manual.sink().is_some()));
    assert_eq!(
        manual.told()[0],
        "start H264 fallback None fps 30 bitrate 2000000 cursor true"
    );
    // A cap below the lowest bitrate the estimate can ask for, so that from here
    // on only the updates change anything.
    session.update(update(None, Some(200_000), None));
    let capped = |_: &Viewer| manual.told().last().unwrap() == "bitrate 200000";
    assert!(viewer.run_until(PATIENCE, capped));
    let seen = manual.told().len();
    // 2% less is ignored when it comes from the estimate, but a cap is a promise.
    session.update(update(Some(90), Some(196_000), Some(false)));
    let told = || manual.told()[seen..].to_vec();
    assert!(viewer.run_until(PATIENCE, |_| told().len() >= 3));
    assert_eq!(told(), ["fps 90", "cursor false", "bitrate 196000"]);
    session.update(update(None, None, None));
    // Nothing may happen in this time, so a slow machine cannot make it fail.
    viewer.run_for(100 * MS);
    assert_eq!(told().len(), 3, "{:?}", told());
}

#[test]
fn failure_is_kept() {
    let manual = Arc::new(Manual::default());
    let (session, _viewer, sink) = connect_manual(&manual);
    sink.failed("the GPU is gone".into());
    sink.failed("a later reason".into());
    assert!(wait_for(|| !session.alive()));
    let stats = session.video_stats();
    assert_eq!(stats.error, "the GPU is gone");
    assert_eq!(
        (stats.backend.as_str(), stats.frames_encoded),
        ("manual", 7)
    );
    assert_eq!(manual.releases(), 1);
    assert!(wait_for(|| manual.told().last().unwrap() == "stopped"));
}

#[test]
fn video_that_does_not_start_ends_it() {
    let manual = Arc::new(Manual {
        refuse_video: true,
        ..Default::default()
    });
    let (session, mut viewer) = connect(manual.clone());
    assert!(viewer.run_until(PATIENCE, |_| !session.alive()));
    assert_eq!(session.video_stats().error, "no encoder");
    assert_eq!(manual.releases(), 1);
}

#[test]
fn codec_the_viewer_lacks_ends_it() {
    let manual = Arc::new(Manual::default());
    let (session, _viewer, sink) = connect_manual(&manual);
    sink.frame(frame(VideoCodec::H265, picture(100), Instant::now()));
    assert!(wait_for(|| !session.alive()));
    let error = session.video_stats().error;
    assert!(error.contains("H265"), "{error}");
    assert!(wait_for(|| sink.backlog() == 0));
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
    assert!(viewer.run_until(PATIENCE, |_| !session.alive()));
    assert_eq!(manual.releases(), 1);
    assert_ne!(session.video_stats().error, "");
    assert!(wait_for(|| manual.told().last().unwrap() == "stopped"));
    // The video may still be handing over frames.
    sink.frame(frame(VideoCodec::H264, picture(100), Instant::now()));
    assert!(wait_for(|| sink.backlog() == 0));
    session.close(Some("session-replaced"));
}

#[test]
fn video_time_runs_from_the_first_frame_until_the_end() {
    let (session, mut viewer) = connect(Arc::new(FakePlatform::new(VIDEO, 60)));
    assert_eq!(session.video_elapsed(), Duration::ZERO);
    viewer.settle();
    let first = session.video_elapsed();
    assert!(first > Duration::ZERO);
    viewer.run_for(200 * MS);
    let later = session.video_elapsed();
    assert!(later >= first + 150 * MS, "{first:?} then {later:?}");
    session.close(None);
    let stopped = session.video_elapsed();
    assert!(stopped >= later);
    std::thread::sleep(100 * MS);
    assert_eq!(session.video_elapsed(), stopped);
}

#[test]
fn video_time_is_zero_when_the_video_never_started() {
    let (session, _viewer) = connect(Arc::new(FakePlatform::new(VIDEO, 60)));
    session.close(None);
    assert_eq!(session.video_elapsed(), Duration::ZERO);
}

#[test]
fn dropping_the_handle_ends_it() {
    let spy = Spy::new();
    let (session, mut viewer) = connect(spy.clone());
    viewer.settle();
    drop(session);
    assert!(wait_for(|| spy.fake.releases() == 1));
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
        assert!(viewer.run_until(PATIENCE, |_| manual.sink().is_some()));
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
    // A busy loop would use all of a core. Waiting for a core does not count as using it, so a
    // busy machine does not raise the share.
    assert!(share < 0.5, "{:.0}% of a core", share * 100.0);

    // Held-back sends must not turn into a busy loop either.
    pause(&session);
    let (began, before) = (Instant::now(), cpu_seconds("rtc-cpu"));
    viewer.run_for(500 * MS);
    let share = (cpu_seconds("rtc-cpu") - before) / began.elapsed().as_secs_f64();
    println!(
        "session thread: {:.2}% of one core while blocked",
        share * 100.0
    );
    assert!(share < 0.10, "{:.0}% of a core", share * 100.0);
}
