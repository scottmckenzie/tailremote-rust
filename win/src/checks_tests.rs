// A made-up PC whose graphics driver stops working in every way that the checks must live with.

use super::*;
use crate::patience::PATIENCE;
use protocol::media::VideoCodec::{H264, H265};
use std::sync::atomic::{AtomicU32, Ordering};

const HUNG: u32 = 0x887A_0006;
const HUNG_TEXT: &str = "the graphics device was lost: 0x887A0006 DXGI_ERROR_DEVICE_HUNG, the \
                         driver stopped responding because of this program's commands";
/// The time limit for a check that hangs. Long enough that it has come that far before.
const HANG_LIMIT: Duration = Duration::from_secs(3);

/// The reason why it is lost, or 0.
type Device = Arc<AtomicU32>;

struct State {
    /// The time limit for a check that hangs.
    hang_limit: Duration,
    /// Time passes only when somebody lets it.
    now: Instant,
    /// Lost at this time.
    dying: Vec<(Instant, Device)>,
    /// When each device was lost.
    lost: Vec<Instant>,
    slept: Vec<Duration>,
    made: usize,
    left_behind: usize,
    /// The devices of what was left behind.
    unclosed: Vec<Device>,
    /// The driver says nothing about these devices.
    silent: Vec<Device>,
    /// The test is over, and everything that hangs goes on.
    over: bool,
}

#[derive(Clone)]
struct Pc(Arc<Mutex<State>>);

impl System for Pc {
    type Device = Device;

    fn now(&self) -> Instant {
        lock(&self.0).now
    }

    fn sleep(&self, time: Duration) {
        // Whoever waits for nothing may do so again and again, with a line in the report each time.
        assert!(!time.is_zero(), "a wait of no time");
        lock(&self.0).slept.push(time);
        self.pass(time);
    }

    fn lost(&self, device: &Device) -> Option<u32> {
        self.hang_while(|s| s.silent.iter().any(|d| Arc::ptr_eq(d, device)));
        Some(device.load(Ordering::SeqCst)).filter(|reason| *reason != 0)
    }

    fn release(&self, device: &Device) {
        // What is not closed may hold the driver's lock.
        assert!(
            !lock(&self.0)
                .unclosed
                .iter()
                .any(|d| Arc::ptr_eq(d, device))
        );
    }

    fn left_behind(&self) -> usize {
        lock(&self.0).left_behind
    }
}

impl Pc {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            hang_limit: HANG_LIMIT,
            now: Instant::now(),
            dying: Vec::new(),
            lost: Vec::new(),
            slept: Vec::new(),
            made: 0,
            left_behind: 0,
            unclosed: Vec::new(),
            silent: Vec::new(),
            over: false,
        })))
    }

    fn make(&self) -> Result<Device, String> {
        lock(&self.0).made += 1;
        Ok(Device::default())
    }

    fn kill(&self, device: &Device, reason: u32) {
        let state = &mut *lock(&self.0);
        if device.swap(reason, Ordering::SeqCst) == 0 {
            state.lost.push(state.now);
        }
    }

    fn kill_after(&self, time: Duration, device: Device) {
        let state = &mut *lock(&self.0);
        state.dying.push((state.now + time, device));
    }

    fn pass(&self, time: Duration) {
        let state = &mut *lock(&self.0);
        state.now += time;
        for (at, device) in state.dying.extract_if(.., |(at, _)| *at <= state.now) {
            if device.swap(HUNG, Ordering::SeqCst) == 0 {
                state.lost.push(at);
            }
        }
    }

    /// The end of a check that has passed.
    fn end(&self, kill: Kill, device: Device) {
        match kill {
            Kill::Closing => self.kill(&device, HUNG),
            Kill::AfterClosing(seconds) => self.kill_after(Duration::from_secs(seconds), device),
            Kill::ClosingLate(seconds) => {
                self.leave_behind(&device);
                self.kill_after(Duration::from_secs(seconds), device);
            }
            _ => {}
        }
    }

    fn hang_while(&self, still: impl Fn(&State) -> bool) {
        while Some(lock(&self.0)).is_some_and(|s| still(&s) && !s.over) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Something that uses a device does not close.
    fn leave_behind(&self, device: &Device) {
        let state = &mut *lock(&self.0);
        state.left_behind += 1;
        state.unclosed.push(device.clone());
    }

    /// Windows stops the whole PC when this is more than five.
    fn most_lost_in_a_minute(&self) -> usize {
        let lost = &lock(&self.0).lost;
        let minute = Duration::from_secs(60);
        lost.iter()
            .map(|from| {
                lost.iter()
                    .filter(|at| *at >= from && **at - *from < minute)
                    .count()
            })
            .max()
            .unwrap_or(0)
    }

    fn slept(&self) -> Vec<u64> {
        lock(&self.0).slept.iter().map(Duration::as_secs).collect()
    }
}

