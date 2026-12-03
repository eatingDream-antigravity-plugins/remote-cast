use crate::cdp::client::{now_iso, CdpClient, CdpError, FrameRecord, FrameReply, PollFrameParams};
use crate::cdp::screenshot::{capture_crisp_if_due, capture_fallback_frame};
pub(crate) use crate::cdp::snapshot::{
    apply_frame_fields, piggyback_post_input_frame_reply, read_frame_snapshot,
};
use crate::i18n::current_lang;
use crate::stream::dedup::{hash_frame_data, hash_tabs, is_safe_base64_bytes};
use crate::stream::profiles::{
    effective_capture_profile, profile_by_name, resolve_profile, AdaptiveProfile, QualityProfile,
    TabInfo, PROFILE_LOW,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CRISP_SETTLE_DELAY: Duration = Duration::from_millis(380);
const WAN_CRISP_SETTLE_DELAY: Duration = Duration::from_millis(2500);
pub(crate) const WAN_CRISP_RTT_THRESHOLD_MS: f64 = 220.0;
const MAX_SETTLE_ATTEMPTS: u8 = 3;
pub(crate) const SETTLE_RETRY_BACKOFF: Duration = Duration::from_millis(150);
pub const SCREENCAST_IDLE_STOP: Duration = Duration::from_secs(12);
pub const SCREENCAST_TIER_DWELL: Duration = Duration::from_secs(2);
const VIEWPORT_CACHE_TTL: Duration = Duration::from_secs(3);
const FALLBACK_ACTIVE_WINDOW: Duration = Duration::from_millis(4500);
const FALLBACK_ACTIVE_INTERVAL: Duration = Duration::from_millis(240);
const FALLBACK_IDLE_INTERVAL: Duration = Duration::from_millis(310);

/// Authoritative owner of screencast/fallback frame capture, zero-copy SHA-1 dedup state,
/// minimum tier dwell hysteresis, and dedicated capture idle / fallback activity clocks.
pub struct FramePipeline {
    pub(crate) screencast_target_id: Option<String>,
    pub(crate) screencast_quality: String,
    pub(crate) screencast_profile: Option<String>,
    screencast_capture_spec: Option<(u8, u32, u32)>,
    pub(crate) screencast_started_at: Option<Instant>,
    pub(crate) screencast_idle_paused: bool,
    pub(crate) capture_idle_at: Instant,
    pub(crate) fallback_active_at: Option<Instant>,
    pub(crate) last_fallback_shot_at: Option<Instant>,
    pub(crate) last_poll_at: Instant,
    pub(crate) frame_seq: u64,
    pub(crate) deduped_frames: u64,
    pub(crate) latest_frame: Option<Arc<FrameRecord>>,
    pub(crate) latest_frame_captured_at: String,
    adaptive_profile: AdaptiveProfile,
    pub(crate) observed_rtt_ms: f64,
    pub(crate) active_profile: &'static QualityProfile,
    cached_viewports: HashMap<String, (u32, u32, Instant)>,
    last_scroll_offsets: HashMap<String, (f64, f64)>,
    last_motion_hash: String,
    last_motion_at: Option<Instant>,
    pub(crate) settle_at: Option<Instant>,
    pub(crate) settle_failures: u8,
    pub(crate) settle_in_flight: bool,
    pub(crate) inputs_in_flight: usize,
    pub(crate) input_generation: u64,
}

impl FramePipeline {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            screencast_target_id: None,
            screencast_quality: "low".to_string(),
            screencast_profile: None,
            screencast_capture_spec: None,
            screencast_started_at: None,
            screencast_idle_paused: false,
            capture_idle_at: now,
            fallback_active_at: None,
            last_fallback_shot_at: None,
            last_poll_at: now,
            frame_seq: 0,
            deduped_frames: 0,
            latest_frame: None,
            latest_frame_captured_at: String::new(),
            adaptive_profile: AdaptiveProfile::default(),
            observed_rtt_ms: 0.0,
            active_profile: &PROFILE_LOW,
            cached_viewports: HashMap::new(),
            last_scroll_offsets: HashMap::new(),
            last_motion_hash: String::new(),
            last_motion_at: None,
            settle_at: None,
            settle_failures: 0,
            settle_in_flight: false,
            inputs_in_flight: 0,
            input_generation: 0,
        }
    }

    pub fn reset_on_disconnect(&mut self) {
        self.screencast_idle_paused = false;
        self.screencast_target_id = None;
        self.screencast_profile = None;
        self.screencast_capture_spec = None;
        self.screencast_started_at = None;
        self.clear_latest_frame();
        self.adaptive_profile = AdaptiveProfile::default();
        self.observed_rtt_ms = 0.0;
        self.active_profile = &PROFILE_LOW;
        self.cached_viewports.clear();
        self.last_scroll_offsets.clear();
        self.last_fallback_shot_at = None;
        self.fallback_active_at = None;
    }

    pub fn notify_activity(&mut self) -> bool {
        let now = Instant::now();
        self.last_poll_at = now;
        self.capture_idle_at = now;
        self.fallback_active_at = Some(now);
        std::mem::replace(&mut self.screencast_idle_paused, false)
    }

    pub fn mark_poll(&mut self) {
        self.last_poll_at = Instant::now();
    }

    pub fn clear_screencast_if_target(&mut self, target_id: &str) {
        if self.screencast_target_id.as_deref() == Some(target_id) {
            self.screencast_target_id = None;
            self.screencast_profile = None;
            self.screencast_capture_spec = None;
            self.screencast_started_at = None;
        }
    }

    pub fn clear_frame_if_target(&mut self, target_id: &str) {
        self.cached_viewports.remove(target_id);
        self.last_scroll_offsets.remove(target_id);
        if self
            .latest_frame
            .as_ref()
            .is_some_and(|f| f.target_id == target_id)
        {
            self.clear_latest_frame();
        }
    }

    pub fn clear_latest_frame(&mut self) {
        self.latest_frame = None;
        self.last_motion_hash.clear();
        self.last_motion_at = None;
        self.settle_at = None;
        self.settle_failures = 0;
    }

    pub fn cached_viewport(&self, target_id: &str) -> Option<(u32, u32)> {
        self.cached_viewports
            .get(target_id)
            .filter(|&&(vw, vh, ts)| vw > 0 && vh > 0 && ts.elapsed() < VIEWPORT_CACHE_TTL)
            .map(|&(vw, vh, _)| (vw, vh))
    }

    pub fn cache_viewport(&mut self, target_id: &str, vw: u32, vh: u32) {
        if vw > 0 && vh > 0 {
            self.cached_viewports
                .insert(target_id.to_string(), (vw, vh, Instant::now()));
        }
    }

    pub fn scroll_offset(&self, target_id: &str) -> (f64, f64) {
        self.last_scroll_offsets
            .get(target_id)
            .copied()
            .unwrap_or((0.0, 0.0))
    }

    pub fn record_scroll_offset(&mut self, target_id: &str, sx: f64, sy: f64) {
        let x = if sx.is_finite() && sx >= 0.0 { sx } else { 0.0 };
        let y = if sy.is_finite() && sy >= 0.0 { sy } else { 0.0 };
        self.last_scroll_offsets
            .insert(target_id.to_string(), (x, y));
    }

    pub fn select_profile(&mut self, preset: &str, rtt_ms: Option<f64>) -> &'static QualityProfile {
        if let Some(sample) = rtt_ms.filter(|r| r.is_finite() && (*r > 0.0 || preset == "auto")) {
            if sample >= 0.0 {
                self.observed_rtt_ms = sample;
            }
        }
        let qp = if preset == "auto" {
            match rtt_ms {
                Some(sample) => self.adaptive_profile.observe(sample),
                None => self.adaptive_profile.profile(),
            }
        } else {
            profile_by_name(preset)
        };
        self.active_profile = qp;
        self.reconcile_settle();
        qp
    }

    pub fn begin_input(&mut self) -> bool {
        self.inputs_in_flight += 1;
        self.input_generation += 1;
        self.notify_activity()
    }

    pub fn finish_input(&mut self, still_active: bool) {
        self.inputs_in_flight -= 1;
        if still_active {
            self.notify_activity();
            self.schedule_settle();
        }
    }

    fn settle_delay(&self) -> Option<Duration> {
        if self.active_profile.name == "ultra" {
            None
        } else if self.observed_rtt_ms >= WAN_CRISP_RTT_THRESHOLD_MS {
            Some(WAN_CRISP_SETTLE_DELAY)
        } else {
            Some(CRISP_SETTLE_DELAY)
        }
    }

    fn schedule_settle(&mut self) {
        let now = Instant::now();
        self.last_motion_at = Some(now);
        self.settle_at = self.settle_delay().map(|delay| now + delay);
        self.settle_failures = 0;
    }

    fn reconcile_settle(&mut self) {
        if self.settle_at.is_none() {
            return;
        }
        match self.settle_delay() {
            None => self.settle_at = None,
            Some(delay) => {
                if let Some(anchor) = self.last_motion_at {
                    let target_due = anchor + delay;
                    if self.settle_failures == 0
                        || self.settle_at.is_some_and(|due| due < target_due)
                    {
                        self.settle_at = Some(target_due);
                    }
                }
            }
        }
    }

    pub fn latest_frame_is_crisp(&self) -> bool {
        self.settle_at.is_none() && self.latest_frame.as_ref().is_some_and(|frame| frame.crisp)
    }

    pub fn settle_deadline(&self, target_id: &str) -> Option<Instant> {
        self.settle_at.filter(|_| {
            self.inputs_in_flight == 0
                && self.settle_failures < MAX_SETTLE_ATTEMPTS
                && !self.settle_in_flight
                && !self.screencast_idle_paused
                && self
                    .latest_frame
                    .as_ref()
                    .is_some_and(|frame| frame.target_id == target_id)
        })
    }

    pub fn is_fallback_due(&self) -> bool {
        if self.settle_in_flight {
            return false;
        }
        let active_recently = self
            .fallback_active_at
            .is_some_and(|t| t.elapsed() < FALLBACK_ACTIVE_WINDOW);
        let interval = if active_recently {
            FALLBACK_ACTIVE_INTERVAL
        } else {
            FALLBACK_IDLE_INTERVAL
        };
        self.last_fallback_shot_at
            .is_none_or(|t| t.elapsed() >= interval)
    }

    pub fn check_idle_timeout(
        &mut self,
        connected: bool,
        paused: bool,
        idle_stop: Option<Duration>,
    ) -> bool {
        let Some(limit) = idle_stop else {
            return false;
        };
        if !connected || paused || self.capture_idle_at.elapsed() < limit {
            return false;
        }
        let had_sc = self.screencast_target_id.is_some();
        self.screencast_idle_paused = true;
        had_sc
    }

    pub fn ingest_motion_frame(&mut self, target_id: &str, data: &str, vw: u32, vh: u32) -> bool {
        let hash = hash_frame_data(data);
        let same_frame = self.latest_frame.as_ref().is_some_and(|frame| {
            frame.target_id == target_id
                && (frame.viewport_width, frame.viewport_height) == (vw, vh)
        });
        if same_frame && self.last_motion_hash == hash {
            self.deduped_frames += 1;
            if self.latest_frame.as_ref().is_some_and(|f| !f.crisp) {
                self.latest_frame_captured_at = now_iso();
            }
            return false;
        }
        self.last_motion_hash.clone_from(&hash);
        self.schedule_settle();
        self.store_frame(target_id, data, hash, (vw, vh), false);
        true
    }

    pub(crate) fn ingest_crisp_frame(&mut self, target_id: &str, data: &str, viewport: (u32, u32)) {
        let hash = format!("webp-{}", hash_frame_data(data));
        self.settle_at = None;
        if self.latest_frame.as_ref().is_some_and(|f| {
            f.target_id == target_id
                && f.hash == hash
                && (f.viewport_width, f.viewport_height) == viewport
        }) {
            self.deduped_frames += 1;
            self.latest_frame_captured_at = now_iso();
            return;
        }
        self.store_frame(target_id, data, hash, viewport, true);
    }

    fn store_frame(
        &mut self,
        target_id: &str,
        data: &str,
        hash: String,
        (viewport_width, viewport_height): (u32, u32),
        crisp: bool,
    ) {
        let (format, prefix): (&'static str, &str) = if crisp {
            ("webp", "data:image/webp;base64,")
        } else {
            ("jpeg", "data:image/jpeg;base64,")
        };
        self.latest_frame_captured_at = now_iso();
        self.frame_seq += 1;
        let image_bytes = (data.len() * 3) / 4;
        let is_safe_image_url = is_safe_base64_bytes(data.as_bytes());

        // Reuse the previous FrameRecord's `image_data_url` String capacity in place when no
        // concurrent poll holds an Arc clone, eliminating steady-state heap allocations.
        if let Some(prev) = self.latest_frame.take() {
            if let Ok(mut rec) = Arc::try_unwrap(prev) {
                rec.seq = self.frame_seq;
                rec.target_id.clear();
                rec.target_id.push_str(target_id);
                rec.hash = hash;
                rec.image_data_url.clear();
                rec.image_data_url.reserve(prefix.len() + data.len());
                rec.image_data_url.push_str(prefix);
                rec.image_data_url.push_str(data);
                rec.is_safe_image_url = is_safe_image_url;
                rec.image_bytes = image_bytes;
                rec.crisp = crisp;
                rec.format = format;
                rec.viewport_width = viewport_width;
                rec.viewport_height = viewport_height;
                self.latest_frame = Some(Arc::new(rec));
                return;
            }
        }
        let mut image_data_url = String::with_capacity(prefix.len() + data.len());
        image_data_url.push_str(prefix);
        image_data_url.push_str(data);
        self.latest_frame = Some(Arc::new(FrameRecord {
            seq: self.frame_seq,
            target_id: target_id.to_string(),
            hash,
            image_data_url,
            is_safe_image_url,
            image_bytes,
            crisp,
            format,
            viewport_width,
            viewport_height,
        }));
    }
}

