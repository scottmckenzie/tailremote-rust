//! The endpoints, called directly and once through a real socket.
mod common;

use common::{MS, PATIENCE, Viewer};
use net::http::serve;
use net::{Auth, FakePlatform, Request, Response, Router, SessionReport, router};
use protocol::api::{stats_json, status_json};
use protocol::media::{
    DisplayInfo, FrameSink, InputSink, Platform, StreamSettings, VideoCodec, VideoStream,
};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

static VIDEO: &[u8] = include_bytes!("../testdata/fake.h264");

const LOCAL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 7445);
const PEER: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), 5000);

struct Rig {
    router: Router,
    platform: Arc<dyn Platform>,
    token: String,
}

fn rig_with(platform: Arc<dyn Platform>) -> Rig {
    let (auth, token) = Auth::new().unwrap();
    Rig {
        router: router(platform.clone(), auth),
        platform,
        token,
    }
}

fn rig() -> Rig {
    rig_with(Arc::new(FakePlatform::new(VIDEO, 60)))
}

fn request(method: &str, target: &str, cookie: Option<&str>, body: &[u8]) -> Request {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    Request {
        method: method.into(),
        path: path.into(),
        query: query.into(),
        headers: cookie
            .map(|c| vec![("Cookie".to_owned(), c.to_owned())])
            .unwrap_or_default(),
        body: body.to_vec(),
        peer: PEER,
        local: LOCAL,
    }
}

fn header<'a>(r: &'a Response, name: &str) -> Option<&'a str> {
    r.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn text(r: &Response) -> String {
    String::from_utf8(r.body.clone()).unwrap()
}

fn json_of(r: &Response) -> Value {
    serde_json::from_slice(&r.body).unwrap_or_else(|_| panic!("not JSON: {}", text(r)))
}

fn is_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Rig {
    /// The cookie, after opening the page with the token.
    fn login(&self) -> String {
        let r = self.get(&format!("/?token={}", self.token), None);
        let set = header(&r, "Set-Cookie").expect("a cookie").to_owned();
        set.split(';').next().unwrap().to_owned()
    }

    fn get(&self, target: &str, cookie: Option<&str>) -> Response {
        self.router.handle(&request("GET", target, cookie, b""))
    }

    fn call(&self, method: &str, target: &str, cookie: &str, body: Value) -> Response {
        let body = if body.is_null() {
            Vec::new()
        } else {
            body.to_string().into_bytes()
        };
        self.router
            .handle(&request(method, target, Some(cookie), &body))
    }

    fn offer_body(sdp: &str, client: &str) -> Value {
        json!({"sdp": sdp, "displayID": "FAKE1", "fps": 60, "clientId": client})
    }

    /// Makes a viewer and offers it to the host.
    fn connect(&self, cookie: &str, client: &str) -> (Viewer, String, Response) {
        let (viewer, sdp) = Viewer::new(&[VideoCodec::H264]);
        let r = self.call("POST", "/api/offer", cookie, Self::offer_body(&sdp, client));
        let id = json_of(&r)["sessionID"].as_str().unwrap_or("").to_owned();
        (viewer, id, r)
    }

    fn open(&self, cookie: &str, client: &str) -> (Viewer, String) {
        let (mut viewer, id, r) = self.connect(cookie, client);
        assert_eq!(r.status, 200, "{}", text(&r));
        viewer.accept(json_of(&r)["sdp"].as_str().unwrap());
        (viewer, id)
    }

    fn session(&self, cookie: &str, method: &str, id: &str, what: &str, body: Value) -> Response {
        let target = format!("/api/sessions/{id}{what}");
        self.call(method, &target, cookie, body)
    }

    fn stats(&self, cookie: &str, id: &str) -> Response {
        self.session(cookie, "GET", id, "/stats", Value::Null)
    }
}

fn find<'a>(reports: &'a [SessionReport], id: &str) -> Vec<&'a SessionReport> {
    reports.iter().filter(|r| r.id == id).collect()
}

fn assert_closed(r: &Response) {
    assert_eq!(r.status, 404);
    assert_eq!(json_of(r), json!({"error": "Session closed"}));
}

// ---- Page and cookie

#[test]
fn page_with_the_token_sets_the_cookie_once() {
    let rig = rig();
    let r = rig.get(&format!("/?token={}", rig.token), None);
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "Content-Type"), Some("text/html; charset=utf-8"));
    assert_eq!(header(&r, "Content-Encoding"), Some("gzip"));
    assert_eq!(r.body, net::asset("/").unwrap().gzip);
    let set = header(&r, "Set-Cookie").expect("a cookie");
    assert!(set.starts_with("tailremote_session="), "{set}");
    let cookie = set.split(';').next().unwrap();

    // With the cookie, the page comes without a new one.
    let again = rig.get(&format!("/?token={}", rig.token), Some(cookie));
    assert_eq!(again.status, 200);
    assert_eq!(again.body, r.body);
    assert_eq!(header(&again, "Set-Cookie"), None);
}