/// Lets the checks run and gives the lines of the report. `run` also gets the PC.
fn report(run: impl FnOnce(&mut Report<Pc>, &Pc)) -> (String, Pc) {
    let pc = Pc::new();
    let mut out = Vec::new();
    run(&mut Report::new(&mut out, pc.clone()), &pc);
    lock(&pc.0).over = true;
    (String::from_utf8(out).unwrap(), pc)
}

fn encoder(card: &str, codec: protocol::media::VideoCodec, software: bool) -> CardEncoder {
    CardEncoder {
        card: card.into(),
        kind: EncoderKind { codec, software },
    }
}

/// What ends the driver in a made-up check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kill {
    Nothing,
    /// Before the encoder is opened.
    Early,
    Working,
    /// Closing it. The check has passed until then.
    Closing,
    /// The driver hangs, and the check with it.
    Hanging,
    /// The same, but the device is lost only after so many seconds, when the check is long over.
    HangingLate(u64),
    /// Closing it does not return, and the device is lost so many seconds later.
    ClosingLate(u64),
    /// All closes well and the check passes, and the device is lost so many seconds later.
    AfterClosing(u64),
}

/// One check with one device. Takes a second.
fn try_one(
    report: &mut Report<Pc>,
    pc: &Pc,
    name: &str,
    encoder: Option<&CardEncoder>,
    kill: Kill,
) -> Option<String> {
    let hangs = matches!(kill, Kill::Hanging | Kill::HangingLate(_));
    let limit = if hangs {
        lock(&pc.0).hang_limit
    } else {
        PATIENCE
    };
    let pc = pc.clone();
    report.check(name, encoder, limit, move |log| {
        let device = log.device(|| pc.make())?;
        pc.pass(Duration::from_secs(1));
        if kill == Kill::Early {
            pc.kill(&device, HUNG);
        }
        log.encoder_opens()?;
        match kill {
            Kill::Nothing | Kill::Early => {}
            Kill::Working => {
                pc.kill(&device, HUNG);
                return Err("it stopped".into());
            }
            Kill::Closing | Kill::AfterClosing(_) | Kill::ClosingLate(_) => pc.end(kill, device),
            Kill::Hanging | Kill::HangingLate(_) => {
                match kill {
                    Kill::HangingLate(s) => pc.kill_after(Duration::from_secs(s), device),
                    _ => pc.kill(&device, HUNG),
                }
                pc.hang_while(|_| true);
            }
        }
        Ok("well".to_string())
    })
}

#[test]
fn without_a_loss_the_report_has_only_the_checks() {
    let (text, pc) = report(|report, pc| {
        report.line("the head");
        let given = report.check("one", None, PATIENCE, {
            let pc = pc.clone();
            move |log| {
                pc.pass(Duration::from_millis(1500));
                log.line("more".into());
                Ok(5)
            }
        });
        assert_eq!(given, Some(5));
        let hard = encoder("a", H265, false);
        // More than one device, but one at a time.
        let made = pc.clone();
        report.check("two", Some(&hard), PATIENCE, move |log| {
            for _ in 0..4 {
                let device = log.device(|| made.make())?;
                log.encoder_opens()?;
                assert_eq!(Arc::strong_count(&device), 2);
                drop(device);
                log.let_go();
                assert!(!log.has_lost());
            }
            Ok("well")
        });
        let failed = report.check("three", Some(&hard), PATIENCE, |_| {
            Err::<u8, _>("bad".into())
        });
        assert_eq!(failed, None);
        let made = report.check("four", None, PATIENCE, |log| {
            log.device(|| Err("no device".into())).map(|_| "well")
        });
        assert_eq!(made, None);
        let result = report.run("five", None, PATIENCE, |_| Ok("well"));
        assert_eq!(result, Some(Ok("well")));
        report.close("PASS: all");
    });
    assert_eq!(
        text,
        "   0.0s the head\n   \
            0.0s starting one\n   \
            1.5s   more\n   \
            1.5s PASS one: 5\n   \
            1.5s starting two\n   \
            1.5s PASS two: well\n   \
            1.5s starting three\n   \
            1.5s FAIL three: bad\n   \
            1.5s starting four\n   \
            1.5s FAIL four: no device\n   \
            1.5s starting five\n   \
            1.5s PASS: all\n"
    );
    assert!(pc.slept().is_empty());
}

