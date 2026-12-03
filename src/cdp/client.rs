use crate::cdp::capture::{self, FramePipeline, SCREENCAST_IDLE_STOP};
use crate::cdp::input::InputDispatcher;
use crate::cdp::protocol::{CdpTransport, TransportFactory};
use crate::cdp::session::{ConnectionMode, TransportState};
pub(crate) use crate::cdp::snapshot::{now_iso, ScreencastEnvelope};
pub use crate::cdp::snapshot::{
    CdpError, FrameRecord, FrameReply, InputBatchParams, InputEvent, JsDialogInfo, PollFrameParams,
    BOOT_SNAPSHOT_MAX_DATA_URL_CHARS,
};
use crate::cdp::targets::{self, TabStateStore};
use crate::config::Config;
use crate::settings::{SettingsStore, DEFAULT_NEW_TAB_URL};
use crate::stream::profiles::{QualityProfile, TabInfo};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
use crate::cdp::capture::SCREENCAST_TIER_DWELL;
#[cfg(test)]
use crate::cdp::input::edit_command_def_for_os;
#[cfg(test)]
use crate::cdp::protocol::TransportEvent;

pub(crate) const CMD_TIMEOUT: Duration = Duration::from_secs(12);

struct PendingCall {
    tx: mpsc::Sender<Result<Value, CdpError>>,
    method: String,
}

/// Facade coordinating orthogonal CDP subsystems (`TransportState`, `TabStateStore`,
/// `FramePipeline`, and `InputDispatcher`).
pub struct CdpClient {
    pub(crate) port_files: Vec<PathBuf>,
    pub(crate) debug_port: u16,
    pub(crate) debug_port_from_env: bool,
    pub(crate) remote_port: Option<u16>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) settings: Option<Arc<SettingsStore>>,
    pub(crate) ws_url_override: Option<String>,
    pub(crate) ws_factory: Option<TransportFactory>,
    pub(crate) connect_lock: Mutex<()>,
    pub(crate) revoke_gen: AtomicU64,
    #[cfg(test)]
    pub(crate) waiting_to_connect: std::sync::atomic::AtomicUsize,
    pub(crate) transport_state: Mutex<TransportState>,
    pub(crate) tabs: Mutex<TabStateStore>,
    pub(crate) capture: Mutex<FramePipeline>,
    pub(crate) screencast_lock: Mutex<()>,
    pending: Mutex<HashMap<u64, PendingCall>>,
    pub(crate) next_id: AtomicU64,
    frame_notify: (Mutex<u64>, Condvar),
    pub(crate) fallback_port_ready: AtomicU16,
    pub(crate) last_remote_port: AtomicU16,
    pub(crate) warming: AtomicBool,
    pub(crate) disposed: AtomicBool,
}

impl CdpClient {
    pub fn from_config(cfg: &Config) -> Arc<Self> {
        let settings = Some(SettingsStore::new(cfg.data_dir.clone()));
        Self::build(
            cfg.port_files.clone(),
            cfg.debug_port,
            cfg.debug_port_from_env,
            cfg.remote_port,
            Some(cfg.data_dir.clone()),
            settings,
            None,
            None,
            true,
        )
    }

    #[allow(dead_code)]
    pub fn new_with_candidates(port_files: Vec<PathBuf>, debug_port: u16) -> Arc<Self> {
        Self::build(
            port_files, debug_port, false, None, None, None, None, None, true,
        )
    }

    #[allow(dead_code)]
    pub fn new(port_file: PathBuf, debug_port: u16) -> Arc<Self> {
        Self::new_with_candidates(vec![port_file], debug_port)
    }

    pub fn with_real_ws(ws_url_override: String) -> Arc<Self> {
        Self::build(
            vec![PathBuf::from("/tmp/nonexistent-port-file")],
            9222,
            false,
            None,
            None,
            None,
            Some(ws_url_override),
            None,
            false,
        )
    }

    pub fn with_factory(
        port_file: PathBuf,
        debug_port: u16,
        ws_url_override: Option<String>,
        ws_factory: TransportFactory,
        spawn_keepalive: bool,
    ) -> Arc<Self> {
        Self::with_candidates_and_factory(
            vec![port_file],
            debug_port,
            ws_url_override,
            ws_factory,
            spawn_keepalive,
        )
    }

