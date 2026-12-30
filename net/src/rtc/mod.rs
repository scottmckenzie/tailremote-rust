//! WebRTC sessions: one viewer, one UDP socket and one thread each.
mod bitrate;
mod burst;
mod latency;
mod rtp;
mod session;

pub use bitrate::encoder_bitrate;
pub use latency::{DelayReport, Histogram, NetworkReport, Percentiles};
pub use rtp::last_packet_timestamp;
pub use session::fatal_recv_error;

use latency::Delays;
use protocol::api::StreamUpdate;
use protocol::media::{Platform, StreamSettings, VideoCodec, VideoStats, VideoStream};
use rtp::PayloadTypes;
use session::{Link, Message, Session};
use std::net::IpAddr;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use str0m::bwe::Bitrate;
use str0m::change::SdpOffer;
use str0m::media::{MediaKind, Mid};
use str0m::rtp::Extension;
use str0m::{Candidate, Rtc};

/// What the bandwidth estimate starts from, in bits per second.
pub const FIRST_ESTIMATE_BPS: u64 = 20_000_000;
/// How long the text sent by `close` gets to arrive.
const CLOSE_WAIT: Duration = Duration::from_millis(40);

pub struct SessionConfig {
    pub id: String,
    pub client_id: String,
    pub local_ip: IpAddr,
    pub settings: StreamSettings,
    pub max_bitrate: u32,
    pub viewer_timeout: Duration,
}

/// Whether this system can make the certificate that every session needs. Ask once before the
/// first viewer comes: without one, `start` panics.
pub fn can_make_certificate() -> bool {
    let crypto = str0m::crypto::from_feature_flags();
    crypto.dtls_provider.generate_certificate().is_some()
}

/// Answers an offer and starts the session. The video starts once the viewer
/// has connected.
pub fn start(
    offer_sdp: &str,
    c: SessionConfig,
    p: Arc<dyn Platform>,
) -> Result<(SessionHandle, String), String> {
    let link =
        Link::open(c.local_ip).map_err(|e| format!("No UDP socket on {}: {e}", c.local_ip))?;
    let offer = SdpOffer::from_sdp_string(offer_sdp).map_err(|e| format!("Invalid offer: {e}"))?;
    let mut rtc = Rtc::builder()
        .clear_codecs()
        .enable_opus(true, false)
        .enable_h264(true)
        .enable_h265(true)
        .set_extension(5, Extension::PlayoutDelay)
        .enable_bwe(Some(Bitrate::bps(FIRST_ESTIMATE_BPS)))
        .set_bwe_smoothing(false)
        .set_send_buffer_video(4000)
        // For `Burst`.
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    // Before the offer is accepted, so that the answer contains it.
    let candidate = Candidate::host(link.address(), "udp").map_err(|e| e.to_string())?;
    rtc.add_local_candidate(candidate);
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| format!("Invalid offer: {e}"))?;
    let (mid, payload_types) =
        video_line(&mut rtc, offer_sdp).ok_or("The offer has no usable video line")?;
    let settings = playable(c.settings, &payload_types)?;
    let input = p.input(&settings.display_id)?;

    let shared = Arc::new(Shared::default());
    let handle = SessionHandle {
        id: c.id,
        client_id: c.client_id,
        viewer_codecs: payload_types.codecs(),
        post: link.post(),
        shared: shared.clone(),
    };
    let session = Session::new(session::Parts {
        rtc,
        link,
        mid,
        payload_types,
        platform: p,
        settings,
        input,
        max_bitrate: c.max_bitrate,
        viewer_timeout: c.viewer_timeout,
        shared,
    });
    std::thread::Builder::new()
        .name(format!("rtc-{}", handle.id))
        .spawn(move || session.run())
        .map_err(|e| format!("No thread for the session: {e}"))?;
    Ok((handle, answer.to_sdp_string()))
}

/// The first video line the viewer wants to receive, with H.264 or H.265 on it.
fn video_line(rtc: &mut Rtc, offer_sdp: &str) -> Option<(Mid, PayloadTypes)> {
    // `str0m` only names the lines in an event after connecting, which is too
    // late to refuse the offer.
    let video_sections = offer_sdp.split("\nm=").filter(|s| s.starts_with("video"));
    let mids = video_sections.filter_map(|s| s.lines().find_map(|l| l.strip_prefix("a=mid:")));
    for mid in mids.map(|m| Mid::from(m.trim())) {
        let wanted = rtc.media(mid).is_some_and(|m| {
            m.kind() == MediaKind::Video && m.direction().is_sending() && !m.disabled()
        });
        if !wanted {
            continue;
        }
        let payload_types = PayloadTypes::choose(rtc.writer(mid)?.payload_params());
        if !payload_types.numbers().is_empty() {
            return Some((mid, payload_types));
        }
    }
    None
}