#[test]
fn the_report_of_a_pc_with_a_bad_encoder() {
    let (text, pc) = report(|report, pc| {
        let (h265, h264) = (encoder("a", H265, false), encoder("a", H264, false));
        try_one(report, pc, "capture", None, Kill::Nothing);
        for fps in [120, 60, 30] {
            let name = format!("H265 at {fps}");
            try_one(report, pc, &name, Some(&h265), Kill::Working);
        }
        try_one(report, pc, "H264 at 120", Some(&h264), Kill::Closing);
        try_one(report, pc, "H264 at 60", Some(&h264), Kill::Nothing);
        report.close("PASS: some");
    });
    let expected = format!(
        "   0.0s starting capture\n   \
            1.0s PASS capture: well\n   \
            1.0s starting H265 at 120\n   \
            2.0s FAIL H265 at 120: it stopped; {HUNG_TEXT}\n   \
            2.0s starting H265 at 60\n   \
            3.0s FAIL H265 at 60: it stopped; {HUNG_TEXT}\n   \
            3.0s SKIP H265 at 30: this encoder ended the graphics driver twice\n   \
            3.0s waiting 3 s before the next check: the graphics driver stopped working or did \
         not respond 2 times within a minute, and what was closed last can still make it do so\n   \
            6.0s starting H264 at 120\n   \
            7.0s FAIL H264 at 120: {HUNG_TEXT}; it would have passed: well\n   \
            7.0s waiting 60 s before the next check: the graphics driver stopped working or did \
         not respond 3 times within a minute, and if that goes on, Windows stops the whole PC\n  \
           67.0s starting H264 at 60\n  \
           68.0s PASS H264 at 60: well\n  \
           68.0s PASS: some\n  \
           68.0s 3 graphics devices were lost in all. Wait a minute before you start tailremote.\n"
    );
    assert_eq!(text, expected);
    assert_eq!(pc.slept(), [3, 60]);
}

#[test]
fn only_the_encoder_that_ended_the_driver_twice_is_left_out() {
    let (hard, soft) = (encoder("a", H264, false), encoder("a", H264, true));
    let other_card = encoder("b", H264, false);
    let (text, _) = report(|report, pc| {
        // It was not open yet.
        for name in ["1", "2", "3"] {
            try_one(report, pc, name, Some(&hard), Kill::Early);
        }
        try_one(report, pc, "4", Some(&hard), Kill::Working);
        // Hours do not help: it is the same encoder.
        pc.pass(Duration::from_secs(7200));
        try_one(report, pc, "5", Some(&hard), Kill::Closing);
        assert_eq!(report.run("6", Some(&hard), PATIENCE, |_| Ok("well")), None);
        for (name, encoder) in [("7", Some(&soft)), ("8", Some(&other_card)), ("9", None)] {
            assert!(try_one(report, pc, name, encoder, Kill::Nothing).is_some());
        }
        try_one(report, pc, "10", Some(&hard), Kill::Nothing);
        report.close("end");
    });
    let skipped: Vec<_> = text.lines().filter(|l| l.contains("SKIP")).collect();
    assert_eq!(skipped.len(), 2, "{text}");
    assert!(skipped[0].contains("SKIP 6: ") && skipped[1].contains("SKIP 10: "));
    assert!(!text.contains("starting 6") && !text.contains("starting 10"));
    assert!(text.contains("FAIL 1: the encoder was not opened; the graphics device was lost: "));
    assert!(
        text.contains(" 5 graphics devices were lost in all."),
        "{text}"
    );
}

#[test]
fn a_check_that_is_left_out_is_not_waited_for() {
    let hard = encoder("a", H264, false);
    let (_, pc) = report(|report, pc| {
        for name in ["1", "2"] {
            try_one(report, pc, name, Some(&hard), Kill::Working);
        }
        try_one(report, pc, "3", None, Kill::Working);
        try_one(report, pc, "4", Some(&hard), Kill::Working);
        report.close("end");
    });
    assert!(pc.slept().is_empty());
    assert_eq!(lock(&pc.0).made, 3);
}