    pub fn with_remote_factory(
        port_file: PathBuf,
        debug_port: u16,
        remote_port: Option<u16>,
        data_dir: Option<PathBuf>,
        ws_factory: TransportFactory,
    ) -> Arc<Self> {
        Self::build(
            vec![port_file],
            debug_port,
            false,
            remote_port,
            data_dir,
            None,
            None,
            Some(ws_factory),
            false,
        )
    }

    pub fn with_candidates_and_factory(
        port_files: Vec<PathBuf>,
        debug_port: u16,
        ws_url_override: Option<String>,
        ws_factory: TransportFactory,
        spawn_keepalive: bool,
    ) -> Arc<Self> {
        Self::build(
            port_files,
            debug_port,
            false,
            None,
            None,
            None,
            ws_url_override,
            Some(ws_factory),
            spawn_keepalive,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        port_files: Vec<PathBuf>,
        debug_port: u16,
        debug_port_from_env: bool,
        remote_port: Option<u16>,
        data_dir: Option<PathBuf>,
        settings: Option<Arc<SettingsStore>>,
        ws_url_override: Option<String>,
        ws_factory: Option<TransportFactory>,
        spawn_keepalive: bool,
    ) -> Arc<Self> {
        let client = Arc::new(Self {
            port_files,
            debug_port,
            debug_port_from_env,
            remote_port,
            data_dir,
            settings,
            ws_url_override,
            ws_factory,
            connect_lock: Mutex::new(()),
            revoke_gen: AtomicU64::new(0),
            #[cfg(test)]
            waiting_to_connect: std::sync::atomic::AtomicUsize::new(0),
            transport_state: Mutex::new(TransportState::new()),
            tabs: Mutex::new(TabStateStore::new()),
            capture: Mutex::new(FramePipeline::new()),
            screencast_lock: Mutex::new(()),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            frame_notify: (Mutex::new(0), Condvar::new()),
            fallback_port_ready: AtomicU16::new(0),
            last_remote_port: AtomicU16::new(0),
            warming: AtomicBool::new(false),
            disposed: AtomicBool::new(false),
        });

        if spawn_keepalive {
            let weak = Arc::downgrade(&client);
            let _ = thread::Builder::new()
                .name("chrome-stream-keepalive".to_string())
                .spawn(move || loop {
                    thread::sleep(Duration::from_secs(2));
                    let Some(c) = weak.upgrade() else { break };
                    if c.disposed.load(Ordering::SeqCst) {
                        break;
                    }
                    c.keepalive_tick();
                });
        }
        client
    }

    pub fn default_new_tab_url(&self) -> String {
        self.settings
            .as_ref()
            .map(|s| s.current().effective_new_tab_url().to_string())
            .unwrap_or_else(|| DEFAULT_NEW_TAB_URL.to_string())
    }

    pub fn idle_pause_timeout(&self) -> Option<Duration> {
        self.settings
            .as_ref()
            .map(|s| s.current().effective_idle_pause())
            .unwrap_or(Some(SCREENCAST_IDLE_STOP))
    }

    pub fn effective_debug_port(&self) -> u16 {
        if self.debug_port_from_env {
            return self.debug_port;
        }
        self.settings
            .as_ref()
            .and_then(|s| s.current().debug_port)
            .unwrap_or(self.debug_port)
    }

    pub fn effective_remote_port(&self) -> Option<u16> {
        self.remote_port
            .or_else(|| self.settings.as_ref().and_then(|s| s.current().remote_port))
    }

    pub fn is_connected(&self) -> bool {
        self.transport_state.lock().unwrap().is_open()
    }

    pub fn connection_mode(&self) -> Option<&'static str> {
        match self.transport_state.lock().unwrap().connection_mode()? {
            ConnectionMode::Personal => Some("personal"),
            ConnectionMode::Remote => Some("remote"),
        }
    }

    pub fn connected_remote_port(&self) -> Option<u16> {
        self.transport_state.lock().unwrap().active_remote_port()
    }

    pub fn is_connecting(&self) -> bool {
        self.transport_state.lock().unwrap().connecting
    }

