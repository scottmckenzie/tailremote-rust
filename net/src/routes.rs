//! Turns HTTP requests into the one WebRTC session the host runs.
use crate::assets::{Asset, asset};
use crate::auth::{Auth, random_hex};
use crate::http::{Request, Response};
use crate::rtc::{
    DelayReport, FIRST_ESTIMATE_BPS, SessionConfig, SessionHandle, encoder_bitrate, start,
};
use protocol::api::{choose_codec, parse_offer, parse_stream_update, stats_json, status_json};
use protocol::media::{Platform, StreamSettings, VideoCodec, VideoStats};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const VIEWER_TIMEOUT: Duration = Duration::from_secs(10);
/// Ended sessions that wait for `reports`. The oldest are forgotten beyond this.
const KEPT_REPORTS: usize = 16;
// Written out, because the client reads these keys and `json!` sorts them.
const AUTH_REQUIRED: &str = r#"{"error":"Authentication required.","authRequired":true}"#;

pub struct SessionReport {
    pub id: String,
    pub alive: bool,
    pub elapsed: Duration,
    pub video: VideoStats,
    pub delay: DelayReport,
    pub formats: Formats,
}

/// What decided the video format of a session.
#[derive(Clone, Debug, Default)]
pub struct Formats {
    /// By the page. It asks for none when it does not care, and for H.265 only where the browser
    /// says that it plays it well.
    pub asked: Option<VideoCodec>,
    /// What the viewer can play.
    pub viewer: Vec<VideoCodec>,
    /// What this PC can encode.
    pub host: Vec<VideoCodec>,
}

pub struct Router {
    platform: Arc<dyn Platform>,
    auth: Auth,
    // Held only for quick bookkeeping, never while a session starts or closes.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    current: Option<Live>,
    ended: VecDeque<SessionReport>,
}

#[derive(Clone)]
struct Live {
    handle: Arc<SessionHandle>,
    formats: Formats,
    /// What `/stream` last set, for the statistics.
    max_bitrate: u32,
}

