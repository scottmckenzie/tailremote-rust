//! Decides which report lines to write at each look at the sessions.
use crate::report::{Mark, final_line, formats_line, interim_line, recent};
use net::SessionReport;
use std::time::Duration;

pub const PRINT_EVERY: Duration = Duration::from_secs(5);

pub struct Watcher {
    /// On the program's clock. Moves by whole intervals, so late looks do not push it back.
    next_print: Duration,
    mark: Option<Mark>,
    /// The sessions whose format was explained and that have not ended yet.
    explained: Vec<String>,
}

impl Watcher {
    pub fn new(now: Duration) -> Watcher {
        Watcher {
            next_print: now + PRINT_EVERY,
            mark: None,
            explained: vec![],
        }
    }

    /// The lines for what `Router::reports` returned at `now`: one about the format for each new
    /// session, one for each ended session, and one for the running session if 5 s have passed
    /// since the last.
    pub fn step(&mut self, now: Duration, reports: &[SessionReport]) -> Vec<String> {
        let due = now >= self.next_print;
        if due {
            while self.next_print <= now {
                self.next_print += PRINT_EVERY;
            }
        }
        let mut lines = vec![];
        for r in reports {
            if !self.explained.contains(&r.id) {
                lines.push(formats_line(r));
                self.explained.push(r.id.clone());
            }
            if !r.alive {
                lines.push(final_line(r));
                self.explained.retain(|id| *id != r.id);
                self.mark = self.mark.take().filter(|m| m.id != r.id);
            } else if due {
                let at = Mark {
                    id: r.id.clone(),
                    frames: r.video.frames_encoded,
                    elapsed: r.elapsed,
                };
                lines.push(interim_line(&r.id, r, &recent(self.mark.as_ref(), &at)));
                self.mark = Some(at);
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use net::{DelayReport, Formats};
    use protocol::media::{VideoCodec, VideoStats};

    fn secs(n: f64) -> Duration {
        Duration::from_secs_f64(n)
    }

    fn report(id: &str, alive: bool, frames: u64, elapsed: f64, error: &str) -> SessionReport {
        SessionReport {
            id: id.into(),
            alive,
            elapsed: secs(elapsed),
            video: VideoStats {
                frames_encoded: frames,
                error: error.into(),
                ..Default::default()
            },
            delay: DelayReport::default(),
            formats: Formats::default(),
        }
    }

    fn running(id: &str, frames: u64, elapsed: f64) -> SessionReport {
        report(id, true, frames, elapsed, "")
    }

    /// The lines with figures, without those about the formats.
    fn step(w: &mut Watcher, now: f64, reports: &[SessionReport]) -> Vec<String> {
        let mut lines = w.step(secs(now), reports);
        lines.retain(|l| !l.contains("the page asked for"));
        lines
    }

    #[test]
    fn a_session_first_says_once_how_its_format_was_chosen() {
        let mut w = Watcher::new(secs(0.0));
        let mut a = running("a", 60, 1.0);
        a.formats = Formats {
            asked: Some(VideoCodec::H265),
            viewer: vec![VideoCodec::H264],
            host: vec![VideoCodec::H265, VideoCodec::H264],
        };
        assert_eq!(
            w.step(secs(1.0), &[a]),
            [
                "session a: the page asked for H265, the browser plays H264, this PC offers H265 and H264"
            ]
        );
        let l = w.step(secs(5.0), &[running("a", 300, 5.0)]);
        assert_eq!(l.len(), 1);
        assert!(l[0].contains(" so far, "), "{}", l[0]);
        // One that has ended already says it before its last line. `a` ends later than `b` began.
        let l = w.step(
            secs(6.0),
            &[report("b", false, 9, 0.5, ""), running("c", 1, 0.1)],
        );
        assert_eq!(l.len(), 3, "{l:?}");
        assert!(l[0].starts_with("session b: the page asked for no format, "));
        assert!(l[1].starts_with("session b ended"));
        assert!(l[2].starts_with("session c: the page asked for no format, "));
        let l = w.step(secs(7.0), &[report("a", false, 360, 6.0, "")]);
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].starts_with("session a ended"));
    }

    #[test]
    fn running_session_prints_every_5_s_with_both_kinds_of_figures() {
        let mut w = Watcher::new(secs(0.0));
        assert!(step(&mut w, 1.0, &[running("a", 60, 1.0)]).is_empty());
        assert!(step(&mut w, 4.0, &[running("a", 240, 4.0)]).is_empty());
        let l = step(&mut w, 5.0, &[running("a", 300, 5.0)]);
        assert_eq!(l.len(), 1);
        assert!(
            l[0].starts_with("session a: 5.0 s so far, 300 frames, 60.0 fps,"),
            "{}",
            l[0]
        );
        assert!(
            l[0].ends_with("| last interval: 300 frames, 60.0 fps"),
            "{}",
            l[0]
        );
        assert!(step(&mut w, 9.0, &[running("a", 540, 9.0)]).is_empty());
        let l = step(&mut w, 10.0, &[running("a", 570, 10.0)]);
        // 57.0 over the whole session, 30 frames in 5 s in the last interval.
        assert!(
            l[0].starts_with("session a: 10.0 s so far, 570 frames, 57.0 fps,"),
            "{}",
            l[0]
        );
        assert!(
            l[0].ends_with("| last interval: 270 frames, 54.0 fps"),
            "{}",
            l[0]
        );
    }

    #[test]
    fn nothing_is_printed_without_a_session() {
        let mut w = Watcher::new(secs(0.0));
        for t in 1..=12 {
            assert!(step(&mut w, t as f64, &[]).is_empty());
        }
    }

    #[test]
    fn session_that_starts_and_ends_between_two_looks_gets_only_a_final_line() {
        let mut w = Watcher::new(secs(0.0));
        assert!(step(&mut w, 1.0, &[]).is_empty());
        let l = step(&mut w, 2.0, &[report("a", false, 90, 1.5, "")]);
        assert_eq!(l.len(), 1);
        assert!(
            l[0].starts_with("session a ended, whole session of 1.5 s, 90 frames: 60.0 fps"),
            "{}",
            l[0]
        );
        assert!(!l[0].contains("error"));
    }

    #[test]
    fn replaced_session_counts_from_its_own_start() {
        let mut w = Watcher::new(secs(0.0));
        step(&mut w, 5.0, &[running("a", 300, 5.0)]);
        // `a` ended and `b` has run 4 s: the first interim line of `b` must not
        // subtract the frames of `a`.
        let l = step(
            &mut w,
            10.0,
            &[report("a", false, 590, 9.8, ""), running("b", 200, 4.0)],
        );
        assert_eq!(l.len(), 2);
        assert!(l[0].starts_with("session a ended"));
        assert!(
            l[1].starts_with("session b: 4.0 s so far, 200 frames, 50.0 fps,"),
            "{}",
            l[1]
        );
        assert!(
            l[1].ends_with("| last interval: 200 frames, 50.0 fps"),
            "{}",
            l[1]
        );
    }

    #[test]
    fn mark_of_an_ended_session_is_forgotten() {
        let mut w = Watcher::new(secs(0.0));
        step(&mut w, 5.0, &[running("a", 300, 5.0)]);
        step(&mut w, 6.0, &[report("a", false, 360, 6.0, "")]);
        // The same id again is a new start; nothing is subtracted.
        let l = step(&mut w, 10.0, &[running("a", 100, 2.0)]);
        assert!(
            l[0].ends_with("| last interval: 100 frames, 50.0 fps"),
            "{}",
            l[0]
        );
    }

    #[test]
    fn error_of_an_ended_session_is_in_the_final_line() {
        let mut w = Watcher::new(secs(0.0));
        let l = step(&mut w, 1.0, &[report("a", false, 10, 1.0, "encoder lost")]);
        assert!(l[0].ends_with(", last problem: encoder lost"), "{}", l[0]);
    }

    #[test]
    fn two_sessions_ending_in_one_look_get_a_line_each() {
        let mut w = Watcher::new(secs(0.0));
        let l = step(
            &mut w,
            1.0,
            &[
                report("a", false, 60, 1.0, ""),
                report("b", false, 30, 0.5, "boom"),
            ],
        );
        assert_eq!(l.len(), 2);
        assert!(l[0].starts_with("session a ended"));
        assert!(l[1].starts_with("session b ended") && l[1].ends_with("last problem: boom"));
    }

    #[test]
    fn late_looks_do_not_make_the_lines_drift() {
        let mut w = Watcher::new(secs(0.0));
        // Each look is up to 0.9 s late. A timer restarted at each print would
        // fire at 5.8, 11.6, 17.4; one that moves by whole intervals fires at
        // the first look at or after 5, 10, 15, 20.
        let looks = [
            1.9, 3.8, 5.8, 6.5, 8.4, 10.1, 12.0, 13.9, 15.0, 16.9, 18.8, 20.7,
        ];
        let fired: Vec<f64> = looks
            .iter()
            .copied()
            .filter(|&t| !step(&mut w, t, &[running("a", 1, t)]).is_empty())
            .collect();
        assert_eq!(fired, [5.8, 10.1, 15.0, 20.7]);
    }

    #[test]
    fn a_long_stall_prints_once_and_goes_on_from_now() {
        let mut w = Watcher::new(secs(0.0));
        assert_eq!(step(&mut w, 23.0, &[running("a", 1, 23.0)]).len(), 1);
        assert!(step(&mut w, 24.0, &[running("a", 1, 24.0)]).is_empty());
        assert_eq!(step(&mut w, 25.0, &[running("a", 1, 25.0)]).len(), 1);
    }
}
