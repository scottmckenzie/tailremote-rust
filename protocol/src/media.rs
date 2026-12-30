use crate::input::InputMessage;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H264",
            VideoCodec::H265 => "H265",
        }
    }
}

pub struct EncodedFrame {
    pub codec: VideoCodec,
    /// Annex B byte stream.
    pub data: Vec<u8>,
    pub key: bool,
    pub captured_at: Instant,
    pub encoded_at: Instant,
}

pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub refresh_rate: u32,
    pub primary: bool,
    pub gpu: String,
}

pub struct StreamSettings {
    pub display_id: String,
    pub codec: VideoCodec,
    pub fallback: Option<VideoCodec>,
    pub fps: u32,
    pub start_bitrate: u32,
    pub show_cursor: bool,
}

#[derive(Clone, Default)]
pub struct VideoStats {
    pub backend: String,
    /// How many pictures the encoder may have at the same time. 0: not known. One or two, and more
    /// while it seems to give a picture only when it gets the next.
    pub at_once: usize,
    pub hardware: bool,
    pub capture: String,
    /// How far ahead of other programs' the graphics work goes, in words. Empty: not known.
    pub graphics_priority: String,
    pub codec: Option<VideoCodec>,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub width: u32,
    pub height: u32,
    pub target_bitrate: u32,
    pub fps: u32,
    pub encode_seconds: f64,
    pub error: String,
}

pub trait FrameSink: Send + Sync {
    fn frame(&self, frame: EncodedFrame);
    /// Frames given but not fully sent.
    fn backlog(&self) -> usize;
    /// Video stopped for good.
    fn failed(&self, reason: String);
}

/// Dropping it stops the video.
pub trait VideoStream: Send {
    fn request_keyframe(&self);
    fn set_bitrate(&self, bps: u32);
    fn set_fps(&self, fps: u32);
    fn set_show_cursor(&self, show: bool);
    fn stats(&self) -> VideoStats;
}

pub trait InputSink: Send {
    fn handle(&mut self, m: &InputMessage);
    fn release_all(&mut self);
}

pub trait Platform: Send + Sync {
    fn device_name(&self) -> String;
    fn displays(&self) -> Vec<DisplayInfo>;
    /// Best first.
    fn codecs(&self) -> Vec<VideoCodec>;
    /// Called on the thread that sends this stream's frames, so that the platform can give it a
    /// higher priority.
    fn start_video(
        &self,
        s: StreamSettings,
        sink: Arc<dyn FrameSink>,
    ) -> Result<Box<dyn VideoStream>, String>;
    fn input(&self, display_id: &str) -> Result<Box<dyn InputSink>, String>;
}

/// True when a keyframe carries its own parameter sets.
pub fn has_parameter_sets(codec: VideoCodec, annex_b: &[u8]) -> bool {
    // H.264 needs SPS and PPS; H.265 needs VPS, SPS and PPS.
    let (want, mut seen): (&[u8], Vec<bool>) = match codec {
        VideoCodec::H264 => (&[7, 8], vec![false; 2]),
        VideoCodec::H265 => (&[32, 33, 34], vec![false; 3]),
    };
    let mut i = 0;
    while i + 3 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            if let Some(&b) = annex_b.get(i + 3) {
                let t = match codec {
                    VideoCodec::H264 => b & 0x1f,
                    VideoCodec::H265 => (b >> 1) & 0x3f,
                };
                if let Some(p) = want.iter().position(|&w| w == t) {
                    seen[p] = true;
                }
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    seen.iter().all(|&s| s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_sets() {
        use VideoCodec::*;
        // H.264: SPS (7), PPS (8), IDR (5), with 4-byte and 3-byte start codes
        assert!(has_parameter_sets(
            H264,
            &[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1]
        ));
        assert!(!has_parameter_sets(H264, &[0, 0, 0, 1, 0x65, 1]));
        // H.265: VPS (32), SPS (33), PPS (34), IDR (19); type is (byte >> 1) & 0x3f
        assert!(has_parameter_sets(
            H265,
            &[
                0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1
            ]
        ));
        assert!(!has_parameter_sets(
            H265,
            &[0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1]
        ));
        assert!(!has_parameter_sets(H264, &[]));

        // One of them is missing.
        for (codec, sets) in [(H264, &[0x67, 0x68][..]), (H265, &[0x40, 0x42, 0x44])] {
            let stream = |types: &[u8]| types.iter().flat_map(|t| [0, 0, 1, *t, 1]).collect();
            let all: Vec<u8> = stream(sets);
            assert!(has_parameter_sets(codec, &all));
            for missing in sets {
                let rest: Vec<u8> = sets.iter().copied().filter(|t| t != missing).collect();
                let mut data: Vec<u8> = stream(&rest);
                assert!(!has_parameter_sets(codec, &data), "{missing:#x}");
                // Nothing comes after the last start code.
                data.extend([0, 0, 1]);
                assert!(!has_parameter_sets(codec, &data), "{missing:#x}");
            }
        }
    }
}
