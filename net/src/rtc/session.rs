//! The session thread. It owns the socket and all of the WebRTC state.
use super::bitrate::{encoder_bitrate, worth_changing};
use super::burst::Burst;
use super::rtp::{PayloadTypes, RtpClock, last_packet_timestamp};
use super::{CLOSE_WAIT, FIRST_ESTIMATE_BPS, Shared, lock};
use mio::net::UdpSocket;
use mio::{Events, Interest, Poll, Token, Waker};
use protocol::api::StreamUpdate;
use protocol::input::parse_input;
use protocol::media::{EncodedFrame, FrameSink, InputSink, Platform, StreamSettings};
use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use str0m::bwe::{Bitrate, BweKind};
use str0m::channel::{ChannelData, ChannelId};
use str0m::media::{Frequency, MediaTime, Mid};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{Event, Input, Output, Rtc, RtcError};

const SOCKET: Token = Token(0);
const WAKER: Token = Token(1);
const SOCKET_BUFFER: usize = 1 << 20;
/// `mio` rounds waits up to 1 ms, so shorter ones are spun.
const SPIN: Duration = Duration::from_micros(500);
/// Datagrams read in one go, so that a flood cannot hold up the video.
const READS_PER_TURN: usize = 64;

/// True when the socket itself is broken. The other errors tell of trouble on
/// the way to the viewer, and the viewer timeout deals with those that last.
pub fn fatal_recv_error(kind: ErrorKind) -> bool {
    use ErrorKind::*;
    !matches!(
        kind,
        WouldBlock
            | TimedOut
            | Interrupted
            | ConnectionReset
            | ConnectionRefused
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
    )
}

/// Whether a failed read ends the session.
fn is_fatal(e: &io::Error) -> bool {
    // Passing errors that Rust gives no `ErrorKind` of their own.
    const WSAENETRESET: i32 = 10052; // A packet's time to live ran out.
    const WSAENOBUFS: i32 = 10055; // Windows was short of memory.
    let passing = matches!(e.raw_os_error(), Some(WSAENETRESET | WSAENOBUFS));
    !passing && fatal_recv_error(e.kind())
}

pub(super) enum Message {
    Frame(EncodedFrame, Ticket),
    /// The video stopped for good. The reason is already in `Shared`.
    VideoFailed,
    Update(StreamUpdate),
    Close(Option<&'static str>),
    #[cfg(feature = "fake")]
    Room(usize),
    #[cfg(feature = "fake")]
    FillOnce,
}

/// Sends messages to the session thread.
#[derive(Clone)]
pub(super) struct Post {
    tx: Sender<Message>,
    waker: Arc<Waker>,
}

impl Post {
    pub(super) fn send(&self, m: Message) {
        // Both fail only after the session has ended.
        if self.tx.send(m).is_ok() {
            let _ = self.waker.wake();
        }
    }
}

/// Counts a frame as unsent until dropped, wherever the frame ends up.
pub(super) struct Ticket(Arc<AtomicUsize>);

impl Ticket {
    fn new(backlog: &Arc<AtomicUsize>) -> Self {
        backlog.fetch_add(1, Ordering::Relaxed);
        Ticket(backlog.clone())
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Sink {
    post: Post,
    backlog: Arc<AtomicUsize>,
    shared: Arc<Shared>,
}

impl FrameSink for Sink {
    fn frame(&self, frame: EncodedFrame) {
        let ticket = Ticket::new(&self.backlog);
        self.post.send(Message::Frame(frame, ticket));
    }

    fn backlog(&self) -> usize {
        self.backlog.load(Ordering::Relaxed)
    }

    fn failed(&self, reason: String) {
        self.shared.fail(reason);
        self.post.send(Message::VideoFailed);
    }
}

/// The socket and the message channel, with one `Poll` to wait for both.
pub(super) struct Link {
    socket: UdpSocket,
    address: SocketAddr,
    poll: Poll,
    inbox: Receiver<Message>,
    post: Post,
    watching_writes: bool,
}

impl Link {
    pub(super) fn open(ip: IpAddr) -> io::Result<Self> {
        let address = SocketAddr::new(ip, 0);
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(address),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        // The system may allow less, which still works.
        let _ = socket.set_send_buffer_size(SOCKET_BUFFER);
        let _ = socket.set_recv_buffer_size(SOCKET_BUFFER);
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        let mut socket = UdpSocket::from_std(socket.into());
        let poll = Poll::new()?;
        poll.registry()
            .register(&mut socket, SOCKET, Interest::READABLE)?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKER)?);
        let (tx, inbox) = channel();
        Ok(Link {
            address: socket.local_addr()?,
            socket,
            poll,
            inbox,
            post: Post { tx, waker },
            watching_writes: false,
        })
    }

