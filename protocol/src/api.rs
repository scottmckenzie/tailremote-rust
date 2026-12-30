//! JSON bodies the browser sends and the host replies with. Rules follow
//! upstream's HostSessionRoutes.cpp so the unmodified web client keeps working.

use crate::media::{DisplayInfo, VideoCodec, VideoStats};
use serde::Serialize;
use serde_json::{Map, Value};

const DEFAULT_BITRATE: u32 = 50_000_000;
const INVALID_BODY: &str = "Invalid JSON body";

#[derive(Clone, Debug)]
pub struct Offer {
    pub sdp: String,
    pub display_id: String,
    pub fps: u32,
    pub max_bitrate: u32,
    pub codec: Option<VideoCodec>,
    pub preferred: Option<VideoCodec>,
    pub show_cursor: bool,
    pub client_id: String,
}

#[derive(Debug, PartialEq)]
pub struct StreamUpdate {
    pub fps: Option<u32>,
    pub max_bitrate: Option<u32>,
    pub show_cursor: Option<bool>,
}

fn frame_rate(v: Option<&Value>) -> Result<u32, String> {
    match v.and_then(Value::as_u64) {
        Some(f @ (30 | 60 | 90 | 120)) => Ok(f as u32),
        _ => Err("Unsupported frame rate".into()),
    }
}

/// Bits per second. Missing or null means the default; only integers are valid.
fn bitrate_limit(body: &Map<String, Value>) -> Result<u32, String> {
    let mbps = match body.get("maxBitrateMbps") {
        None | Some(Value::Null) => return Ok(DEFAULT_BITRATE),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from)),
        Some(_) => None,
    };
    let mbps = mbps.ok_or("Expected an integer bitrate limit")?;
    Ok(mbps.clamp(1, 50) as u32 * 1_000_000)
}

fn codec(v: Option<&Value>) -> Option<VideoCodec> {
    match v?.as_str()? {
        "H264" => Some(VideoCodec::H264),
        "H265" => Some(VideoCodec::H265),
        _ => None,
    }
}

fn object(body: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(body).map_err(|_| INVALID_BODY.to_string())
}

pub fn parse_offer(body: &[u8]) -> Result<Offer, String> {
    let Value::Object(m) = object(body)? else {
        return Err("Expected an offer object".into());
    };
    let fps = frame_rate(m.get("fps"))?;
    let max_bitrate = bitrate_limit(&m)?;
    let text = |k: &str| m.get(k).and_then(Value::as_str);
    let display_id = text("displayID").ok_or("Missing displayID")?.to_string();
    let sdp = text("sdp").ok_or("Missing sdp")?.to_string();
    let client_id = text("clientId")
        .unwrap_or_default()
        .trim_matches([' ', '\t', '\r', '\n'])
        .chars()
        .take(64)
        .collect();
    Ok(Offer {
        sdp,
        display_id,
        fps,
        max_bitrate,
        codec: codec(m.get("codec")),
        preferred: codec(m.get("preferredCodec")),
        show_cursor: m
            .get("showCursor")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        client_id,
    })
}

pub fn parse_stream_update(body: &[u8]) -> Result<StreamUpdate, String> {
    let Value::Object(m) = object(body)? else {
        return Err(INVALID_BODY.into());
    };
    let fps = match m.get("fps") {
        None | Some(Value::Null) => None,
        v => Some(frame_rate(v)?),
    };
    let max_bitrate = match m.get("updateBitrate") {
        Some(Value::Bool(true)) => Some(bitrate_limit(&m)?),
        _ => None,
    };
    Ok(StreamUpdate {
        fps,
        max_bitrate,
        show_cursor: m.get("showCursor").and_then(Value::as_bool),
    })
}

