//! What the program says in its console window. A thread of its own writes it, because the window
//! takes no text for as long as somebody has some of it selected, and a closed one gives errors.
//! Neither the video nor the report file nor the end of the program may wait for that.
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// So many lines wait for a console that takes none. After that the oldest are left out.
const MOST: usize = 1000;
/// How long the end of the program waits for the last lines.
const END_LIMIT: Duration = Duration::from_secs(1);

static CONSOLE: LazyLock<Console> = LazyLock::new(|| Console::new(io::stdout(), io::stderr()));

/// Shows a line.
pub fn say(text: impl Into<String>) {
    CONSOLE.add(To::Out, text.into());
}

/// Shows an error or a warning.
pub fn warn(text: impl Into<String>) {
    CONSOLE.add(To::Err, text.into());
}

/// Call before the program ends, so that its last words still appear.
pub fn finish() {
    CONSOLE.finish(END_LIMIT);
}

/// Calls `finish` when it is dropped, also after a crash.
pub struct Finish;

impl Drop for Finish {
    fn drop(&mut self) {
        finish();
    }
}

/// Shows what is written to it, one or more whole lines with each `flush`.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
pub struct Lines(Vec<u8>);

impl Write for Lines {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.extend(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let text = std::mem::take(&mut self.0);
        if !text.is_empty() {
            say(String::from_utf8_lossy(&text).trim_end_matches('\n'));
        }
        Ok(())
    }
}

enum To {
    Out,
    Err,
}

#[derive(Default)]
struct Waiting {
    lines: VecDeque<(To, String)>,
    /// The thread is writing one more.
    writing: bool,
}

struct Console {
    waiting: Arc<(Mutex<Waiting>, Condvar)>,
    has_thread: bool,
}

impl Console {
    fn new(mut out: impl Write + Send + 'static, mut err: impl Write + Send + 'static) -> Self {
        let waiting = Arc::<(Mutex<Waiting>, Condvar)>::default();
        let shared = waiting.clone();
        let work = move || {
            loop {
                let (to, text) = next(&shared);
                // Nothing can be done about a console that is gone.
                let _ = match to {
                    To::Out => write(&mut out, text),
                    To::Err => write(&mut err, text),
                };
            }
        };
        let thread = std::thread::Builder::new()
            .name("console".into())
            .spawn(work);
        Console {
            waiting,
            has_thread: thread.is_ok(),
        }
    }

    fn add(&self, to: To, text: String) {
        if !self.has_thread {
            let _ = write(&mut io::stderr(), text);
            return;
        }
        let (waiting, changed) = &*self.waiting;
        let mut waiting = lock(waiting);
        if waiting.lines.len() >= MOST {
            waiting.lines.pop_front();
        }
        waiting.lines.push_back((to, text));
        changed.notify_all();
    }

    /// Waits until all is written. False when that takes longer than `limit`.
    fn finish(&self, limit: Duration) -> bool {
        let (waiting, changed) = &*self.waiting;
        let busy = |w: &mut Waiting| w.writing || !w.lines.is_empty();
        let result = changed.wait_timeout_while(lock(waiting), limit, busy);
        !result.unwrap_or_else(PoisonError::into_inner).1.timed_out()
    }
}

/// The next line, as soon as there is one. The one before is written then.
fn next((waiting, changed): &(Mutex<Waiting>, Condvar)) -> (To, String) {
    let mut waiting = lock(waiting);
    waiting.writing = false;
    changed.notify_all();
    loop {
        if let Some(line) = waiting.lines.pop_front() {
            waiting.writing = true;
            return line;
        }
        waiting = changed
            .wait(waiting)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// In one piece, so that nothing gets between the text and the end of its line.
fn write(to: &mut impl Write, mut text: String) -> io::Result<()> {
    text.push('\n');
    to.write_all(text.as_bytes())?;
    to.flush()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// No test waits for so long unless something is wrong.
    const PATIENCE: Duration = Duration::from_secs(30);

    /// Notes what it gets, after `gate` if there is one.
    #[derive(Clone)]
    struct Window {
        text: Arc<Mutex<String>>,
        gate: Option<Arc<Mutex<()>>>,
        begins: mpsc::Sender<()>,
    }

    impl Write for Window {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let _ = self.begins.send(());
            let _open = self.gate.as_ref().map(|gate| lock(gate));
            lock(&self.text).push_str(std::str::from_utf8(data).unwrap());
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn window(gate: Option<Arc<Mutex<()>>>) -> (Console, Arc<Mutex<String>>, mpsc::Receiver<()>) {
        let (begins, begun) = mpsc::channel();
        let text = Arc::<Mutex<String>>::default();
        let window = Window {
            text: text.clone(),
            gate,
            begins,
        };
        (Console::new(window.clone(), window), text, begun)
    }

    #[test]
    fn all_lines_appear_in_their_order_before_the_end() {
        let (console, text, _begun) = window(None);
        let mut expected = String::new();
        for i in 0..500 {
            let to = if i % 3 == 0 { To::Err } else { To::Out };
            console.add(to, format!("line {i}"));
            expected += &format!("line {i}\n");
        }
        assert!(console.finish(PATIENCE));
        assert_eq!(*lock(&text), expected);
    }

    #[test]
    fn nobody_waits_for_a_console_that_takes_nothing() {
        let gate = Arc::new(Mutex::new(()));
        let closed = lock(&gate);
        let (console, text, begun) = window(Some(gate.clone()));
        console.add(To::Out, "first".into());
        begun.recv_timeout(PATIENCE).unwrap();
        assert!(!console.finish(Duration::from_millis(10)));
        for i in 0..MOST + 5 {
            console.add(To::Out, format!("{i}"));
        }
        assert!(!console.finish(Duration::from_millis(10)));
        assert_eq!(*lock(&text), "");

        // The newest lines are the ones that matter.
        drop(closed);
        assert!(console.finish(PATIENCE));
        let newest = (5..MOST + 5).map(|i| i.to_string());
        let expected: Vec<_> = std::iter::once("first".to_string()).chain(newest).collect();
        assert_eq!(lock(&text).lines().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn a_closed_console_does_no_harm() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        let console = Console::new(Closed, Closed);
        for _ in 0..3 {
            console.add(To::Out, "line".into());
            console.add(To::Err, "line".into());
        }
        assert!(console.finish(PATIENCE));
    }
}