#[test]
fn a_wrong_token_gets_the_page_and_no_cookie() {
    let rig = rig();
    for target in ["/?token=nope", "/?token=", "/?x=1", "/", "/?token"] {
        let r = rig.get(target, None);
        assert_eq!(r.status, 200, "{target}");
        assert_eq!(header(&r, "Set-Cookie"), None, "{target}");
        assert_eq!(r.body, net::asset("/").unwrap().gzip);
    }
    // None of that spent the real token.
    assert!(
        header(
            &rig.get(&format!("/?token={}", rig.token), None),
            "Set-Cookie"
        )
        .is_some()
    );
}

#[test]
fn only_the_page_redeems_the_token() {
    let rig = rig();
    let r = rig.get(&format!("/app.js?token={}", rig.token), None);
    assert_eq!(r.status, 200);
    assert_eq!(
        header(&r, "Content-Type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(header(&r, "Set-Cookie"), None);
    // Every address that returns index.html counts.
    let r = rig.get(&format!("/display/FAKE1?token={}", rig.token), None);
    assert!(header(&r, "Set-Cookie").is_some());
}

#[test]
fn static_files_need_no_cookie_and_other_paths_are_not_found() {
    let rig = rig();
    assert_eq!(rig.get("/style.css", None).status, 200);
    let r = rig.get("/nothing-here", None);
    assert_eq!(r.status, 404);
    let r = rig.get("/../Cargo.toml", None);
    assert_eq!(r.status, 404);
}

#[test]
fn only_get_is_allowed_outside_the_api() {
    let rig = rig();
    for method in ["PUT", "POST", "DELETE", "PATCH", "HEAD"] {
        let r = rig.router.handle(&request(method, "/", None, b""));
        assert_eq!(r.status, 405, "{method}");
        assert_eq!(header(&r, "Allow"), Some("GET"));
    }
    assert_eq!(
        rig.router
            .handle(&request("POST", "/app.js", None, b""))
            .status,
        405
    );
}

// ---- Cookie check on /api

#[test]
fn api_needs_the_cookie_whatever_the_path() {
    let rig = rig();
    let cookie = rig.login();
    let wrong = "tailremote_session=00000000000000000000000000000000";
    let expected = r#"{"error":"Authentication required.","authRequired":true}"#;
    for (method, path) in [
        ("GET", "/api/status"),
        ("POST", "/api/offer"),
        ("GET", "/api/sessions/abc/stats"),
        ("DELETE", "/api/sessions/abc"),
        ("GET", "/api/nothing"),
        ("PUT", "/api/status"),
        ("GET", "/api/"),
        ("GET", "/api"),
    ] {
        for c in [None, Some(wrong)] {
            let r = rig.router.handle(&request(method, path, c, b"{}"));
            assert_eq!(r.status, 401, "{method} {path}");
            assert_eq!(text(&r), expected);
            assert_eq!(header(&r, "Content-Type"), Some("application/json"));
        }
    }
    // The same paths with the cookie reach the routes.
    assert_eq!(
        rig.call("GET", "/api/status", &cookie, Value::Null).status,
        200
    );
    // A token in the query of an API request is not a login.
    let r = rig.router.handle(&request(
        "GET",
        &format!("/api/status?token={}", rig.token),
        None,
        b"",
    ));
    assert_eq!(r.status, 401);
    assert_eq!(header(&r, "Set-Cookie"), None);
}

#[test]
fn status_is_the_platforms_status() {
    let rig = rig();
    let cookie = rig.login();
    let r = rig.call("GET", "/api/status", &cookie, Value::Null);
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "Content-Type"), Some("application/json"));
    let p = &rig.platform;
    assert_eq!(
        text(&r),
        status_json(&p.device_name(), &p.codecs(), &p.displays())
    );
}

#[test]
fn other_api_paths_are_json_404s() {
    let rig = rig();
    let cookie = rig.login();
    let (_viewer, id) = rig.open(&cookie, "c1");
    let unknown = [
        ("POST", format!("/api/sessions/{id}/audio")),
        ("POST", format!("/api/sessions/{id}/display")),
        ("GET", format!("/api/sessions/{id}/stream")),
        ("POST", format!("/api/sessions/{id}/stats")),
        ("PUT", format!("/api/sessions/{id}")),
        ("GET", format!("/api/sessions/{id}")),
        ("GET", format!("/api/sessions/{id}/stats/more")),
        ("GET", "/api/sessions".to_owned()),
        ("GET", "/api/offer".to_owned()),
        ("POST", "/api/status".to_owned()),
        ("GET", "/api/clipboard".to_owned()),
        ("GET", "/api/".to_owned()),
    ];
    for (method, path) in unknown {
        let r = rig.call(method, &path, &cookie, Value::Null);
        assert_eq!(r.status, 404, "{method} {path}");
        assert_eq!(header(&r, "Content-Type"), Some("application/json"));
        assert!(json_of(&r)["error"].is_string(), "{method} {path}");
    }
    // None of that disturbed the session.
    assert_eq!(rig.stats(&cookie, &id).status, 200);
}

// ---- Offers

#[test]
fn offer_gives_an_id_and_an_answer_and_video_follows() {
    let rig = rig();
    let cookie = rig.login();
    let (mut viewer, id, r) = rig.connect(&cookie, "c1");
    assert_eq!(r.status, 200, "{}", text(&r));
    assert_eq!(header(&r, "Content-Type"), Some("application/json"));
    let body = json_of(&r);
    assert!(is_hex32(&id), "{id}");
    assert!(body["sdp"].as_str().unwrap().starts_with("v=0"));
    assert_eq!(body.as_object().unwrap().len(), 2);
    viewer.accept(body["sdp"].as_str().unwrap());
    viewer.settle();
    assert_eq!(rig.stats(&cookie, &id).status, 200);
}

