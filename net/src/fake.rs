//! A test source: plays a looping H.264 file in place of screen capture.
use protocol::input::InputMessage;
use protocol::media::{
    DisplayInfo, EncodedFrame, FrameSink, InputSink, Platform, StreamSettings, VideoCodec,
    VideoStats, VideoStream,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const DISPLAY: &str = "FAKE1";
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
/// The source skips a frame when this many are waiting to be sent.
const MAX_BACKLOG: usize = 2;

pub struct FakePlatform {
    units: Arc<Vec<AccessUnit>>,
    fps: u32,
    inputs: Arc<Mutex<Vec<InputMessage>>>,
    releases: Arc<AtomicUsize>,
}

impl FakePlatform {
    /// `h264` is an Annex B file in which every frame starts with a delimiter.
    pub fn new(h264: &'static [u8], fps: u32) -> Self {
        FakePlatform {
            units: Arc::new(access_units(h264)),
            fps: fps.max(1),
            inputs: Arc::default(),
            releases: Arc::default(),
        }
    }

    /// All input received so far.
    pub fn inputs(&self) -> Vec<InputMessage> {
        lock(&self.inputs).clone()
    }

    /// How often `release_all` was called.
    pub fn releases(&self) -> usize {
        self.releases.load(Ordering::SeqCst)
    }
}

impl Platform for FakePlatform {
    fn device_name(&self) -> String {
        "Fake PC".into()
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: DISPLAY.into(),
            name: "Fake display".into(),
            width: WIDTH,
            height: HEIGHT,
            pixel_width: WIDTH,
            pixel_height: HEIGHT,
            refresh_rate: self.fps,
            primary: true,
            gpu: "None".into(),
        }]
    }

    fn codecs(&self) -> Vec<VideoCodec> {
        vec![VideoCodec::H264]
    }

    fn start_video(
        &self,
        s: StreamSettings,
        sink: Arc<dyn FrameSink>,
    ) -> Result<Box<dyn VideoStream>, String> {
        if s.display_id != DISPLAY {
            return Err("Unknown display".into());
        }
        if s.codec != VideoCodec::H264 {
            return Err("The fake source only has H.264".into());
        }
        if !self.units.iter().any(|u| u.key) {
            return Err("The fake video has no keyframe".into());
        }
        let stats = Arc::new(Mutex::new(VideoStats {
            backend: "fake".into(),
            capture: "fake".into(),
            codec: Some(VideoCodec::H264),
            width: WIDTH,
            height: HEIGHT,
            target_bitrate: s.start_bitrate,
            ..Default::default()
        }));
        let (commands, inbox) = channel();
        let mut player = Player {
            units: self.units.clone(),
            next: 0,
            max_fps: self.fps,
            interval: Duration::ZERO,
            sink,
            stats: stats.clone(),
        };
        player.set_fps(s.fps);
        let thread = std::thread::Builder::new()
            .name("fake-video".into())
            .spawn(move || player.run(&inbox))
            .map_err(|e| e.to_string())?;
        Ok(Box::new(FakeStream {
            commands: Some(commands),
            stats,
            thread: Some(thread),
        }))
    }

    fn input(&self, display_id: &str) -> Result<Box<dyn InputSink>, String> {
        if display_id != DISPLAY {
            return Err("Unknown display".into());
        }
        Ok(Box::new(FakeInput {
            inputs: self.inputs.clone(),
            releases: self.releases.clone(),
        }))
    }
}

struct FakeInput {
    inputs: Arc<Mutex<Vec<InputMessage>>>,
    releases: Arc<AtomicUsize>,
}

impl InputSink for FakeInput {
    fn handle(&mut self, m: &InputMessage) {
        lock(&self.inputs).push(m.clone());
    }

    fn release_all(&mut self) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
}

enum Command {
    Keyframe,
    Fps(u32),
}

struct FakeStream {
    /// Dropped to stop the thread.
    commands: Option<Sender<Command>>,
    stats: Arc<Mutex<VideoStats>>,
    thread: Option<JoinHandle<()>>,
}

impl FakeStream {
    fn tell(&self, c: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(c);
        }
    }
}