    pub(super) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(super) fn post(&self) -> Post {
        self.post.clone()
    }

    /// Waits for room in the send buffer, or for datagrams. Never for both: a
    /// socket nearly always has room, so that would wake the thread for nothing.
    fn watch_writes(&mut self, writes: bool) -> io::Result<()> {
        if self.watching_writes == writes {
            return Ok(());
        }
        self.watching_writes = writes;
        let interest = if writes {
            Interest::WRITABLE
        } else {
            Interest::READABLE
        };
        self.poll
            .registry()
            .reregister(&mut self.socket, SOCKET, interest)
    }
}

/// Everything a session starts with.
pub(super) struct Parts {
    pub(super) rtc: Rtc,
    pub(super) link: Link,
    pub(super) mid: Mid,
    pub(super) payload_types: PayloadTypes,
    pub(super) platform: Arc<dyn Platform>,
    pub(super) settings: StreamSettings,
    pub(super) input: Box<dyn InputSink>,
    pub(super) max_bitrate: u32,
    pub(super) viewer_timeout: Duration,
    pub(super) shared: Arc<Shared>,
}

/// Why a session ends.
enum End {
    /// Closed, or the viewer has gone.
    Normal,
    Failed(String),
}

impl From<RtcError> for End {
    fn from(e: RtcError) -> Self {
        End::Failed(format!("WebRTC error: {e}"))
    }
}

impl From<io::Error> for End {
    fn from(e: io::Error) -> Self {
        End::Failed(format!("Network error: {e}"))
    }
}

/// Why the session ends when `poll_output` returned a DTLS error.
///
/// When the viewer's goodbye arrives just when `str0m` has something to send, `str0m` first fails
/// to send that. Only the next poll reports the goodbye, in one of the two ways that `drain` knows.
/// After any other DTLS error it reports something else.
fn end_after(rtc: &mut Rtc, error: RtcError) -> End {
    match rtc.poll_output() {
        Ok(Output::Event(Event::Closed)) | Err(RtcError::Sctp(_)) => End::Normal,
        _ => error.into(),
    }
}

/// A frame `str0m` has, whose last packet has not left yet.
struct InFlight {
    timestamp: u32,
    size: usize,
    captured_at: Instant,
    encoded_at: Instant,
    _ticket: Ticket,
}

struct Closing {
    by: Instant,
    /// Taken once written.
    text: Option<&'static str>,
}

pub(super) struct Session {
    rtc: Rtc,
    link: Link,
    events: Events,
    buffer: Vec<u8>,
    /// When `str0m` next wants to run.
    due: Instant,
    /// When to read the socket. `None` until it reports something.
    read_at: Option<Instant>,
    /// When the socket was last asked for news.
    looked: Instant,
    /// The packet the socket had no room for. `str0m` must not be touched until
    /// it is sent, or packets would leave out of order.
    unsent: Option<Transmit>,
    /// So many packets still go before the socket is full.
    #[cfg(feature = "fake")]
    room: usize,
    /// The next send finds the socket full.
    #[cfg(feature = "fake")]
    full_once: bool,

    mid: Mid,
    payload_types: PayloadTypes,
    video_pts: Vec<u8>,
    clock: RtpClock,
    frames: VecDeque<(EncodedFrame, Ticket)>,
    in_flight: VecDeque<InFlight>,
    burst: Burst,

