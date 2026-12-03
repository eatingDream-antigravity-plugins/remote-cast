use crate::cdp::capture::ensure_screencast;
use crate::cdp::client::CdpClient;
use crate::cdp::screenshot::capture_fallback_frame;
use crate::i18n::current_lang;
use crate::stream::dedup::{hash_tabs, is_target_gone_error};
use crate::stream::profiles::{resolve_profile, TabInfo};
use chrono::Utc;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub(crate) struct ScreencastFields<'a> {
    pub(crate) session_id: Option<&'a str>,
    pub(crate) ack_session_id: Option<i64>,
    pub(crate) data: Option<&'a str>,
    pub(crate) vw: u32,
    pub(crate) vh: u32,
    pub(crate) sx: f64,
    pub(crate) sy: f64,
}

impl<'a> ScreencastEnvelope<'a> {
    pub(crate) fn fields(&'a self) -> ScreencastFields<'a> {
        let params = self.params.as_ref();
        let meta = params.and_then(|p| p.metadata.as_ref());
        ScreencastFields {
            session_id: self.session_id.as_deref(),
            ack_session_id: params.and_then(|p| p.ack_session_id),
            data: params.and_then(|p| p.data.as_deref()),
            vw: meta
                .and_then(|m| m.device_width)
                .map(|n| n.round() as u32)
                .filter(|&n| n > 0)
                .unwrap_or(1280),
            vh: meta
                .and_then(|m| m.device_height)
                .map(|n| n.round() as u32)
                .filter(|&n| n > 0)
                .unwrap_or(800),
            sx: meta.and_then(|m| m.scroll_offset_x).unwrap_or(0.0),
            sy: meta.and_then(|m| m.scroll_offset_y).unwrap_or(0.0),
        }
    }
}

pub(crate) fn extract_screencast_value<'a>(msg: &'a Value) -> ScreencastFields<'a> {
    let params = msg.get("params");
    let meta = params.and_then(|p| p.get("metadata"));
    ScreencastFields {
        session_id: msg.get("sessionId").and_then(Value::as_str),
        ack_session_id: params
            .and_then(|p| p.get("sessionId"))
            .and_then(Value::as_i64),
        data: params.and_then(|p| p.get("data")).and_then(Value::as_str),
        vw: meta
            .and_then(|m| m.get("deviceWidth"))
            .and_then(Value::as_f64)
            .map(|n| n.round() as u32)
            .filter(|&n| n > 0)
            .unwrap_or(1280),
        vh: meta
            .and_then(|m| m.get("deviceHeight"))
            .and_then(Value::as_f64)
            .map(|n| n.round() as u32)
            .filter(|&n| n > 0)
            .unwrap_or(800),
        sx: meta
            .and_then(|m| m.get("scrollOffsetX"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        sy: meta
            .and_then(|m| m.get("scrollOffsetY"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    }
}

pub const BOOT_SNAPSHOT_MAX_DATA_URL_CHARS: usize = 120_000;

/// Deserializes `Option<Cow<'de, str>>` borrowing directly from the JSON input buffer whenever
/// the string has no escape sequences (true for 100% of base64 frames), eliminating the
/// owned-`String` allocation performed by serde's default `Deserialize for Cow<str>`.
fn deserialize_opt_cow_str<'de, D>(deserializer: D) -> Result<Option<Cow<'de, str>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptCowVisitor;
    impl<'de> Visitor<'de> for OptCowVisitor {
        type Value = Option<Cow<'de, str>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional string")
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_str(self)
        }
        fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v)))
        }
    }
    deserializer.deserialize_option(OptCowVisitor)
}

#[derive(Deserialize)]
pub(crate) struct ScreencastEnvelope<'a> {
    #[serde(default)]
    pub(crate) id: Option<u64>,
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow_str")]
    pub(crate) method: Option<Cow<'a, str>>,
    #[serde(
        default,
        borrow,
        rename = "sessionId",
        deserialize_with = "deserialize_opt_cow_str"
    )]
    pub(crate) session_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) params: Option<ScreencastParams<'a>>,
}

#[derive(Deserialize)]
pub(crate) struct ScreencastParams<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_opt_cow_str")]
    pub(crate) data: Option<Cow<'a, str>>,
    #[serde(default, rename = "sessionId")]
    pub(crate) ack_session_id: Option<i64>,
    #[serde(default)]
    pub(crate) metadata: Option<ScreencastMeta>,
}