#[test]
fn a_check_makes_no_second_device_after_a_loss() {
    // It may look at the first one itself or not.
    for looks in [true, false] {
        let (text, pc) = report(|report, pc| {
            let pc = pc.clone();
            report.check("capture", None, PATIENCE, move |log| {
                let first = log.device(|| pc.make())?;
                pc.kill(&first, 0x887A_0020);
                if looks {
                    log.let_go();
                    assert!(log.has_lost());
                }
                assert!(log.device(|| pc.make()).is_err());
                Ok("well")
            });
            report.close("end");
        });
        assert_eq!(lock(&pc.0).made, 1);
        let why = "FAIL capture: the graphics device was lost: 0x887A0020 \
                   DXGI_ERROR_DRIVER_INTERNAL_ERROR";
        assert!(text.contains(why), "{text}");
        let all = " 1 graphics device was lost in all.";
        assert!(text.contains(all), "{text}");
    }
}

#[test]
fn a_check_makes_no_second_device_when_that_could_be_the_fourth() {
    for lost_before in [1, 2] {
        let (_, pc) = report(|report, pc| {
            for name in ["1", "2"].iter().take(lost_before) {
                try_one(report, pc, name, None, Kill::Working);
            }
            let pc = pc.clone();
            report.check("capture", None, PATIENCE, move |log| {
                pc.leave_behind(&log.device(|| pc.make())?);
                log.device(|| pc.make()).map(|_| "well")
            });
        });
        assert_eq!(lock(&pc.0).made, 3, "{lost_before}");
    }
}

#[test]
fn a_check_that_was_left_behind_gets_no_device_and_no_encoder() {
    // Its time is up before it makes one, or while it does.
    for making in [false, true] {
        let (answer, answered) = mpsc::channel();
        let (go_on, may_go_on) = mpsc::channel::<()>();
        let (_, pc) = report(|report, pc| {
            let made = pc.clone();
            report.check("capture", None, HANG_LIMIT, move |log| {
                let wait = || may_go_on.recv().unwrap_or_default();
                if !making {
                    wait();
                }
                let device = log.device(|| {
                    if making {
                        wait();
                    }
                    made.make()
                });
                let _ = answer.send(device.is_ok());
                Ok("well")
            });
            drop(go_on);
            assert_eq!(answered.recv_timeout(PATIENCE), Ok(false));
        });
        assert_eq!(lock(&pc.0).made, usize::from(making));
    }
    // Its time is up before it opens the encoder.
    let (answer, answered) = mpsc::channel();
    let (go_on, may_go_on) = mpsc::channel::<()>();
    report(|report, pc| {
        let made = pc.clone();
        report.check("H264", None, HANG_LIMIT, move |log| {
            let _device = log.device(|| made.make())?;
            may_go_on.recv().unwrap_or_default();
            let _ = answer.send(log.encoder_opens().is_ok());
            Ok("well")
        });
        drop(go_on);
        assert_eq!(answered.recv_timeout(PATIENCE), Ok(false));
    });
}

/// The driver may not return from that.
#[test]
fn the_report_never_drops_a_device_that_was_left_behind() {
    let (sender, devices) = mpsc::channel();
    let (text, pc) = report(|report, pc| {
        let its = pc.clone();
        report.check("capture", None, PATIENCE, move |log| {
            for seconds in [1, 2] {
                let device = log.device(|| its.make())?;
                its.leave_behind(&device);
                let _ = sender.send(Arc::downgrade(&device));
                its.kill_after(Duration::from_secs(seconds), device);
            }
            Ok("well")
        });
        pc.pass(Duration::from_secs(1));
        report.close("end");
    });
    // One was lost before the end and one is lost now, so the PC has let go of both.
    assert!(
        text.contains(" 1 graphics device was lost in all."),
        "{text}"
    );
    pc.pass(Duration::from_secs(1));
    let devices: Vec<_> = devices.iter().collect();
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().all(|d| d.upgrade().is_some()));
}

