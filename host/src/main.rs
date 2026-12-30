#![forbid(unsafe_code)]

mod console;
mod report;
mod watch;

use net::{Auth, router, serve};
use protocol::media::VideoCodec;
use report::ReportFile;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpListener};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use watch::Watcher;
use win::policy::CaptureChoice;

const DEFAULT_PORT: u16 = 7445;
/// How long a connection may sit idle before the host closes it.
const IDLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(1);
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
    #[cfg(windows)]
    win::init();
    let _finish = console::Finish;
    // The usual message would wait for the console, and the thread that crashed with it.
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        console::warn(format!(
            "thread \"{}\" {info}",
            thread.name().unwrap_or("-")
        ));
    }));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match parse_args(&args) {
        Err(message) => {
            console::warn(format!("{message}\n\n{USAGE}"));
            ExitCode::from(2)
        }
        Ok(Command::Run {
            port,
            capture,
            codec,
        }) => stream(port, capture, codec),
        Ok(Command::Selftest) => selftest(),
        Ok(Command::Flash) => flash(),
    }
}

/// Also ends the program when a thread hangs in the graphics driver, which could block a normal exit.
#[cfg(windows)]
fn exit(code: u8) -> ! {
    console::finish();
    win::exit(code)
}

/// Shows the self-test's report and keeps it in a file beside the program.
#[cfg(windows)]
fn selftest() -> ExitCode {
    const FILE: &str = "selftest-report.txt";
    let mut out = report::Tee::create(report::beside_program(FILE), console::Lines::default());
    let passed = win::selftest::run_selftest(&mut out, console::warn);
    if out.has_file() {
        console::say(format!("The report is also in {FILE} beside the program."));
    }
    // A check that did not finish has left a thread behind.
    exit(u8::from(!passed))
}

#[cfg(not(windows))]
fn selftest() -> ExitCode {
    console::warn("selftest exists only on Windows.");
    ExitCode::FAILURE
}

#[cfg(windows)]
fn flash() -> ExitCode {
    console::say(
        "Black and white window for tools/click-latency.js. Click to switch, Esc to close.",
    );
    match win::flash::run_flash() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            console::warn(format!("flash: {message}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn flash() -> ExitCode {
    console::warn("flash exists only on Windows.");
    ExitCode::FAILURE
}

#[cfg(windows)]
fn stream(port: u16, capture: CaptureChoice, codec: Option<VideoCodec>) -> ExitCode {
    let platform = win::WindowsPlatform::new(capture, codec);
    match (platform.no_h265(), codec) {
        (None, _) => {}
        (Some(reason), Some(_)) => {
            console::warn(format!(
                "This PC cannot encode H.265, so there would be no video: {reason}\n\
                 Start tailremote without --codec h265 to use H.264."
            ));
            exit(1);
        }
        // `serve_and_report` says it.
        (Some(_), None) => {}
    }
    // The report file must not tell where the user's folders are.
    let no_h265 = platform.no_h265().map(win::policy::without_paths);
    let _ = serve_and_report(Arc::new(platform), port, capture, codec, no_h265);
    // It only returns when something went wrong. A stream may have left a thread behind.
    exit(1)
}

#[cfg(not(windows))]
fn stream(port: u16, capture: CaptureChoice, codec: Option<VideoCodec>) -> ExitCode {
    static VIDEO: &[u8] = include_bytes!("../../net/testdata/fake.h264");
    let platform = Arc::new(net::FakePlatform::new(VIDEO, 60));
    console::say("Not Windows: playing a test video instead of the screen.");
    let no_h265 = Some("the test video is H.264".into());
    serve_and_report(platform, port, capture, codec, no_h265)
}

/// `no_h265`: why H.265 is not offered although it was not ruled out.
fn serve_and_report(
    platform: Arc<dyn protocol::media::Platform>,
    port: u16,
    capture: CaptureChoice,
    codec: Option<VideoCodec>,
    no_h265: Option<String>,
) -> ExitCode {
    let started = Instant::now();
    if !net::can_make_certificate() {
        console::warn(
            "This system cannot make the certificate that encrypts the video, so no viewer could \
             connect.",
        );
        return ExitCode::FAILURE;
    }
    let (auth, token) = match Auth::new() {
        Ok(a) => a,
        Err(e) => {
            console::warn(format!("Cannot make a one-time token: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
        Ok(l) => l,
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            console::warn(format!(
                "Port {port} is already in use. Is tailremote already running? \
                 Close it, or choose another port with --port."
            ));
            return ExitCode::FAILURE;
        }
        Err(e) => {
            console::warn(format!("Cannot listen on port {port}: {e}"));
            return ExitCode::FAILURE;
        }
    };

    console::say(format!(
        "tailremote {} is listening on port {port}.",
        env!("CARGO_PKG_VERSION")
    ));
    console::say("Open one of these links in a browser:");
    for a in link_addresses(&local_ipv4()) {
        console::say(format!("  http://{a}:{port}/?token={token}"));
    }
    console::say("A link works once. Restarting tailremote gives a new one.");

    let router = Arc::new(router(platform, auth));
    let server = {
        let router = router.clone();
        let handler = Arc::new(move |r: &net::Request| router.handle(r));
        match std::thread::Builder::new()
            .name("serve".into())
            .spawn(move || serve(listener, IDLE, handler))
        {
            Ok(h) => h,
            Err(e) => {
                console::warn(format!("Cannot start the server: {e}"));
                return ExitCode::FAILURE;
            }
        }
    };

    let mut file = ReportFile::open(started);
    let mut emit = |text: &str| console::say(file.line(text));
    emit(&format!(
        "# tailremote {} port={port} capture={} codec={}",
        env!("CARGO_PKG_VERSION"),
        format!("{capture:?}").to_lowercase(),
        codec.map_or("auto".into(), |c| c.as_str().to_lowercase()),
    ));
    if let Some(reason) = no_h265 {
        emit(&format!(
            "This PC cannot encode H.265, so viewers get H.264: {reason}"
        ));
    }
    let mut watcher = Watcher::new(started.elapsed());
    loop {
        std::thread::sleep(POLL);
        if server.is_finished() {
            let how = if server.join().is_err() {
                "crashed"
            } else {
                "stopped"
            };
            console::warn(format!(
                "The server {how}, so no viewer can connect. Restart tailremote."
            ));
            return ExitCode::FAILURE;
        }
        for line in watcher.step(started.elapsed(), &router.reports()) {
            emit(&line);
        }
    }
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
