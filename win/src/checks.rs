// How the self-test runs its checks: one after the other, each with a time limit, and never so
// that the graphics driver stops working more often than Windows puts up with. No Windows calls,
// so it tests on Linux with a made-up PC.
//
// Threads: the caller's thread only writes the report. Every check runs on a thread of its own
// and is left behind when it passes its limit. Whether a device is lost after its check is asked
// on a helper thread, because the driver may not answer at all.

use crate::policy::{EncoderKind, Known, LATE_TIME, MOST_LOST, without_paths};
use std::cmp::Reverse;
use std::fmt::Display as Text;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long to wait for the driver's answer about a device that was left behind.
const ANSWER_LIMIT: Duration = Duration::from_secs(5);
/// An encoder that has ended the driver so often is not tried again.
const MOST_BY_ONE: usize = 2;

/// What the checks need of the PC.
pub trait System: Clone + Send + 'static {
    /// A graphics device.
    type Device: Clone + Send + 'static;

    fn now(&self) -> Instant;
    fn sleep(&self, time: Duration);
    /// The reason if the driver has given this device up.
    fn lost(&self, device: &Self::Device) -> Option<u32>;
    /// Call when everything that uses the device is closed.
    fn release(&self, device: &Self::Device);
    /// How many times so far closing something on this thread took so long that it was left behind.
    fn left_behind(&self) -> usize;
}

/// An encoder of one graphics card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardEncoder {
    pub card: String,
    pub kind: EncoderKind,
}

/// What to do before a check.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Start,
    /// Leave it out.
    Skip,
    Wait(Duration, String),
}

/// The graphics devices that the self-test has lost, and what follows from that:
///
/// - `Known` counts them. After the third one within a minute no check starts for a minute, so
///   that Windows does not stop the PC.
/// - A check makes no device after it has lost one, and it has failed.
/// - What was left behind can still lose its device: a check that did not end, or something that
///   did not close. It counts like a loss at once, and once more if the device is lost later.
/// - What has closed well can still lose its device within `LATE_TIME`, and that counts too. One
///   crash of the driver may take the device of the next check as well. Both count then, because
///   nobody looks often enough to tell that from two crashes, but only the next one's encoder gets
///   the blame. Where the third loss could come from there, the next check waits until it cannot.
/// - An encoder that has ended the driver twice is left out from then on, on every display of that
///   card. What is lost before the encoder is opened is not its fault.
#[derive(Default)]
struct Losses {
    known: Known,
    /// The encoder of each loss that one had a part in.
    by: Vec<CardEncoder>,
    total: usize,
}

impl Losses {
    /// `closed`: until when to look at each device that has closed well.
    fn next(&self, encoder: Option<&CardEncoder>, closed: &[Instant], now: Instant) -> Next {
        let times = self.by.iter().filter(|by| Some(*by) == encoder).count();
        if times >= MOST_BY_ONE {
            return Next::Skip;
        }
        let wait = |time: Duration, times, why| {
            let text = format!(
                "waiting {} s before the next check: the graphics driver stopped working or did \
                 not respond {times} times within a minute, and {why}",
                time.as_secs_f64().ceil()
            );
            Next::Wait(time, text)
        };
        if let Some((times, left)) = self.known.too_many_lost(now) {
            let why = "if that goes on, Windows stops the whole PC";
            return wait(left, times, why);
        }
        let times = self.known.lost_lately(now);
        // One stays in the list after its time for as long as the driver does not answer.
        match closed.iter().filter(|until| **until > now).max() {
            Some(until) if times > 0 && times + closed.len() >= MOST_LOST => {
                let why = "what was closed last can still make it do so";
                wait(*until - now, times, why)
            }
            _ => Next::Start,
        }
    }

    fn lost(&mut self, by: Option<CardEncoder>, now: Instant) {
        self.known.device_lost(now);
        self.by.extend(by);
        self.total += 1;
    }

    /// Something still has a device and does not respond.
    fn may_be_lost(&mut self, now: Instant) {
        self.known.device_lost(now);
    }