#[test]
fn ids_differ() {
    let rig = rig();
    let cookie = rig.login();
    let (_v1, a) = rig.open(&cookie, "");
    let (_v2, b) = rig.open(&cookie, "");
    assert_ne!(a, b);
}

#[test]
fn offer_for_an_unknown_display_is_404() {
    let rig = rig();
    let cookie = rig.login();
    let (_viewer, sdp) = Viewer::new(&[VideoCodec::H264]);
    let body = json!({"sdp": sdp, "displayID": "NOPE", "fps": 60});
    let r = rig.call("POST", "/api/offer", &cookie, body);
    assert_eq!(r.status, 404);
    assert_eq!(json_of(&r), json!({"error": "Display unavailable"}));
}

#[test]
fn bad_offers_are_400_and_leave_the_session_running() {
    let rig = rig();
    let cookie = rig.login();
    let (_viewer, id) = rig.open(&cookie, "c1");
    let (_other, good_sdp) = Viewer::new(&[VideoCodec::H264]);
    let cases = [
        (b"nope".to_vec(), "Invalid JSON body".to_owned()),
        (
            br#"{"sdp":"x","displayID":"FAKE1","fps":61}"#.to_vec(),
            "Unsupported frame rate".to_owned(),
        ),
        (
            json!({"sdp": "garbage", "displayID": "FAKE1", "fps": 60})
                .to_string()
                .into_bytes(),
            String::new(),
        ),
        (
            json!({"sdp": good_sdp.replace("m=video", "m=text"), "displayID": "FAKE1", "fps": 60})
                .to_string()
                .into_bytes(),
            String::new(),
        ),
    ];
    for (body, message) in cases {
        let r = rig
            .router
            .handle(&request("POST", "/api/offer", Some(&cookie), &body));
        assert_eq!(r.status, 400, "{}", text(&r));
        let error = json_of(&r)["error"].as_str().unwrap().to_owned();
        assert!(!error.is_empty());
        if !message.is_empty() {
            assert_eq!(error, message);
        }
        assert!(!text(&r).contains("v=0"), "no SDP in errors");
    }
    assert_eq!(rig.stats(&cookie, &id).status, 200);
    let reports = rig.router.reports();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].alive);
}

/// Why a viewer gets H.264 when the PC has H.265 is otherwise hard to tell.
#[test]
fn a_report_says_how_the_format_was_chosen() {
    let rig = rig();
    let cookie = rig.login();
    let (_viewer, sdp) = Viewer::new(&[VideoCodec::H265, VideoCodec::H264]);
    for (key, asked) in [
        ("codec", Some(VideoCodec::H265)),
        ("preferredCodec", Some(VideoCodec::H265)),
        ("other", None),
    ] {
        let mut body = Rig::offer_body(&sdp, "c1");
        body[key] = "H265".into();
        assert_eq!(rig.call("POST", "/api/offer", &cookie, body).status, 200);
        let reports = rig.router.reports();
        let formats = &reports.last().unwrap().formats;
        assert_eq!(formats.asked, asked, "{key}");
        assert_eq!(formats.viewer, [VideoCodec::H265, VideoCodec::H264]);
        assert_eq!(formats.host, [VideoCodec::H264]);
    }
    // A viewer that has only one.
    let (_viewer, _id, _) = rig.connect(&cookie, "c1");
    let reports = rig.router.reports();
    assert_eq!(reports.last().unwrap().formats.viewer, [VideoCodec::H264]);
}

#[test]
fn offer_uses_connection_address() {
    let rig = rig();
    let cookie = rig.login();
    let (_viewer, _id, r) = rig.connect(&cookie, "c1");
    assert_eq!(r.status, 200);
    let sdp = json_of(&r)["sdp"].as_str().unwrap().to_owned();
    let candidates: Vec<_> = sdp
        .lines()
        .filter(|l| l.starts_with("a=candidate"))
        .collect();
    assert_eq!(candidates.len(), 1, "{candidates:?}");
    assert!(candidates[0].contains(" 127.0.0.1 "), "{}", candidates[0]);

    // The address is the one the request came to, not a fixed one.
    let (_viewer, offer) = Viewer::new(&[VideoCodec::H264]);
    let mut req = request(
        "POST",
        "/api/offer",
        Some(&cookie),
        Rig::offer_body(&offer, "c2").to_string().as_bytes(),
    );
    req.local = SocketAddr::from((Ipv4Addr::new(127, 0, 0, 2), 7445));
    let r = rig.router.handle(&req);
    assert_eq!(r.status, 200, "{}", text(&r));
    let sdp = json_of(&r)["sdp"].as_str().unwrap().to_owned();
    let candidates: Vec<_> = sdp
        .lines()
        .filter(|l| l.starts_with("a=candidate"))
        .collect();
    assert_eq!(candidates.len(), 1);
    assert!(candidates[0].contains(" 127.0.0.2 "), "{}", candidates[0]);
}