impl Default for FramePipeline {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn check_idle_screencast_stop(client: &Arc<CdpClient>) -> bool {
    let connected = client.is_connected();
    let paused = client.is_paused();
    let idle_stop = client.idle_pause_timeout();
    let should_stop = client
        .capture
        .lock()
        .unwrap()
        .check_idle_timeout(connected, paused, idle_stop);
    if should_stop {
        stop_screencast(client);
        client.notify_frame_waiters();
    }
    should_stop
}

pub(crate) fn stop_screencast(client: &Arc<CdpClient>) {
    let _guard = client.screencast_lock.lock().unwrap();
    stop_screencast_locked(client);
}

fn stop_screencast_locked(client: &Arc<CdpClient>) {
    let prev_tid = {
        let mut cap = client.capture.lock().unwrap();
        let Some(tid) = cap.screencast_target_id.take() else {
            return;
        };
        cap.screencast_profile = None;
        cap.screencast_capture_spec = None;
        cap.screencast_started_at = None;
        tid
    };
    let sid = client.tabs.lock().unwrap().session_for(&prev_tid);
    if let Some(sid) = sid {
        if client.is_connected() {
            let _ = client.send_cdp(
                "Page.stopScreencast",
                json!({}),
                Some(&sid),
                Duration::from_secs(3),
            );
        }
    }
}

pub(crate) fn ensure_screencast(
    client: &Arc<CdpClient>,
    target_id: &str,
    quality_preset: &str,
    rtt_ms: Option<f64>,
    force_profile: bool,
) -> Result<(String, &'static QualityProfile), CdpError> {
    let _guard = client.screencast_lock.lock().unwrap();
    let (qp, eff_qp) = {
        let tabs = client.tabs.lock().unwrap();
        let existing_sid = tabs.session_for(target_id);
        let mut cap = client.capture.lock().unwrap();
        cap.mark_poll();
        let qp = cap.select_profile(quality_preset, rtt_ms);
        let eff_qp = effective_capture_profile(qp, cap.observed_rtt_ms);
        let want_spec = (eff_qp.quality, eff_qp.max_width, eff_qp.max_height);
        if tabs.active_target_id.as_deref() != Some(target_id) {
            return Ok((existing_sid.unwrap_or_default(), qp));
        }
        if cap.screencast_target_id.as_deref() == Some(target_id) {
            if let (Some(cur_name), Some(sid)) = (cap.screencast_profile.as_deref(), existing_sid) {
                let in_dwell = !force_profile
                    && cap
                        .screencast_started_at
                        .is_some_and(|t| t.elapsed() < SCREENCAST_TIER_DWELL);
                if cur_name == qp.name
                    && (cap.screencast_capture_spec == Some(want_spec) || in_dwell)
                {
                    cap.screencast_quality = quality_preset.to_string();
                    return Ok((sid, qp));
                }
                if in_dwell && quality_preset != "auto" {
                    return Ok((sid, profile_by_name(cur_name)));
                }
            }
        }
        (qp, eff_qp)
    };

    stop_screencast_locked(client);
    let sid = client.attach(target_id)?;
    {
        let tabs = client.tabs.lock().unwrap();
        let mut cap = client.capture.lock().unwrap();
        if tabs.paused
            || tabs.active_target_id.as_deref() != Some(target_id)
            || tabs.has_dialog(target_id)
            || cap.screencast_idle_paused
        {
            return Ok((sid, qp));
        }
        cap.screencast_target_id = Some(target_id.to_string());
        cap.screencast_quality = quality_preset.to_string();
        cap.screencast_profile = Some(qp.name.to_string());
        cap.screencast_capture_spec = Some((eff_qp.quality, eff_qp.max_width, eff_qp.max_height));
        cap.screencast_started_at = Some(Instant::now());
        if cap
            .latest_frame
            .as_ref()
            .is_some_and(|f| f.target_id != target_id)
        {
            cap.clear_latest_frame();
        }
    }

    client.sync_focus_emulation(Some(target_id));
    let start_res = client.send_cdp(
        "Page.startScreencast",
        json!({
            "format": "jpeg",
            "quality": eff_qp.quality,
            "maxWidth": eff_qp.max_width,
            "maxHeight": eff_qp.max_height,
            "everyNthFrame": eff_qp.every_nth_frame,
        }),
        Some(&sid),
        Duration::from_secs(5),
    );
    if let Err(err) = start_res {
        {
            let mut cap = client.capture.lock().unwrap();
            cap.screencast_target_id = None;
            cap.screencast_profile = None;
            cap.screencast_capture_spec = None;
            cap.screencast_started_at = None;
        }
        if err.is_target_gone() {
            client.tabs.lock().unwrap().evict_session(target_id);
            return Err(err);
        }
    }
    Ok((sid, qp))
}

/// Warms the active tab screencast ONLY when no screencast is currently active.
pub(crate) fn warm_active_tab(client: &Arc<CdpClient>, quality_preset: Option<&str>, rtt_ms: f64) {
    if !client.is_connected() || client.is_paused() {
        return;
    }
    let effective_preset = {
        let cap = client.capture.lock().unwrap();
        if cap.screencast_target_id.is_some() || cap.screencast_idle_paused {
            return;
        }
        quality_preset
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| cap.screencast_quality.clone())
    };
    let active = client.active_target_id();
    if let Ok((Some(tid), _)) = client.resolve_target_id(active.as_deref(), false, true) {
        let _ = ensure_screencast(
            client,
            &tid,
            &effective_preset,
            (rtt_ms > 0.0).then_some(rtt_ms),
            false,
        );
    }
}