pub fn router(p: Arc<dyn Platform>, auth: Auth) -> Router {
    Router {
        platform: p,
        auth,
        state: Mutex::default(),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn json_error(status: u16, message: &str) -> Response {
    Response::json(status, json!({ "error": message }).to_string())
}

fn session_closed() -> Response {
    json_error(404, "Session closed")
}

/// What upstream sends when there is nothing to say.
fn done() -> Response {
    Response::json(200, "{}".into())
}

fn report(live: &Live) -> SessionReport {
    let h = &live.handle;
    // `alive` first: a session that has ended no longer changes the rest.
    let alive = h.alive();
    SessionReport {
        id: h.id().to_owned(),
        alive,
        elapsed: h.video_elapsed(),
        video: h.video_stats(),
        delay: h.delay(),
        formats: live.formats.clone(),
    }
}

impl Router {
    pub fn handle(&self, r: &Request) -> Response {
        // Checked before anything else, so that a stranger learns nothing about the paths.
        if let Some(rest) = api_path(&r.path) {
            if !self.auth.allowed(r.header("Cookie")) {
                return Response::json(401, AUTH_REQUIRED.into());
            }
            return self.api(r, rest);
        }
        self.page(r)
    }

    /// The running session, if any, and each session that ended since the last call.
    pub fn reports(&self) -> Vec<SessionReport> {
        let (mut out, current) = {
            let mut state = lock(&self.state);
            let ended: Vec<_> = state.ended.drain(..).collect();
            (ended, state.current.clone())
        };
        if let Some(live) = current {
            let r = report(&live);
            if r.alive {
                out.push(r);
            } else {
                // Whoever takes a session out of `current` files its ended report, so
                // that it is filed once. If a delete or an offer took it first, they do.
                let mut state = lock(&self.state);
                if state
                    .current
                    .as_ref()
                    .is_some_and(|l| l.handle.id() == r.id)
                {
                    let live = state.current.take();
                    drop(state);
                    drop(live);
                    out.push(r);
                }
            }
        }
        out
    }

    fn page(&self, r: &Request) -> Response {
        if r.method != "GET" {
            return Response::error(405, "Method not allowed").header("Allow", "GET");
        }
        let Some(file) = asset(&r.path) else {
            return Response::error(404, "Not found");
        };
        let mut response = Response::new(200)
            .header("Content-Type", file.mime)
            .header("Content-Encoding", "gzip");
        response.body = file.gzip.to_vec();
        // Only the page redeems the token, and a login that works stays as it is.
        if is_index(file)
            && !self.auth.allowed(r.header("Cookie"))
            && let Some(token) = query_value(&r.query, "token")
            && let Some(cookie) = self.auth.redeem(token)
        {
            response = response.header("Set-Cookie", &cookie);
        }
        response
    }

    fn api(&self, r: &Request, rest: &str) -> Response {
        let segments: Vec<_> = rest.strip_prefix('/').unwrap_or("").split('/').collect();
        match (r.method.as_str(), segments.as_slice()) {
            ("GET", ["status"]) => self.status(),
            ("POST", ["offer"]) => self.offer(r),
            ("GET", ["sessions", id, "stats"]) => self.stats(id),
            ("POST", ["sessions", id, "stream"]) => self.stream(id, &r.body),
            ("DELETE", ["sessions", id]) => self.delete(id),
            _ => json_error(404, "Not found"),
        }
    }

    fn status(&self) -> Response {
        let p = &self.platform;
        Response::json(
            200,
            status_json(&p.device_name(), &p.codecs(), &p.displays()),
        )
    }

    fn offer(&self, r: &Request) -> Response {
        let offer = match parse_offer(&r.body) {
            Ok(o) => o,
            Err(e) => return json_error(400, &e),
        };
        if !self
            .platform
            .displays()
            .iter()
            .any(|d| d.id == offer.display_id)
        {
            return json_error(404, "Display unavailable");
        }
        let host = self.platform.codecs();
        let codec = choose_codec(&offer, &host);
        // H.265 is the one that some viewers cannot play.
        let fallback = (codec == VideoCodec::H265 && host.contains(&VideoCodec::H264))
            .then_some(VideoCodec::H264);
        let Ok(id) = random_hex() else {
            return json_error(500, "No session ID");
        };
        let config = SessionConfig {
            id: id.clone(),
            client_id: offer.client_id.clone(),
            local_ip: r.local.ip(),
            settings: StreamSettings {
                display_id: offer.display_id,
                codec,
                fallback,
                fps: offer.fps,
                // What the session will pick for itself, so the encoder does not
                // change bitrate before its first frame.
                start_bitrate: encoder_bitrate(FIRST_ESTIMATE_BPS, offer.max_bitrate),
                show_cursor: offer.show_cursor,
            },
            max_bitrate: offer.max_bitrate,
            viewer_timeout: VIEWER_TIMEOUT,
        };
        // The old session keeps running until the new one has started.
        let (handle, answer) = match start(&offer.sdp, config, self.platform.clone()) {
            Ok(started) => started,
            Err(e) => return json_error(400, &e),
        };
        let new = Live {
            formats: Formats {
                asked: offer.codec.or(offer.preferred),
                viewer: handle.viewer_codecs().to_vec(),
                host,
            },
            handle: Arc::new(handle),
            max_bitrate: offer.max_bitrate,
        };
        // Of two offers at once, each takes the other's session out, so one is left.
        let old = lock(&self.state).current.replace(new);
        if let Some(old) = old {
            self.retire(&old, &offer.client_id);
        }
        Response::json(200, json!({ "sessionID": id, "sdp": answer }).to_string())
    }

    /// Closes the session another viewer is replacing and files its report.
    fn retire(&self, old: &Live, new_client: &str) {
        let handle = &old.handle;
        if handle.alive() {
            // The same viewer reconnecting needs no goodbye; another one does.
            let same = !new_client.is_empty() && handle.client_id() == new_client;
            handle.close((!same).then_some("session-replaced"));
        }
        self.keep(report(old));
    }

    fn keep(&self, r: SessionReport) {
        let mut state = lock(&self.state);
        if state.ended.len() == KEPT_REPORTS {
            state.ended.pop_front();
        }
        state.ended.push_back(r);
    }

    /// The running session with this ID. One that has ended counts as gone.
    fn find(&self, id: &str) -> Option<(Arc<SessionHandle>, u32)> {
        let state = lock(&self.state);
        let live = state.current.as_ref()?;
        (live.handle.id() == id && live.handle.alive())
            .then(|| (live.handle.clone(), live.max_bitrate))
    }

    fn stats(&self, id: &str) -> Response {
        let Some((handle, max_bitrate)) = self.find(id) else {
            return session_closed();
        };
        Response::json(200, stats_json(&handle.video_stats(), max_bitrate))
    }

    fn stream(&self, id: &str, body: &[u8]) -> Response {
        let Some((handle, _)) = self.find(id) else {
            return session_closed();
        };
        let update = match parse_stream_update(body) {
            Ok(u) => u,
            Err(e) => return json_error(400, &e),
        };
        if let Some(limit) = update.max_bitrate {
            let mut state = lock(&self.state);
            if let Some(live) = state.current.as_mut().filter(|l| l.handle.id() == id) {
                live.max_bitrate = limit;
            }
        }
        handle.update(update);
        done()
    }

    fn delete(&self, id: &str) -> Response {
        let taken = {
            let mut state = lock(&self.state);
            let running = state
                .current
                .as_ref()
                .is_some_and(|l| l.handle.id() == id && l.handle.alive());
            if running { state.current.take() } else { None }
        };
        let Some(live) = taken else {
            return session_closed();
        };
        live.handle.close(None);
        self.keep(report(&live));
        done()
    }
}

/// What follows `/api`, if the path is under it.
fn api_path(path: &str) -> Option<&str> {
    path.strip_prefix("/api")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The page is whatever `asset` returns for `/index.html`, which several paths share.
fn is_index(file: Asset) -> bool {
    asset("/index.html").is_some_and(|i| std::ptr::eq(i.gzip, file.gzip))
}

fn query_value<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}