#[test]
fn a_device_that_is_lost_after_its_check_counts_as_well() {
    let hard = encoder("a", H264, false);
    let (text, pc) = report(|report, pc| {
        try_one(report, pc, "hangs", Some(&hard), Kill::Hanging);
        try_one(
            report,
            pc,
            "hangs longer",
            Some(&hard),
            Kill::HangingLate(1),
        );
        // The next one ends after the device was lost, and nothing of that is its fault.
        assert!(try_one(report, pc, "good", None, Kill::Nothing).is_some());
        try_one(report, pc, "same encoder", Some(&hard), Kill::Nothing);
        assert!(try_one(report, pc, "closes badly", None, Kill::ClosingLate(3)).is_some());
        pc.pass(Duration::from_secs(3));
        report.close("end");
    });
    let limit = "not finished after 3 s, so Windows or the driver does not respond";
    let has = |line: &str| assert!(text.contains(line), "no '{line}' in\n{text}");
    has(&format!("FAIL hangs: {limit}; {HUNG_TEXT}\n"));
    has(&format!("FAIL hangs longer: {limit}\n"));
    has(&format!("s   after hangs longer: {HUNG_TEXT}\n"));
    has("SKIP same encoder: ");
    has("PASS closes badly: well\n");
    has(&format!("s   after closes badly: {HUNG_TEXT}\n"));
    has(" 3 graphics devices were lost in all.");
    assert!(
        text.find("after closes badly") < text.find("s end\n"),
        "{text}"
    );
    assert_eq!(lock(&pc.0).lost.len(), 3);
}

/// The graphics card may still work on what it got last.
#[test]
fn a_device_that_is_lost_after_all_was_closed_well_counts_as_well() {
    let (hard, other) = (encoder("a", H264, false), encoder("a", H265, false));
    let (text, pc) = report(|report, pc| {
        for name in ["1", "2"] {
            let kill = Kill::AfterClosing(2);
            assert!(try_one(report, pc, name, Some(&hard), kill).is_some());
            // It may be noticed before the next check or after it.
            let time = if name == "1" { 3 } else { 1 };
            pc.pass(Duration::from_secs(time));
            assert!(try_one(report, pc, "good", None, Kill::Nothing).is_some());
        }
        assert!(try_one(report, pc, "3", Some(&hard), Kill::Nothing).is_none());
        // Its own encoder ends the driver, and that takes what the check before has closed.
        let before = pc.clone();
        report.check("4", Some(&other), PATIENCE, move |log| {
            let device = log.device(|| before.make())?;
            log.encoder_opens()?;
            before.kill_after(Duration::from_secs(1), device);
            Ok("well")
        });
        try_one(report, pc, "5", None, Kill::Working);
        report.close("end");
    });
    for name in ["1", "2", "4"] {
        let line = format!("  after {name}: {HUNG_TEXT}\n");
        assert_eq!(text.matches(&line).count(), 1, "{name} in\n{text}");
    }
    assert!(text.contains("SKIP 3: "), "{text}");
    let all = " 4 graphics devices were lost in all.";
    assert!(text.contains(all), "{text}");
    assert_eq!(lock(&pc.0).lost.len(), 4);
}

#[test]
fn an_encoder_is_not_left_out_because_the_next_one_ends_the_driver() {
    let (good, bad) = (encoder("a", H264, false), encoder("a", H265, false));
    for kill in [Kill::Closing, Kill::ClosingLate(1), Kill::AfterClosing(1)] {
        let (text, pc) = report(|report, pc| {
            for _ in 0..3 {
                // They are lost together.
                let device = Device::default();
                for (encoder, kill) in [(&good, Kill::Nothing), (&bad, kill)] {
                    let (its, device) = (pc.clone(), device.clone());
                    report.check("one", Some(encoder), PATIENCE, move |log| {
                        let device = log.device(|| Ok(device))?;
                        log.encoder_opens()?;
                        its.pass(Duration::from_secs(1));
                        its.end(kill, device);
                        Ok("well")
                    });
                }
                pc.pass(Duration::from_secs(60));
            }
            assert!(try_one(report, pc, "good", Some(&good), Kill::Nothing).is_some());
            assert!(try_one(report, pc, "bad", Some(&bad), Kill::Nothing).is_none());
            report.close("end");
        });
        assert!(text.contains("SKIP bad: "), "{kill:?}: {text}");
        assert_eq!(lock(&pc.0).lost.len(), 2, "{kill:?}: {text}");
    }
}