/// Polls the active tab frame and tab state WITHOUT ever auto-dialing Chrome when disconnected.
pub(crate) fn poll_frame_reply(
    client: &Arc<CdpClient>,
    params: PollFrameParams,
) -> Result<FrameReply, CdpError> {
    let t_start = Instant::now();
    let mut profile = resolve_profile(&params.quality_preset, params.rtt_ms);

    if !client.is_connected() {
        let port_file = client.public_port_file();
        let chrome_ready = port_file["valid"].as_bool().unwrap_or(false);
        let (epoch, pause_epoch) = {
            let ts = client.tabs.lock().unwrap();
            (ts.tab_epoch, ts.pause_epoch)
        };
        return Ok(FrameReply::meta_only(json!({
            "connected": false,
            "connectionMode": Value::Null,
            "remotePort": Value::Null,
            "crisp": false,
            "format": Value::Null,
            "paused": false,
            "pauseEpoch": pause_epoch,
            "screencastPausedIdle": false,
            "noTabs": false,
            "chromeReady": chrome_ready,
            "portFile": port_file,
            "activeTargetId": Value::Null,
            "dialog": Value::Null,
            "epoch": epoch,
            "tabs": [],
            "tabsHash": "empty",
            "changed": false,
            "unchanged": true,
            "seq": params.since_seq,
            "frameHash": "",
            "imageBytes": 0,
            "qualityApplied": profile.name,
            "locale": current_lang().as_str(),
            "serverMs": t_start.elapsed().as_millis() as u64,
            "capturedAt": now_iso(),
        })));
    }

    if params.force_refresh {
        client.capture.lock().unwrap().notify_activity();
    } else {
        client.capture.lock().unwrap().mark_poll();
        check_idle_screencast_stop(client);
    }

    let paused = client.is_paused();
    let idle_paused = client.capture.lock().unwrap().screencast_idle_paused;
    let mut tabs: Vec<TabInfo> = Vec::new();
    let mut recovered = false;

    for attempt in 0..2 {
        let ask_tid = (attempt == 0)
            .then_some(params.target_id.as_deref())
            .flatten();
        let (mut resolved_tid, mut resolved_tabs) =
            client.resolve_target_id(ask_tid, params.force_refresh || attempt > 0, false)?;

        if resolved_tid.is_none()
            && !params.force_refresh
            && params.wait_ms > 0
            && !paused
            && !idle_paused
            && client.wait_for_notify(Duration::from_millis(params.wait_ms.clamp(40, 1200)))
            && client.is_connected()
        {
            (resolved_tid, resolved_tabs) = client.resolve_target_id(None, true, false)?;
        }

        let Some(target_id) = resolved_tid else {
            let snap = read_frame_snapshot(client);
            let seq = client.capture.lock().unwrap().frame_seq;
            let t_hash = hash_tabs(&resolved_tabs);
            let mut resp = json!({
                "connected": snap.connection_mode.is_some(),
                "connectionMode": snap.connection_mode,
                "remotePort": snap.remote_port,
                "crisp": false,
                "format": Value::Null,
                "paused": snap.paused,
                "pauseEpoch": snap.pause_epoch,
                "screencastPausedIdle": snap.idle_paused,
                "noTabs": true,
                "activeTargetId": snap.active,
                "dialog": Value::Null,
                "epoch": snap.epoch,
                "tabsHash": t_hash,
                "page": { "title": "", "url": "", "viewportWidth": 1280, "viewportHeight": 800 },
                "changed": false,
                "unchanged": true,
                "seq": seq,
                "frameHash": "",
                "imageBytes": 0,
                "qualityApplied": profile.name,
                "locale": current_lang().as_str(),
                "serverMs": t_start.elapsed().as_millis() as u64,
                "capturedAt": now_iso(),
            });
            if params.known_tabs_hash.is_empty() || params.known_tabs_hash != t_hash {
                resp["tabs"] = json!(resolved_tabs);
            }
            return Ok(FrameReply::meta_only(resp));
        };
        tabs = resolved_tabs;

        let attempt_res = poll_target_frame(
            client,
            &target_id,
            &params,
            paused,
            idle_paused,
            &mut profile,
        );
        match attempt_res {
            Ok(())
                if attempt == 0 && client.tabs.lock().unwrap().is_recently_closed(&target_id) =>
            {
                recovered = true;
            }
            Ok(()) => break,
            Err(err) if err.is_target_gone() && client.is_connected() && attempt == 0 => {
                if client.handle_target_gone(&target_id, true) {
                    client.notify_frame_waiters();
                }
                recovered = true;
            }
            Err(err) => return Err(err),
        }
    }

    let snap = read_frame_snapshot(client);
    if snap.connection_mode.is_none() {
        tabs.clear();
    }
    let mut resp = json!({
        "connected": snap.connection_mode.is_some(),
        "paused": snap.paused,
        "pauseEpoch": snap.pause_epoch,
        "noTabs": false,
        "locale": current_lang().as_str(),
        "serverMs": t_start.elapsed().as_millis() as u64,
    });
    let image_frame = apply_frame_fields(
        &mut resp,
        snap,
        &tabs,
        params.since_seq,
        &params.last_frame_hash,
        &params.known_tabs_hash,
        params.force_refresh,
        false,
        profile.name,
    );
    if recovered {
        resp["recovered"] = json!(true);
    }
    Ok(FrameReply {
        meta: resp,
        image_frame,
    })
}

