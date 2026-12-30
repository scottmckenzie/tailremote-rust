//! The one-line summaries, on the console and in the report file.
use crate::console;
use net::{DelayReport, Percentiles, SessionReport};
use protocol::media::{VideoCodec, VideoStats};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Where a session stood when a line was written.
pub struct Mark {
    pub id: String,
    pub frames: u64,
    pub elapsed: Duration,
}

pub struct Recent {
    pub frames: u64,
    pub fps: f64,
}

/// Frames and rate since the previous line. Without a previous line of the same
/// session, everything since the session started counts.
pub fn recent(previous: Option<&Mark>, now: &Mark) -> Recent {
    let (frames, seconds) = match previous.filter(|p| p.id == now.id) {
        Some(p) => (
            now.frames.saturating_sub(p.frames),
            now.elapsed.saturating_sub(p.elapsed).as_secs_f64(),
        ),
        None => (now.frames, now.elapsed.as_secs_f64()),
    };
    let fps = if seconds > 0.0 {
        frames as f64 / seconds
    } else {
        0.0
    };
    Recent { frames, fps }
}

/// One line for the whole session so far.
pub fn summary(stats: &VideoStats, delay: &DelayReport, elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();
    let fps = if seconds > 0.0 {
        stats.frames_encoded as f64 / seconds
    } else {
        0.0
    };
    let name = |s: &str| {
        if s.is_empty() {
            "-".to_owned()
        } else {
            s.to_owned()
        }
    };
    // Explains the figures: with two at a time an encoder keeps up although each takes longer than
    // the time between two pictures.
    let at_once = match stats.at_once {
        0 => String::new(),
        1 => ", 1 picture at a time".into(),
        n => format!(", {n} pictures at a time"),
    };
    let priority = match stats.graphics_priority.as_str() {
        "" => String::new(),
        words => format!(", graphics priority {words}"),
    };
    format!(
        "{fps:.1} fps, dropped {}, encode {}, send {}, total {} (p50/p95/p99), \
         estimate {:.1} Mbps, codec {}, encoder {}{at_once}, capture {}{priority}",
        stats.frames_dropped,
        triple(&delay.encode),
        triple(&delay.send),
        triple(&delay.total),
        delay.estimate_bps as f64 / 1e6,
        stats.codec.map_or("-", |c| c.as_str()),
        name(&stats.backend),
        name(&stats.capture),
    )
}

/// Why the session has the video format that it has.
pub fn formats_line(r: &SessionReport) -> String {
    let f = &r.formats;
    let names = |codecs: &[VideoCodec]| {
        let names: Vec<_> = codecs.iter().map(|c| c.as_str()).collect();
        names.join(" and ")
    };
    format!(
        "session {}: the page asked for {}, the browser plays {}, this PC offers {}",
        r.id,
        f.asked.map_or("no format", |c| c.as_str()),
        names(&f.viewer),
        names(&f.host),
    )
}

/// The line every 5 s: the session so far, then the last interval apart.
/// The first figures are the whole session, so the file keeps them if the
/// program is stopped without a final line.
pub fn interim_line(id: &str, r: &SessionReport, last: &Recent) -> String {
    let mut line = format!(
        "session {id}: {:.1} s so far, {} frames, {} | last interval: {} frames, {:.1} fps",
        r.elapsed.as_secs_f64(),
        r.video.frames_encoded,
        summary(&r.video, &r.delay, r.elapsed),
        last.frames,
        last.fps,
    );
    let n = &r.delay.network;
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    if let (Some(reply), Some(fastest)) = (n.reply, n.fastest) {
        let (reply, fastest) = (ms(reply), ms(fastest));
        line.push_str(&format!(", reply {reply:.1} ms (fastest {fastest:.1})"));
    }
    if let Some(loss) = n.loss {
        line.push_str(&format!(", loss {:.1} %", loss * 100.0));
    }
    line
}

pub fn final_line(r: &SessionReport) -> String {
    let mut line = format!(
        "session {} ended, whole session of {:.1} s, {} frames: {}",
        r.id,
        r.elapsed.as_secs_f64(),
        r.video.frames_encoded,
        summary(&r.video, &r.delay, r.elapsed)
    );
    let n = &r.delay.network;
    if n.replies.count > 0 {
        line.push_str(&format!(", reply {} (p50/p95/p99)", triple(&n.replies)));
    }
    if let Some(loss) = n.most_loss {
        let loss = loss * 100.0;
        line.push_str(&format!(", loss {loss:.1} % in the worst second"));
    }
    if !r.video.error.is_empty() {
        line.push_str(&format!(", last problem: {}", r.video.error));
    }
    line
}