/// The other loss came while this device was still well.
#[test]
fn a_loss_of_another_check_before_takes_no_blame_away() {
    let hard = encoder("a", H264, false);
    let (text, _) = report(|report, pc| {
        for _ in 0..2 {
            try_one(report, pc, "one", Some(&hard), Kill::AfterClosing(4));
            try_one(report, pc, "two", None, Kill::Working);
            pc.pass(Duration::from_secs(60));
        }
        assert!(try_one(report, pc, "three", Some(&hard), Kill::Nothing).is_none());
        report.close("end");
    });
    assert!(text.contains("SKIP three: "), "{text}");
}

#[test]
fn a_closed_device_is_let_go_when_nothing_can_happen_to_it_any_more() {
    let (sender, devices) = mpsc::channel();
    report(|report, pc| {
        let its = pc.clone();
        report.check("one", None, PATIENCE, move |log| {
            let _ = sender.send(Arc::downgrade(&log.device(|| its.make())?));
            Ok("well")
        });
        let device = devices.recv().unwrap();
        pc.pass(LATE_TIME - Duration::from_millis(1));
        report.look_for_late_losses();
        assert_eq!(report.watched.len(), 1);
        pc.pass(Duration::from_millis(1));
        report.look_for_late_losses();
        assert!(report.watched.is_empty());
        // On another thread, in case that the driver does not return.
        let begin = Instant::now();
        while device.strong_count() > 0 {
            assert!(begin.elapsed() < PATIENCE);
            std::thread::sleep(Duration::from_millis(1));
        }
    });
}

#[test]
fn a_late_loss_is_not_the_fault_of_an_encoder_that_was_never_opened() {
    let hard = encoder("a", H264, false);
    let (text, _) = report(|report, pc| {
        for name in ["1", "2"] {
            let its = pc.clone();
            report.check(name, Some(&hard), PATIENCE, move |log| {
                let device = log.device(|| its.make())?;
                its.leave_behind(&device);
                its.kill_after(Duration::from_secs(1), device);
                Ok("well")
            });
            pc.pass(Duration::from_secs(1));
        }
        assert!(try_one(report, pc, "3", Some(&hard), Kill::Nothing).is_some());
        report.close("end");
    });
    let all = " 2 graphics devices were lost in all.";
    assert!(text.contains(all), "{text}");
}

#[test]
fn what_does_not_respond_counts_before_it_loses_its_device() {
    // Two are lost, and the third may be at any moment.
    for third in [Kill::HangingLate(2), Kill::ClosingLate(2)] {
        let (text, pc) = report(|report, pc| {
            for name in ["1", "2"] {
                try_one(report, pc, name, None, Kill::Working);
            }
            try_one(report, pc, "3", None, third);
            try_one(report, pc, "4", None, Kill::Working);
            report.close("end");
        });
        assert_eq!(pc.slept(), [60], "{third:?}\n{text}");
        assert_eq!(pc.most_lost_in_a_minute(), 3, "{third:?}");
        assert!(
            text.contains(" 4 graphics devices were lost in all."),
            "{text}"
        );
    }
    // What has lost its device already counts once.
    let (_, pc) = report(|report, pc| {
        try_one(report, pc, "1", None, Kill::Hanging);
        try_one(report, pc, "2", None, Kill::Working);
        try_one(report, pc, "3", None, Kill::Nothing);
    });
    assert!(pc.slept().is_empty());
}

#[test]
fn a_driver_that_does_not_answer_does_not_stop_the_report() {
    let started = Instant::now();
    let (text, _) = report(|report, pc| {
        try_one(report, pc, "hangs", None, Kill::HangingLate(1000));
        {
            let state = &mut *lock(&pc.0);
            let device = state.dying.iter().map(|(_, device)| device.clone());
            state.silent.extend(device);
        }
        for name in ["1", "2", "3", "4", "5", "6"] {
            report.check(name, None, PATIENCE, |_| Ok("well"));
        }
        // It still answers for others.
        try_one(report, pc, "late", None, Kill::AfterClosing(1));
        pc.pass(Duration::from_secs(1));
        // It hangs when the check looks at its device.
        let its = pc.clone();
        report.check("7", None, Duration::from_millis(100), move |log| {
            let device = log.device(|| its.make())?;
            lock(&its.0).silent.push(device);
            Ok("well")
        });
        report.close("end");
    });
    assert!(text.contains("s   after late: "), "{text}");
    assert!(text.contains("PASS 6: well"), "{text}");
    assert!(text.contains("FAIL 7: not finished"), "{text}");
    // It is waited for once for each device.
    assert!(started.elapsed() < PATIENCE, "{:?}", started.elapsed());
}