    platform: Arc<dyn Platform>,
    /// Present until the viewer connects and the video starts.
    settings: Option<StreamSettings>,
    input: Option<Box<dyn InputSink>>,
    text_channel: Option<ChannelId>,
    closing: Option<Closing>,

    estimate_bps: u64,
    max_bitrate: u32,
    cap_changed: bool,
    /// The bitrate the encoder was last given.
    bitrate: u32,

    viewer_timeout: Duration,
    /// The last packet from the viewer. Before it connects, the session's start.
    last_heard: Instant,
    shared: Arc<Shared>,
}

impl Session {
    pub(super) fn new(p: Parts) -> Self {
        let now = Instant::now();
        Session {
            rtc: p.rtc,
            link: p.link,
            events: Events::with_capacity(8),
            // The largest datagram there is: Windows reports a longer one as an error.
            buffer: vec![0; 1 << 16],
            due: now,
            read_at: None,
            looked: now,
            unsent: None,
            #[cfg(feature = "fake")]
            room: usize::MAX,
            #[cfg(feature = "fake")]
            full_once: false,
            mid: p.mid,
            payload_types: p.payload_types,
            video_pts: p.payload_types.numbers(),
            clock: RtpClock::new(now),
            frames: VecDeque::new(),
            in_flight: VecDeque::new(),
            burst: Burst::default(),
            platform: p.platform,
            settings: Some(p.settings),
            input: Some(p.input),
            text_channel: None,
            closing: None,
            estimate_bps: FIRST_ESTIMATE_BPS,
            max_bitrate: p.max_bitrate,
            cap_changed: false,
            bitrate: 0,
            viewer_timeout: p.viewer_timeout,
            last_heard: now,
            shared: p.shared,
        }
    }

    pub(super) fn run(mut self) {
        let end = catch_unwind(AssertUnwindSafe(|| {
            loop {
                if let Err(end) = self.step() {
                    return end;
                }
            }
        }));
        let crashed = end.is_err();
        match end {
            Ok(End::Normal) => {}
            Ok(End::Failed(reason)) => self.shared.fail(reason),
            Err(_) => self.shared.fail("The session stopped unexpectedly".into()),
        }
        // Each step on its own, so that a panic in one does not skip the rest.
        let _ = catch_unwind(AssertUnwindSafe(|| self.release_input()));
        if !crashed {
            let _ = catch_unwind(AssertUnwindSafe(|| self.hang_up()));
        }
        let video = catch_unwind(AssertUnwindSafe(|| self.shared.stop_video()));
        self.shared.end();
        // Last, because an encoder can take a while to stop.
        drop(video);
    }

    fn step(&mut self) -> Result<(), End> {
        self.wait()?;
        self.read_messages()?;
        self.retry_unsent()?;
        self.apply_cap()?;
        self.say_goodbye()?;
        if self.due <= Instant::now() {
            self.tick()?;
        }
        self.send_frames()?;
        if self.read_at.is_some_and(|t| t <= Instant::now()) {
            self.receive()?;
        }
        if Instant::now() >= self.deadline() {
            return Err(End::Normal);
        }
        Ok(())
    }

    /// When the session ends if nothing else happens.
    fn deadline(&self) -> Instant {
        let vanished = self.last_heard + self.viewer_timeout;
        match &self.closing {
            Some(c) => c.by.min(vanished),
            None => vanished,
        }
    }