// ---- Replacing sessions

#[test]
fn another_client_replaces_the_session_and_tells_it() {
    let rig = rig();
    let cookie = rig.login();
    let (mut old_viewer, old) = rig.open(&cookie, "phone");
    old_viewer.settle();
    let (mut new_viewer, new) = rig.open(&cookie, "laptop");
    new_viewer.settle();
    new_viewer.play(10);
    assert!(new_viewer.frames[0].is_keyframe());

    // That the old viewer gets nothing new is in session.rs, where the order is fixed: here a frame
    // that was on its way can arrive after the text.
    assert!(old_viewer.run_until(PATIENCE, |v| v.host_hung_up));
    assert_eq!(old_viewer.texts, ["session-replaced"]);
    assert_closed(&rig.stats(&cookie, &old));
    assert_eq!(rig.stats(&cookie, &new).status, 200);
}

#[test]
fn an_empty_client_id_is_never_the_same() {
    let rig = rig();
    let cookie = rig.login();
    let (mut old_viewer, old) = rig.open(&cookie, "");
    old_viewer.settle();
    let (_new_viewer, _new) = rig.open(&cookie, "");
    assert!(old_viewer.run_until(PATIENCE, |v| !v.texts.is_empty()));
    assert_eq!(old_viewer.texts, ["session-replaced"]);
    assert_closed(&rig.stats(&cookie, &old));
}

#[test]
fn the_same_client_replaces_the_session_without_a_word() {
    let rig = rig();
    let cookie = rig.login();
    let (mut old_viewer, old) = rig.open(&cookie, "phone");
    old_viewer.settle();
    let (_new_viewer, new) = rig.open(&cookie, "phone");
    assert_closed(&rig.stats(&cookie, &old));
    assert_eq!(rig.stats(&cookie, &new).status, 200);
    // Nothing is said to the old viewer before the host hangs up.
    assert!(old_viewer.run_until(PATIENCE, |v| v.host_hung_up));
    assert!(old_viewer.texts.is_empty(), "{:?}", old_viewer.texts);
}

#[test]
fn two_offers_at_once_leave_one_session() {
    let rig = rig();
    let cookie = rig.login();
    let n = 4;
    let offers: Vec<_> = (0..n).map(|_| Viewer::new(&[VideoCodec::H264])).collect();
    let barrier = Barrier::new(n);
    let ids: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = offers
            .iter()
            .enumerate()
            .map(|(i, (_, sdp))| {
                let (rig, cookie, barrier) = (&rig, &cookie, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    let body = Rig::offer_body(sdp, &format!("client-{i}"));
                    let r = rig.call("POST", "/api/offer", cookie, body);
                    assert_eq!(r.status, 200, "{}", text(&r));
                    json_of(&r)["sessionID"].as_str().unwrap().to_owned()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let reports = rig.router.reports();
    for id in &ids {
        assert_eq!(find(&reports, id).len(), 1, "{id} reported once");
    }
    assert_eq!(reports.len(), n);
    let alive: Vec<_> = reports.iter().filter(|r| r.alive).collect();
    assert_eq!(alive.len(), 1);
    // Whatever is running is the one the stats route finds.
    for id in &ids {
        let expected = if *id == alive[0].id { 200 } else { 404 };
        assert_eq!(rig.stats(&cookie, id).status, expected);
    }
}

// ---- Session routes

#[test]
fn stats_follow_the_stream_route() {
    let rig = rig();
    let cookie = rig.login();
    let (mut viewer, id) = rig.open(&cookie, "c1");
    viewer.settle();
    let r = rig.stats(&cookie, &id);
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "Content-Type"), Some("application/json"));
    let stats = json_of(&r);
    assert_eq!(stats["maxBitrate"], 50_000_000);
    assert_eq!(stats["encoderImplementation"], "fake");
    assert!(stats["framesEncoded"].as_u64().unwrap() > 0);

    // The same fields `stats_json` makes.
    let fields = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    let shape: Value = serde_json::from_str(&stats_json(&Default::default(), 0)).unwrap();
    assert_eq!(fields(&stats), fields(&shape));

    let body = json!({"updateBitrate": true, "maxBitrateMbps": 5, "fps": 30});
    let r = rig.session(&cookie, "POST", &id, "/stream", body);
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "Content-Type"), Some("application/json"));
    assert_eq!(json_of(&r), json!({}));
    assert_eq!(json_of(&rig.stats(&cookie, &id))["maxBitrate"], 5_000_000);

    // A change without `updateBitrate` leaves the limit alone.
    let body = json!({"maxBitrateMbps": 9, "showCursor": true});
    assert_eq!(
        rig.session(&cookie, "POST", &id, "/stream", body).status,
        200
    );
    assert_eq!(json_of(&rig.stats(&cookie, &id))["maxBitrate"], 5_000_000);

    // The encoder was told about the lower limit.
    let lowered = wait_until(|| {
        json_of(&rig.stats(&cookie, &id))["targetBitrate"]
            .as_u64()
            .is_some_and(|b| b <= 5_000_000)
    });
    assert!(lowered, "{}", text(&rig.stats(&cookie, &id)));
}

