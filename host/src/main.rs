#![forbid(unsafe_code)]
// The report and the server are used by the Windows build once Task 8 adds its platform.
#![cfg_attr(windows, allow(dead_code))]

mod report;

use net::{Auth, SessionReport, router, serve};
use protocol::media::VideoCodec;
use report::{Mark, ReportFile, recent, summary, summary_at_rate};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpListener};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use win::policy::CaptureChoice;

const DEFAULT_PORT: u16 = 7445;
/// How long a connection may sit idle before the host closes it.
const IDLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(1);
const PRINT_EVERY: Duration = Duration::from_secs(5);
const USAGE: &str = "Usage:
  tailremote [--port 7445] [--capture auto|wgc|dxgi] [--codec auto|h264|h265]
  tailremote selftest
  tailremote flash";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run {
        port: u16,
        capture: CaptureChoice,
        codec: Option<VideoCodec>,
    },
    Selftest,
    Flash,
}

fn parse_args(args: &[&str]) -> Result<Command, String> {
    match args {
        ["selftest"] => return Ok(Command::Selftest),
        ["flash"] => return Ok(Command::Flash),
        _ => {}
    }
    let mut port = DEFAULT_PORT;
    let mut capture = CaptureChoice::Auto;
    let mut codec = None;
    let mut rest = args.iter();
    while let Some(&option) = rest.next() {
        let mut value = |name: &str| {
            rest.next()
                .copied()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match option {
            "--port" => {
                let v = value(option)?;
                port = match v.parse::<u16>() {
                    Ok(p) if p > 0 => p,
                    _ => return Err(format!("{v} is not a port between 1 and 65535")),
                };
            }
            "--capture" => {
                capture = match value(option)? {
                    "auto" => CaptureChoice::Auto,
                    "wgc" => CaptureChoice::Wgc,
                    "dxgi" => CaptureChoice::Dxgi,
                    v => return Err(format!("{v} is not a capture method (auto, wgc or dxgi)")),
                };
            }
            "--codec" => {
                codec = match value(option)? {
                    "auto" => None,
                    "h264" => Some(VideoCodec::H264),
                    "h265" => Some(VideoCodec::H265),
                    v => return Err(format!("{v} is not a codec (auto, h264 or h265)")),
                };
            }
            other => return Err(format!("Unknown option: {other}")),
        }
    }
    Ok(Command::Run {
        port,
        capture,
        codec,
    })
}

/// The addresses to print links for: none that only this PC can use, and
/// the loopback address if nothing else is left.
fn link_addresses(all: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    let usable: Vec<_> = all
        .iter()
        .copied()
        .filter(|a| !a.is_loopback() && !a.is_link_local())
        .collect();
    if usable.is_empty() {
        vec![Ipv4Addr::LOCALHOST]
    } else {
        usable
    }
}

fn local_ipv4() -> Vec<Ipv4Addr> {
    // If the list cannot be read, the loopback link is still printed.
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(a) => Some(a),
            std::net::IpAddr::V6(_) => None,
        })
        .collect()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match parse_args(&args) {
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            ExitCode::from(2)
        }
        Ok(Command::Run {
            port,
            capture,
            codec,
        }) => stream(port, capture, codec),
        Ok(Command::Selftest | Command::Flash) => not_built_yet(),
    }
}

#[cfg(windows)]
fn not_built_yet() -> ExitCode {
    eprintln!("Not built yet.");
    ExitCode::FAILURE
}

#[cfg(not(windows))]
fn not_built_yet() -> ExitCode {
    eprintln!("selftest and flash exist only on Windows.");
    ExitCode::FAILURE
}

#[cfg(windows)]
fn stream(_: u16, _: CaptureChoice, _: Option<VideoCodec>) -> ExitCode {
    eprintln!("Not built yet.");
    ExitCode::FAILURE
}

#[cfg(not(windows))]
fn stream(port: u16, capture: CaptureChoice, codec: Option<VideoCodec>) -> ExitCode {
    static VIDEO: &[u8] = include_bytes!("../../net/testdata/fake.h264");
    let platform = Arc::new(net::FakePlatform::new(VIDEO, 60));
    println!("Not Windows: playing a test video instead of the screen.");
    serve_and_report(platform, port, capture, codec)
}

