use crate::cdp::client::BOOT_SNAPSHOT_MAX_DATA_URL_CHARS;
use crate::config::APP_VERSION;
use crate::mcp::tools::redact_relay_payload;
use crate::relay::ipc::RelayBackend;
use serde_json::{json, Value};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const SWR_FRESH_TTL: Duration = Duration::from_millis(500);
const SWR_MAX_STALE_TTL: Duration = Duration::from_millis(2500);
#[cfg(not(test))]
pub(crate) const KEEP_FRESH_INTERVAL: Duration = Duration::from_secs(15);

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone)]
pub(crate) struct BootSnapshot {
    pub(crate) metadata: Value,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) image: Arc<str>,
}

impl BootSnapshot {
    pub(crate) fn from_relay(mut metadata: Value) -> Option<Self> {
        let obj = metadata.as_object_mut()?;
        let image = match obj.remove("imageDataUrl") {
            Some(Value::String(data)) if data.len() <= BOOT_SNAPSHOT_MAX_DATA_URL_CHARS => {
                Arc::from(data)
            }
            Some(Value::String(_)) => {
                clear_boot_frame(&mut metadata);
                Arc::from("")
            }
            _ => Arc::from(""),
        };
        redact_relay_payload(&mut metadata);
        if let Some(obj) = metadata.as_object_mut() {
            obj.insert("appVersion".to_string(), json!(APP_VERSION));
            if obj.get("bootTs").and_then(Value::as_u64).is_none() {
                obj.insert("bootTs".to_string(), json!(now_epoch_ms()));
            }
        }
        Some(Self { metadata, image })
    }
}

pub(crate) fn clear_boot_frame(snapshot: &mut Value) {
    snapshot["seq"] = json!(0);
    snapshot["frameHash"] = json!("");
    snapshot["imageBytes"] = json!(0);
    snapshot["changed"] = json!(false);
    snapshot["unchanged"] = json!(true);
}

