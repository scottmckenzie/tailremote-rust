//! RTP details: timestamps, payload types and spotting a frame's last packet.
use protocol::media::VideoCodec;
use std::cmp::Reverse;
use std::time::Instant;
use str0m::format::{Codec, PayloadParams};
use str0m::media::Pt;

/// The RTP timestamp of a packet that ends a video frame.
pub fn last_packet_timestamp(datagram: &[u8], video_pts: &[u8]) -> Option<u32> {
    let header = datagram.get(..12)?;
    let is_rtp = header[0] >> 6 == 2 && !(192..=223).contains(&header[1]);
    let marker = header[1] & 0x80 != 0;
    if !is_rtp || !marker || !video_pts.contains(&(header[1] & 0x7f)) {
        return None;
    }
    Some(u32::from_be_bytes([
        header[4], header[5], header[6], header[7],
    ]))
}

/// Turns capture times into 90 kHz timestamps that rise with every frame.
pub(super) struct RtpClock {
    epoch: Instant,
    last: Option<u64>,
}

impl RtpClock {
    pub(super) fn new(epoch: Instant) -> Self {
        RtpClock { epoch, last: None }
    }

    pub(super) fn stamp(&mut self, captured_at: Instant) -> u64 {
        let micros = captured_at
            .saturating_duration_since(self.epoch)
            .as_micros() as u64;
        let ticks = micros * 9 / 100;
        // A viewer takes two frames with one timestamp for a single frame.
        let ticks = self.last.map_or(ticks, |last| ticks.max(last + 1));
        self.last = Some(ticks);
        ticks
    }
}

/// The payload type to send each codec with, if the viewer accepts the codec.
#[derive(Clone, Copy)]
pub(super) struct PayloadTypes {
    h264: Option<Pt>,
    h265: Option<Pt>,
}

impl PayloadTypes {
    pub(super) fn choose<'a>(negotiated: impl Iterator<Item = &'a PayloadParams>) -> Self {
        let mut h264: Vec<&PayloadParams> = vec![];
        let mut h265 = None;
        for p in negotiated {
            match p.spec().codec {
                Codec::H264 => h264.push(p),
                Codec::H265 => h265 = h265.or(Some(p.pt())),
                _ => {}
            }
        }
        h264.sort_by_key(|p| Reverse(h264_rank(p)));
        PayloadTypes {
            h264: h264.first().map(|p| p.pt()),
            h265,
        }
    }

    pub(super) fn get(&self, codec: VideoCodec) -> Option<Pt> {
        match codec {
            VideoCodec::H264 => self.h264,
            VideoCodec::H265 => self.h265,
        }
    }

    pub(super) fn codecs(&self) -> Vec<VideoCodec> {
        let mut codecs = vec![VideoCodec::H265, VideoCodec::H264];
        codecs.retain(|&c| self.get(c).is_some());
        codecs
    }

    pub(super) fn numbers(&self) -> Vec<u8> {
        [self.h264, self.h265]
            .into_iter()
            .flatten()
            .map(|pt| *pt)
            .collect()
    }
}