    /// The last line of the report. The program counts from zero when it starts, but Windows
    /// does not.
    fn closing(&self) -> Option<String> {
        let devices = match self.total {
            0 => return None,
            1 => "1 graphics device was".into(),
            n => format!("{n} graphics devices were"),
        };
        Some(format!(
            "{devices} lost in all. Wait a minute before you start tailremote."
        ))
    }
}

/// What `GetDeviceRemovedReason` says, with the words of Microsoft's list of these codes.
fn lost_because(reason: u32) -> String {
    let words = match reason {
        0x887A_0001 => " DXGI_ERROR_INVALID_CALL, a call had invalid data",
        0x887A_0005 => {
            " DXGI_ERROR_DEVICE_REMOVED, the card was removed or turned off or its driver was updated"
        }
        0x887A_0006 => {
            " DXGI_ERROR_DEVICE_HUNG, the driver stopped responding because of this program's commands"
        }
        0x887A_0007 => " DXGI_ERROR_DEVICE_RESET, the card failed because of a bad command",
        0x887A_0020 => {
            " DXGI_ERROR_DRIVER_INTERNAL_ERROR, the driver had an error and reset the card"
        }
        _ => "",
    };
    format!("the graphics device was lost: 0x{reason:08X}{words}")
}

/// A check that lost its device has failed, even if that happened when it was closing.
fn judged<T: Text>(result: Result<T, String>, lost: Option<u32>) -> Result<T, String> {
    let Some(reason) = lost.map(lost_because) else {
        return result;
    };
    Err(match result {
        Ok(text) => format!("{reason}; it would have passed: {text}"),
        Err(e) => format!("{e}; {reason}"),
    })
}

/// The graphics devices of one check.
struct Devices<D> {
    current: Option<Held<D>>,
    /// They are not lost yet, but can still be, see `Losses`.
    left: Vec<Held<D>>,
    /// Why one was lost.
    lost: Option<u32>,
    /// The check is over, although its thread may go on.
    over: bool,
}

struct Held<D> {
    device: D,
    /// `System::left_behind` from before there was the device.
    left_behind: usize,
    /// An encoder was opened with it.
    encoder: bool,
    /// Nothing uses it any more.
    closed: Option<Closed>,
}

struct Closed {
    /// How long to look whether it is lost.
    until: Instant,
    /// `Losses::total` when it was well.
    losses: usize,
}

/// A running check's way to the report and to a graphics device.
pub struct Log<T, S: System> {
    news: mpsc::Sender<News<T>>,
    system: S,
    encoder: Option<CardEncoder>,
    devices: Arc<Mutex<Devices<S::Device>>>,
    losses: Arc<Mutex<Losses>>,
}

enum News<T> {
    Line(String),
    Done(Result<T, String>),
}

impl<T, S: System> Log<T, S> {
    /// An extra line in the report.
    pub fn line(&self, text: String) {
        // After a timeout nobody listens any more.
        let _ = self.news.send(News::Line(text));
    }

    /// The only way for a check to make a graphics device, and it has one at a time: close
    /// everything that uses the one before.
    pub fn device(
        &self,
        make: impl FnOnce() -> Result<S::Device, String>,
    ) -> Result<S::Device, String> {
        self.let_go();
        self.may_make_a_device()?;
        let left_behind = self.system.left_behind();
        let device = make()?;
        let mut devices = lock(&self.devices);
        if devices.over {
            return Err("the check is over".into());
        }
        devices.current = Some(Held {
            device: device.clone(),
            left_behind,
            encoder: false,
            closed: None,
        });
        Ok(device)
    }

    fn may_make_a_device(&self) -> Result<(), String> {
        let devices = lock(&self.devices);
        let too_many = lock(&self.losses).known.too_many_lost(self.system.now());
        if devices.over || devices.lost.is_some() || too_many.is_some() {
            return Err("no other graphics device is made in this check".into());
        }
        Ok(())
    }