    pub fn is_paused(&self) -> bool {
        self.tabs.lock().unwrap().paused
    }

    pub fn pause_epoch(&self) -> u64 {
        self.tabs.lock().unwrap().pause_epoch
    }

    #[cfg(test)]
    pub fn is_screencast_idle_paused(&self) -> bool {
        self.capture.lock().unwrap().screencast_idle_paused
    }

    #[cfg(test)]
    pub fn rewind_capture_idle(&self, age: Duration) {
        let mut cap = self.capture.lock().unwrap();
        cap.capture_idle_at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
    }

    #[cfg(test)]
    pub fn rewind_screencast_started_at(&self, age: Duration) {
        let mut cap = self.capture.lock().unwrap();
        cap.screencast_started_at =
            Some(Instant::now().checked_sub(age).unwrap_or_else(Instant::now));
    }

    pub fn active_target_id(&self) -> Option<String> {
        self.tabs.lock().unwrap().active_target_id.clone()
    }

    pub fn active_dialog(&self) -> Value {
        self.tabs.lock().unwrap().active_dialog_value()
    }

    pub fn tab_epoch(&self) -> u64 {
        self.tabs.lock().unwrap().tab_epoch
    }

    pub fn deduped_frames(&self) -> u64 {
        self.capture.lock().unwrap().deduped_frames
    }

    #[cfg(test)]
    pub fn screencast_target_id(&self) -> Option<String> {
        self.capture.lock().unwrap().screencast_target_id.clone()
    }

    #[cfg(test)]
    pub fn screencast_profile(&self) -> Option<String> {
        self.capture.lock().unwrap().screencast_profile.clone()
    }

    pub(crate) fn handle_target_gone(&self, target_id: &str, mark_closed: bool) -> bool {
        let active_changed = self
            .tabs
            .lock()
            .unwrap()
            .mark_target_gone(target_id, mark_closed);
        {
            let mut cap = self.capture.lock().unwrap();
            cap.clear_screencast_if_target(target_id);
            cap.clear_frame_if_target(target_id);
        }
        active_changed
    }

    pub(crate) fn notify_frame_waiters(&self) {
        let (lock, cvar) = &self.frame_notify;
        let mut gen = lock.lock().unwrap();
        *gen = gen.wrapping_add(1);
        cvar.notify_all();
    }

    pub(crate) fn wait_for_next_frame(
        &self,
        since_seq: u64,
        timeout: Duration,
        expected_target_id: Option<&str>,
        wait_for_settle: bool,
    ) {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &self.frame_notify;
        let mut gen = lock.lock().unwrap();
        loop {
            if !self.is_connected() {
                return;
            }
            {
                let mut ts = self.tabs.lock().unwrap();
                if ts.paused {
                    return;
                }
                if let Some(tid) = expected_target_id {
                    if ts.is_recently_closed(tid)
                        || ts.has_dialog(tid)
                        || ts.active_target_id.as_deref() != Some(tid)
                    {
                        return;
                    }
                }
            }
            let now = Instant::now();
            let next_wake = {
                let cap = self.capture.lock().unwrap();
                if cap.screencast_idle_paused {
                    return;
                }
                if let Some(f) = &cap.latest_frame {
                    let target_ok = expected_target_id.is_none_or(|tid| f.target_id == tid);
                    if target_ok && f.seq > since_seq {
                        return;
                    }
                }
                if wait_for_settle {
                    expected_target_id
                        .and_then(|tid| cap.settle_deadline(tid))
                        .map_or(deadline, |settle_at| deadline.min(settle_at))
                } else {
                    deadline
                }
            };
            if now >= next_wake {
                return;
            }
            let (next_gen, _) = cvar.wait_timeout(gen, next_wake - now).unwrap();
            gen = next_gen;
        }
    }

    pub(crate) fn wait_for_notify(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.frame_notify;
        let gen = lock.lock().unwrap();
        let start_gen = *gen;
        let (next_gen, res) = cvar.wait_timeout(gen, timeout).unwrap();
        !res.timed_out() && *next_gen != start_gen
    }