/// The router's own viewer timeout is shorter than this wait, so a session that ends here may
/// have ended for that. `session.rs` shows that it ends when the viewer hangs up.
fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let end = std::time::Instant::now() + PATIENCE;
    while !done() {
        if std::time::Instant::now() >= end {
            return false;
        }
        std::thread::sleep(5 * MS);
    }
    true
}

#[test]
fn the_video_starts_with_what_the_offer_and_the_estimate_allow() {
    let probe = Probe::new(vec![VideoCodec::H264]);
    let rig = rig_with(probe.clone());
    let cookie = rig.login();

    // 90% of the 20 Mbit/s the estimate starts at, as the encoder will see it.
    let (mut viewer, id) = rig.open(&cookie, "a");
    viewer.settle();
    assert_eq!(rig.stats(&cookie, &id).status, 200);
    let seen = probe.started();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].display_id, "FAKE1");
    assert_eq!((seen[0].codec, seen[0].fallback), (VideoCodec::H264, None));
    assert_eq!(seen[0].fps, 60);
    assert!(!seen[0].show_cursor);
    assert_eq!(seen[0].start_bitrate, 18_000_000);

    // A lower limit holds the start down, and the other options arrive.
    let (mut viewer, sdp) = Viewer::new(&[VideoCodec::H264]);
    let body = json!({"sdp": sdp, "displayID": "FAKE1", "fps": 30, "maxBitrateMbps": 10,
        "showCursor": true, "clientId": "b"});
    let r = rig.call("POST", "/api/offer", &cookie, body);
    viewer.accept(json_of(&r)["sdp"].as_str().unwrap());
    viewer.settle();
    let seen = probe.started();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].start_bitrate, 10_000_000);
    assert_eq!(seen[1].fps, 30);
    assert!(seen[1].show_cursor);
}

#[test]
fn h265_falls_back_to_h264_when_the_host_has_both() {
    for (host, expected) in [
        (
            vec![VideoCodec::H265, VideoCodec::H264],
            Some(VideoCodec::H264),
        ),
        (vec![VideoCodec::H265], None),
        (vec![VideoCodec::H264, VideoCodec::H265], None),
    ] {
        let probe = Probe::new(host.clone());
        let rig = rig_with(probe.clone());
        let cookie = rig.login();
        let (mut viewer, sdp) = Viewer::new(&[VideoCodec::H264, VideoCodec::H265]);
        let wanted = if host[0] == VideoCodec::H265 {
            "H265"
        } else {
            "H264"
        };
        let body = json!({"sdp": sdp, "displayID": "FAKE1", "fps": 60, "preferredCodec": wanted});
        let r = rig.call("POST", "/api/offer", &cookie, body);
        assert_eq!(r.status, 200, "{}", text(&r));
        viewer.accept(json_of(&r)["sdp"].as_str().unwrap());
        viewer.settle();
        let seen = probe.started();
        assert_eq!(seen[0].fallback, expected, "{host:?}");
        assert_eq!(seen[0].codec.as_str(), wanted);
    }
}

#[test]
fn stream_errors_are_400() {
    let rig = rig();
    let cookie = rig.login();
    let (_viewer, id) = rig.open(&cookie, "c1");
    for (body, message) in [
        (&b"nope"[..], "Invalid JSON body"),
        (br#"{"fps":61}"#, "Unsupported frame rate"),
        (
            br#"{"updateBitrate":true,"maxBitrateMbps":1.5}"#,
            "Expected an integer bitrate limit",
        ),
    ] {
        let target = format!("/api/sessions/{id}/stream");
        let r = rig
            .router
            .handle(&request("POST", &target, Some(&cookie), body));
        assert_eq!(r.status, 400);
        assert_eq!(json_of(&r), json!({"error": message}));
    }
    // A rejected change does not touch the limit.
    assert_eq!(json_of(&rig.stats(&cookie, &id))["maxBitrate"], 50_000_000);
}

#[test]
fn delete_ends_the_session() {
    let rig = rig();
    let cookie = rig.login();
    let (mut viewer, id) = rig.open(&cookie, "c1");
    viewer.settle();
    let r = rig.session(&cookie, "DELETE", &id, "", Value::Null);
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "Content-Type"), Some("application/json"));
    assert_eq!(json_of(&r), json!({}));
    assert_closed(&rig.stats(&cookie, &id));
    let reports = rig.router.reports();
    assert_eq!(find(&reports, &id).len(), 1);
    assert!(!find(&reports, &id)[0].alive);
    // The viewer sees the host hang up.
    assert!(viewer.run_until(PATIENCE, |v| v.host_hung_up));
    // A second delete finds nothing.
    assert_closed(&rig.session(&cookie, "DELETE", &id, "", Value::Null));
}

#[test]
fn old_ids_are_closed_sessions() {
    let rig = rig();
    let cookie = rig.login();
    let (_viewer, old) = rig.open(&cookie, "a");
    let (_viewer2, new) = rig.open(&cookie, "b");
    for id in [old.as_str(), "unknown", "", &"0".repeat(32)] {
        assert_closed(&rig.stats(&cookie, id));
        assert_closed(&rig.session(&cookie, "POST", id, "/stream", json!({})));
        assert_closed(&rig.session(&cookie, "DELETE", id, "", Value::Null));
    }
    // A bad body gets the same answer when the session is gone.
    let target = format!("/api/sessions/{old}/stream");
    let r = rig
        .router
        .handle(&request("POST", &target, Some(&cookie), b"nope"));
    assert_closed(&r);
    assert_eq!(rig.stats(&cookie, &new).status, 200);
}

