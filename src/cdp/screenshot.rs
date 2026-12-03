use crate::cdp::capture::{FramePipeline, SETTLE_RETRY_BACKOFF, WAN_CRISP_RTT_THRESHOLD_MS};
use crate::cdp::client::{CdpClient, CdpError};
use crate::cdp::targets::TabStateStore;
use crate::stream::profiles::{effective_capture_profile, QualityProfile, PROFILE_HIGH};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn extract_layout_pair(metrics: &Value, keys: [(&str, &str); 4]) -> Option<(f64, f64)> {
    for (kx, ky) in keys {
        if let (Some(x), Some(y)) = (
            metrics.pointer(kx).and_then(Value::as_f64),
            metrics.pointer(ky).and_then(Value::as_f64),
        ) {
            if x.is_finite() && y.is_finite() {
                return Some((x, y));
            }
        }
    }
    None
}

fn extract_layout_viewport(metrics: &Value) -> Option<(u32, u32)> {
    extract_layout_pair(
        metrics,
        [
            (
                "/cssVisualViewport/clientWidth",
                "/cssVisualViewport/clientHeight",
            ),
            (
                "/visualViewport/clientWidth",
                "/visualViewport/clientHeight",
            ),
            (
                "/cssLayoutViewport/clientWidth",
                "/cssLayoutViewport/clientHeight",
            ),
            (
                "/layoutViewport/clientWidth",
                "/layoutViewport/clientHeight",
            ),
        ],
    )
    .filter(|&(w, h)| w > 0.0 && h > 0.0)
    .map(|(w, h)| (w.round() as u32, h.round() as u32))
}

fn extract_layout_scroll(metrics: &Value) -> Option<(f64, f64)> {
    extract_layout_pair(
        metrics,
        [
            ("/cssVisualViewport/pageX", "/cssVisualViewport/pageY"),
            ("/visualViewport/pageX", "/visualViewport/pageY"),
            ("/cssLayoutViewport/pageX", "/cssLayoutViewport/pageY"),
            ("/layoutViewport/pageX", "/layoutViewport/pageY"),
        ],
    )
    .map(|(x, y)| (x.max(0.0), y.max(0.0)))
}

struct CaptureSnapshot<'a> {
    session_id: &'a str,
    target_id: &'a str,
    target_epoch: u64,
    pause_epoch: u64,
    seq: u64,
    input_generation: u64,
}

impl<'a> CaptureSnapshot<'a> {
    fn new(
        tabs: &TabStateStore,
        cap: &FramePipeline,
        target_id: &'a str,
        session_id: &'a str,
    ) -> Self {
        Self {
            session_id,
            target_id,
            target_epoch: tabs.tab_epoch,
            pause_epoch: tabs.pause_epoch,
            seq: cap.frame_seq,
            input_generation: cap.input_generation,
        }
    }

    fn is_current(&self, tabs: &TabStateStore, cap: &FramePipeline) -> bool {
        tabs.active_target_id.as_deref() == Some(self.target_id)
            && tabs.sessions.get(self.target_id).map(String::as_str) == Some(self.session_id)
            && tabs.tab_epoch == self.target_epoch
            && tabs.pause_epoch == self.pause_epoch
            && cap.frame_seq == self.seq
            && cap.input_generation == self.input_generation
            && cap.inputs_in_flight == 0
            && !tabs.has_dialog(self.target_id)
    }
}

fn is_restricted_eval_url(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    [
        "chrome://",
        "devtools://",
        "edge://",
        "chrome-extension://",
        "chrome-untrusted://",
        "view-source:",
    ]
    .iter()
    .any(|p| low.starts_with(p))
        || (low.starts_with("about:") && low != "about:blank")
}

fn clip_coord(v: f64) -> Value {
    let clamped = if v.is_finite() && v >= 0.0 { v } else { 0.0 };
    if clamped.fract() == 0.0 && clamped <= u64::MAX as f64 {
        json!(clamped as u64)
    } else {
        json!(clamped)
    }
}

fn build_clip(sx: f64, sy: f64, vw: u32, vh: u32, max_w: u32, max_h: u32) -> Value {
    let scale = (max_w as f64 / vw as f64)
        .min(max_h as f64 / vh as f64)
        .min(1.0);
    json!({
        "x": clip_coord(sx),
        "y": clip_coord(sy),
        "width": vw,
        "height": vh,
        "scale": (scale * 1000.0).round() / 1000.0,
    })
}

