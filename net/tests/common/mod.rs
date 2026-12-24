//! A second `str0m` peer that plays the browser's part, shared by the test files.
#![allow(dead_code)]
use protocol::media::VideoCodec;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::media::{Direction, MediaData, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, Input, Output, Rtc, RtcError};

pub const MS: Duration = Duration::from_millis(1);

pub struct Viewer {
    pub rtc: Rtc,
    pub socket: UdpSocket,
    pub pending: Option<SdpPendingOffer>,
    pub video: Mid,
    pub audio: Mid,
    pub input: ChannelId,
    pub mouse: ChannelId,
    pub open: Vec<ChannelId>,
    pub frames: Vec<MediaData>,
    pub audio_packets: usize,
    pub texts: Vec<String>,
    pub largest_datagram: usize,
    /// Where the host is.
    pub host: Option<SocketAddr>,
    pub host_hung_up: bool,
    /// Answers connection checks, but never gets as far as encryption.
    pub only_checks: bool,
    pub last_check: Vec<u8>,
}

impl Viewer {
    pub fn new(codecs: &[VideoCodec]) -> (Viewer, String) {
        Viewer::with_media(codecs, true)
    }

    pub fn with_media(codecs: &[VideoCodec], want_video: bool) -> (Viewer, String) {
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

    pub fn accept(&mut self, answer: &str) {
        let answer = SdpAnswer::from_sdp_string(answer).unwrap();
        let pending = self.pending.take().unwrap();
        self.rtc.sdp_api().accept_answer(pending, answer).unwrap();
    }

    /// Runs until `done` holds, or gives up after `limit` and returns false.
    pub fn run_until(&mut self, limit: Duration, mut done: impl FnMut(&Viewer) -> bool) -> bool {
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

    pub fn run_for(&mut self, time: Duration) {
        self.run_until(time, |_| false);
    }

    pub fn drain(&mut self) -> Instant {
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

    pub fn send(&mut self, channel: ChannelId, binary: bool, data: &[u8]) {
        let mut channel = self.rtc.channel(channel).expect("channel is open");
        assert!(channel.write(binary, data).unwrap());
        self.drain();
    }

    /// Runs until both channels are open and some video has arrived.
    pub fn settle(&mut self) {
        let ready = self.run_until(3000 * MS, |v| v.open.len() == 2 && !v.frames.is_empty());
        assert!(ready, "no video within 3 s");
    }

    /// Runs until the last frame is about 10 after a keyframe, so that the next
    /// one in the video is still 800 ms away.
    pub fn settle_after_keyframe(&mut self) {
        self.settle();
        let ok = self.run_until(2500 * MS, |v| {
            let last_key = v.frames.iter().rposition(|f| f.is_keyframe());
            last_key.is_some_and(|i| (10..=20).contains(&(v.frames.len() - i)))
        });
        assert!(ok, "no quiet spot after a keyframe");
    }

    pub fn keyframe_within(&mut self, limit: Duration) -> bool {
        let seen = self.frames.len();
        self.run_until(limit, |v| v.frames[seen..].iter().any(|f| f.is_keyframe()))
    }
}