#[test]
fn a_session_that_ended_by_itself_is_closed() {
    let rig = rig();
    let cookie = rig.login();
    let (mut viewer, id) = rig.open(&cookie, "c1");
    viewer.settle();
    viewer.rtc.close().unwrap();
    viewer.drain();
    assert!(wait_until(|| rig.stats(&cookie, &id).status == 404));
    assert_closed(&rig.stats(&cookie, &id));
    assert_closed(&rig.session(&cookie, "POST", &id, "/stream", json!({})));
    assert_closed(&rig.session(&cookie, "DELETE", &id, "", Value::Null));
}

// ---- Reports

#[test]
fn reports_show_the_running_session_and_each_ended_one_once() {
    let rig = rig();
    let cookie = rig.login();
    assert!(rig.router.reports().is_empty());

    let (mut first_viewer, first) = rig.open(&cookie, "a");
    let before = rig.router.reports();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].id, first);
    assert!(before[0].alive);
    assert_eq!(before[0].elapsed, Duration::ZERO);

    first_viewer.settle();
    first_viewer.run_for(300 * MS);
    let running = rig.router.reports();
    assert_eq!(running.len(), 1);
    assert!(running[0].alive);
    assert!(running[0].elapsed >= 250 * MS, "{:?}", running[0].elapsed);
    assert!(running[0].video.frames_encoded > 0);

    // Replaced between two calls: reported once, as ended.
    let (_second_viewer, second) = rig.open(&cookie, "b");
    let after = rig.router.reports();
    assert_eq!(after.len(), 2);
    let ended = find(&after, &first);
    assert_eq!(ended.len(), 1);
    assert!(!ended[0].alive);
    assert!(ended[0].video.frames_encoded >= running[0].video.frames_encoded);
    assert!(find(&after, &second)[0].alive);
    let then = rig.router.reports();
    assert_eq!(then.len(), 1);
    assert_eq!(then[0].id, second);

    // The time of an ended session stands still.
    assert_eq!(
        rig.session(&cookie, "DELETE", &second, "", Value::Null)
            .status,
        200
    );
    let done = rig.router.reports();
    assert_eq!(done.len(), 1);
    assert!(!done[0].alive);
    let elapsed = done[0].elapsed;
    assert_eq!(elapsed, Duration::ZERO, "its video never started");
    assert!(rig.router.reports().is_empty());
}

#[test]
fn an_ended_session_keeps_its_time() {
    let rig = rig();
    let cookie = rig.login();
    let (mut viewer, id) = rig.open(&cookie, "a");
    viewer.settle();
    viewer.run_for(200 * MS);
    assert_eq!(
        rig.session(&cookie, "DELETE", &id, "", Value::Null).status,
        200
    );
    let done = rig.router.reports();
    assert_eq!(done.len(), 1);
    assert!(!done[0].alive);
    assert!(done[0].elapsed >= 150 * MS, "{:?}", done[0].elapsed);
    assert!(done[0].video.frames_encoded > 0);
    assert!(done[0].delay.total.count > 0 || done[0].delay.encode.count > 0);
}

#[test]
fn a_session_that_ended_by_itself_is_reported_once() {
    let rig = rig();
    let cookie = rig.login();
    let (mut viewer, id) = rig.open(&cookie, "a");
    viewer.settle();
    viewer.rtc.close().unwrap();
    viewer.drain();
    assert!(wait_until(|| rig.stats(&cookie, &id).status == 404));
    let reports = rig.router.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].id, id);
    assert!(!reports[0].alive);
    assert!(rig.router.reports().is_empty());
}

#[test]
fn memory_for_ended_sessions_is_bounded() {
    let rig = rig();
    let cookie = rig.login();
    // Same client, so each offer closes the one before without a message.
    let sessions = 60;
    let mut last = String::new();
    for _ in 0..sessions {
        let (_viewer, id, r) = rig.connect(&cookie, "same");
        assert_eq!(r.status, 200, "{}", text(&r));
        last = id;
    }
    let reports = rig.router.reports();
    // What is kept for ended sessions, and the running one.
    assert_eq!(reports.len(), 16 + 1);
    // The newest are the ones kept.
    assert!(find(&reports, &last)[0].alive);
    assert!(rig.router.reports().len() == 1);
}

// ---- Locking

/// What `start_video` was given, kept for the test to look at.
#[derive(Clone)]
struct Started {
    display_id: String,
    codec: VideoCodec,
    fallback: Option<VideoCodec>,
    fps: u32,
    start_bitrate: u32,
    show_cursor: bool,
}

/// Wraps the fake source: records settings, and can make `input` wait.
struct Probe {
    fake: FakePlatform,
    codecs: Vec<VideoCodec>,
    started: Mutex<Vec<Started>>,
    shut: AtomicBool,
    waiting: AtomicBool,
}

impl Probe {
    fn new(codecs: Vec<VideoCodec>) -> Arc<Probe> {
        Arc::new(Probe {
            fake: FakePlatform::new(VIDEO, 60),
            codecs,
            started: Mutex::default(),
            shut: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
        })
    }