pub(crate) fn capture_fallback_frame(
    client: &Arc<CdpClient>,
    target_id: &str,
    session_id: &str,
    qp: &'static QualityProfile,
    force_vp_refresh: bool,
) -> Result<(), CdpError> {
    let (snapshot, viewport, cached_vp, fallback_scroll, tab_url, eff_qp) = {
        let tabs = client.tabs.lock().unwrap();
        let mut cap = client.capture.lock().unwrap();
        let snapshot = CaptureSnapshot::new(&tabs, &cap, target_id, session_id);
        if !snapshot.is_current(&tabs, &cap) {
            return Ok(());
        }
        cap.last_fallback_shot_at = Some(Instant::now());
        let cached_vp = (!force_vp_refresh)
            .then(|| cap.cached_viewport(target_id))
            .flatten();
        let viewport = cached_vp
            .or_else(|| {
                cap.latest_frame
                    .as_ref()
                    .filter(|f| {
                        f.target_id == target_id && f.viewport_width > 0 && f.viewport_height > 0
                    })
                    .map(|f| (f.viewport_width, f.viewport_height))
            })
            .unwrap_or((1280, 800));
        let fallback_scroll = cap.scroll_offset(target_id);
        let tab_url = tabs
            .cached_tabs
            .iter()
            .find(|t| t.target_id == target_id)
            .map(|t| t.url.clone())
            .unwrap_or_default();
        let eff_qp = effective_capture_profile(qp, cap.observed_rtt_ms);
        (
            snapshot,
            viewport,
            cached_vp,
            fallback_scroll,
            tab_url,
            eff_qp,
        )
    };

    let shot = request_fallback_screenshot(
        client,
        session_id,
        &eff_qp,
        viewport,
        cached_vp,
        fallback_scroll,
        &tab_url,
    );
    let changed = {
        let tabs = client.tabs.lock().unwrap();
        let mut cap = client.capture.lock().unwrap();
        if !snapshot.is_current(&tabs, &cap) {
            return Ok(());
        }
        let FallbackShot {
            shot,
            viewport: (vw, vh),
            scroll: (sx, sy),
            measured_vp,
        } = shot?;
        if measured_vp {
            cap.cache_viewport(target_id, vw, vh);
            cap.record_scroll_offset(target_id, sx, sy);
        }
        shot["data"]
            .as_str()
            .filter(|data| !data.is_empty())
            .is_some_and(|data| cap.ingest_motion_frame(target_id, data, vw, vh))
    };
    if changed {
        client.notify_frame_waiters();
    }
    Ok(())
}

struct FallbackShot {
    shot: Value,
    viewport: (u32, u32),
    scroll: (f64, f64),
    measured_vp: bool,
}

fn request_fallback_screenshot(
    client: &Arc<CdpClient>,
    session_id: &str,
    qp: &QualityProfile,
    (mut vw, mut vh): (u32, u32),
    cached_vp: Option<(u32, u32)>,
    (mut sx, mut sy): (f64, f64),
    tab_url: &str,
) -> Result<FallbackShot, CdpError> {
    let mut got_vp = cached_vp.is_some();
    let mut measured_vp = false;
    if let Some((cw, ch)) = cached_vp {
        vw = cw;
        vh = ch;
    }

    if !got_vp && !is_restricted_eval_url(tab_url) {
        match client.send_cdp(
            "Runtime.evaluate",
            json!({
                "expression": "JSON.stringify([window.innerWidth||1280,window.innerHeight||800,window.scrollX||0,window.scrollY||0])",
                "returnByValue": true,
            }),
            Some(session_id),
            Duration::from_millis(800),
        ) {
            Ok(ev) => {
                if let Some(arr) = ev
                    .pointer("/result/value")
                    .and_then(Value::as_str)
                    .and_then(|raw| serde_json::from_str::<Vec<f64>>(raw).ok())
                {
                    if arr.len() >= 2 && arr[0] > 0.0 && arr[1] > 0.0 {
                        vw = arr[0].round() as u32;
                        vh = arr[1].round() as u32;
                        if arr.len() >= 4 && arr[2].is_finite() && arr[3].is_finite() {
                            sx = arr[2].max(0.0);
                            sy = arr[3].max(0.0);
                        }
                        got_vp = true;
                        measured_vp = true;
                    }
                }
            }
            Err(err) if err.is_target_gone() => return Err(err),
            Err(_) => {}
        }
    }

    if !got_vp {
        match client.send_cdp(
            "Page.getLayoutMetrics",
            json!({}),
            Some(session_id),
            Duration::from_millis(1000),
        ) {
            Ok(metrics) => {
                if let Some((mw, mh)) = extract_layout_viewport(&metrics) {
                    vw = mw;
                    vh = mh;
                    if let Some((mx, my)) = extract_layout_scroll(&metrics) {
                        sx = mx;
                        sy = my;
                    }
                    got_vp = true;
                    measured_vp = true;
                }
            }
            Err(err) if err.is_target_gone() => return Err(err),
            Err(_) => {}
        }
    }

    let mut capture_params = json!({
        "format": "jpeg",
        "quality": qp.quality,
        "fromSurface": true,
    });
    if got_vp {
        capture_params["clip"] = build_clip(sx, sy, vw, vh, qp.max_width, qp.max_height);
    }

    let shot = match client.send_cdp(
        "Page.captureScreenshot",
        capture_params.clone(),
        Some(session_id),
        Duration::from_secs(8),
    ) {
        Ok(v) => v,
        Err(err) if err.is_target_gone() || capture_params.get("clip").is_none() => {
            return Err(err);
        }
        Err(_) => client.send_cdp(
            "Page.captureScreenshot",
            json!({ "format": "jpeg", "quality": qp.quality, "fromSurface": true }),
            Some(session_id),
            Duration::from_secs(8),
        )?,
    };

    Ok(FallbackShot {
        shot,
        viewport: (vw, vh),
        scroll: (sx, sy),
        measured_vp,
    })
}