    /// Call right before the check's encoder is opened. What is lost from then on can be its fault.
    /// An error when the device is lost already or the check was left behind.
    pub fn encoder_opens(&self) -> Result<(), String> {
        let lost = self
            .held()
            .and_then(|(device, _)| self.system.lost(&device));
        match &mut lock(&self.devices).current {
            Some(held) if lost.is_none() => held.encoder = true,
            _ => return Err("the encoder was not opened".into()),
        }
        Ok(())
    }

    fn held(&self) -> Option<(S::Device, usize)> {
        let devices = lock(&self.devices);
        let held = devices.current.as_ref()?;
        Some((held.device.clone(), held.left_behind))
    }

    /// Whether this check has lost its device. Call `let_go` first.
    pub fn has_lost(&self) -> bool {
        lock(&self.devices).lost.is_some()
    }

    /// Call when everything that uses the device is closed. Closing can end the driver as well, so
    /// this is where the device is looked at.
    pub fn let_go(&self) {
        let Some((device, left_before)) = self.held() else {
            return;
        };
        // Nothing is locked here, nor when the device is dropped: the driver may not return, and
        // then the report must go on.
        let left_behind = self.system.left_behind() > left_before;
        if !left_behind {
            self.system.release(&device);
        }
        let reason = self.system.lost(&device);
        let now = self.system.now();
        let mut devices = lock(&self.devices);
        // If there is none, the check was left behind meanwhile, and the report has the device.
        let Some(mut held) = devices.current.take() else {
            return;
        };
        let mut losses = lock(&self.losses);
        if let Some(reason) = reason {
            devices.lost.get_or_insert(reason);
            losses.lost(self.encoder.clone().filter(|_| held.encoder), now);
            drop(losses);
            drop(devices);
            drop(held);
            return;
        }
        if left_behind {
            losses.may_be_lost(now);
        } else {
            held.closed = Some(Closed {
                until: now + LATE_TIME,
                losses: losses.total,
            });
        }
        devices.left.push(held);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing that can panic runs while one is held.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A device that can still be lost although its check is over.
struct Watched<D> {
    /// The check.
    name: String,
    encoder: Option<CardEncoder>,
    /// Never dropped on the report's thread, because the driver may not return from that, and not
    /// at all if something left behind still uses it.
    device: ManuallyDrop<D>,
    closed: Option<Closed>,
    /// The driver was asked and has not answered yet.
    asked: Option<mpsc::Receiver<Option<u32>>>,
}

/// Crashes on any thread that are not in the report yet.
static CRASHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Collects crashes for the report. Replaces the usual message, which has a path of the PC that
/// this program was built on. `show`: for the case that the thread that writes the report is the
/// one that crashed.
pub fn note_crashes(show: fn(String)) {
    std::panic::set_hook(Box::new(move |info| {
        let place = info.location().map_or(String::new(), |l| {
            let file = l.file().rsplit(['/', '\\']).next().unwrap_or_default();
            format!(" at {file}:{}", l.line())
        });
        let text = without_paths(info.payload_as_str().unwrap_or("no reason given"));
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        let crash = format!("thread \"{thread}\" crashed{place}: {text}");
        show(crash.clone());
        CRASHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(crash);
    }));
}

pub struct Report<'a, S: System> {
    out: &'a mut dyn Write,
    system: S,
    started: Instant,
    losses: Arc<Mutex<Losses>>,
    watched: Vec<Watched<S::Device>>,
    /// Asks the driver about them. None when it has none yet or has not answered.
    asker: Option<mpsc::Sender<Question<S::Device>>>,
}

struct Question<D> {
    device: D,
    answer: mpsc::Sender<Option<u32>>,
}

impl<'a, S: System> Report<'a, S> {
    pub fn new(out: &'a mut dyn Write, system: S) -> Self {
        Self {
            out,
            started: system.now(),
            system,
            losses: Arc::default(),
            watched: Vec::new(),
            asker: None,
        }
    }

