//! Runs the real program, with a real viewer or without, and reads what it wrote.
#![cfg(not(windows))]
#[path = "../../net/tests/common/mod.rs"]
mod common;

use common::{PATIENCE, Viewer};
use protocol::media::VideoCodec;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, PipeWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn http(
    port: u16,
    method: &str,
    target: &str,
    cookie: Option<&str>,
    body: &str,
) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n");
    if let Some(c) = cookie {
        head.push_str(&format!("Cookie: {c}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    stream.write_all(head.as_bytes()).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).ok();
    let raw = String::from_utf8_lossy(&bytes).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    (head.to_owned(), body.to_owned())
}

fn report_lines(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The frame count that follows `label` in a report line.
fn frames_after(line: &str, label: &str) -> usize {
    line.split(label)
        .nth(1)
        .and_then(|r| r.split(' ').next())
        .and_then(|n| n.parse().ok())
        .expect("a frame count")
}

/// Stops the program and removes its folder, also when the test fails.
struct Host {
    child: Child,
    dir: std::path::PathBuf,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What becomes of the console once the link is read.
#[derive(Clone, Copy, PartialEq)]
enum Console {
    /// As with `tailremote | head -n 3`.
    Closed,
    /// Nobody reads it any more. In Windows' console window a selection does that.
    Stuck,
}

/// Fills the pipe to the last byte and so blocks for as long as somebody could still read it.
fn fill(mut console: PipeWriter) {
    std::thread::spawn(move || while console.write_all(&[b'\n'; 4096]).is_ok() {});
}

#[test]
fn a_session_is_reported_although_the_console_is_closed() {
    a_real_session_writes_interim_and_final_lines(Console::Closed, 0);
}

#[test]
fn a_session_is_reported_although_the_console_is_stuck() {
    a_real_session_writes_interim_and_final_lines(Console::Stuck, 1);
}

fn a_real_session_writes_interim_and_final_lines(console: Console, number: u32) {
    // In a folder of its own, so that the report file lands there. Not a copy: another test may
    // start its program at that moment, which then holds the unfinished copy open for a moment,
    // and Linux does not run a file that somebody writes.
    let name = format!("report-test-{}-{number}", std::process::id());
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("tailremote");
    std::fs::hard_link(env!("CARGO_BIN_EXE_tailremote"), &exe).unwrap();
    let report = dir.join("tailremote-report.txt");

    let port = 20000 + ((std::process::id() * 2 + number) % 20000) as u16;
    let (reader, writer) = std::io::pipe().unwrap();
    let child = Command::new(&exe)
        .args(["--port", &port.to_string()])
        .stdout(writer.try_clone().unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _host = Host { child, dir };
    let mut stdout = BufReader::new(reader);
    let mut token = None;
    let mut line = String::new();
    while token.is_none() {
        line.clear();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "no link was printed"
        );
        token = line.split("?token=").nth(1).map(|t| t.trim().to_owned());
    }
    let token = token.unwrap();
    let _unread = match console {
        Console::Closed => {
            drop(stdout);
            None
        }
        Console::Stuck => {
            fill(writer);
            Some(stdout)
        }
    };

    let (head, _) = http(port, "GET", &format!("/?token={token}"), None, "");
    let cookie = head
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .and_then(|c| c.split(';').next())
        .expect("a cookie")
        .to_owned();

    let (mut viewer, sdp) = Viewer::new(&[VideoCodec::H264]);
    let offer = json!({"sdp": sdp, "displayID": "FAKE1", "fps": 60, "clientId": "test"});
    let (_, body) = http(
        port,
        "POST",
        "/api/offer",
        Some(&cookie),
        &offer.to_string(),
    );
    let answer: Value = serde_json::from_str(&body).unwrap();
    viewer.accept(answer["sdp"].as_str().unwrap());
    viewer.settle();

    // One 5 s line is due after about 5 s; the program looks once a second.
    let start = Instant::now();
    let mut interim = vec![];
    while interim.is_empty() && start.elapsed() < PATIENCE {
        viewer.run_for(Duration::from_millis(500));
        interim = report_lines(&report)
            .into_iter()
            .filter(|l| l.contains(" so far, "))
            .collect();
    }
    assert!(
        !interim.is_empty(),
        "no interim line: {:?}",
        report_lines(&report)
    );
    let line = &interim[0];
    // Whole-session figures first, then the last interval.
    assert!(line.contains(" s so far, "), "{line}");
    assert!(line.contains(" fps, dropped "), "{line}");
    assert!(
        line.contains("codec H264, encoder fake, capture fake"),
        "{line}"
    );
    assert!(line.contains("| last interval: "), "{line}");
    // The viewer is on this machine and has answered by now.
    assert!(line.contains(" fps, reply "), "{line}");
    assert!(line.contains(" ms (fastest "), "{line}");
    let frames = frames_after(line, " s so far, ");
    assert!(frames > 0, "{line}");

    // Ending the session writes one final line.
    assert!(viewer.run_until(PATIENCE, |v| v.frames.len() > 100));
    let id = answer["sessionID"].as_str().unwrap();
    http(
        port,
        "DELETE",
        &format!("/api/sessions/{id}"),
        Some(&cookie),
        "",
    );
    let start = Instant::now();
    let mut ended = vec![];
    while ended.is_empty() && start.elapsed() < PATIENCE {
        std::thread::sleep(Duration::from_millis(200));
        ended = report_lines(&report)
            .into_iter()
            .filter(|l| l.contains(" ended, whole session of "))
            .collect();
    }
    assert_eq!(ended.len(), 1, "{:?}", report_lines(&report));
    // The whole session: every frame that arrived, and those of the interim line.
    let total = frames_after(&ended[0], " s, ");
    assert!(total >= viewer.frames.len(), "{}", ended[0]);
    assert!(total >= frames, "{}", ended[0]);

    let lines = report_lines(&report);
    // Shown with `--nocapture`.
    println!("{}", lines.join("\n"));
    assert!(lines[0].contains("# tailremote "), "{}", lines[0]);
    assert!(
        lines[1].ends_with(
            "This PC cannot encode H.265, so viewers get H.264: the test video is H.264"
        ),
        "{}",
        lines[1]
    );
    let formats = "the page asked for no format, the browser plays H264, this PC offers H264";
    assert!(
        lines[2].ends_with(&format!("session {id}: {formats}")),
        "{}",
        lines[2]
    );
    assert!(
        lines.iter().all(|l| !l.contains(&token)),
        "the token is in the report file"
    );
}

#[test]
fn the_reason_for_the_end_appears_and_the_end_does_not_wait_for_the_console() {
    let taken = TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let program = || {
        let mut program = Command::new(env!("CARGO_BIN_EXE_tailremote"));
        program.args(["--port", &port]);
        program
    };
    let output = program().output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("is already in use"), "{text}");
    // Ends as soon as it has begun.
    for _ in 0..20 {
        let mut program = Command::new(env!("CARGO_BIN_EXE_tailremote"));
        let output = program.arg("--help").output().unwrap();
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(text.ends_with("tailremote flash\n"), "{text}");
    }

    let (_reader, writer) = std::io::pipe().unwrap();
    fill(writer.try_clone().unwrap());
    // Until it is full.
    std::thread::sleep(Duration::from_millis(200));
    let mut child = program()
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > PATIENCE {
            let _ = child.kill();
            panic!("it waits for the console");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(1));
}