pub(crate) fn capture_crisp_if_due(
    client: &Arc<CdpClient>,
    target_id: &str,
    session_id: &str,
) -> Result<(), CdpError> {
    let (snapshot, deadline, viewport, fallback_scroll, is_wan, max_dims) = {
        let tabs = client.tabs.lock().unwrap();
        let mut cap = client.capture.lock().unwrap();
        let snapshot = CaptureSnapshot::new(&tabs, &cap, target_id, session_id);
        if tabs.paused || !snapshot.is_current(&tabs, &cap) {
            return Ok(());
        }
        let Some(deadline) = cap
            .settle_deadline(target_id)
            .filter(|due| *due <= Instant::now())
        else {
            return Ok(());
        };
        cap.settle_in_flight = true;
        let frame = cap.latest_frame.as_ref().unwrap();
        let fallback_scroll = cap.scroll_offset(target_id);
        let is_wan = cap.observed_rtt_ms >= WAN_CRISP_RTT_THRESHOLD_MS;
        let max_dims = if is_wan {
            let eff = effective_capture_profile(cap.active_profile, cap.observed_rtt_ms);
            (eff.max_width, eff.max_height)
        } else {
            (PROFILE_HIGH.max_width, PROFILE_HIGH.max_height)
        };
        (
            snapshot,
            deadline,
            (frame.viewport_width, frame.viewport_height),
            fallback_scroll,
            is_wan,
            max_dims,
        )
    };

    let webp_quality: u8 = if is_wan { 68 } else { 86 };
    let mut crisp_params = json!({
        "format": "webp",
        "quality": webp_quality,
        "fromSurface": true,
    });
    let (vw, vh) = viewport;
    let (scroll_x, scroll_y) = if vw > 0 && vh > 0 {
        let layout_scroll = client
            .send_cdp(
                "Page.getLayoutMetrics",
                json!({}),
                Some(session_id),
                Duration::from_millis(800),
            )
            .ok()
            .and_then(|metrics| extract_layout_scroll(&metrics));
        let (sx, sy) = layout_scroll.unwrap_or(fallback_scroll);
        crisp_params["clip"] = build_clip(sx, sy, vw, vh, max_dims.0, max_dims.1);
        (sx, sy)
    } else {
        fallback_scroll
    };

    let shot = match client.send_cdp(
        "Page.captureScreenshot",
        crisp_params.clone(),
        Some(session_id),
        Duration::from_secs(8),
    ) {
        Ok(v) => Ok(v),
        Err(err) if err.is_target_gone() || is_wan || crisp_params.get("clip").is_none() => {
            Err(err)
        }
        Err(_) => client.send_cdp(
            "Page.captureScreenshot",
            json!({ "format": "webp", "quality": webp_quality }),
            Some(session_id),
            Duration::from_secs(8),
        ),
    };

    let result = {
        let tabs = client.tabs.lock().unwrap();
        let mut cap = client.capture.lock().unwrap();
        cap.settle_in_flight = false;
        if cap.settle_at != Some(deadline)
            || !snapshot.is_current(&tabs, &cap)
            || cap.screencast_idle_paused
        {
            Ok(())
        } else {
            match shot {
                Err(err) if err.is_target_gone() => Err(err),
                shot => {
                    let data = shot.as_ref().ok().and_then(|value| value["data"].as_str());
                    if let Some(data) = data.filter(|data| !data.is_empty()) {
                        cap.record_scroll_offset(target_id, scroll_x, scroll_y);
                        cap.ingest_crisp_frame(target_id, data, viewport);
                    } else {
                        cap.settle_failures += 1;
                        cap.settle_at = Some(
                            Instant::now() + SETTLE_RETRY_BACKOFF * u32::from(cap.settle_failures),
                        );
                    }
                    Ok(())
                }
            }
        }
    };
    client.notify_frame_waiters();
    result
}