    /// Sleeps until there is something to do.
    fn wait(&mut self) -> Result<(), End> {
        let mut until = self.deadline();
        if self.unsent.is_none() {
            until = until.min(self.due);
            until = self.read_at.map_or(until, |t| until.min(t));
        }
        let now = Instant::now();
        let left = until.saturating_duration_since(now);
        let timeout = if left >= SPIN {
            left
        } else if now - self.looked >= SPIN {
            // Paced packets can follow each other for a long time. The viewer's
            // clicks must not wait for the last one.
            Duration::ZERO
        } else {
            while Instant::now() < until {
                std::hint::spin_loop();
            }
            return Ok(());
        };
        match self.link.poll.poll(&mut self.events, Some(timeout)) {
            Err(e) if e.kind() != ErrorKind::Interrupted => return Err(e.into()),
            _ => {}
        }
        self.looked = Instant::now();
        if self.events.iter().any(|e| e.token() == SOCKET) {
            self.read_at = Some(self.looked);
        }
        Ok(())
    }

    fn read_messages(&mut self) -> Result<(), End> {
        while let Ok(message) = self.link.inbox.try_recv() {
            match message {
                Message::Frame(frame, ticket) => self.frames.push_back((frame, ticket)),
                // The goodbye text has to go out first. Its deadline ends the
                // session.
                Message::VideoFailed | Message::Close(None) if self.closing.is_some() => {}
                Message::VideoFailed | Message::Close(None) => return Err(End::Normal),
                Message::Update(u) => self.update(u),
                Message::Close(Some(text)) => {
                    if self.closing.is_none() {
                        self.release_input();
                        self.closing = Some(Closing {
                            by: Instant::now() + CLOSE_WAIT,
                            text: Some(text),
                        });
                    }
                }
                #[cfg(feature = "fake")]
                Message::Room(packets) => self.room = packets,
                #[cfg(feature = "fake")]
                Message::FillOnce => self.full_once = true,
            }
        }
        Ok(())
    }

    fn update(&mut self, u: StreamUpdate) {
        if let Some(cap) = u.max_bitrate {
            self.max_bitrate = cap;
            self.cap_changed = true;
        }
        if let Some(settings) = &mut self.settings {
            settings.fps = u.fps.unwrap_or(settings.fps);
            settings.show_cursor = u.show_cursor.unwrap_or(settings.show_cursor);
            return;
        }
        self.shared.with_video(|video| {
            if let Some(fps) = u.fps {
                video.set_fps(fps);
            }
            if let Some(show) = u.show_cursor {
                video.set_show_cursor(show);
            }
        });
    }

    /// Runs `str0m` until it has nothing more to send. Must follow every change
    /// made to it. Stops early when the socket is full.
    fn drain(&mut self) -> Result<(), End> {
        while self.unsent.is_none() {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(due)) => {
                    self.due = due;
                    break;
                }
                Ok(Output::Transmit(packet)) => self.transmit(packet)?,
                Ok(Output::Event(event)) => self.event(event)?,
                // Instead of `Closed`, when the viewer hangs up before the data
                // channels are ready. `poll_output` has no other SCTP error.
                Err(RtcError::Sctp(_)) => return Err(End::Normal),
                Err(e @ RtcError::Dtls(_)) => return Err(end_after(&mut self.rtc, e)),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<(), End> {
        if self.unsent.is_some() {
            return Ok(());
        }
        self.rtc.handle_input(Input::Timeout(Instant::now()))?;
        self.drain()?;
        self.forget_vanished_frames();
        Ok(())
    }

    /// Drops frames that turned into no packets at all, such as an empty one.
    /// Nothing else would ever take them off the backlog.
    fn forget_vanished_frames(&mut self) {
        if self.unsent.is_some() || self.in_flight.is_empty() {
            return;
        }
        let mut api = self.rtc.direct_api();
        let queue = api
            .stream_tx_by_mid(self.mid, None)
            .and_then(|s| s.queue_info());
        if queue.is_some_and(|q| q.packet_count() == 0) {
            self.in_flight.clear();
        }
    }

    fn send_frames(&mut self) -> Result<(), End> {
        // A viewer that was told goodbye gets no more video.
        while self.unsent.is_none()
            && self.closing.is_none()
            && let Some((frame, ticket)) = self.frames.pop_front()
        {
            let pt = self.payload_types.get(frame.codec).ok_or_else(|| {
                End::Failed(format!("The viewer cannot play {}", frame.codec.as_str()))
            })?;
            let timestamp = self.clock.stamp(frame.captured_at);
            self.choose_pace(frame.data.len());
            let writer = self.rtc.writer(self.mid).ok_or(End::Normal)?;
            self.in_flight.push_back(InFlight {
                timestamp: timestamp as u32,
                size: frame.data.len(),
                captured_at: frame.captured_at,
                encoded_at: frame.encoded_at,
                _ticket: ticket,
            });
            writer
                .playout_delay(MediaTime::ZERO, MediaTime::ZERO)
                .write(
                    pt,
                    frame.captured_at,
                    MediaTime::new(timestamp, Frequency::NINETY_KHZ),
                    frame.data,
                )?;
            self.drain()?;
            // Cuts the frame into packets.
            self.tick()?;
        }
        Ok(())
    }

    /// Decides whether a frame of `size` bytes leaves all at once.
    fn choose_pace(&mut self, size: usize) {
        let waiting = size + self.in_flight.iter().map(|f| f.size).sum::<usize>();
        let at_once =
            self.burst
                .allowed(self.estimate_bps, self.max_bitrate, waiting, Instant::now());
        if let Some(stream) = self.rtc.direct_api().stream_tx_by_mid(self.mid, None) {
            stream.set_unpaced(at_once);
        }
    }

    fn transmit(&mut self, packet: Transmit) -> Result<(), End> {
        let sent = loop {
            match self.send(&packet) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                result => break result,
            }
        };
        match sent {
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                self.unsent = Some(packet);
                self.link.watch_writes(true)?;
            }
            // Any other error loses this one packet, as a network may.
            _ => self.packet_gone(&packet.contents, sent.is_ok()),
        }
        Ok(())
    }