/// The requested codec if the host has it, else H.264, else whatever the host has.
pub fn choose_codec(o: &Offer, host: &[VideoCodec]) -> VideoCodec {
    let wanted = o.codec.or(o.preferred).unwrap_or(VideoCodec::H264);
    if host.contains(&wanted) || host.is_empty() && wanted == VideoCodec::H264 {
        wanted
    } else if host.contains(&VideoCodec::H264) || host.is_empty() {
        VideoCodec::H264
    } else {
        host[0]
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DisplayJson<'a> {
    id: &'a str,
    name: &'a str,
    width: u32,
    height: u32,
    pixel_width: u32,
    pixel_height: u32,
    refresh_rate: u32,
    primary: bool,
    is_virtual: bool,
    gpu: &'a str,
    hdr: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusJson<'a> {
    name: &'a str,
    platform: &'static str,
    device_type: &'static str,
    same_device: bool,
    local_settings: bool,
    screen_recording: bool,
    accessibility: bool,
    display_modes: bool,
    virtual_displays: bool,
    codecs: Vec<&'static str>,
    displays: Vec<DisplayJson<'a>>,
}

pub fn status_json(name: &str, codecs: &[VideoCodec], displays: &[DisplayInfo]) -> String {
    let status = StatusJson {
        name,
        platform: "windows",
        device_type: "desktop",
        same_device: false,
        local_settings: false,
        screen_recording: true,
        accessibility: true,
        display_modes: false,
        virtual_displays: false,
        codecs: codecs.iter().map(|c| c.as_str()).collect(),
        displays: displays
            .iter()
            .map(|d| DisplayJson {
                id: &d.id,
                name: &d.name,
                width: d.width,
                height: d.height,
                pixel_width: d.pixel_width,
                pixel_height: d.pixel_height,
                refresh_rate: d.refresh_rate,
                primary: d.primary,
                is_virtual: false,
                gpu: &d.gpu,
                hdr: false,
            })
            .collect(),
    };
    // Plain structs of strings and numbers always serialize.
    serde_json::to_string(&status).unwrap_or_default()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatsJson<'a> {
    encoder_implementation: &'a str,
    power_efficient_encoder: bool,
    frames_encoded: u64,
    frame_width: u32,
    frame_height: u32,
    target_bitrate: u32,
    max_bitrate: u32,
    capture_fps: u32,
    hdr: bool,
    total_encode_time: f64,
    error: &'a str,
}

pub fn stats_json(v: &VideoStats, max_bitrate: u32) -> String {
    let stats = StatsJson {
        encoder_implementation: &v.backend,
        power_efficient_encoder: v.hardware,
        frames_encoded: v.frames_encoded,
        frame_width: v.width,
        frame_height: v.height,
        target_bitrate: v.target_bitrate,
        max_bitrate,
        capture_fps: v.fps,
        hdr: false,
        total_encode_time: v.encode_seconds,
        error: &v.error,
    };
    serde_json::to_string(&stats).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{DisplayInfo, VideoCodec::*, VideoStats};
    use serde_json::{Value, json};

    fn offer(v: Value) -> Result<Offer, String> {
        parse_offer(v.to_string().as_bytes())
    }

    fn base() -> Value {
        json!({"sdp": "v=0", "displayID": "d1", "fps": 60})
    }

    #[test]
    fn real_client_offer() {
        let body = br#"{"sdp":"v=0\r\n","displayID":"\\\\.\\DISPLAY1","fps":120,"audio":false,
            "showCursor":true,"clientId":"  abc-123 ","preferredCodec":"H265","hevcLevel":"5.1",
            "maxWidth":3840,"maxHeight":2160}"#;
        let o = parse_offer(body).unwrap();
        assert_eq!(o.sdp, "v=0\r\n");
        assert_eq!(o.display_id, "\\\\.\\DISPLAY1");
        assert_eq!(o.fps, 120);
        assert_eq!(o.max_bitrate, 50_000_000);
        assert_eq!(o.codec, None);
        assert_eq!(o.preferred, Some(H265));
        assert!(o.show_cursor);
        assert_eq!(o.client_id, "abc-123");
    }

    #[test]
    fn offer_defaults() {
        let o = offer(base()).unwrap();
        assert!(!o.show_cursor);
        assert_eq!(o.client_id, "");
        assert_eq!((o.codec, o.preferred), (None, None));
        let o = offer(
            json!({"sdp":"x","displayID":"d","fps":30,"showCursor":"yes","clientId":5,
            "codec":"VP9","preferredCodec":7}),
        )
        .unwrap();
        assert!(!o.show_cursor);
        assert_eq!(o.client_id, "");
        assert_eq!((o.codec, o.preferred), (None, None));
        let o = offer(json!({"sdp":"x","displayID":"d","fps":30,"codec":"H264"})).unwrap();
        assert_eq!(o.codec, Some(H264));
    }

    #[test]
    fn offer_bitrate() {
        let with = |b: Value| {
            let mut v = base();
            v["maxBitrateMbps"] = b;
            offer(v).map(|o| o.max_bitrate)
        };
        assert_eq!(with(Value::Null), Ok(50_000_000));
        assert_eq!(with(json!(3)), Ok(3_000_000));
        assert_eq!(with(json!(900)), Ok(50_000_000));
        assert_eq!(with(json!(0)), Ok(1_000_000));
        assert_eq!(with(json!(-4)), Ok(1_000_000));
        assert_eq!(with(json!(u64::MAX)), Ok(50_000_000));
        for bad in [json!(2.5), json!("3"), json!(true), json!([3])] {
            assert_eq!(with(bad), Err("Expected an integer bitrate limit".into()));
        }
    }

    #[test]
    fn offer_errors() {
        let e = |b: &[u8]| parse_offer(b).unwrap_err();
        assert_eq!(e(b""), "Invalid JSON body");
        assert_eq!(e(b"{"), "Invalid JSON body");
        for b in [&b"[]"[..], b"3", b"null", b"\"x\""] {
            assert_eq!(e(b), "Expected an offer object");
        }
        for fps in [json!(0), json!(45), json!(60.0), json!("60"), json!(null)] {
            let mut v = base();
            v["fps"] = fps;
            assert_eq!(offer(v).unwrap_err(), "Unsupported frame rate");
        }
        for fps in [30, 60, 90, 120] {
            let mut v = base();
            v["fps"] = json!(fps);
            assert_eq!(offer(v).unwrap().fps, fps);
        }
        assert_eq!(e(br#"{"sdp":"x","fps":60}"#), "Missing displayID");
        assert_eq!(
            e(br#"{"sdp":"x","displayID":3,"fps":60}"#),
            "Missing displayID"
        );
        assert_eq!(e(br#"{"displayID":"d","fps":60}"#), "Missing sdp");
        assert_eq!(e(br#"{"sdp":1,"displayID":"d","fps":60}"#), "Missing sdp");
        // Checked in listed order: fps, then bitrate, then displayID, then sdp.
        assert_eq!(e(b"{}"), "Unsupported frame rate");
        assert_eq!(
            e(br#"{"fps":60,"maxBitrateMbps":"x"}"#),
            "Expected an integer bitrate limit"
        );
        assert_eq!(e(br#"{"fps":60}"#), "Missing displayID");
    }

    #[test]
    fn client_id_trim_and_cut() {
        let id = |s: &str| {
            let mut v = base();
            v["clientId"] = json!(s);
            offer(v).unwrap().client_id
        };
        assert_eq!(id(" \t\r\nabc \n"), "abc");
        assert_eq!(id("   "), "");
        assert_eq!(id(&"a".repeat(64)), "a".repeat(64));
        assert_eq!(id(&"a".repeat(80)), "a".repeat(64));
        // 64 characters, not bytes, and never half of one.
        let long = "é".repeat(70);
        assert_eq!(id(&long), "é".repeat(64));
    }

    #[test]
    fn stream_update() {
        let u = |b: &[u8]| parse_stream_update(b);
        assert_eq!(
            u(b"{}").unwrap(),
            StreamUpdate {
                fps: None,
                max_bitrate: None,
                show_cursor: None
            }
        );
        assert_eq!(
            u(br#"{"fps":90,"showCursor":false}"#).unwrap(),
            StreamUpdate {
                fps: Some(90),
                max_bitrate: None,
                show_cursor: Some(false)
            }
        );
        assert_eq!(u(br#"{"fps":null}"#).unwrap().fps, None);
        assert_eq!(u(br#"{"showCursor":1}"#).unwrap().show_cursor, None);
        // Bitrate only counts when updateBitrate is true.
        assert_eq!(u(br#"{"maxBitrateMbps":5}"#).unwrap().max_bitrate, None);
        assert_eq!(
            u(br#"{"maxBitrateMbps":5,"updateBitrate":false}"#)
                .unwrap()
                .max_bitrate,
            None
        );
        assert_eq!(
            u(br#"{"maxBitrateMbps":5,"updateBitrate":"true"}"#)
                .unwrap()
                .max_bitrate,
            None
        );
        assert_eq!(
            u(br#"{"maxBitrateMbps":5,"updateBitrate":true}"#)
                .unwrap()
                .max_bitrate,
            Some(5_000_000)
        );
        assert_eq!(
            u(br#"{"updateBitrate":true}"#).unwrap().max_bitrate,
            Some(50_000_000)
        );
        // Invalid values are errors only when they are looked at.
        assert_eq!(u(br#"{"maxBitrateMbps":"x"}"#).unwrap().max_bitrate, None);
        assert_eq!(
            u(br#"{"updateBitrate":true,"maxBitrateMbps":1.5}"#).unwrap_err(),
            "Expected an integer bitrate limit"
        );
        assert_eq!(u(br#"{"fps":61}"#).unwrap_err(), "Unsupported frame rate");
        assert_eq!(u(b"nope").unwrap_err(), "Invalid JSON body");
        assert_eq!(u(b"[1]").unwrap_err(), "Invalid JSON body");
        assert_eq!(u(b"7").unwrap_err(), "Invalid JSON body");
    }

    fn o(
        codec: Option<crate::media::VideoCodec>,
        preferred: Option<crate::media::VideoCodec>,
    ) -> Offer {
        Offer {
            sdp: String::new(),
            display_id: String::new(),
            fps: 60,
            max_bitrate: 1,
            codec,
            preferred,
            show_cursor: false,
            client_id: String::new(),
        }
    }

    #[test]
    fn codec_choice() {
        let both = [H265, H264];
        assert_eq!(choose_codec(&o(None, None), &both), H264);
        assert_eq!(choose_codec(&o(None, Some(H265)), &both), H265);
        assert_eq!(choose_codec(&o(Some(H265), Some(H264)), &both), H265);
        assert_eq!(choose_codec(&o(Some(H264), Some(H265)), &both), H264);
        // Not supported by the host.
        assert_eq!(choose_codec(&o(Some(H265), None), &[H264]), H264);
        assert_eq!(choose_codec(&o(None, Some(H265)), &[H264]), H264);
        assert_eq!(choose_codec(&o(None, None), &[H265]), H265);
        assert_eq!(choose_codec(&o(Some(H264), None), &[H265]), H265);
        assert_eq!(choose_codec(&o(Some(H265), None), &[]), H264);
    }

    #[test]
    fn status() {
        let d = DisplayInfo {
            id: "\\\\.\\DISPLAY1".into(),
            name: "Main".into(),
            width: 1920,
            height: 1080,
            pixel_width: 3840,
            pixel_height: 2160,
            refresh_rate: 144,
            primary: true,
            gpu: "GPU".into(),
        };
        let v: Value = serde_json::from_str(&status_json("PC", &[H265, H264], &[d])).unwrap();
        assert_eq!(
            v,
            json!({
                "name": "PC", "platform": "windows", "deviceType": "desktop",
                "sameDevice": false, "localSettings": false, "screenRecording": true,
                "accessibility": true, "displayModes": false, "virtualDisplays": false,
                "codecs": ["H265", "H264"],
                "displays": [{
                    "id": "\\\\.\\DISPLAY1", "name": "Main", "width": 1920, "height": 1080,
                    "pixelWidth": 3840, "pixelHeight": 2160, "refreshRate": 144,
                    "primary": true, "isVirtual": false, "gpu": "GPU", "hdr": false
                }]
            })
        );
        let v: Value = serde_json::from_str(&status_json("PC", &[], &[])).unwrap();
        assert_eq!(v["codecs"], json!([]));
        assert_eq!(v["displays"], json!([]));
    }

    #[test]
    fn stats() {
        let s = VideoStats {
            backend: "h264_mf_hw".into(),
            at_once: 1,
            hardware: true,
            capture: "dxgi".into(),
            graphics_priority: "high".into(),
            codec: Some(VideoCodec::H264),
            frames_encoded: 5_000_000_000,
            frames_dropped: 3,
            width: 1920,
            height: 1080,
            target_bitrate: 8_000_000,
            fps: 59,
            encode_seconds: 1.5,
            error: "boom".into(),
        };
        let v: Value = serde_json::from_str(&stats_json(&s, 20_000_000)).unwrap();
        assert_eq!(
            v,
            json!({
                "encoderImplementation": "h264_mf_hw", "powerEfficientEncoder": true,
                "framesEncoded": 5_000_000_000u64, "frameWidth": 1920, "frameHeight": 1080,
                "targetBitrate": 8_000_000, "maxBitrate": 20_000_000, "captureFps": 59,
                "hdr": false, "totalEncodeTime": 1.5, "error": "boom"
            })
        );
        let v: Value = serde_json::from_str(&stats_json(&VideoStats::default(), 1)).unwrap();
        assert_eq!(v["powerEfficientEncoder"], false);
        assert_eq!(v["error"], "");
    }
}