fn triple(p: &Percentiles) -> String {
    format!("{:.1}/{:.1}/{:.1} ms", p.p50_ms, p.p95_ms, p.p99_ms)
}

/// Appends to `tailremote-report.txt` beside the program. A file that cannot be
/// written costs one warning, and streaming goes on.
pub struct ReportFile {
    file: Option<File>,
    started: Instant,
}

impl ReportFile {
    pub fn open(started: Instant) -> ReportFile {
        let file = match beside_program("tailremote-report.txt") {
            Some(path) => OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| warn(&path.display().to_string(), &e))
                .ok(),
            None => {
                warn(
                    "the report file",
                    &std::io::Error::other("program path unknown"),
                );
                None
            }
        };
        ReportFile { file, started }
    }

    /// Writes the line, with the seconds since the program started in front, and
    /// returns it as written so the console can show the same text.
    pub fn line(&mut self, text: &str) -> String {
        let line = format!("{:8.1}s {text}", self.started.elapsed().as_secs_f64());
        if let Some(file) = &mut self.file
            && let Err(e) = writeln!(file, "{line}").and_then(|()| file.flush())
        {
            console::warn(format!(
                "Warning: cannot write the report file ({e}); the report goes to this window only."
            ));
            self.file = None;
        }
        line
    }
}

/// Writes the self-test's report to the console and to a file, which replaces an
/// older one. Without the file the report still goes to the console.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Tee<W> {
    console: W,
    file: Option<File>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl<W: Write> Tee<W> {
    pub fn create(path: Option<PathBuf>, console: W) -> Self {
        let file = path
            .ok_or_else(|| std::io::Error::other("program path unknown"))
            .and_then(File::create)
            .map_err(|e| warn("the report file", &e))
            .ok();
        Tee { console, file }
    }

    /// True while everything written so far is in the file too.
    pub fn has_file(&self) -> bool {
        self.file.is_some()
    }

    fn file(&mut self, step: impl FnOnce(&mut File) -> std::io::Result<()>) {
        if let Some(file) = &mut self.file
            && let Err(e) = step(file)
        {
            console::warn(format!(
                "Warning: cannot write the report file ({e}); the report goes to this window only."
            ));
            self.file = None;
        }
    }
}

impl<W: Write> Write for Tee<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        // A closed console must not keep the report out of the file.
        let _ = self.console.write_all(data);
        self.file(|f| f.write_all(data));
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.console.flush();
        // All the way to the disk: a bad driver can take the whole PC down.
        self.file(|f| f.sync_data());
        Ok(())
    }
}

pub fn beside_program(name: &str) -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join(name))
}