fn poll_target_frame(
    client: &Arc<CdpClient>,
    target_id: &str,
    params: &PollFrameParams,
    paused: bool,
    idle_paused: bool,
    profile: &mut &'static QualityProfile,
) -> Result<(), CdpError> {
    let has_open_dialog = client.tabs.lock().unwrap().has_dialog(target_id);
    if paused || idle_paused {
        if params.force_refresh && !has_open_dialog {
            let sid = client.attach(target_id)?;
            capture_fallback_frame(client, target_id, &sid, profile, true)?;
        }
        return Ok(());
    }
    if has_open_dialog {
        return Ok(());
    }

    let (sid, qp) = ensure_screencast(
        client,
        target_id,
        &params.quality_preset,
        (params.rtt_ms > 0.0 || params.quality_preset == "auto").then_some(params.rtt_ms),
        params.force_refresh,
    )?;
    *profile = qp;
    if client.tabs.lock().unwrap().has_dialog(target_id) {
        return Ok(());
    }

    let (has_valid_frame, same_as_client_hash, cur_seq, sc_running, fb_due, settle_due) = {
        let cap = client.capture.lock().unwrap();
        let sc_on = cap.screencast_target_id.as_deref() == Some(target_id);
        let due = cap.is_fallback_due();
        let settle_due = cap.settle_deadline(target_id);
        match &cap.latest_frame {
            Some(f) if f.target_id == target_id => (
                true,
                !params.last_frame_hash.is_empty() && f.hash == params.last_frame_hash,
                f.seq,
                sc_on,
                due,
                settle_due,
            ),
            _ => (false, false, cap.frame_seq, sc_on, due, settle_due),
        }
    };

    if params.force_refresh {
        let prev_seq = client.capture.lock().unwrap().frame_seq;
        if sc_running {
            client.wait_for_next_frame(
                prev_seq,
                Duration::from_millis(160),
                Some(target_id),
                false,
            );
        }
        let need_fallback = !client.tabs.lock().unwrap().has_dialog(target_id) && {
            let cap = client.capture.lock().unwrap();
            cap.frame_seq == prev_seq
                || cap
                    .latest_frame
                    .as_ref()
                    .is_none_or(|f| f.target_id != target_id)
        };
        if need_fallback {
            capture_fallback_frame(client, target_id, &sid, profile, true)?;
        }
    } else if !has_valid_frame {
        if sc_running {
            client.wait_for_next_frame(0, Duration::from_millis(300), Some(target_id), false);
        }
        let need_fallback = !client.tabs.lock().unwrap().has_dialog(target_id)
            && client
                .capture
                .lock()
                .unwrap()
                .latest_frame
                .as_ref()
                .is_none_or(|f| f.target_id != target_id);
        if need_fallback {
            capture_fallback_frame(client, target_id, &sid, profile, false)?;
        }
    } else if settle_due.is_some_and(|due| due <= Instant::now()) {
        capture_crisp_if_due(client, target_id, &sid)?;
    } else if !sc_running && fb_due {
        capture_fallback_frame(client, target_id, &sid, profile, false)?;
    } else if (cur_seq <= params.since_seq || same_as_client_hash) && params.wait_ms > 0 {
        let wait = params.wait_ms.clamp(40, 1200);
        client.wait_for_next_frame(
            params.since_seq.max(cur_seq),
            Duration::from_millis(wait),
            Some(target_id),
            true,
        );
        capture_crisp_if_due(client, target_id, &sid)?;
    }
    Ok(())
}