#[derive(Deserialize)]
pub(crate) struct ScreencastMeta {
    #[serde(default, rename = "deviceWidth")]
    pub(crate) device_width: Option<f64>,
    #[serde(default, rename = "deviceHeight")]
    pub(crate) device_height: Option<f64>,
    #[serde(default, rename = "scrollOffsetX")]
    pub(crate) scroll_offset_x: Option<f64>,
    #[serde(default, rename = "scrollOffsetY")]
    pub(crate) scroll_offset_y: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct CdpError {
    pub message: String,
    pub cdp_code: Option<i64>,
    pub method: Option<String>,
}

impl CdpError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            cdp_code: None,
            method: None,
        }
    }

    pub fn is_target_gone(&self) -> bool {
        is_target_gone_error(&self.message, self.cdp_code)
    }
}

impl std::fmt::Display for CdpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(m) = &self.method {
            write!(f, "{m}: {}", self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

#[derive(Debug)]
pub struct FrameRecord {
    pub seq: u64,
    pub target_id: String,
    pub hash: String,
    pub image_data_url: String,
    pub(crate) is_safe_image_url: bool,
    pub image_bytes: usize,
    pub crisp: bool,
    pub format: &'static str,
    pub viewport_width: u32,
    pub viewport_height: u32,
}

/// Zero-clone relay reply carrying metadata JSON alongside an optional `Arc<FrameRecord>`
/// so `daemon.rs` streams `imageDataUrl` directly to `BufWriter<UnixStream>` without
/// cloning the base64 frame into `serde_json::Value`.
pub struct FrameReply {
    pub meta: Value,
    pub image_frame: Option<Arc<FrameRecord>>,
}

impl FrameReply {
    pub fn meta_only(meta: Value) -> Self {
        Self {
            meta,
            image_frame: None,
        }
    }

    pub fn with_frame(meta: Value, frame: Arc<FrameRecord>) -> Self {
        Self {
            meta,
            image_frame: Some(frame),
        }
    }

    pub fn into_value(mut self) -> Value {
        if let Some(frame) = self.image_frame {
            self.meta["imageDataUrl"] = json!(frame.image_data_url.as_str());
        }
        self.meta
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JsDialogInfo {
    pub target_id: String,
    #[serde(rename = "type")]
    pub dialog_type: String,
    pub message: String,
    pub default_prompt: String,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PollFrameParams {
    pub target_id: Option<String>,
    #[serde(default)]
    pub since_seq: u64,
    #[serde(default)]
    pub last_frame_hash: String,
    #[serde(default)]
    pub known_tabs_hash: String,
    #[serde(default = "default_quality_preset")]
    pub quality_preset: String,
    #[serde(default)]
    pub rtt_ms: f64,
    #[serde(default = "default_wait_ms")]
    pub wait_ms: u64,
    #[serde(default)]
    pub force_refresh: bool,
}

fn default_quality_preset() -> String {
    "auto".to_string()
}

fn default_wait_ms() -> u64 {
    350
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputBatchParams {
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default, rename = "targetEpoch")]
    pub target_epoch: Option<u64>,
    #[serde(default)]
    pub events: Vec<InputEvent>,
    #[serde(default)]
    pub include_frame: bool,
    #[serde(default)]
    pub since_seq: u64,
    #[serde(default)]
    pub last_frame_hash: String,
    #[serde(default)]
    pub known_tabs_hash: String,
    #[serde(default = "default_quality_preset")]
    pub quality_preset: String,
    #[serde(default)]
    pub rtt_ms: f64,
}

impl Default for InputBatchParams {
    fn default() -> Self {
        Self {
            target_id: None,
            target_epoch: None,
            events: Vec::new(),
            include_frame: false,
            since_seq: 0,
            last_frame_hash: String::new(),
            known_tabs_hash: String::new(),
            quality_preset: default_quality_preset(),
            rtt_ms: 0.0,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct InputEvent {
    pub action: String,
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub button: Option<String>,
    #[serde(default)]
    pub buttons: Option<u8>,
    #[serde(default)]
    pub click_count: Option<u8>,
    #[serde(default)]
    pub modifiers: Option<i32>,
    #[serde(default)]
    pub delta_x: Option<f64>,
    #[serde(default)]
    pub delta_y: Option<f64>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub press_enter: Option<bool>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub repeat: Option<u8>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub accept: Option<bool>,
    #[serde(default)]
    pub prompt_text: Option<String>,
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl CdpClient {
    pub fn status_snapshot(&self, relay_pid: u32, relay_version: &str) -> Value {
        let port_file = self.public_port_file();
        let chrome_ready = port_file["valid"].as_bool().unwrap_or(false);
        let (connected, connecting, connection_mode, remote_port) = {
            let tr = self.transport_state.lock().unwrap();
            (
                tr.is_open(),
                tr.connecting,
                tr.connection_mode(),
                tr.active_remote_port(),
            )
        };
        let (paused, pause_epoch, no_tabs, active_tid, dialog, epoch) = {
            let ts = self.tabs.lock().unwrap();
            (
                connected && ts.paused,
                ts.pause_epoch,
                connected && ts.cached_tabs.is_empty() && ts.active_target_id.is_none(),
                ts.active_target_id.clone(),
                if connected {
                    ts.active_dialog_value()
                } else {
                    Value::Null
                },
                ts.tab_epoch,
            )
        };
        let (idle_paused, has_cached_frame, profile, deduped_frames) = {
            let cap = self.capture.lock().unwrap();
            (
                connected && cap.screencast_idle_paused,
                cap.latest_frame.is_some(),
                cap.screencast_profile.clone(),
                cap.deduped_frames,
            )
        };

        json!({
            "hostname": "localhost",
            "locale": current_lang().as_str(),
            "connected": connected,
            "connectionMode": connection_mode,
            "remotePort": remote_port,
            "connecting": connecting,
            "paused": paused,
            "pauseEpoch": pause_epoch,
            "screencastPausedIdle": idle_paused,
            "noTabs": no_tabs,
            "chromeReady": chrome_ready,
            "portFile": port_file,
            "activeTargetId": active_tid,
            "dialog": dialog,
            "epoch": epoch,
            "hasCachedFrame": has_cached_frame,
            "qualityProfile": profile,
            "dedupedFrames": deduped_frames,
            "relayVersion": relay_version,
            "relayPid": relay_pid,
            "checkedAt": now_iso(),
        })
    }

    /// Builds a zero-side-effect boot snapshot for SWR HTML injection.
    /// Never downgrades or restarts an already-active high/medium screencast.
    pub fn boot_snapshot(
        self: &Arc<Self>,
        relay_pid: u32,
        relay_version: &str,
        quality_preset: Option<&str>,
        rtt_ms: f64,
    ) -> Value {
        let connection_mode = self.connection_mode();
        let remote_port = self.connected_remote_port();
        let connected = connection_mode.is_some();
        let (paused, pause_epoch, tabs, active_tid, epoch, dialog) = {
            let ts = self.tabs.lock().unwrap();
            (
                connected && ts.paused,
                ts.pause_epoch,
                if connected {
                    ts.cached_tabs.clone()
                } else {
                    Vec::new()
                },
                ts.active_target_id.clone(),
                ts.tab_epoch,
                if connected {
                    ts.active_dialog_value()
                } else {
                    Value::Null
                },
            )
        };
        let (idle_paused, frame, crisp, profile, has_active_sc) = {
            let cap = self.capture.lock().unwrap();
            let f = connected.then(|| {
                cap.latest_frame
                    .as_ref()
                    .filter(|f| active_tid.as_deref() == Some(f.target_id.as_str()))
                    .cloned()
            });
            (
                connected && cap.screencast_idle_paused,
                f.flatten(),
                cap.latest_frame_is_crisp(),
                cap.screencast_profile
                    .clone()
                    .unwrap_or_else(|| "low".into()),
                cap.screencast_target_id.is_some(),
            )
        };

        if connected && !paused && !idle_paused && !tabs.is_empty() && !has_active_sc {
            self.warm_in_background(quality_preset.map(String::from), rtt_ms);
        }

        let embedded_frame = frame
            .as_ref()
            .filter(|f| f.image_data_url.len() <= BOOT_SNAPSHOT_MAX_DATA_URL_CHARS);
        let tab_meta = active_tid
            .as_deref()
            .and_then(|id| tabs.iter().find(|t| t.target_id == id));
        let port_file = self.public_port_file();
        let chrome_ready = port_file["valid"].as_bool().unwrap_or(false);

        json!({
            "hostname": "localhost",
            "locale": current_lang().as_str(),
            "connected": connected,
            "connectionMode": connection_mode,
            "remotePort": remote_port,
            "connecting": self.is_connecting(),
            "paused": paused,
            "pauseEpoch": pause_epoch,
            "screencastPausedIdle": idle_paused,
            "noTabs": connected && tabs.is_empty() && active_tid.is_none(),
            "chromeReady": chrome_ready,
            "portFile": port_file,
            "activeTargetId": active_tid,
            "dialog": dialog,
            "epoch": epoch,
            "tabs": tabs,
            "tabsHash": hash_tabs(&tabs),
            "page": {
                "title": tab_meta.map(|t| t.title.as_str()).unwrap_or(""),
                "url": tab_meta.map(|t| t.url.as_str()).unwrap_or(""),
                "viewportWidth": frame.as_ref().map(|f| f.viewport_width).unwrap_or(1280),
                "viewportHeight": frame.as_ref().map(|f| f.viewport_height).unwrap_or(800),
            },
            "changed": embedded_frame.is_some(),
            "unchanged": embedded_frame.is_none(),
            "seq": embedded_frame.map(|f| f.seq).unwrap_or(0),
            "frameHash": embedded_frame.map(|f| f.hash.as_str()).unwrap_or(""),
            "imageDataUrl": embedded_frame.map(|f| f.image_data_url.as_str()).unwrap_or(""),
            "imageBytes": embedded_frame.map(|f| f.image_bytes).unwrap_or(0),
            "crisp": frame.is_some() && crisp,
            "format": frame.as_ref().map(|f| f.format),
            "qualityApplied": profile,
            "relayVersion": relay_version,
            "relayPid": relay_pid,
            "checkedAt": now_iso(),
        })
    }
}

pub(crate) struct FrameSnapshotMeta {
    pub(crate) connection_mode: Option<&'static str>,
    pub(crate) remote_port: Option<u16>,
    pub(crate) active: Option<String>,
    pub(crate) epoch: u64,
    pub(crate) paused: bool,
    pub(crate) pause_epoch: u64,
    pub(crate) dialog: Value,
    pub(crate) popup_switched: bool,
    pub(crate) frame: Option<Arc<FrameRecord>>,
    pub(crate) crisp: bool,
    pub(crate) idle_paused: bool,
    pub(crate) captured_at: Option<String>,
}

pub(crate) fn read_frame_snapshot(client: &Arc<CdpClient>) -> FrameSnapshotMeta {
    let connection_mode = client.connection_mode();
    let remote_port = client.connected_remote_port();
    let mut ts = client.tabs.lock().unwrap();
    let active = ts
        .active_target_id
        .clone()
        .filter(|_| connection_mode.is_some());
    let dialog = ts.active_dialog_value();
    let popup_switched = active
        .as_deref()
        .is_some_and(|id| ts.take_popup_switched(id));
    let cap = client.capture.lock().unwrap();
    let frame = cap
        .latest_frame
        .as_ref()
        .filter(|f| active.as_deref() == Some(f.target_id.as_str()))
        .cloned();
    let captured_at = frame.as_ref().map(|_| cap.latest_frame_captured_at.clone());
    let crisp = frame.is_some() && cap.latest_frame_is_crisp();
    FrameSnapshotMeta {
        connection_mode,
        remote_port,
        active,
        epoch: ts.tab_epoch,
        paused: ts.paused,
        pause_epoch: ts.pause_epoch,
        dialog,
        popup_switched,
        frame,
        crisp,
        idle_paused: cap.screencast_idle_paused,
        captured_at,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_frame_fields(
    resp: &mut Value,
    snap: FrameSnapshotMeta,
    tabs: &[TabInfo],
    since_seq: u64,
    last_frame_hash: &str,
    known_tabs_hash: &str,
    force_refresh: bool,
    force_include_tabs: bool,
    profile_name: &str,
) -> Option<Arc<FrameRecord>> {
    let same_hash = snap
        .frame
        .as_ref()
        .is_some_and(|f| !last_frame_hash.is_empty() && f.hash == last_frame_hash);
    let diff_hash = snap
        .frame
        .as_ref()
        .is_some_and(|f| !last_frame_hash.is_empty() && f.hash != last_frame_hash);
    let changed = snap
        .frame
        .as_ref()
        .is_some_and(|f| !same_hash && (force_refresh || f.seq > since_seq || diff_hash));

    let t_hash = hash_tabs(tabs);
    let include_tabs =
        force_include_tabs || known_tabs_hash.is_empty() || known_tabs_hash != t_hash;
    let tab_meta = tabs
        .iter()
        .find(|t| snap.active.as_deref() == Some(t.target_id.as_str()));

    resp["connectionMode"] = json!(snap.connection_mode);
    resp["remotePort"] = json!(snap.remote_port);
    resp["activeTargetId"] = json!(snap.active);
    resp["epoch"] = json!(snap.epoch);
    resp["dialog"] = snap.dialog;
    resp["crisp"] = json!(snap.crisp);
    resp["format"] = json!(snap.frame.as_ref().map(|f| f.format));
    resp["screencastPausedIdle"] = json!(snap.idle_paused);
    resp["tabsHash"] = json!(t_hash);
    resp["page"] = json!({
        "title": tab_meta.map(|t| t.title.as_str()).unwrap_or(""),
        "url": tab_meta.map(|t| t.url.as_str()).unwrap_or(""),
        "viewportWidth": snap.frame.as_ref().map(|f| f.viewport_width).unwrap_or(1280),
        "viewportHeight": snap.frame.as_ref().map(|f| f.viewport_height).unwrap_or(800),
    });
    resp["changed"] = json!(changed);
    resp["unchanged"] = json!(!changed);
    resp["seq"] = json!(snap.frame.as_ref().map(|f| f.seq).unwrap_or(since_seq));
    resp["frameHash"] = json!(snap.frame.as_ref().map(|f| f.hash.as_str()).unwrap_or(""));
    resp["imageBytes"] = json!(if changed {
        snap.frame.as_ref().map(|f| f.image_bytes).unwrap_or(0)
    } else {
        0
    });
    resp["qualityApplied"] = json!(profile_name);
    resp["capturedAt"] = json!(snap.captured_at.unwrap_or_else(now_iso));
    if include_tabs {
        resp["tabs"] = json!(tabs);
    }
    if snap.popup_switched {
        resp["popupSwitched"] = json!(true);
    }
    if changed {
        snap.frame
    } else {
        if snap.crisp {
            resp["imageDataUrl"] = json!("");
        }
        None
    }
}

/// Piggybacks the post-input frame onto `chrome_stream_input` (`<= 45ms` wait budget) so
/// `maxInFlight = 1` Remote Control sessions paint interactive clicks/scrolls in 1 WAN RTT.
pub(crate) fn piggyback_post_input_frame_reply(
    client: &Arc<CdpClient>,
    resp: &mut Value,
    params: &InputBatchParams,
    pre_input_seq: u64,
    tabs: &[TabInfo],
    force_include_tabs: bool,
) -> Option<Arc<FrameRecord>> {
    if !params.include_frame || !client.is_connected() || client.is_paused() {
        return None;
    }
    let active_tid = resp["activeTargetId"].as_str().map(String::from);
    let hover_only = !params.events.is_empty()
        && params
            .events
            .iter()
            .all(|ev| ev.action == "mousemove" && ev.buttons.unwrap_or(0) == 0);
    let mut profile = resolve_profile(&params.quality_preset, params.rtt_ms);

    if let Some(tid) = active_tid.as_deref() {
        if resp["dialog"].is_null() {
            if let Ok((sid, qp)) =
                ensure_screencast(client, tid, &params.quality_preset, None, false)
            {
                profile = qp;
                let (sc_running, fb_due) = {
                    let cap = client.capture.lock().unwrap();
                    (
                        cap.screencast_target_id.as_deref() == Some(tid),
                        cap.is_fallback_due(),
                    )
                };
                if sc_running {
                    let wait_ms = if hover_only { 12 } else { 45 };
                    client.wait_for_next_frame(
                        pre_input_seq,
                        Duration::from_millis(wait_ms),
                        Some(tid),
                        false,
                    );
                } else if (!hover_only || fb_due) && !client.tabs.lock().unwrap().has_dialog(tid) {
                    let _ = capture_fallback_frame(client, tid, &sid, qp, false);
                }
            }
        }
    }

    let snap = read_frame_snapshot(client);
    apply_frame_fields(
        resp,
        snap,
        tabs,
        params.since_seq,
        &params.last_frame_hash,
        &params.known_tabs_hash,
        false,
        force_include_tabs,
        profile.name,
    )
}