    fn send(&mut self, packet: &Transmit) -> io::Result<usize> {
        #[cfg(feature = "fake")]
        if self.room == 0 || std::mem::take(&mut self.full_once) {
            return Err(ErrorKind::WouldBlock.into());
        } else if self.room < usize::MAX {
            self.room -= 1;
        }
        self.link
            .socket
            .send_to(&packet.contents, packet.destination)
    }

    fn retry_unsent(&mut self) -> Result<(), End> {
        let Some(packet) = self.unsent.take() else {
            return Ok(());
        };
        self.transmit(packet)?;
        if self.unsent.is_none() {
            self.link.watch_writes(false)?;
            // Datagrams may have come in meanwhile.
            self.read_at = Some(Instant::now());
            self.drain()?;
        }
        Ok(())
    }

    /// Completes a frame when its last packet has gone. A packet can carry the
    /// same timestamp again later, and then finds no frame.
    fn packet_gone(&mut self, datagram: &[u8], sent: bool) {
        let Some(timestamp) = last_packet_timestamp(datagram, &self.video_pts) else {
            return;
        };
        let Some(i) = self.in_flight.iter().position(|f| f.timestamp == timestamp) else {
            return;
        };
        // Packets leave in order, so any earlier frame is finished as well.
        let frame = self.in_flight.drain(..=i).next_back();
        if let Some(frame) = frame.filter(|_| sent) {
            let encode = frame
                .encoded_at
                .saturating_duration_since(frame.captured_at);
            lock(&self.shared.delays).record(encode, frame.encoded_at.elapsed());
        }
    }

    fn receive(&mut self) -> Result<(), End> {
        let mut failed = false;
        for _ in 0..READS_PER_TURN {
            if self.unsent.is_some() {
                return Ok(());
            }
            match self.link.socket.recv_from(&mut self.buffer) {
                Ok((len, source)) => {
                    failed = false;
                    self.datagram(len, source)?;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    self.read_at = None;
                    return Ok(());
                }
                Err(e) if is_fatal(&e) => return Err(e.into()),
                // Windows reports one of these for each packet a closed port
                // refused, ahead of any datagrams, so read past them.
                Err(_) => failed = true,
            }
        }
        // An error that never clears must not keep the thread busy.
        let pause = Duration::from_millis(failed.into());
        self.read_at = Some(Instant::now() + pause);
        Ok(())
    }