    pub(crate) fn reset_connection_state(&self, had_transport: bool) {
        self.tabs.lock().unwrap().reset_on_disconnect(had_transport);
        self.capture.lock().unwrap().reset_on_disconnect();
        self.fail_all_pending("Chrome CDP connection closed");
    }

    pub(crate) fn fail_all_pending(&self, reason: &str) {
        let drained: Vec<PendingCall> = self
            .pending
            .lock()
            .unwrap()
            .drain()
            .map(|(_, v)| v)
            .collect();
        for p in drained {
            let _ = p.tx.send(Err(CdpError::new(reason)));
        }
    }

    pub(crate) fn handle_incoming_message(&self, generation: u64, raw: &str) {
        // Hot path: parse `Page.screencastFrame` directly with zero-copy borrowed `data`
        // so duplicate and changed frames never allocate a 150+ KiB `serde_json::Value` tree.
        // Restrict the marker probe to the first 192 bytes (and skip `"id":` responses) so
        // large `Page.captureScreenshot` replies never pay an O(N) full-string scan.
        let raw_bytes = raw.as_bytes();
        let probe = &raw_bytes[..raw_bytes.len().min(192)];
        const SC_TAG: &[u8] = b"\"Page.screencastFrame\"";
        if !raw.starts_with("{\"id\":") && probe.windows(SC_TAG.len()).any(|w| w == SC_TAG) {
            if let Ok(env) = serde_json::from_str::<ScreencastEnvelope<'_>>(raw) {
                if env.id.is_none() && env.method.as_deref() == Some("Page.screencastFrame") {
                    self.handle_screencast_fast(generation, env);
                    return;
                }
            }
        }