pub fn stage_status_from_snapshot(snap: &Value) -> Value {
    let mut out = json!({ "hostname": "localhost" });
    for key in [
        "connected",
        "connecting",
        "paused",
        "screencastPausedIdle",
        "noTabs",
        "chromeReady",
    ] {
        if let Some(value) = snap[key].as_bool() {
            out[key] = json!(value);
        }
    }
    for key in ["epoch", "pauseEpoch"] {
        if let Some(value) = snap[key].as_u64() {
            out[key] = json!(value);
        }
    }
    out["connectionMode"] = match snap["connectionMode"].as_str() {
        Some(mode @ ("personal" | "remote")) => json!(mode),
        _ => Value::Null,
    };
    out["remotePort"] = snap["remotePort"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .filter(|&port| port > 0)
        .map(|port| json!(port))
        .unwrap_or(Value::Null);
    out["portFile"] = json!({
        "exists": snap["portFile"]["exists"].as_bool().unwrap_or(false),
        "valid": snap["portFile"]["valid"].as_bool().unwrap_or(false),
        "stale": snap["portFile"]["stale"].as_bool().unwrap_or(false),
        "port": snap["portFile"]["port"].as_u64().and_then(|port| u16::try_from(port).ok()),
    });
    out
}

struct SwrState {
    snapshot: Option<BootSnapshot>,
    updated_at: Option<Instant>,
    refreshing: bool,
    generation: u64,
    revokes_in_flight: usize,
}

/// Stale-While-Revalidate cache for relay `boot_snapshot` + Chrome readiness.
/// Populated asynchronously at `chrome-stream-mcp serve` startup so first-click `resources/read`
/// and `chrome_stream_stage` return from RAM in <0.5 ms without blocking on relay spawn or IPC.
pub struct SwrBootCache {
    relay: Arc<dyn RelayBackend>,
    state: Mutex<SwrState>,
    ready_cv: Condvar,
    #[cfg(not(test))]
    stop_mu: Mutex<bool>,
    #[cfg(not(test))]
    stop_cv: Condvar,
}

impl SwrBootCache {
    pub fn new(relay: Arc<dyn RelayBackend>) -> Arc<Self> {
        Arc::new(Self {
            relay,
            state: Mutex::new(SwrState {
                snapshot: None,
                updated_at: None,
                refreshing: false,
                generation: 0,
                revokes_in_flight: 0,
            }),
            ready_cv: Condvar::new(),
            #[cfg(not(test))]
            stop_mu: Mutex::new(false),
            #[cfg(not(test))]
            stop_cv: Condvar::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn is_warm(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .is_some()
    }

    #[cfg(test)]
    pub(crate) fn backdate_updated_at(&self, age: Duration) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.updated_at = Some(Instant::now() - age);
    }

    fn fetch_from_relay(&self, timeout: Duration) -> Option<BootSnapshot> {
        self.relay
            .call("boot_snapshot", json!({}), timeout)
            .or_else(|_| self.relay.call("status", json!({}), timeout))
            .ok()
            .and_then(BootSnapshot::from_relay)
    }

    fn finish_refresh(
        &self,
        generation: u64,
        previous_update: Option<Instant>,
        fetched: Option<BootSnapshot>,
        clear_on_failure: bool,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.generation != generation {
            return;
        }
        if st.updated_at == previous_update {
            if let Some(snapshot) = fetched {
                st.snapshot = Some(snapshot);
                st.updated_at = Some(Instant::now());
            } else if clear_on_failure {
                st.snapshot = None;
                st.updated_at = None;
            }
        }
        st.refreshing = false;
        self.ready_cv.notify_all();
    }

    /// Triggers a single-flight background refresh (warms relay connection + fetches snapshot).
    pub fn prewarm_async(self: &Arc<Self>, warm_relay: bool) {
        let (generation, previous_update) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.refreshing || st.revokes_in_flight != 0 {
                return;
            }
            st.refreshing = true;
            (st.generation, st.updated_at)
        };
        let me = Arc::clone(self);
        let worker = thread::Builder::new()
            .name("chrome-stream-warm".to_string())
            .spawn(move || {
                if warm_relay {
                    let _ = me.relay.warm();
                    let _ = me.relay.call("warm", json!({}), Duration::from_millis(800));
                }
                let fetched = me.fetch_from_relay(Duration::from_millis(1500));
                me.finish_refresh(generation, previous_update, fetched, false);
            });
        if worker.is_err() {
            self.finish_refresh(generation, previous_update, None, false);
        }
    }

    fn get_swr_with_ttl(
        self: &Arc<Self>,
        cold_wait: Duration,
        max_stale_ttl: Duration,
    ) -> Option<BootSnapshot> {
        let (
            cached,
            needs_bg_refresh,
            wait_in_flight,
            clear_on_failure,
            generation,
            previous_update,
        ) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.revokes_in_flight != 0 {
                return None;
            }
            let age = st.updated_at.map(|t| t.elapsed());
            if let Some(snap) = st
                .snapshot
                .clone()
                .filter(|_| age.is_some_and(|a| a <= max_stale_ttl))
            {
                let bg = age.is_none_or(|a| a >= SWR_FRESH_TTL) && !st.refreshing;
                if bg {
                    st.refreshing = true;
                }
                (Some(snap), bg, false, false, st.generation, st.updated_at)
            } else if st.refreshing {
                (None, false, true, false, st.generation, st.updated_at)
            } else {
                let expired = st.snapshot.is_some();
                st.refreshing = true;
                (None, false, false, expired, st.generation, st.updated_at)
            }
        };

        if let Some(snap) = cached {
            if needs_bg_refresh {
                let me = Arc::clone(self);
                let worker = thread::Builder::new()
                    .name("chrome-stream-swr".to_string())
                    .spawn(move || {
                        let fetched = me.fetch_from_relay(Duration::from_millis(1500));
                        me.finish_refresh(generation, previous_update, fetched, false);
                    });
                if worker.is_err() {
                    self.finish_refresh(generation, previous_update, None, false);
                }
            }
            return Some(snap);
        }

        if wait_in_flight {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.refreshing && !cold_wait.is_zero() {
                let (guard, _) = self
                    .ready_cv
                    .wait_timeout_while(st, cold_wait, |s| {
                        s.refreshing
                            && s.generation == generation
                            && s.updated_at == previous_update
                    })
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
            }
            if st.revokes_in_flight != 0
                || st.updated_at.is_none_or(|t| t.elapsed() > max_stale_ttl)
            {
                return None;
            }
            return st.snapshot.clone();
        }

        let fetched = self.fetch_from_relay(cold_wait.max(Duration::from_millis(200)));
        self.finish_refresh(generation, previous_update, fetched, clear_on_failure);
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.revokes_in_flight != 0 || st.updated_at.is_none_or(|t| t.elapsed() > max_stale_ttl) {
            return None;
        }
        st.snapshot.clone()
    }

    pub(crate) fn get_swr(self: &Arc<Self>, cold_wait: Duration) -> Option<BootSnapshot> {
        self.get_swr_with_ttl(cold_wait, SWR_MAX_STALE_TTL)
    }

    pub fn stage_status(self: &Arc<Self>, cold_wait: Duration) -> Option<Value> {
        self.get_swr_with_ttl(cold_wait, SWR_FRESH_TTL)
            .map(|snapshot| stage_status_from_snapshot(&snapshot.metadata))
    }

    #[cfg(not(test))]
    pub(crate) fn refresh_keep_fresh(&self) {
        let (generation, previous_update) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.refreshing
                || st.revokes_in_flight != 0
                || st
                    .updated_at
                    .is_some_and(|t| t.elapsed() < KEEP_FRESH_INTERVAL)
            {
                return;
            }
            st.refreshing = true;
            (st.generation, st.updated_at)
        };
        let fetched = self.fetch_from_relay(Duration::from_millis(1500));
        self.finish_refresh(generation, previous_update, fetched, false);
    }

    #[cfg(not(test))]
    pub(crate) fn wait_stop(&self, timeout: Duration) -> bool {
        let Ok(guard) = self.stop_mu.lock() else {
            return true;
        };
        if *guard {
            return true;
        }
        let (guard, _) = self
            .stop_cv
            .wait_timeout_while(guard, timeout, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    #[cfg(not(test))]
    pub(crate) fn stop_keep_fresh(&self) {
        if let Ok(mut stopped) = self.stop_mu.lock() {
            *stopped = true;
            self.stop_cv.notify_all();
        }
    }

    pub fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    pub fn begin_revoke(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.generation += 1;
        st.revokes_in_flight += 1;
        st.snapshot = None;
        st.updated_at = None;
        st.refreshing = false;
        self.ready_cv.notify_all();
    }

    pub fn finish_revoke(&self, confirmed: Option<&Value>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.generation += 1;
        st.revokes_in_flight -= 1;
        if st.revokes_in_flight == 0 {
            if let Some(sc) = confirmed {
                Self::merge_result(&mut st, sc, None);
            }
        }
        self.ready_cv.notify_all();
    }

    pub fn update_from_tool_result(&self, generation: u64, sc: &Value) {
        self.update_from_tool_result_with_image(generation, sc, None);
    }

    /// Merges metadata in place and shares `Arc<str>` pixels with zero allocation.
    pub(crate) fn update_from_tool_result_with_image(
        &self,
        generation: u64,
        sc: &Value,
        ext_img: Option<&Arc<str>>,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.generation != generation || st.revokes_in_flight != 0 {
            return;
        }
        Self::merge_result(&mut st, sc, ext_img);
        self.ready_cv.notify_all();
    }

    fn merge_result(st: &mut SwrState, sc: &Value, ext_img: Option<&Arc<str>>) {
        let BootSnapshot {
            metadata: snap,
            image,
        } = st.snapshot.get_or_insert_with(|| BootSnapshot {
            metadata: json!({
                "hostname": "localhost",
                "appVersion": APP_VERSION,
                "connected": false,
                "connectionMode": Value::Null,
                "crisp": false,
                "format": Value::Null,
                "connecting": false,
                "tabs": [],
                "tabsHash": "empty",
                "changed": false,
                "unchanged": true,
                "seq": 0,
                "frameHash": "",
                "imageBytes": 0,
                "qualityApplied": "low",
            }),
            image: Arc::from(""),
        });

        let connected = sc.get("connected").and_then(Value::as_bool);
        if let Some(c) = connected {
            snap["connected"] = json!(c);
        }
        let mut mode_changed = false;
        if let Some(mode) = sc.get("connectionMode") {
            mode_changed = snap.get("connectionMode") != Some(mode);
            snap["connectionMode"] = mode.clone();
            if mode == "personal" {
                snap["remotePort"] = Value::Null;
            }
        }
        if let Some(rp) = sc.get("remotePort") {
            snap["remotePort"] = rp.clone();
        }
        for key in ["locale", "pauseEpoch", "connecting"] {
            if let Some(value) = sc.get(key) {
                snap[key] = value.clone();
            }
        }
        if let Some(pf) = sc.get("portFile").filter(|v| !v.is_null()) {
            snap["portFile"] = pf.clone();
            if let Some(valid) = pf.get("valid").and_then(Value::as_bool) {
                snap["chromeReady"] = json!(valid);
            }
        }

        if connected == Some(false) {
            snap["connectionMode"] = Value::Null;
            snap["remotePort"] = Value::Null;
            snap["crisp"] = json!(false);
            snap["format"] = Value::Null;
            snap["paused"] = json!(false);
            snap["screencastPausedIdle"] = json!(false);
            snap["noTabs"] = json!(false);
            snap["dialog"] = Value::Null;
            snap["tabs"] = json!([]);
            snap["tabsHash"] = json!("empty");
            snap["activeTargetId"] = Value::Null;
            snap["page"] =
                json!({ "title": "", "url": "", "viewportWidth": 1280, "viewportHeight": 800 });
            clear_boot_frame(snap);
            *image = Arc::from("");
        } else {
            for key in ["paused", "screencastPausedIdle"] {
                if let Some(b) = sc.get(key).and_then(Value::as_bool) {
                    snap[key] = json!(b);
                }
            }
            if let Some(dlg) = sc.get("dialog") {
                snap["dialog"] = dlg.clone();
            }
            let no_tabs = sc
                .get("noTabs")
                .and_then(Value::as_bool)
                .or_else(|| sc.get("tabs").and_then(Value::as_array).map(Vec::is_empty))
                .unwrap_or_else(|| snap["noTabs"] == true);
            let prev_tid = snap
                .get("activeTargetId")
                .and_then(Value::as_str)
                .map(String::from);
            if no_tabs {
                snap["noTabs"] = json!(true);
                snap["activeTargetId"] = Value::Null;
            } else {
                snap["noTabs"] = json!(false);
                if let Some(tid) = sc.get("activeTargetId").filter(|v| !v.is_null()) {
                    snap["activeTargetId"] = tid.clone();
                }
            }
            let target_changed =
                prev_tid.as_deref() != snap.get("activeTargetId").and_then(Value::as_str);

            if let Some(ep) = sc.get("epoch").filter(|v| !v.is_null()) {
                snap["epoch"] = ep.clone();
            }
            if let Some(tabs) = sc.get("tabs").filter(|v| v.is_array()) {
                snap["tabs"] = tabs.clone();
            }
            if let Some(th) = sc
                .get("tabsHash")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                snap["tabsHash"] = json!(th);
            }
            if let Some(page) = sc.get("page").filter(|v| v.is_object()) {
                snap["page"] = page.clone();
            }
            if let Some(q) = sc.get("qualityApplied").and_then(Value::as_str) {
                snap["qualityApplied"] = json!(q);
            }

            if target_changed || mode_changed || no_tabs {
                clear_boot_frame(snap);
                *image = Arc::from("");
                snap["crisp"] = json!(false);
                snap["format"] = Value::Null;
            }
            if !no_tabs {
                for key in ["crisp", "format"] {
                    if let Some(value) = sc.get(key) {
                        snap[key] = value.clone();
                    }
                }
                if sc["changed"] == true {
                    let img_len = ext_img
                        .map(|a| a.len())
                        .or_else(|| sc["imageDataUrl"].as_str().map(str::len))
                        .unwrap_or(0);
                    if img_len > 0 && img_len <= BOOT_SNAPSHOT_MAX_DATA_URL_CHARS {
                        if snap["frameHash"] != sc["frameHash"] || image.is_empty() {
                            if let Some(img_arc) = ext_img {
                                *image = Arc::clone(img_arc);
                            } else if let Some(s) = sc["imageDataUrl"].as_str() {
                                *image = Arc::from(s);
                            }
                        }
                        for key in ["imageBytes", "seq", "frameHash"] {
                            snap[key] = sc[key].clone();
                        }
                        snap["changed"] = json!(true);
                        snap["unchanged"] = json!(false);
                    } else {
                        clear_boot_frame(snap);
                        *image = Arc::from("");
                    }
                }
            }
        }

        redact_relay_payload(snap);
        snap["appVersion"] = json!(APP_VERSION);
        snap["bootTs"] = json!(now_epoch_ms());
        st.updated_at = Some(Instant::now());
    }
}