#[test]
fn a_closed_device_is_waited_for_once_although_the_driver_does_not_answer() {
    let (text, pc) = report(|report, pc| {
        for name in ["1", "2"] {
            try_one(report, pc, name, None, Kill::Working);
        }
        let (sender, devices) = mpsc::channel();
        let its = pc.clone();
        report.check("3", None, PATIENCE, move |log| {
            let _ = sender.send(log.device(|| its.make())?);
            Ok("well")
        });
        lock(&pc.0).silent.push(devices.recv().unwrap());
        // It could be the third, but not any more after its time.
        for name in ["4", "5"] {
            try_one(report, pc, name, None, Kill::Nothing);
        }
        report.close("end");
    });
    // Before the fifth because of the fourth.
    assert_eq!(pc.slept(), [5, 5], "{text}");
    for name in ["3", "4", "5"] {
        assert!(text.contains(&format!("PASS {name}: well")), "{text}");
    }
}

/// Checks in any order, of any encoder, on two cards, with everything that can happen.
#[test]
fn never_more_than_three_devices_are_lost_in_a_minute() {
    let mut random = 0x2545_F491_4F6C_DD1D_u64;
    let mut below = |n: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % n
    };
    let (mut worst, mut skipped, mut waited) = (0, 0, 0);
    // Every check is a thread, and in Wine these are slow to start and end. Linux does it all.
    let rounds = if cfg!(windows) { 33 } else { 150 };
    for round in (0..).take(rounds) {
        // From a driver that never fails to one that always does.
        let bad = round % 11;
        let (text, pc) = report(|report, pc| {
            // Whether a check has come far enough to hang does not matter here.
            lock(&pc.0).hang_limit = Duration::from_millis(5);
            for i in 0..30 {
                let kind = below(6);
                let card = if kind % 2 == 0 { "a" } else { "b" };
                let encoder = match kind / 2 {
                    0 => None,
                    1 => Some(encoder(card, H265, false)),
                    _ => Some(encoder(card, H264, below(4) == 0)),
                };
                let late = below(40);
                let kill = match below(7) {
                    _ if below(10) >= bad => Kill::Nothing,
                    0 => Kill::Early,
                    1 => Kill::Working,
                    2 => Kill::Closing,
                    3 => Kill::Hanging,
                    4 => Kill::HangingLate(late),
                    5 => Kill::AfterClosing(late % 5),
                    _ => Kill::ClosingLate(late),
                };
                try_one(report, pc, &format!("{i}"), encoder.as_ref(), kill);
                pc.pass(Duration::from_secs(below(12)));
            }
            report.close("end");
        });
        for i in 0..30 {
            let results = ["PASS", "FAIL", "SKIP"].map(|r| text.contains(&format!("s {r} {i}: ")));
            assert_eq!(results.iter().filter(|r| **r).count(), 1, "{i} in\n{text}");
        }
        let most = pc.most_lost_in_a_minute();
        assert!(most <= 3, "{most} in\n{text}");
        worst = worst.max(most);
        skipped += text.matches("SKIP").count();
        waited += pc.slept().len();
        // Never longer than a minute at a time.
        assert!(pc.slept().iter().all(|s| *s <= 60));
        let lost = lock(&pc.0).lost.len();
        let closing = format!(" {lost} graphics device");
        assert!(lost == 0 || text.lines().last().unwrap().contains(&closing));
        assert_eq!(text.contains("lost in all"), lost > 0);
    }
    let some = rounds * 2 / 3;
    assert!(
        worst == 3 && skipped > some && waited > some,
        "{worst}, {skipped}, {waited}"
    );
}

#[test]
fn the_reason_is_told_in_words_where_it_is_known() {
    for (code, name) in [
        (0x887A_0001, "DXGI_ERROR_INVALID_CALL, "),
        (0x887A_0005, "DXGI_ERROR_DEVICE_REMOVED, "),
        (0x887A_0006, "DXGI_ERROR_DEVICE_HUNG, "),
        (0x887A_0007, "DXGI_ERROR_DEVICE_RESET, "),
        (0x887A_0020, "DXGI_ERROR_DRIVER_INTERNAL_ERROR, "),
    ] {
        let text = lost_because(code);
        assert!(
            text.contains(&format!("lost: 0x{code:08X} {name}")),
            "{text}"
        );
    }
    assert_eq!(
        lost_because(0x8000_4005),
        "the graphics device was lost: 0x80004005"
    );
}