    /// Flushed every time, so the last line is there even when the PC stops working.
    pub fn line(&mut self, text: &str) {
        let time = (self.system.now() - self.started).as_secs_f64();
        // The caller knows when its file cannot be written; the checks go on regardless.
        let _ = writeln!(self.out, "{time:6.1}s {text}");
        let _ = self.out.flush();
    }

    /// The self-test's result, and what to know about lost devices. It does not wait whether the
    /// last one is lost.
    pub fn close(&mut self, result: &str) {
        self.look_for_late_losses();
        self.line(result);
        let closing = lock(&self.losses).closing();
        if let Some(text) = closing {
            self.line(&text);
        }
    }

    /// Runs one check and says PASS or FAIL, or SKIP when it is left out. None when it did not
    /// pass. `encoder` is the one that it opens.
    pub fn check<T: Text + Send + 'static>(
        &mut self,
        name: &str,
        encoder: Option<&CardEncoder>,
        limit: Duration,
        body: impl FnOnce(&Log<T, S>) -> Result<T, String> + Send + 'static,
    ) -> Option<T> {
        let result = self.run(name, encoder, limit, body)?;
        match &result {
            Ok(text) => self.line(&format!("PASS {name}: {text}")),
            Err(text) => self.line(&format!("FAIL {name}: {text}")),
        }
        result.ok()
    }