fn serve_and_report(
    platform: Arc<dyn protocol::media::Platform>,
    port: u16,
    capture: CaptureChoice,
    codec: Option<VideoCodec>,
) -> ExitCode {
    let started = Instant::now();
    let (auth, token) = match Auth::new() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Cannot make a one-time token: {e}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
        Ok(l) => l,
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            eprintln!(
                "Port {port} is already in use. Is tailremote already running? \
                 Close it, or choose another port with --port."
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("Cannot listen on port {port}: {e}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "tailremote {} is listening on port {port}.",
        env!("CARGO_PKG_VERSION")
    );
    println!("Open one of these links in a browser:");
    for a in link_addresses(&local_ipv4()) {
        println!("  http://{a}:{port}/?token={token}");
    }
    println!("A link works once. Restarting tailremote gives a new one.");

    let router = Arc::new(router(platform, auth));
    {
        let router = router.clone();
        let handler = Arc::new(move |r: &net::Request| router.handle(r));
        if let Err(e) = std::thread::Builder::new()
            .name("serve".into())
            .spawn(move || serve(listener, IDLE, handler))
        {
            eprintln!("Cannot start the server: {e}");
            return ExitCode::FAILURE;
        }
    }

    let mut file = ReportFile::open(started);
    let mut emit = |text: &str| println!("{}", file.line(text));
    emit(&format!(
        "# tailremote {} port={port} capture={} codec={}",
        env!("CARGO_PKG_VERSION"),
        format!("{capture:?}").to_lowercase(),
        codec.map_or("auto".into(), |c| c.as_str().to_lowercase()),
    ));
    watch(&router, &mut emit)
}

/// Prints the running session every 5 s, and each session that ended, once.
fn watch(router: &net::Router, emit: &mut dyn FnMut(&str)) -> ! {
    let mut last_print = Instant::now();
    let mut last_mark: Option<Mark> = None;
    loop {
        std::thread::sleep(POLL);
        let due = last_print.elapsed() >= PRINT_EVERY;
        for r in router.reports() {
            if r.alive {
                if due {
                    let now = Mark {
                        id: r.id.clone(),
                        frames: r.video.frames_encoded,
                        elapsed: r.elapsed,
                    };
                    let rate = recent(last_mark.as_ref(), &now);
                    let text = summary_at_rate(&r.video, &r.delay, rate.fps);
                    emit(&format!(
                        "session {}: {text}, {} frames since the last line",
                        r.id, rate.frames
                    ));
                    last_mark = Some(now);
                }
            } else {
                emit(&final_line(&r));
                last_mark = last_mark.filter(|m| m.id != r.id);
            }
        }
        if due {
            last_print = Instant::now();
        }
    }
}

fn final_line(r: &SessionReport) -> String {
    let mut line = format!(
        "session {} ended, whole session: {}",
        r.id,
        summary(&r.video, &r.delay, r.elapsed)
    );
    if !r.video.error.is_empty() {
        line.push_str(&format!(", error: {}", r.video.error));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::media::VideoCodec;
    use win::policy::CaptureChoice;

    fn parse(a: &[&str]) -> Result<Command, String> {
        parse_args(a)
    }

    fn run(port: u16, capture: CaptureChoice, codec: Option<VideoCodec>) -> Command {
        Command::Run {
            port,
            capture,
            codec,
        }
    }

    #[test]
    fn defaults() {
        assert_eq!(parse(&[]), Ok(run(7445, CaptureChoice::Auto, None)));
    }

    #[test]
    fn each_option() {
        assert_eq!(
            parse(&["--port", "8000"]),
            Ok(run(8000, CaptureChoice::Auto, None))
        );
        assert_eq!(
            parse(&["--capture", "wgc"]),
            Ok(run(7445, CaptureChoice::Wgc, None))
        );
        assert_eq!(
            parse(&["--capture", "dxgi"]),
            Ok(run(7445, CaptureChoice::Dxgi, None))
        );
        assert_eq!(
            parse(&["--capture", "auto"]),
            Ok(run(7445, CaptureChoice::Auto, None))
        );
        assert_eq!(
            parse(&["--codec", "h264"]),
            Ok(run(7445, CaptureChoice::Auto, Some(VideoCodec::H264)))
        );
        assert_eq!(
            parse(&["--codec", "h265"]),
            Ok(run(7445, CaptureChoice::Auto, Some(VideoCodec::H265)))
        );
        assert_eq!(
            parse(&["--codec", "auto"]),
            Ok(run(7445, CaptureChoice::Auto, None))
        );
        assert_eq!(
            parse(&["--codec", "h265", "--port", "1", "--capture", "dxgi"]),
            Ok(run(1, CaptureChoice::Dxgi, Some(VideoCodec::H265)))
        );
        assert_eq!(
            parse(&["--port", "65535"]),
            Ok(run(65535, CaptureChoice::Auto, None))
        );
    }

    #[test]
    fn subcommands() {
        assert_eq!(parse(&["selftest"]), Ok(Command::Selftest));
        assert_eq!(parse(&["flash"]), Ok(Command::Flash));
        assert!(parse(&["selftest", "--port", "1"]).is_err());
        assert!(parse(&["flash", "extra"]).is_err());
    }

    fn ip(a: [u8; 4]) -> Ipv4Addr {
        Ipv4Addr::from(a)
    }

    #[test]
    fn links_skip_loopback_and_link_local() {
        let all = [
            ip([127, 0, 0, 1]),
            ip([169, 254, 3, 4]),
            ip([192, 168, 1, 20]),
            ip([100, 64, 0, 2]),
        ];
        assert_eq!(
            link_addresses(&all),
            [ip([192, 168, 1, 20]), ip([100, 64, 0, 2])]
        );
        // 169.253 and 169.255 are ordinary addresses.
        assert_eq!(
            link_addresses(&[ip([169, 253, 0, 1]), ip([169, 255, 0, 1])]),
            [ip([169, 253, 0, 1]), ip([169, 255, 0, 1])]
        );
    }

    #[test]
    fn links_fall_back_to_loopback() {
        assert_eq!(link_addresses(&[]), [Ipv4Addr::LOCALHOST]);
        assert_eq!(
            link_addresses(&[ip([127, 0, 0, 1]), ip([169, 254, 1, 1])]),
            [Ipv4Addr::LOCALHOST]
        );
    }

    #[test]
    fn bad_input() {
        for bad in [
            &["--bogus"][..],
            &["--port"],
            &["--port", "0"],
            &["--port", "70000"],
            &["--port", "-1"],
            &["--port", "abc"],
            &["--capture", "gdi"],
            &["--capture"],
            &["--codec", "av1"],
            &["--codec"],
            &["stray"],
            &["--port", "7445", "--bogus", "x"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?} was accepted");
        }
        // The message names the offending option.
        assert!(parse(&["--bogus"]).unwrap_err().contains("--bogus"));
        assert!(parse(&["--port", "70000"]).unwrap_err().contains("70000"));
    }
}