/// Limits the codecs to those the viewer accepts.
fn playable(mut s: StreamSettings, viewer: &PayloadTypes) -> Result<StreamSettings, String> {
    s.fallback = s.fallback.filter(|&f| viewer.get(f).is_some());
    if viewer.get(s.codec).is_none() {
        let wanted = s.codec.as_str();
        s.codec = s
            .fallback
            .take()
            .ok_or_else(|| format!("The viewer cannot play {wanted}"))?;
    }
    if s.fallback == Some(s.codec) {
        s.fallback = None;
    }
    Ok(s)
}

/// Controls a running session. Dropping it ends the session.
pub struct SessionHandle {
    id: String,
    client_id: String,
    viewer_codecs: Vec<VideoCodec>,
    post: session::Post,
    shared: Arc<Shared>,
}

impl SessionHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// The formats the viewer can play, best first.
    pub fn viewer_codecs(&self) -> &[VideoCodec] {
        &self.viewer_codecs
    }

    pub fn alive(&self) -> bool {
        !*lock(&self.shared.ended)
    }

    pub fn video_stats(&self) -> VideoStats {
        let video = lock(&self.shared.video);
        let mut stats = match &video.stream {
            Some(stream) => stream.stats(),
            None => video.last.clone(),
        };
        drop(video);
        let error = lock(&self.shared.error);
        if !error.is_empty() {
            stats.error.clone_from(&error);
        }
        stats
    }

    /// Time since the video started: zero before that, and fixed once the
    /// session has ended.
    pub fn video_elapsed(&self) -> Duration {
        lock(&self.shared.clock).elapsed()
    }

    pub fn delay(&self) -> DelayReport {
        lock(&self.shared.delays).report()
    }

    pub fn update(&self, u: StreamUpdate) {
        self.post.send(Message::Update(u));
    }

    /// Ends the session, after giving the viewer up to 40 ms to receive the
    /// text. `alive` is false once this returns.
    pub fn close(&self, tell_viewer: Option<&'static str>) {
        self.post.send(Message::Close(tell_viewer));
        let ended = lock(&self.shared.ended);
        let (mut ended, _) = self
            .shared
            .ended_changed
            .wait_timeout_while(ended, CLOSE_WAIT, |ended| !*ended)
            .unwrap_or_else(PoisonError::into_inner);
        // A platform call can hold up the thread. It still ends once that returns.
        *ended = true;
        lock(&self.shared.clock).stop();
    }

    /// Makes sends behave as if the socket were full.
    #[cfg(feature = "fake")]
    pub fn pause_sending(&self, pause: bool) {
        self.pause_sending_after(if pause { 0 } else { usize::MAX });
    }

    /// The same as soon as so many packets have left.
    #[cfg(feature = "fake")]
    pub fn pause_sending_after(&self, packets: usize) {
        self.post.send(Message::Room(packets));
    }

    /// Makes one send find the socket full. Only the socket can tell the session
    /// that it has room again.
    #[cfg(feature = "fake")]
    pub fn fill_socket_once(&self) {
        self.post.send(Message::FillOnce);
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.post.send(Message::Close(None));
    }
}

/// What the handle, the video source and the session thread have in common.
#[derive(Default)]
struct Shared {
    video: Mutex<Video>,
    /// Why the session failed, if it did.
    error: Mutex<String>,
    delays: Mutex<Delays>,
    ended: Mutex<bool>,
    ended_changed: Condvar,
    clock: Mutex<Clock>,
}

/// When the video started and when the session ended.
#[derive(Default)]
struct Clock {
    started: Option<Instant>,
    stopped: Option<Instant>,
}

impl Clock {
    fn elapsed(&self) -> Duration {
        let Some(started) = self.started else {
            return Duration::ZERO;
        };
        self.stopped
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(started)
    }

    fn start(&mut self) {
        self.started.get_or_insert_with(Instant::now);
    }

    fn stop(&mut self) {
        self.stopped.get_or_insert_with(Instant::now);
    }
}

#[derive(Default)]
struct Video {
    stream: Option<Box<dyn VideoStream>>,
    /// The final figures, once the video has stopped.
    last: VideoStats,
}

impl Shared {
    /// Keeps the first reason: later ones are usually its consequences, or come
    /// from a video source that is being stopped.
    fn fail(&self, reason: String) {
        if *lock(&self.ended) {
            return;
        }
        let mut error = lock(&self.error);
        if error.is_empty() {
            *error = reason;
        }
    }

    /// Calls `f` with the video, if it is running.
    fn with_video(&self, f: impl FnOnce(&dyn VideoStream)) {
        if let Some(stream) = &lock(&self.video).stream {
            f(&**stream);
        }
    }

    /// Takes the video out, for the caller to drop without holding the lock.
    fn stop_video(&self) -> Option<Box<dyn VideoStream>> {
        let mut video = lock(&self.video);
        let stream = video.stream.take();
        if let Some(stream) = &stream {
            video.last = stream.stats();
        }
        stream
    }

    fn end(&self) {
        *lock(&self.ended) = true;
        lock(&self.clock).stop();
        self.ended_changed.notify_all();
    }
}

/// A panic elsewhere must not make the figures unreadable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