    fn datagram(&mut self, len: usize, source: SocketAddr) -> Result<(), End> {
        let now = Instant::now();
        let data = &self.buffer[..len];
        let Ok(received) = Receive::new(Protocol::Udp, source, self.link.address, data) else {
            return Ok(());
        };
        let input = Input::Receive(now, received);
        // Strangers can reach the port too.
        if !self.rtc.accepts(&input) {
            return Ok(());
        }
        // Until the viewer has connected, its packets do not buy it more time.
        if self.settings.is_none() {
            self.last_heard = now;
        }
        self.rtc.handle_input(input)?;
        self.drain()
    }

    fn event(&mut self, event: Event) -> Result<(), End> {
        match event {
            Event::Connected => self.start_video()?,
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.estimate_bps = estimate.as_u64();
                lock(&self.shared.delays).estimate_bps = self.estimate_bps;
                self.adjust_bitrate(false);
            }
            Event::PeerStats(s) => {
                // Not `s.rtt`, which includes the time the viewer collects packets for a report.
                let pair = s.selected_candidate_pair;
                let answer = pair.and_then(|p| p.current_round_trip_time);
                let loss = s.egress_loss_fraction;
                self.burst.measured(answer, loss, Instant::now());
                lock(&self.shared.delays).network(answer, self.burst.fastest(), loss);
            }
            Event::KeyframeRequest(_) => self.shared.with_video(|v| v.request_keyframe()),
            Event::ChannelOpen(id, label) if label == "input" => self.text_channel = Some(id),
            Event::ChannelData(data) => self.channel_data(&data),
            Event::Closed => return Err(End::Normal),
            _ => {}
        }
        Ok(())
    }

    fn channel_data(&mut self, d: &ChannelData) {
        if d.binary {
            if let (Some(message), Some(input)) = (parse_input(&d.data), &mut self.input) {
                input.handle(&message);
            }
        } else if d.data == b"request-keyframe" {
            self.shared.with_video(|v| v.request_keyframe());
        }
    }

    fn start_video(&mut self) -> Result<(), End> {
        let Some(mut settings) = self.settings.take() else {
            return Ok(());
        };
        self.cap_changed = false;
        self.set_probe_target();
        settings.start_bitrate = settings.start_bitrate.min(self.max_bitrate);
        self.bitrate = settings.start_bitrate;
        let sink = Arc::new(Sink {
            post: self.link.post(),
            backlog: Arc::default(),
            shared: self.shared.clone(),
        });
        let stream = self
            .platform
            .start_video(settings, sink)
            .map_err(End::Failed)?;
        lock(&self.shared.video).stream = Some(stream);
        lock(&self.shared.clock).start();
        self.adjust_bitrate(false);
        // Starting an encoder can take long, and nothing was read meanwhile.
        self.last_heard = Instant::now();
        Ok(())
    }

    /// Lets `str0m` look for twice the bandwidth that the video may use.
    fn set_probe_target(&mut self) {
        let desired = Bitrate::bps(2 * u64::from(self.max_bitrate));
        self.rtc.bwe().set_bitrate(Bitrate::ZERO, desired);
    }

    fn apply_cap(&mut self) -> Result<(), End> {
        // Before the video starts, `start_video` applies it.
        if !self.cap_changed || self.unsent.is_some() || self.settings.is_some() {
            return Ok(());
        }
        self.cap_changed = false;
        self.set_probe_target();
        self.adjust_bitrate(true);
        self.drain()
    }

    /// `exact` passes small changes on too, so that a new cap always holds.
    fn adjust_bitrate(&mut self, exact: bool) {
        let target = encoder_bitrate(self.estimate_bps, self.max_bitrate);
        if worth_changing(self.bitrate, target) || exact && target != self.bitrate {
            self.shared.with_video(|v| {
                self.bitrate = target;
                v.set_bitrate(target);
            });
        }
    }

    /// Writes the text given to `close`. The deadline then ends the session: the
    /// viewer may confirm the text as late as 200 ms after it arrived.
    fn say_goodbye(&mut self) -> Result<(), End> {
        let Some(closing) = &mut self.closing else {
            return Ok(());
        };
        if self.unsent.is_some() {
            return Ok(());
        }
        let Some(text) = closing.text.take() else {
            return Ok(());
        };
        let id = self.text_channel.ok_or(End::Normal)?;
        let mut channel = self.rtc.channel(id).ok_or(End::Normal)?;
        channel.write(false, text.as_bytes())?;
        self.drain()
    }

    fn release_input(&mut self) {
        if let Some(mut input) = self.input.take() {
            input.release_all();
        }
    }

    /// Tells the viewer that the connection is over, without waiting for a reply.
    fn hang_up(&mut self) {
        if let Some(packet) = self.unsent.take() {
            let _ = self.send(&packet);
        }
        // Fails while the data channels are being set up. Then only an RTCP BYE is
        // queued, and the DTLS goodbye is not sent.
        let _ = self.rtc.close();
        while let Ok(output) = self.rtc.poll_output() {
            match output {
                Output::Transmit(packet) => {
                    let _ = self.send(&packet);
                }
                Output::Event(_) => {}
                Output::Timeout(_) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patience::PATIENCE;
    use std::io::ErrorKind::*;
    use str0m::Candidate;
    use str0m::change::SdpOffer;

    #[test]
    fn only_real_socket_failures_are_fatal() {
        for kind in [WouldBlock, TimedOut, Interrupted, ConnectionReset] {
            assert!(!fatal_recv_error(kind), "{kind:?}");
        }
        // Passing trouble on the way to the viewer; the viewer timeout covers the rest.
        for kind in [
            ConnectionRefused,
            HostUnreachable,
            NetworkUnreachable,
            NetworkDown,
        ] {
            assert!(!fatal_recv_error(kind), "{kind:?}");
        }
        for kind in [PermissionDenied, NotConnected, InvalidInput, Other] {
            assert!(fatal_recv_error(kind), "{kind:?}");
        }
    }

    #[test]
    fn passing_windows_errors_are_not_fatal() {
        for code in [10052, 10055] {
            assert!(!is_fatal(&io::Error::from_raw_os_error(code)), "{code}");
        }
        // WSAENOTSOCK, which has no kind of its own either.
        assert!(is_fatal(&io::Error::from_raw_os_error(10038)));
        assert!(is_fatal(&PermissionDenied.into()));
        assert!(!is_fatal(&ConnectionReset.into()));
    }

    #[test]
    fn waits_for_room_only_when_asked() {
        let mut link = Link::open(std::net::Ipv4Addr::LOCALHOST.into()).unwrap();
        let mut events = Events::with_capacity(8);
        // On Windows `mio` re-arms a socket whose interest changed in two steps:
        // the first `poll` after `reregister` returns at once and empty, and the
        // next one brings the event. The session loop just polls again.
        let mut woken = |link: &mut Link, within: Duration| {
            let end = Instant::now() + within;
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                link.poll.poll(&mut events, Some(left)).unwrap();
                if events.iter().any(|e| e.token() == SOCKET) {
                    return true;
                }
            }
            false
        };
        // Nothing may happen in this time. A slow machine cannot make that fail.
        let quiet = Duration::from_millis(50);
        assert!(
            !woken(&mut link, quiet),
            "an idle socket must not wake the thread"
        );
        link.watch_writes(true).unwrap();
        assert!(woken(&mut link, PATIENCE), "there is room");
        link.watch_writes(false).unwrap();
        assert!(!woken(&mut link, quiet));
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(b"x", link.address()).unwrap();
        assert!(woken(&mut link, PATIENCE), "a datagram is waiting");
    }

    #[test]
    fn a_ticket_counts_for_as_long_as_it_lives() {
        let backlog = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..3 {
            tx.send(Ticket::new(&backlog)).unwrap();
        }
        assert_eq!(backlog.load(Ordering::Relaxed), 3);
        drop(rx.recv());
        assert_eq!(backlog.load(Ordering::Relaxed), 2);
        // Frames still in the channel when a session ends.
        drop(rx);
        assert_eq!(backlog.load(Ordering::Relaxed), 0);
        assert!(tx.send(Ticket::new(&backlog)).is_err());
        assert_eq!(backlog.load(Ordering::Relaxed), 0);
    }

    /// A host and a viewer that have agreed to connect. There is no network between them, and time
    /// passes as the test says.
    fn peers(now: Instant) -> (Rtc, Rtc) {
        let peer = |port| {
            let mut rtc = Rtc::new(now);
            let address = SocketAddr::from(([127, 0, 0, 1], port));
            rtc.add_local_candidate(Candidate::host(address, "udp").unwrap());
            rtc
        };
        let (mut host, mut viewer) = (peer(1), peer(2));
        let mut change = viewer.sdp_api();
        change.add_channel("input".into());
        let (offer, pending) = change.apply().unwrap();
        // Makes the host begin, both with the encryption and with the data channels.
        let offer = offer
            .to_sdp_string()
            .replace("a=setup:actpass", "a=setup:passive");
        let offer = SdpOffer::from_sdp_string(&offer).unwrap();
        let answer = host.sdp_api().accept_offer(offer).unwrap();
        viewer.sdp_api().accept_answer(pending, answer).unwrap();
        (host, viewer)
    }

    /// Runs `from` at the time `now` and gives `to` what it sends, except data (23).
    fn pass(from: &mut Rtc, to: &mut Rtc, now: Instant) {
        from.handle_input(Input::Timeout(now)).unwrap();
        loop {
            match from.poll_output().unwrap() {
                Output::Timeout(_) => return,
                Output::Transmit(t) if t.contents[0] != 23 => {
                    let r = Receive::new(t.proto, t.source, t.destination, &t.contents).unwrap();
                    to.handle_input(Input::Receive(now, r)).unwrap();
                }
                _ => {}
            }
        }
    }

    /// Polls until there is an error or nothing left.
    fn poll_error(rtc: &mut Rtc) -> Option<RtcError> {
        loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(_)) => return None,
                Ok(_) => {}
                Err(e) => return Some(e),
            }
        }
    }

    #[test]
    fn goodbye_with_a_reply_due_while_the_channels_are_set_up_is_a_normal_end() {
        let start = Instant::now();
        let (mut host, mut viewer) = peers(start);
        let mut now = start;
        while !(host.is_connected() && viewer.is_connected()) {
            now += Duration::from_millis(10);
            assert!(now < start + Duration::from_secs(60), "not connected");
            pass(&mut host, &mut viewer, now);
            pass(&mut viewer, &mut host, now);
        }
        // Nobody has replied about the channels, so by then the host has to ask again.
        now += Duration::from_secs(5);
        viewer.close().unwrap();
        pass(&mut viewer, &mut host, now);
        let error = poll_error(&mut host).unwrap();
        assert!(matches!(error, RtcError::Dtls(_)), "{error:?}");
        assert!(matches!(end_after(&mut host, error), End::Normal));
    }

    #[test]
    fn dtls_failure_is_reported() {
        let start = Instant::now();
        let (mut host, _viewer) = peers(start);
        let mut now = start;
        // Nobody replies, so the host gives up after a while.
        let error = loop {
            now += Duration::from_secs(1);
            assert!(now < start + Duration::from_secs(600), "still trying");
            host.handle_input(Input::Timeout(now)).unwrap();
            if let Some(e) = poll_error(&mut host) {
                break e;
            }
        };
        assert!(matches!(error, RtcError::Dtls(_)), "{error:?}");
        let expected = format!("WebRTC error: {error}");
        let End::Failed(reason) = end_after(&mut host, error) else {
            panic!("taken for a goodbye");
        };
        assert_eq!(reason, expected);
    }
}