fn warn(what: &str, e: &std::io::Error) {
    console::warn(format!(
        "Warning: cannot open {what} ({e}); the report goes to this window only."
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use net::NetworkReport;

    fn mark(id: &str, frames: u64, secs: u64) -> Mark {
        Mark {
            id: id.into(),
            frames,
            elapsed: Duration::from_secs(secs),
        }
    }

    #[test]
    fn tee_writes_both_and_replaces_an_older_file() {
        let path = std::env::temp_dir().join(format!("tailremote-tee-{}", std::process::id()));
        std::fs::write(&path, "an older and much longer report").unwrap();
        let mut tee = Tee::create(Some(path.clone()), Vec::new());
        writeln!(tee, "one {}", 1).unwrap();
        tee.flush().unwrap();
        writeln!(tee, "two").unwrap();
        assert!(tee.has_file());
        assert_eq!(tee.console, b"one 1\ntwo\n");
        assert_eq!(std::fs::read(&path).unwrap(), b"one 1\ntwo\n");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn tee_goes_on_without_a_file() {
        let nowhere = std::env::temp_dir().join("tailremote-no-such-folder/report");
        for path in [None, Some(nowhere)] {
            let mut tee = Tee::create(path, Vec::new());
            assert!(!tee.has_file());
            writeln!(tee, "still here").unwrap();
            tee.flush().unwrap();
            assert_eq!(tee.console, b"still here\n");
        }
    }

    #[test]
    fn first_line_counts_from_the_session_start() {
        let r = recent(None, &mark("a", 300, 5));
        assert_eq!(r.frames, 300);
        assert_eq!(r.fps, 60.0);
    }

    #[test]
    fn normal_line_counts_since_the_previous_one() {
        let r = recent(Some(&mark("a", 300, 5)), &mark("a", 550, 10));
        assert_eq!(r.frames, 250);
        assert_eq!(r.fps, 50.0);
    }

    #[test]
    fn new_session_between_lines_starts_from_zero() {
        // The old session had 300 frames, the new one has 90 in 2 s.
        let r = recent(Some(&mark("a", 300, 40)), &mark("b", 90, 2));
        assert_eq!(r.frames, 90);
        assert_eq!(r.fps, 45.0);
    }

    #[test]
    fn zero_interval_gives_zero_fps() {
        let r = recent(Some(&mark("a", 300, 5)), &mark("a", 300, 5));
        assert_eq!(r.frames, 0);
        assert_eq!(r.fps, 0.0);
        let r = recent(None, &mark("a", 0, 0));
        assert_eq!((r.frames, r.fps), (0, 0.0));
    }

    #[test]
    fn counter_that_went_backwards_does_not_underflow() {
        let r = recent(Some(&mark("a", 300, 5)), &mark("a", 100, 10));
        assert_eq!(r.frames, 0);
    }

    fn pct(p50: f64) -> Percentiles {
        Percentiles {
            p50_ms: p50,
            p95_ms: p50 * 2.0,
            p99_ms: p50 * 3.0,
            max_ms: 99.0,
            count: 10,
        }
    }

    #[test]
    fn summary_line() {
        let mut stats = VideoStats {
            backend: "fake-enc".into(),
            capture: "fake-cap".into(),
            frames_encoded: 600,
            frames_dropped: 7,
            codec: Some(VideoCodec::H264),
            ..Default::default()
        };
        let delay = DelayReport {
            encode: pct(1.0),
            send: pct(2.5),
            total: pct(4.0),
            estimate_bps: 12_340_000,
            ..Default::default()
        };
        for (at_once, words) in [
            (0, ""),
            (1, ", 1 picture at a time"),
            (2, ", 2 pictures at a time"),
        ] {
            stats.at_once = at_once;
            assert_eq!(
                summary(&stats, &delay, Duration::from_secs(10)),
                format!(
                    "60.0 fps, dropped 7, encode 1.0/2.0/3.0 ms, send 2.5/5.0/7.5 ms, \
                     total 4.0/8.0/12.0 ms (p50/p95/p99), estimate 12.3 Mbps, \
                     codec H264, encoder fake-enc{words}, capture fake-cap"
                )
            );
        }
    }

    #[test]
    fn summary_says_what_windows_allowed_the_graphics_work() {
        let stats = VideoStats {
            graphics_priority: "high".into(),
            ..Default::default()
        };
        let s = summary(&stats, &DelayReport::default(), Duration::ZERO);
        assert!(s.ends_with(", capture -, graphics priority high"), "{s}");
    }

    fn with_network(network: NetworkReport) -> SessionReport {
        SessionReport {
            id: "a".into(),
            alive: true,
            elapsed: Duration::from_secs(5),
            video: VideoStats::default(),
            delay: DelayReport {
                network,
                ..Default::default()
            },
            formats: Default::default(),
        }
    }

    #[test]
    fn interim_line_ends_with_the_network_of_the_last_seconds() {
        let last = Recent {
            frames: 300,
            fps: 60.0,
        };
        let mut n = NetworkReport {
            reply: Some(Duration::from_micros(22_440)),
            fastest: Some(Duration::from_micros(18_100)),
            loss: Some(0.0123),
            ..Default::default()
        };
        let l = interim_line("a", &with_network(n), &last);
        let end = "| last interval: 300 frames, 60.0 fps, reply 22.4 ms (fastest 18.1), loss 1.2 %";
        assert!(l.ends_with(end), "{l}");
        // Before the first answer there is only what is known.
        (n.reply, n.fastest) = (None, None);
        let l = interim_line("a", &with_network(n), &last);
        assert!(l.ends_with(" 60.0 fps, loss 1.2 %"), "{l}");
        n.loss = None;
        let l = interim_line("a", &with_network(n), &last);
        assert!(l.ends_with(" 60.0 fps"), "{l}");
    }

    #[test]
    fn final_line_has_the_network_of_the_whole_session() {
        let mut r = with_network(NetworkReport {
            replies: pct(2.0),
            most_loss: Some(0.031),
            ..Default::default()
        });
        r.video.error = "boom".into();
        let l = final_line(&r);
        let end = ", reply 2.0/4.0/6.0 ms (p50/p95/p99), loss 3.1 % in the worst second, last problem: boom";
        assert!(l.ends_with(end), "{l}");
        r.delay.network = NetworkReport::default();
        let l = final_line(&r);
        assert!(!l.contains("reply") && !l.contains("loss"), "{l}");
    }

    #[test]
    fn summary_without_data() {
        let s = summary(
            &VideoStats::default(),
            &DelayReport::default(),
            Duration::ZERO,
        );
        assert!(s.starts_with("0.0 fps, dropped 0,"), "{s}");
        assert!(s.contains("codec -, encoder -, capture -"), "{s}");
    }
}