    fn started(&self) -> Vec<Started> {
        self.started.lock().unwrap().clone()
    }
}

impl Platform for Probe {
    fn device_name(&self) -> String {
        self.fake.device_name()
    }
    fn displays(&self) -> Vec<DisplayInfo> {
        self.fake.displays()
    }
    fn codecs(&self) -> Vec<VideoCodec> {
        self.codecs.clone()
    }
    fn start_video(
        &self,
        mut s: StreamSettings,
        sink: Arc<dyn FrameSink>,
    ) -> Result<Box<dyn VideoStream>, String> {
        self.started.lock().unwrap().push(Started {
            display_id: s.display_id.clone(),
            codec: s.codec,
            fallback: s.fallback,
            fps: s.fps,
            start_bitrate: s.start_bitrate,
            show_cursor: s.show_cursor,
        });
        // The fake source only has H.264.
        s.codec = VideoCodec::H264;
        s.fallback = None;
        self.fake.start_video(s, sink)
    }
    fn input(&self, display_id: &str) -> Result<Box<dyn InputSink>, String> {
        if self.shut.load(Ordering::SeqCst) {
            self.waiting.store(true, Ordering::SeqCst);
            while self.shut.load(Ordering::SeqCst) {
                std::thread::sleep(MS);
            }
        }
        self.fake.input(display_id)
    }
}

#[test]
fn stats_do_not_wait_for_an_offer_being_set_up() {
    let gated = Probe::new(vec![VideoCodec::H264]);
    let rig = rig_with(gated.clone());
    let cookie = rig.login();
    let (_viewer, id) = rig.open(&cookie, "a");
    gated.shut.store(true, Ordering::SeqCst);
    let (_viewer2, sdp) = Viewer::new(&[VideoCodec::H264]);

    let (done, finished) = channel();
    std::thread::scope(|s| {
        let offer = s.spawn(|| {
            let r = rig.call("POST", "/api/offer", &cookie, Rig::offer_body(&sdp, "b"));
            assert_eq!(r.status, 200);
        });
        assert!(wait_until(|| gated.waiting.load(Ordering::SeqCst)));
        // These run on another thread, so a lock held by the offer fails the test
        // instead of hanging it.
        let probe = s.spawn(|| {
            let stats = rig.stats(&cookie, &id).status;
            let reports = rig.router.reports().len();
            let status = rig.call("GET", "/api/status", &cookie, Value::Null).status;
            done.send((stats, reports, status)).unwrap();
        });
        let result = finished.recv_timeout(PATIENCE);
        gated.shut.store(false, Ordering::SeqCst);
        assert_eq!(result.expect("stats waited for the offer"), (200, 1, 200));
        probe.join().unwrap();
        offer.join().unwrap();
    });
}

#[test]
fn an_offer_racing_a_delete_leaves_the_new_session_and_one_report() {
    let probe = Probe::new(vec![VideoCodec::H264]);
    let rig = rig_with(probe.clone());
    let cookie = rig.login();
    let (_old_viewer, old) = rig.open(&cookie, "a");
    let (mut viewer, sdp) = Viewer::new(&[VideoCodec::H264]);

    // The offer is held inside `rtc::start` while the old session is deleted.
    probe.shut.store(true, Ordering::SeqCst);
    let answer = std::thread::scope(|s| {
        let offer = s.spawn(|| rig.call("POST", "/api/offer", &cookie, Rig::offer_body(&sdp, "b")));
        assert!(wait_until(|| probe.waiting.load(Ordering::SeqCst)));
        let r = rig.session(&cookie, "DELETE", &old, "", Value::Null);
        assert_eq!(r.status, 200);
        probe.shut.store(false, Ordering::SeqCst);
        offer.join().unwrap()
    });
    assert_eq!(answer.status, 200, "{}", text(&answer));
    let new = json_of(&answer)["sessionID"].as_str().unwrap().to_owned();
    viewer.accept(json_of(&answer)["sdp"].as_str().unwrap());
    viewer.settle();

    assert_closed(&rig.stats(&cookie, &old));
    assert_eq!(rig.stats(&cookie, &new).status, 200);
    let reports = rig.router.reports();
    assert_eq!(reports.len(), 2);
    assert!(!find(&reports, &old)[0].alive && find(&reports, &old).len() == 1);
    assert!(find(&reports, &new)[0].alive && find(&reports, &new).len() == 1);
    let later = rig.router.reports();
    assert_eq!(later.len(), 1);
    assert_eq!(later[0].id, new);
}

// ---- Through a real socket