impl VideoStream for FakeStream {
    fn request_keyframe(&self) {
        self.tell(Command::Keyframe);
    }

    fn set_bitrate(&self, bps: u32) {
        lock(&self.stats).target_bitrate = bps;
    }

    fn set_fps(&self, fps: u32) {
        self.tell(Command::Fps(fps));
    }

    fn set_show_cursor(&self, _show: bool) {}

    fn stats(&self) -> VideoStats {
        lock(&self.stats).clone()
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.commands = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Player {
    units: Arc<Vec<AccessUnit>>,
    next: usize,
    max_fps: u32,
    interval: Duration,
    sink: Arc<dyn FrameSink>,
    stats: Arc<Mutex<VideoStats>>,
}

impl Player {
    fn run(&mut self, inbox: &Receiver<Command>) {
        let mut due = Instant::now();
        loop {
            match inbox.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(Command::Keyframe) => self.skip_to_keyframe(),
                Ok(Command::Fps(fps)) => self.set_fps(fps),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    self.play_one();
                    // After a stall, go on from now instead of catching up.
                    due = (due + self.interval).max(Instant::now());
                }
            }
        }
    }

    fn set_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, self.max_fps);
        self.interval = Duration::from_secs(1) / fps;
        lock(&self.stats).fps = fps;
    }

    fn skip_to_keyframe(&mut self) {
        while !self.units[self.next].key {
            self.next = (self.next + 1) % self.units.len();
        }
    }

    fn play_one(&mut self) {
        if self.sink.backlog() >= MAX_BACKLOG {
            // `next` stays, as an encoder that skips a capture stays decodable.
            lock(&self.stats).frames_dropped += 1;
            return;
        }
        let captured_at = Instant::now();
        let unit = &self.units[self.next];
        let frame = EncodedFrame {
            codec: VideoCodec::H264,
            data: unit.data.to_vec(),
            key: unit.key,
            captured_at,
            encoded_at: Instant::now(),
        };
        self.next = (self.next + 1) % self.units.len();
        let mut stats = lock(&self.stats);
        stats.frames_encoded += 1;
        stats.encode_seconds += (frame.encoded_at - captured_at).as_secs_f64();
        drop(stats);
        self.sink.frame(frame);
    }
}

struct AccessUnit {
    data: &'static [u8],
    key: bool,
}

/// Splits an Annex B stream before each access unit delimiter.
fn access_units(h264: &'static [u8]) -> Vec<AccessUnit> {
    const IDR: u8 = 5;
    const DELIMITER: u8 = 9;
    let mut starts = vec![];
    let mut keys = vec![];
    for i in 0..h264.len().saturating_sub(3) {
        if h264[i..i + 3] != [0, 0, 1] {
            continue;
        }
        match h264[i + 3] & 0x1f {
            DELIMITER => {
                // The start code may have a fourth byte in front.
                let long = i > 0 && h264[i - 1] == 0;
                starts.push(i - usize::from(long));
                keys.push(false);
            }
            IDR => {
                if let Some(key) = keys.last_mut() {
                    *key = true;
                }
            }
            _ => {}
        }
    }
    let ends = starts.iter().copied().skip(1).chain([h264.len()]);
    let units = starts.iter().zip(ends).zip(keys);
    units
        .map(|((&start, end), key)| AccessUnit {
            data: &h264[start..end],
            key,
        })
        .collect()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: &[u8] = include_bytes!("../testdata/fake.h264");

    #[test]
    fn splits_at_delimiters() {
        let units = access_units(VIDEO);
        assert_eq!(units.len(), 120);
        let keys: Vec<usize> = (0..120).filter(|&i| units[i].key).collect();
        assert_eq!(keys, [0, 60]);
        assert!(units.iter().all(|u| u.data.starts_with(&[0, 0, 0, 1, 9])));
        assert_eq!(
            units.iter().map(|u| u.data.len()).sum::<usize>(),
            VIDEO.len()
        );
        assert!(access_units(&[]).is_empty());
        assert!(access_units(&[0, 0, 1, 0x65, 1]).is_empty());
    }
}