    /// Runs `body` on its own thread and leaves it behind after `limit`. None when the check is
    /// left out.
    pub fn run<T: Text + Send + 'static>(
        &mut self,
        name: &str,
        encoder: Option<&CardEncoder>,
        limit: Duration,
        body: impl FnOnce(&Log<T, S>) -> Result<T, String> + Send + 'static,
    ) -> Option<Result<T, String>> {
        if !self.may_start(name, encoder) {
            return None;
        }
        self.line(&format!("starting {name}"));
        let (sender, news) = mpsc::channel();
        let devices = Arc::new(Mutex::new(Devices {
            current: None,
            left: Vec::new(),
            lost: None,
            over: false,
        }));
        let log = Log {
            news: sender,
            system: self.system.clone(),
            encoder: encoder.cloned(),
            devices: devices.clone(),
            losses: self.losses.clone(),
        };
        let started = std::thread::Builder::new()
            .name("check".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| body(&log)))
                    .unwrap_or_else(|_| Err("the check crashed, see above".into()));
                log.let_go();
                let _ = log.news.send(News::Done(result));
            });
        let mut ended = true;
        let result = match started {
            Err(e) => Err(format!("cannot start a thread: {e}")),
            Ok(_) => {
                let deadline = Instant::now() + limit;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match news.recv_timeout(left) {
                        Ok(News::Line(text)) => self.line(&format!("  {text}")),
                        // The thread is not joined: its end runs clean-up code of the driver,
                        // which could block.
                        Ok(News::Done(result)) => break result,
                        Err(RecvTimeoutError::Disconnected) => {
                            break Err("the check ended without a result".into());
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            ended = false;
                            break Err(format!(
                                "not finished after {} s, so Windows or the driver does not respond",
                                limit.as_secs()
                            ));
                        }
                    }
                }
            }
        };
        let crashes = std::mem::take(&mut *CRASHES.lock().unwrap_or_else(PoisonError::into_inner));
        for crash in crashes {
            self.line(&format!("  {crash}"));
        }
        let lost = self.take_over(name, encoder, &devices, ended);
        Some(judged(result, lost))
    }

    /// Waits until one more device may be lost. False: the check is left out.
    fn may_start(&mut self, name: &str, encoder: Option<&CardEncoder>) -> bool {
        loop {
            self.look_for_late_losses();
            let closed = self.watched.iter().filter_map(|w| w.closed.as_ref());
            let closed: Vec<_> = closed.map(|closed| closed.until).collect();
            let next = lock(&self.losses).next(encoder, &closed, self.system.now());
            match next {
                Next::Start => return true,
                Next::Skip => {
                    self.line(&format!(
                        "SKIP {name}: this encoder ended the graphics driver twice"
                    ));
                    return false;
                }
                Next::Wait(time, why) => {
                    self.line(&why);
                    self.system.sleep(time);
                }
            }
        }
    }

    /// Call when a check has ended or its time is up. Says why its device was lost, if it was.
    fn take_over(
        &mut self,
        name: &str,
        encoder: Option<&CardEncoder>,
        devices: &Mutex<Devices<S::Device>>,
        ended: bool,
    ) -> Option<u32> {
        let (mut lost, left) = {
            let mut devices = lock(devices);
            devices.over = true;
            let mut left = std::mem::take(&mut devices.left);
            left.extend(devices.current.take());
            (devices.lost, left)
        };
        self.watched.extend(left.into_iter().map(|held| Watched {
            name: name.into(),
            encoder: encoder.filter(|_| held.encoder).cloned(),
            device: ManuallyDrop::new(held.device),
            closed: held.closed,
            asked: None,
        }));
        for (of, reason) in self.newly_lost() {
            if of == name {
                lost.get_or_insert(reason);
            } else {
                self.lost_late(&of, reason);
            }
        }
        if !ended && lost.is_none() {
            lock(&self.losses).may_be_lost(self.system.now());
        }
        lost
    }

    fn look_for_late_losses(&mut self) {
        for (of, reason) in self.newly_lost() {
            self.lost_late(&of, reason);
        }
    }

    fn lost_late(&mut self, name: &str, reason: u32) {
        self.line(&format!("  after {name}: {}", lost_because(reason)));
    }

    /// Looks at the devices that can still be lost and counts those that are by now. Gives the
    /// names of their checks and the reasons.
    fn newly_lost(&mut self) -> Vec<(String, u32)> {
        let mut found = Vec::new();
        let mut watched = std::mem::take(&mut self.watched);
        // If a crash takes several, what did not close is the likely reason, or else what closed
        // last.
        watched.sort_by_key(|w| w.closed.as_ref().map(|closed| Reverse(closed.until)));
        for mut watched in watched {
            let now = self.system.now();
            // Who has not answered in time once is not waited for again.
            let (answer, limit) = match watched.asked.take() {
                Some(answer) => (answer, Duration::ZERO),
                None => (self.ask(&watched.device), ANSWER_LIMIT),
            };
            match answer.recv_timeout(limit) {
                Ok(Some(reason)) => {
                    let mut losses = lock(&self.losses);
                    let closed = watched.closed.as_ref();
                    let alone = closed.is_none_or(|closed| closed.losses == losses.total);
                    losses.lost(watched.encoder.filter(|_| alone), now);
                    found.push((watched.name, reason));
                    continue;
                }
                Ok(None) => match &mut watched.closed {
                    Some(closed) if now >= closed.until => {
                        let device = watched.device;
                        let _ = std::thread::Builder::new()
                            .name("device".into())
                            .spawn(move || drop(ManuallyDrop::into_inner(device)));
                        continue;
                    }
                    Some(closed) => closed.losses = lock(&self.losses).total,
                    None => {}
                },
                Err(RecvTimeoutError::Timeout) => {
                    watched.asked = Some(answer);
                    self.asker = None;
                }
                Err(RecvTimeoutError::Disconnected) => {}
            }
            self.watched.push(watched);
        }
        found
    }

    fn ask(&mut self, device: &S::Device) -> mpsc::Receiver<Option<u32>> {
        let (sender, answer) = mpsc::channel();
        let question = Question {
            device: device.clone(),
            answer: sender,
        };
        let asker = self.asker.get_or_insert_with(|| {
            let (asker, questions) = mpsc::channel::<Question<S::Device>>();
            let system = self.system.clone();
            // Without a thread there is no answer, and the next look asks again.
            let _ = std::thread::Builder::new()
                .name("ask".into())
                .spawn(move || {
                    for Question { device, answer } in questions {
                        let _ = answer.send(system.lost(&device));
                    }
                });
            asker
        });
        if asker.send(question).is_err() {
            self.asker = None;
        }
        answer
    }
}

#[cfg(test)]
#[path = "checks_tests.rs"]
mod tests;
