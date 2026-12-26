//! Runs the real program with a real viewer and reads what it wrote to its report file.
#![cfg(not(windows))]
#[path = "../../net/tests/common/mod.rs"]
mod common;

use common::{PATIENCE, Viewer};
use protocol::media::VideoCodec;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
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
    child: std::process::Child,
    dir: std::path::PathBuf,
    // Held open: the program's console output must not hit a closed pipe.
    _stdout: BufReader<std::process::ChildStdout>,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_real_session_writes_interim_and_final_lines() {
    // A copy in its own folder, so that the report file lands there.
    let dir = std::env::temp_dir().join(format!("tailremote-report-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("tailremote");
    std::fs::copy(env!("CARGO_BIN_EXE_tailremote"), &exe).unwrap();
    let report = dir.join("tailremote-report.txt");

    let port = 20000 + (std::process::id() % 20000) as u16;
    let mut child = Command::new(&exe)
        .args(["--port", &port.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let host = |stdout| Host {
        child,
        dir: dir.clone(),
        _stdout: stdout,
    };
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
    let _host = host(stdout);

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
        lines.iter().all(|l| !l.contains(&token)),
        "the token is in the report file"
    );
}