fn http(
    addr: SocketAddr,
    method: &str,
    target: &str,
    cookie: Option<&str>,
    body: &str,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n");
    if let Some(c) = cookie {
        head.push_str(&format!("Cookie: {c}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    stream.write_all(head.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(raw[..split].to_vec()).unwrap();
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    (status, headers, raw[split + 4..].to_vec())
}

#[test]
fn a_viewer_connects_through_the_http_server() {
    let rig = rig();
    let router = Arc::new(rig.router);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let router = router.clone();
        std::thread::spawn(move || {
            serve(listener, PATIENCE, Arc::new(move |r| router.handle(r)));
        });
    }

    let (status, headers, body) = http(addr, "GET", &format!("/?token={}", rig.token), None, "");
    assert_eq!(status, 200);
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "Content-Encoding" && v == "gzip")
    );
    assert_eq!(body, net::asset("/").unwrap().gzip);
    let cookie = headers
        .iter()
        .find(|(k, _)| k == "Set-Cookie")
        .map(|(_, v)| v.split(';').next().unwrap().to_owned())
        .expect("a cookie");

    let (status, _, _) = http(addr, "GET", "/api/status", None, "");
    assert_eq!(status, 401);
    let (status, _, body) = http(addr, "GET", "/api/status", Some(&cookie), "");
    assert_eq!(status, 200);
    let p = &rig.platform;
    assert_eq!(
        String::from_utf8(body).unwrap(),
        status_json(&p.device_name(), &p.codecs(), &p.displays())
    );

    let (mut viewer, sdp) = Viewer::new(&[VideoCodec::H264]);
    let offer = Rig::offer_body(&sdp, "browser").to_string();
    let (status, _, body) = http(addr, "POST", "/api/offer", Some(&cookie), &offer);
    assert_eq!(status, 200);
    let answer: Value = serde_json::from_slice(&body).unwrap();
    viewer.accept(answer["sdp"].as_str().unwrap());
    viewer.settle();
    assert!(viewer.frames.iter().any(|f| f.is_keyframe()));
    assert!(viewer.largest_datagram <= 1200 + 100);

    let target = format!(
        "/api/sessions/{}/stats",
        answer["sessionID"].as_str().unwrap()
    );
    let (status, _, body) = http(addr, "GET", &target, Some(&cookie), "");
    assert_eq!(status, 200);
    let stats: Value = serde_json::from_slice(&body).unwrap();
    assert!(stats["framesEncoded"].as_u64().unwrap() > 0);
    let target = format!("/api/sessions/{}", answer["sessionID"].as_str().unwrap());
    let (status, _, _) = http(addr, "DELETE", &target, Some(&cookie), "");
    assert_eq!(status, 200);
    assert!(viewer.run_until(PATIENCE, |v| v.host_hung_up));
}

// ---- Exactly-once reports

/// Counts how often each session was reported as ended.
fn count_ended(counts: &mut std::collections::HashMap<String, usize>, reports: Vec<SessionReport>) {
    for r in reports.into_iter().filter(|r| !r.alive) {
        *counts.entry(r.id).or_default() += 1;
    }
}

/// `reports` runs without pause while sessions are replaced and deleted. How
/// the threads interleave is up to the scheduler, so this runs many rounds.
#[test]
fn reports_racing_replace_and_delete_report_each_ended_session_once() {
    let rig = rig();
    let cookie = rig.login();
    let rounds = 150;
    let stop = AtomicBool::new(false);
    let mut counts = std::collections::HashMap::new();
    let mut made = Vec::new();
    std::thread::scope(|s| {
        let collector = s.spawn(|| {
            let mut counts = std::collections::HashMap::new();
            while !stop.load(Ordering::SeqCst) {
                count_ended(&mut counts, rig.router.reports());
            }
            counts
        });
        for i in 0..rounds {
            // Another client each time, so the old session is told and closed.
            let (_viewer, id, r) = rig.connect(&cookie, &format!("c{i}"));
            assert_eq!(r.status, 200, "{}", text(&r));
            made.push(id.clone());
            if i % 3 == 0 {
                rig.session(&cookie, "DELETE", &id, "", Value::Null);
            }
        }
        stop.store(true, Ordering::SeqCst);
        counts = collector.join().unwrap();
    });
    count_ended(&mut counts, rig.router.reports());
    // The last one is still running; every other one was reported exactly once.
    let running = made.last().unwrap();
    for id in &made {
        let expected = usize::from(id != running);
        assert_eq!(counts.get(id).copied().unwrap_or(0), expected, "{id}");
    }
}

/// A session that died by itself is replaced while `reports` runs.
#[test]
fn a_session_that_died_by_itself_is_reported_once_even_if_replaced_at_once() {
    let rig = rig();
    let cookie = rig.login();
    let rounds = 25;
    let stop = AtomicBool::new(false);
    let mut counts = std::collections::HashMap::new();
    let mut made = Vec::new();
    std::thread::scope(|s| {
        let collector = s.spawn(|| {
            let mut counts = std::collections::HashMap::new();
            while !stop.load(Ordering::SeqCst) {
                count_ended(&mut counts, rig.router.reports());
            }
            counts
        });
        for i in 0..rounds {
            let (mut viewer, id) = rig.open(&cookie, &format!("c{i}"));
            made.push(id.clone());
            // Hang up, and offer again before anyone has looked at the session.
            viewer.settle();
            viewer.rtc.close().unwrap();
            viewer.drain();
            let (_next, next) = rig.open(&cookie, &format!("c{i}-next"));
            made.push(next);
        }
        stop.store(true, Ordering::SeqCst);
        counts = collector.join().unwrap();
    });
    count_ended(&mut counts, rig.router.reports());
    let running = made.last().unwrap();
    for id in &made {
        let expected = usize::from(id != running);
        assert_eq!(counts.get(id).copied().unwrap_or(0), expected, "{id}");
    }
}