        let Ok(msg) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let tr = self.transport_state.lock().unwrap();
        if tr.transport.is_none()
            || tr.connect_generation != generation
            || self.disposed.load(Ordering::SeqCst)
        {
            return;
        }

        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            let entry = self.pending.lock().unwrap().remove(&id);
            drop(tr);
            if let Some(entry) = entry {
                if let Some(err_obj) = msg.get("error") {
                    let message = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| err_obj.to_string());
                    let code = err_obj.get("code").and_then(Value::as_i64);
                    let _ = entry.tx.send(Err(CdpError {
                        message,
                        cdp_code: code,
                        method: Some(entry.method),
                    }));
                } else {
                    let res = msg.get("result").cloned().unwrap_or_else(|| json!({}));
                    let _ = entry.tx.send(Ok(res));
                }
            }
            return;
        }

        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return;
        };
        if method == "Page.screencastFrame" {
            let fields = crate::cdp::snapshot::extract_screencast_value(&msg);
            let ack = fields
                .ack_session_id
                .and_then(|fa| tr.transport.as_ref().map(|t| (Arc::clone(t), fa)));
            let wake = self.ingest_screencast_frame(&fields);
            drop(tr);
            if let Some((transport, frame_ack)) = ack {
                self.send_screencast_ack(transport.as_ref(), frame_ack, fields.session_id);
            }
            if wake {
                self.notify_frame_waiters();
            }
            return;
        }
        let wake = self.handle_target_event(method, &msg);
        drop(tr);
        if wake {
            self.notify_frame_waiters();
        }
    }

    fn ingest_screencast_frame(&self, f: &crate::cdp::snapshot::ScreencastFields<'_>) -> bool {
        let Some(data) = f.data.filter(|d| !d.is_empty()) else {
            return false;
        };
        let mut tabs = self.tabs.lock().unwrap();
        let Some(tid) = f.session_id.and_then(|s| tabs.target_for_session(s)) else {
            return false;
        };
        if tabs.paused
            || tabs.active_target_id.as_deref() != Some(tid.as_str())
            || tabs.is_recently_closed(&tid)
        {
            return false;
        }
        let mut capture = self.capture.lock().unwrap();
        if capture.screencast_target_id.as_deref() != Some(tid.as_str()) {
            return false;
        }
        capture.cache_viewport(&tid, f.vw, f.vh);
        capture.record_scroll_offset(&tid, f.sx, f.sy);
        capture.ingest_motion_frame(&tid, data, f.vw, f.vh)
    }

    fn handle_screencast_fast(&self, generation: u64, env: ScreencastEnvelope<'_>) {
        let tr = self.transport_state.lock().unwrap();
        let Some(transport) = tr.transport.as_ref() else {
            return;
        };
        if tr.connect_generation != generation || self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let fields = env.fields();
        let ack = fields
            .ack_session_id
            .map(|frame_ack| (Arc::clone(transport), frame_ack));
        let wake = self.ingest_screencast_frame(&fields);
        drop(tr);

        // Always ACK Chrome even when the late frame from a previous target was dropped!
        if let Some((transport, frame_ack)) = ack {
            self.send_screencast_ack(transport.as_ref(), frame_ack, fields.session_id);
        }
        if wake {
            self.notify_frame_waiters();
        }
    }

    fn send_screencast_ack(
        &self,
        transport: &dyn CdpTransport,
        frame_ack: i64,
        session_id: Option<&str>,
    ) {
        if !transport.is_open() {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = String::with_capacity(128);
        let _ = write!(
            msg,
            r#"{{"id":{id},"method":"Page.screencastFrameAck","params":{{"sessionId":{frame_ack}}}"#
        );
        if let Some(sid) = session_id {
            if sid
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                let _ = write!(msg, r#","sessionId":"{sid}"}}"#);
            } else {
                let _ = write!(
                    msg,
                    r#","sessionId":{}}}"#,
                    serde_json::to_string(sid).unwrap_or_else(|_| "\"\"".into())
                );
            }
        } else {
            msg.push('}');
        }
        let _ = transport.send_text(&msg);
    }

    fn handle_target_event(&self, method: &str, msg: &Value) -> bool {
        let params = msg.get("params");
        match method {
            "Page.javascriptDialogOpening" => {
                let Some(p) = params else { return false };
                let sid = msg.get("sessionId").and_then(Value::as_str);
                let field = |k, d: &str| p.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
                self.tabs.lock().unwrap().open_dialog(
                    sid,
                    field("type", "alert"),
                    field("message", ""),
                    field("defaultPrompt", ""),
                    field("url", ""),
                )
            }
            "Page.javascriptDialogClosed" => {
                let sid = msg.get("sessionId").and_then(Value::as_str);
                self.tabs.lock().unwrap().close_dialog_for_session(sid)
            }
            "Target.targetDestroyed" => msg
                .pointer("/params/targetId")
                .and_then(Value::as_str)
                .is_some_and(|tid| self.handle_target_gone(tid, true)),
            "Target.detachedFromTarget" => {
                let sid = params
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str);
                let param_tid = params
                    .and_then(|p| p.get("targetId"))
                    .and_then(Value::as_str);
                let detached = self.tabs.lock().unwrap().detach_session(sid, param_tid);
                if let Some(tid) = detached {
                    self.capture
                        .lock()
                        .unwrap()
                        .clear_screencast_if_target(&tid);
                }
                false
            }
            "Target.targetCreated" => {
                let switched = self
                    .tabs
                    .lock()
                    .unwrap()
                    .handle_target_created(params.and_then(|p| p.get("targetInfo")));
                if switched {
                    let mut cap = self.capture.lock().unwrap();
                    cap.clear_latest_frame();
                    cap.notify_activity();
                }
                true
            }
            "Target.targetInfoChanged" => {
                self.tabs.lock().unwrap().invalidate_tab_cache();
                false
            }
            _ => false,
        }
    }

    pub fn send_no_wait(&self, method: &str, params: Value, session_id: Option<&str>) {
        let transport = self.transport_state.lock().unwrap().transport.clone();
        if let Some(t) = transport {
            self.send_on_transport(t.as_ref(), method, params, session_id);
        }
    }

    pub(crate) fn send_on_transport(
        &self,
        transport: &dyn CdpTransport,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) {
        if !transport.is_open() {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            payload["sessionId"] = json!(sid);
        }
        let _ = transport.send_text(&payload.to_string());
    }

    pub fn send_cdp(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        self.send_cdp_at_generation(None, method, params, session_id, timeout)
    }

    pub(crate) fn transport_generation(&self) -> u64 {
        self.transport_state.lock().unwrap().connect_generation
    }

    pub(crate) fn with_current_tabs<T>(
        &self,
        generation: u64,
        apply: impl FnOnce(&mut TabStateStore) -> T,
    ) -> Result<T, CdpError> {
        let state = self.transport_state.lock().unwrap();
        if state.connect_generation != generation || !state.is_open() {
            return Err(CdpError::new("Chrome CDP connection changed"));
        }
        Ok(apply(&mut self.tabs.lock().unwrap()))
    }

    pub(crate) fn send_cdp_at_generation(
        self: &Arc<Self>,
        generation: Option<u64>,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            payload["sessionId"] = json!(sid);
        }

        let (tx, rx) = mpsc::channel();
        let transport = {
            let state = self.transport_state.lock().unwrap();
            if generation.is_some_and(|g| g != state.connect_generation) {
                return Err(CdpError::new("Chrome CDP connection changed"));
            }
            let transport = state
                .transport
                .as_ref()
                .filter(|t| t.is_open())
                .ok_or_else(|| CdpError::new("Chrome CDP connection closed"))?;
            self.pending.lock().unwrap().insert(
                id,
                PendingCall {
                    tx,
                    method: method.to_string(),
                },
            );
            Arc::clone(transport)
        };

        if let Err(err_msg) = transport.send_text(&payload.to_string()) {
            self.pending.lock().unwrap().remove(&id);
            return Err(CdpError::new(err_msg));
        }

        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap().remove(&id);
                Err(CdpError::new(format!("CDP timeout on {method}")))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.pending.lock().unwrap().remove(&id);
                Err(CdpError::new("Chrome CDP connection closed"))
            }
        }
    }

    pub fn list_tabs(self: &Arc<Self>, force: bool) -> Result<Vec<TabInfo>, CdpError> {
        targets::list_tabs(self, force)
    }

    pub fn resolve_target_id(
        self: &Arc<Self>,
        requested_id: Option<&str>,
        force_tabs: bool,
        update_active: bool,
    ) -> Result<(Option<String>, Vec<TabInfo>), CdpError> {
        targets::resolve_target_id(self, requested_id, force_tabs, update_active)
    }

    pub fn attach(self: &Arc<Self>, target_id: &str) -> Result<String, CdpError> {
        targets::attach(self, target_id)
    }

    pub fn stop_screencast(self: &Arc<Self>) {
        capture::stop_screencast(self);
    }

    pub fn ensure_screencast(
        self: &Arc<Self>,
        target_id: &str,
        quality_preset: &str,
        rtt_ms: f64,
    ) -> Result<(String, &'static QualityProfile), CdpError> {
        capture::ensure_screencast(
            self,
            target_id,
            quality_preset,
            (rtt_ms > 0.0).then_some(rtt_ms),
            false,
        )
    }

    pub fn warm_active_tab(self: &Arc<Self>, quality_preset: Option<&str>, rtt_ms: f64) {
        capture::warm_active_tab(self, quality_preset, rtt_ms);
    }

    pub fn close_tab(
        self: &Arc<Self>,
        target_id_to_close: Option<&str>,
        target_epoch: Option<u64>,
        quality_preset: Option<&str>,
    ) -> Result<Value, CdpError> {
        targets::close_tab(self, target_id_to_close, target_epoch, quality_preset)
    }

    pub fn poll_frame(self: &Arc<Self>, params: PollFrameParams) -> Result<Value, CdpError> {
        capture::poll_frame_reply(self, params).map(FrameReply::into_value)
    }

    pub fn poll_frame_reply(
        self: &Arc<Self>,
        params: PollFrameParams,
    ) -> Result<FrameReply, CdpError> {
        capture::poll_frame_reply(self, params)
    }

    pub fn dispatch_input_batch(
        self: &Arc<Self>,
        params: InputBatchParams,
    ) -> Result<Value, CdpError> {
        InputDispatcher::dispatch_batch_reply(self, params).map(FrameReply::into_value)
    }

    pub fn dispatch_input_batch_reply(
        self: &Arc<Self>,
        params: InputBatchParams,
    ) -> Result<FrameReply, CdpError> {
        InputDispatcher::dispatch_batch_reply(self, params)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/cdp_client.rs"]
pub mod tests;