/// Higher is better. Frames larger than a packet need packetization mode 1.
fn h264_rank(p: &PayloadParams) -> (bool, u8) {
    let format = p.spec().format;
    let profile = match format.profile_level_id.unwrap_or(0) >> 16 {
        0x64 => 3, // High
        0x4d => 2, // Main
        0x42 => 1, // Baseline
        _ => 0,
    };
    (format.packetization_mode == Some(1), profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use str0m::format::{CodecSpec, FormatParams};
    use str0m::media::Frequency;

    /// A 16-byte RTP packet: marker as given, payload type `pt`.
    fn packet(marker: bool, pt: u8, timestamp: u32) -> Vec<u8> {
        let mut d = vec![0x90, pt | if marker { 0x80 } else { 0 }, 0x12, 0x34];
        d.extend(timestamp.to_be_bytes());
        d.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        d
    }

    #[test]
    fn finds_the_last_packet_of_a_frame() {
        let pts = [102, 114];
        let ts = 0x0102_0304;
        assert_eq!(
            last_packet_timestamp(&packet(true, 102, ts), &pts),
            Some(ts)
        );
        assert_eq!(
            last_packet_timestamp(&packet(true, 114, u32::MAX), &pts),
            Some(u32::MAX)
        );
        // Not the last packet.
        assert_eq!(last_packet_timestamp(&packet(false, 102, ts), &pts), None);
        // A retransmission, which has its own payload type.
        assert_eq!(last_packet_timestamp(&packet(true, 103, ts), &pts), None);
        assert_eq!(last_packet_timestamp(&packet(true, 102, ts), &[]), None);
    }

    #[test]
    fn ignores_everything_that_is_not_rtp() {
        // RTCP packet types overlap payload types 64 to 95 with the marker set.
        for kind in 192..=223u8 {
            let mut d = packet(true, 0, 7);
            d[1] = kind;
            assert_eq!(last_packet_timestamp(&d, &[kind & 0x7f]), None);
        }
        // STUN and DTLS start with other top bits.
        for first in [0x00, 0x16, 0x40, 0xC0] {
            let mut d = packet(true, 102, 7);
            d[0] = first;
            assert_eq!(last_packet_timestamp(&d, &[102]), None);
        }
        let whole = packet(true, 102, 7);
        assert_eq!(last_packet_timestamp(&whole[..11], &[102]), None);
        assert_eq!(last_packet_timestamp(&whole[..12], &[102]), Some(7));
        assert_eq!(last_packet_timestamp(&[], &[102]), None);
    }

    #[test]
    fn clock_runs_at_90_khz_and_always_rises() {
        let t0 = Instant::now();
        let mut clock = RtpClock::new(t0);
        assert_eq!(clock.stamp(t0), 0);
        assert_eq!(clock.stamp(t0 + Duration::from_secs(1)), 90_000);
        // The same moment, and an earlier one.
        assert_eq!(clock.stamp(t0 + Duration::from_secs(1)), 90_001);
        assert_eq!(clock.stamp(t0), 90_002);
        assert_eq!(clock.stamp(t0 + Duration::from_secs(2)), 180_000);
    }

    fn h264(pt: u8, mode: u8, profile_level_id: u32) -> PayloadParams {
        let format = FormatParams {
            packetization_mode: Some(mode),
            profile_level_id: Some(profile_level_id),
            ..Default::default()
        };
        params(pt, Codec::H264, format)
    }

    fn params(pt: u8, codec: Codec, format: FormatParams) -> PayloadParams {
        let spec = CodecSpec {
            codec,
            clock_rate: Frequency::NINETY_KHZ,
            channels: None,
            format,
        };
        PayloadParams::new(pt.into(), None, spec)
    }

    #[test]
    fn prefers_mode_1_then_the_higher_profile() {
        let baseline = h264(1, 1, 0x42e01f);
        let main = h264(2, 1, 0x4d001f);
        let high = h264(3, 1, 0x64001f);
        let high_mode_0 = h264(4, 0, 0x64001f);
        let pick = |list: &[&PayloadParams]| {
            PayloadTypes::choose(list.iter().copied()).get(VideoCodec::H264)
        };
        assert_eq!(
            pick(&[&baseline, &high_mode_0, &main, &high]),
            Some(3.into())
        );
        assert_eq!(pick(&[&high_mode_0, &baseline, &main]), Some(2.into()));
        assert_eq!(pick(&[&high_mode_0, &baseline]), Some(1.into()));
        assert_eq!(pick(&[&high_mode_0]), Some(4.into()));
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn keeps_the_codecs_apart() {
        let h265 = params(49, Codec::H265, FormatParams::default());
        let vp8 = params(96, Codec::Vp8, FormatParams::default());
        let both = [h264(3, 1, 0x64001f), vp8, h265];
        let t = PayloadTypes::choose(both.iter());
        assert_eq!(t.get(VideoCodec::H264), Some(3.into()));
        assert_eq!(t.get(VideoCodec::H265), Some(49.into()));
        assert_eq!(t.numbers(), vec![3, 49]);
        let t = PayloadTypes::choose([vp8].iter());
        assert_eq!(t.get(VideoCodec::H265), None);
        assert!(t.numbers().is_empty());
    }
}
