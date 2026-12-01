use crate::cdp::capture::{self, FramePipeline, SCREENCAST_IDLE_STOP};
#[cfg(not(test))]
use crate::cdp::discovery::is_loopback_port_alive;
use crate::cdp::discovery::{
    discover_port_file, probe_debug_port_ws_url, validate_loopback_ws_url, PortFileStatus,
};
use crate::cdp::input::InputDispatcher;
use crate::cdp::launcher;
use crate::cdp::protocol::{
    CancelSignal, CdpTransport, TransportEvent, TransportFactory, WsTransport,
};
use crate::cdp::targets::{self, TabStateStore};
use crate::config::Config;
use crate::i18n::{chrome_not_found_error, current_lang};
use crate::settings::{SettingsStore, DEFAULT_NEW_TAB_URL};
use crate::stream::dedup::{base64_decode, base64_encode, hash_tabs, is_target_gone_error};
use crate::stream::profiles::{QualityProfile, TabInfo};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
use crate::cdp::capture::SCREENCAST_TIER_DWELL;
#[cfg(test)]
use crate::cdp::input::edit_command_def_for_os;

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(65);
pub(crate) const CMD_TIMEOUT: Duration = Duration::from_secs(12);
pub const BOOT_SNAPSHOT_MAX_DATA_URL_CHARS: usize = 120_000;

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
    pub image_bytes: usize,
    pub crisp: bool,
    pub format: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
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

struct PendingCall {
    tx: mpsc::Sender<Result<Value, CdpError>>,
    method: String,
}

pub struct ExportedSession {
    pub stream: TcpStream,
    pub meta: Value,
    pub revoke_gen: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum ConnectionMode {
    Personal,
    Remote,
}

struct TransportState {
    transport: Option<Arc<dyn CdpTransport>>,
    connecting: bool,
    connect_cancel: Option<Arc<CancelSignal>>,
    connection_mode: Option<ConnectionMode>,
    endpoint: Option<String>,
    connected_port: Option<u16>,
    connect_generation: u64,
    last_keepalive_at: Instant,
}

impl TransportState {
    fn new() -> Self {
        Self {
            transport: None,
            connecting: false,
            connect_cancel: None,
            connection_mode: None,
            endpoint: None,
            connected_port: None,
            connect_generation: 0,
            last_keepalive_at: Instant::now(),
        }
    }

    fn connection_mode(&self) -> Option<ConnectionMode> {
        self.connection_mode.filter(|_| self.is_open())
    }

    fn active_remote_port(&self) -> Option<u16> {
        (self.connection_mode() == Some(ConnectionMode::Remote))
            .then_some(self.connected_port)
            .flatten()
    }

    fn is_open(&self) -> bool {
        self.transport
            .as_ref()
            .map(|t| t.is_open())
            .unwrap_or(false)
    }
}

/// Facade coordinating orthogonal CDP subsystems (`TransportState`, `TabStateStore`,
/// `FramePipeline`, and `InputDispatcher`).
pub struct CdpClient {
    port_files: Vec<PathBuf>,
    debug_port: u16,
    debug_port_from_env: bool,
    remote_port: Option<u16>,
    data_dir: Option<PathBuf>,
    settings: Option<Arc<SettingsStore>>,
    ws_url_override: Option<String>,
    ws_factory: Option<TransportFactory>,
    connect_lock: Mutex<()>,
    revoke_gen: AtomicU64,
    #[cfg(test)]
    waiting_to_connect: std::sync::atomic::AtomicUsize,
    transport_state: Mutex<TransportState>,
    pub(crate) tabs: Mutex<TabStateStore>,
    pub(crate) capture: Mutex<FramePipeline>,
    pub(crate) screencast_lock: Mutex<()>,
    pending: Mutex<HashMap<u64, PendingCall>>,
    next_id: AtomicU64,
    frame_notify: (Mutex<u64>, Condvar),
    fallback_port_ready: AtomicU16,
    last_remote_port: AtomicU16,
    warming: AtomicBool,
    disposed: AtomicBool,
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

    #[cfg(test)]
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

    #[cfg(test)]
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

    #[cfg(test)]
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

    #[cfg(test)]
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

    pub fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        self.disconnect();
    }

    fn keepalive_tick(self: &Arc<Self>) {
        self.tabs.lock().unwrap().prune_closed();
        let need_ping = {
            let mut tr = self.transport_state.lock().unwrap();
            let now = Instant::now();
            let ping =
                tr.is_open() && now.duration_since(tr.last_keepalive_at) >= KEEPALIVE_INTERVAL;
            if ping {
                tr.last_keepalive_at = now;
            }
            ping
        };
        if need_ping {
            let _ = self.send_cdp(
                "Browser.getVersion",
                json!({}),
                None,
                Duration::from_secs(5),
            );
        }
        capture::check_idle_screencast_stop(self);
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

    /// Keeps background tabs compositing & focus-responsive via `Emulation.setFocusEmulationEnabled`
    /// without calling `Target.activateTarget` or `Page.bringToFront` (preventing macOS focus steal).
    pub fn sync_focus_emulation(&self, target_id: Option<&str>) {
        let (prev_sid, next_sid) = {
            let mut tabs = self.tabs.lock().unwrap();
            let desired = target_id.and_then(|tid| tabs.session_for(tid));
            if tabs.focused_session == desired {
                return;
            }
            let prev = tabs.focused_session.take();
            tabs.focused_session = desired.clone();
            (prev, desired)
        };
        if let Some(prev) = prev_sid {
            self.send_no_wait(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": false }),
                Some(&prev),
            );
        }
        if let Some(next) = next_sid {
            self.send_no_wait(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
                Some(&next),
            );
        }
    }

    pub fn port_file_status(&self) -> PortFileStatus {
        discover_port_file(&self.port_files)
    }

    fn probe_remote_endpoint(&self) -> Option<(u16, String)> {
        if let Some(pinned) = self.effective_remote_port() {
            return probe_debug_port_ws_url(pinned).map(|url| (pinned, url));
        }
        if let Some(dir) = self.data_dir.as_deref() {
            if let Some((port, url)) = launcher::discover_managed_remote_ws_url(dir) {
                self.last_remote_port.store(port, Ordering::Relaxed);
                return Some((port, url));
            }
        }
        let debug_port = self.effective_debug_port();
        let remembered = self.last_remote_port.load(Ordering::Relaxed);
        if remembered > 0 && remembered != debug_port {
            if let Some(url) = probe_debug_port_ws_url(remembered) {
                return Some((remembered, url));
            }
        }
        let pf = self.port_file_status();
        let personal_owns_debug_port = pf.valid && pf.port == Some(debug_port);
        if !personal_owns_debug_port {
            if let Some(url) = probe_debug_port_ws_url(debug_port) {
                return Some((debug_port, url));
            }
        }
        None
    }

    /// Background non-blocking Chrome readiness probe (DevToolsActivePort + optional loopback debug port).
    /// Never opens a Chrome WebSocket so it never triggers Chrome's Allow dialog prematurely.
    pub fn prewarm_readiness(&self) {
        let pf = self.port_file_status();
        if pf.valid {
            self.fallback_port_ready.store(0, Ordering::Relaxed);
            return;
        }
        let port = self.probe_remote_endpoint().map(|(p, _)| p).unwrap_or(0);
        self.fallback_port_ready.store(port, Ordering::Relaxed);
    }

    fn effective_fallback_port(&self) -> u16 {
        #[cfg(not(test))]
        {
            let mut fb_port = self.fallback_port_ready.load(Ordering::Relaxed);
            if fb_port > 0 && !is_loopback_port_alive(fb_port) {
                fb_port = 0;
                self.fallback_port_ready.store(0, Ordering::Relaxed);
            }
            if fb_port == 0 {
                fb_port = self.probe_remote_endpoint().map(|(p, _)| p).unwrap_or(0);
                self.fallback_port_ready.store(fb_port, Ordering::Relaxed);
            }
            fb_port
        }
        #[cfg(test)]
        {
            self.fallback_port_ready.load(Ordering::Relaxed)
        }
    }

    /// Privacy-safe port summary for MCP/UI payloads (never leaks local home path or browser WS UUID).
    pub fn public_port_file(&self) -> Value {
        if let Some(remote_port) = self.connected_remote_port() {
            return json!({
                "exists": true,
                "valid": true,
                "stale": false,
                "port": remote_port,
                "updatedAt": Value::Null,
                "fallback": true,
            });
        }
        let pf = self.port_file_status();
        let mut summary = pf.public_summary();
        if !pf.valid {
            let fb_port = self.effective_fallback_port();
            if fb_port > 0 {
                summary["valid"] = json!(true);
                summary["stale"] = json!(false);
                summary["port"] = json!(fb_port);
                summary["fallback"] = json!(true);
            }
        }
        summary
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

    pub fn pause(self: &Arc<Self>) {
        self.tabs.lock().unwrap().set_paused(true);
        self.capture.lock().unwrap().screencast_idle_paused = false;
        self.stop_screencast();
        self.notify_frame_waiters();
    }

    pub fn resume(&self) {
        self.tabs.lock().unwrap().set_paused(false);
        self.capture.lock().unwrap().notify_activity();
        self.notify_frame_waiters();
    }

    pub(crate) fn pause_status(&self) -> (bool, bool, u64) {
        let state = self.transport_state.lock().unwrap();
        let tabs = self.tabs.lock().unwrap();
        let connected = state.is_open();
        (connected, connected && tabs.paused, tabs.pause_epoch)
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

    #[cfg(test)]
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

    pub fn status_snapshot(&self, relay_pid: u32, relay_version: &str) -> Value {
        let port_file = self.public_port_file();
        let chrome_ready = port_file
            .get("valid")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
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
            let f = if connected {
                cap.latest_frame.as_ref().and_then(|f| {
                    if active_tid.as_deref() == Some(f.target_id.as_str()) {
                        Some(Arc::clone(f))
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            (
                connected && cap.screencast_idle_paused,
                f,
                cap.latest_frame_is_crisp(),
                cap.screencast_profile
                    .clone()
                    .unwrap_or_else(|| "low".into()),
                cap.screencast_target_id.is_some(),
            )
        };

        // Only warm on cold start when NO screencast is active; never downgrade an active stream!
        if connected && !paused && !idle_paused && !tabs.is_empty() && !has_active_sc {
            self.warm_in_background(quality_preset.map(String::from), rtt_ms);
        }

        let embedded_frame = frame
            .as_ref()
            .filter(|f| f.image_data_url.len() <= BOOT_SNAPSHOT_MAX_DATA_URL_CHARS);
        let tab_meta = active_tid
            .as_deref()
            .and_then(|id| tabs.iter().find(|t| t.target_id == id));
        let title = tab_meta.map(|t| t.title.as_str()).unwrap_or("");
        let url = tab_meta.map(|t| t.url.as_str()).unwrap_or("");
        let t_hash = hash_tabs(&tabs);
        let port_file = self.public_port_file();
        let chrome_ready = port_file
            .get("valid")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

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
            "tabsHash": t_hash,
            "page": {
                "title": title,
                "url": url,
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
            "format": frame.as_ref().map(|f| f.format.as_str()),
            "qualityApplied": profile,
            "relayVersion": relay_version,
            "relayPid": relay_pid,
            "checkedAt": now_iso(),
        })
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
                    let target_ok = expected_target_id
                        .map(|tid| f.target_id == tid)
                        .unwrap_or(true);
                    if target_ok && f.seq > since_seq {
                        return;
                    }
                }
                if wait_for_settle {
                    expected_target_id
                        .and_then(|target_id| cap.settle_deadline(target_id))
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

    pub fn disconnect(&self) {
        self.sync_focus_emulation(None);
        let (old_transport, cancel_signal) = {
            let mut tr = self.transport_state.lock().unwrap();
            self.revoke_gen.fetch_add(1, Ordering::SeqCst);
            tr.connect_generation += 1;
            tr.connecting = false;
            let cancel = tr.connect_cancel.take();
            let old = tr.transport.take();
            tr.connection_mode = None;
            tr.endpoint = None;
            tr.connected_port = None;
            self.reset_connection_state(old.is_some());
            (old, cancel)
        };
        if let Some(cancel) = cancel_signal {
            cancel.cancel();
        }
        self.notify_frame_waiters();
        if let Some(t) = old_transport {
            t.close();
        }
    }

    pub fn was_revoked_since(&self, revoke_gen: u64) -> bool {
        self.revoke_gen.load(Ordering::SeqCst) != revoke_gen
    }

    /// Quiesces the active Chrome WebSocket at an RFC 6455 message boundary and exports
    /// its raw TCP stream + session state for zero-reauthorization live relay handoff.
    pub fn export_session(self: &Arc<Self>) -> Result<ExportedSession, String> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err("Relay is shutting down".into());
        }
        let revoke_gen = self.revoke_gen.load(Ordering::SeqCst);
        let _connect_guard = self
            .connect_lock
            .try_lock()
            .map_err(|_| "Relay is busy connecting".to_string())?;
        if !self.is_connected() || self.is_connecting() {
            return Err("No active Chrome session to export".into());
        }
        let (transport, generation) = {
            let tr = self.transport_state.lock().unwrap();
            if tr.connecting || !tr.is_open() {
                return Err("No active Chrome session to export".into());
            }
            let Some(t) = tr.transport.as_ref() else {
                return Err("No active Chrome session to export".into());
            };
            (Arc::clone(t), tr.connect_generation)
        };
        // Stop any active screencast so Chrome stops pushing frames during the handoff window.
        self.stop_screencast();

        let Some((stream, residual)) = transport.take_handoff() else {
            return Err("Active transport does not support live handoff".into());
        };

        let (mode, endpoint, connected_port) = {
            let mut tr = self.transport_state.lock().unwrap();
            if tr.connect_generation != generation {
                return Err("Chrome session changed during handoff".into());
            }
            tr.connect_generation += 1;
            tr.connecting = false;
            let _ = tr.transport.take();
            let mode = tr.connection_mode.take();
            let endpoint = tr.endpoint.take();
            let port = tr.connected_port.take();
            (mode, endpoint, port)
        };

        let Some(endpoint) = endpoint else {
            return Err("Missing endpoint metadata for handoff".into());
        };
        let mode_str = match mode.unwrap_or(ConnectionMode::Personal) {
            ConnectionMode::Personal => "personal",
            ConnectionMode::Remote => "remote",
        };
        let (paused, pause_epoch, tab_epoch, active_target_id, sessions, focused_session) = {
            let mut ts = self.tabs.lock().unwrap();
            let out = (
                ts.paused,
                ts.pause_epoch,
                ts.tab_epoch,
                ts.active_target_id.clone(),
                ts.sessions.clone(),
                ts.focused_session.clone(),
            );
            ts.reset_on_disconnect(false);
            out
        };
        let frame_seq = {
            let mut cap = self.capture.lock().unwrap();
            let seq = cap.frame_seq;
            cap.reset_on_disconnect();
            seq
        };
        self.fail_all_pending("Chrome CDP session handed off to upgraded relay");
        self.notify_frame_waiters();

        let next_id = self.next_id.load(Ordering::SeqCst);
        let meta = json!({
            "connectionMode": mode_str,
            "endpoint": endpoint,
            "connectedPort": connected_port,
            "paused": paused,
            "pauseEpoch": pause_epoch,
            "tabEpoch": tab_epoch,
            "activeTargetId": active_target_id,
            "frameSeq": frame_seq,
            "nextId": next_id,
            "residualBase64": base64_encode(&residual),
            "sessions": sessions,
            "focusedSession": focused_session,
        });
        Ok(ExportedSession {
            stream,
            meta,
            revoke_gen,
        })
    }

    /// Adopts a live loopback Chrome WebSocket TCP stream handed off from a previous relay
    /// version without reopening the WebSocket or re-triggering Chrome's Allow dialog.
    pub fn adopt_session(self: &Arc<Self>, stream: TcpStream, meta: Value) -> Result<(), String> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err("Relay is shutting down".into());
        }
        let endpoint = meta
            .get("endpoint")
            .and_then(Value::as_str)
            .ok_or("Missing endpoint in handoff metadata")?
            .to_string();
        let (_, validated_port, _) = validate_loopback_ws_url(&endpoint)?;
        let peer = stream
            .peer_addr()
            .map_err(|e| format!("Invalid handed-off TCP socket: {e}"))?;
        if peer.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            && peer.ip() != std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        {
            return Err("Refusing non-loopback handed-off socket".into());
        }
        let mode = match meta.get("connectionMode").and_then(Value::as_str) {
            Some("remote") => ConnectionMode::Remote,
            Some("personal") | None => ConnectionMode::Personal,
            Some(_) => return Err("Invalid connectionMode in handoff metadata".into()),
        };
        let residual_b64 = meta
            .get("residualBase64")
            .and_then(Value::as_str)
            .unwrap_or("");
        if residual_b64.len() > 256 * 1024 {
            return Err("Handoff residual buffer exceeded limit".into());
        }
        let residual = base64_decode(residual_b64)?;
        let connected_port = meta
            .get("connectedPort")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0)
            .or(Some(validated_port));
        let paused = meta.get("paused").and_then(Value::as_bool).unwrap_or(false);
        let pause_epoch = meta.get("pauseEpoch").and_then(Value::as_u64).unwrap_or(0);
        let tab_epoch = meta
            .get("tabEpoch")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1);
        let frame_seq = meta.get("frameSeq").and_then(Value::as_u64).unwrap_or(0);
        let active_target_id = meta
            .get("activeTargetId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let focused_session = meta
            .get("focusedSession")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let next_id = meta.get("nextId").and_then(Value::as_u64).unwrap_or(1);

        let _connect_guard = self
            .connect_lock
            .try_lock()
            .map_err(|_| "Relay is busy connecting".to_string())?;
        let generation = {
            let mut tr = self.transport_state.lock().unwrap();
            if tr.is_open() || tr.connecting {
                return Err("Relay already has an active session".into());
            }
            tr.connect_generation += 1;
            tr.connect_generation
        };

        // Restore session metadata BEFORE starting the WebSocket reader so incoming CDP events
        // cannot race with or be wiped by `tabs.reset_on_disconnect`.
        self.next_id
            .fetch_max(next_id.saturating_add(64), Ordering::SeqCst);
        {
            let mut ts = self.tabs.lock().unwrap();
            ts.reset_on_disconnect(false);
            ts.paused = paused;
            ts.pause_epoch = pause_epoch;
            ts.tab_epoch = tab_epoch;
            ts.active_target_id = active_target_id;
            if let Some(map) = meta.get("sessions").and_then(Value::as_object) {
                for (tid, sid) in map.iter().take(256) {
                    if let Some(sid_str) = sid.as_str().filter(|s| !s.is_empty()) {
                        if targets::is_valid_target_id(tid) {
                            ts.record_attach(tid, sid_str);
                        }
                    }
                }
            }
            ts.focused_session = focused_session.filter(|sid| ts.target_for_session(sid).is_some());
        }
        {
            let mut cap = self.capture.lock().unwrap();
            cap.reset_on_disconnect();
            cap.frame_seq = cap.frame_seq.max(frame_seq);
            cap.notify_activity();
        }

        let weak = Arc::downgrade(self);
        let on_event = Arc::new(move |ev: TransportEvent| {
            let Some(client) = weak.upgrade() else { return };
            match ev {
                TransportEvent::Text(raw) => client.handle_incoming_message(generation, &raw),
                TransportEvent::Closed => client.handle_transport_closed(generation),
            }
        });
        let transport: Arc<dyn CdpTransport> = {
            let mut tr = self.transport_state.lock().unwrap();
            if tr.connect_generation != generation || self.disposed.load(Ordering::SeqCst) {
                return Err("Relay state changed during adopt".into());
            }
            let transport: Arc<dyn CdpTransport> =
                WsTransport::from_adopted(stream, residual, on_event)?;
            tr.transport = Some(Arc::clone(&transport));
            tr.connection_mode = Some(mode);
            tr.endpoint = Some(endpoint);
            tr.connected_port = connected_port;
            tr.last_keepalive_at = Instant::now();
            if mode == ConnectionMode::Remote {
                if let Some(port) = connected_port {
                    self.last_remote_port.store(port, Ordering::Relaxed);
                    self.fallback_port_ready.store(port, Ordering::Relaxed);
                }
            }
            transport
        };

        let disc_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let disc_payload = json!({
            "id": disc_id,
            "method": "Target.setDiscoverTargets",
            "params": { "discover": true },
        })
        .to_string();
        if let Err(err) = transport.send_text(&disc_payload) {
            self.disconnect();
            return Err(format!("Adopted Chrome WebSocket write failed: {err}"));
        }
        self.notify_frame_waiters();
        Ok(())
    }

    fn reset_connection_state(&self, had_transport: bool) {
        self.tabs.lock().unwrap().reset_on_disconnect(had_transport);
        self.capture.lock().unwrap().reset_on_disconnect();
        self.fail_all_pending("Chrome CDP connection closed");
    }

    fn fail_all_pending(&self, reason: &str) {
        let drained: Vec<PendingCall> = {
            let mut map = self.pending.lock().unwrap();
            map.drain().map(|(_, v)| v).collect()
        };
        for p in drained {
            let _ = p.tx.send(Err(CdpError::new(reason)));
        }
    }

    /// Explicitly establishes a CDP WebSocket connection to Chrome.
    /// ONLY invoked by explicit `connect` RPC (never by background polls or input batches).
    pub fn ensure_connected(self: &Arc<Self>) -> Result<(), CdpError> {
        self.ensure_connected_with_mode("auto")
    }

    pub fn ensure_connected_with_mode(self: &Arc<Self>, mode: &str) -> Result<(), CdpError> {
        let requested = match mode {
            "auto" => None,
            "personal" => Some(ConnectionMode::Personal),
            "remote" => Some(ConnectionMode::Remote),
            _ => {
                return Err(CdpError::new(
                    "Invalid connect mode. Expected auto, personal, or remote.",
                ))
            }
        };
        self.connect(requested, None)
    }

    pub fn launch_remote(self: &Arc<Self>, data_dir: &Path) -> Result<(), CdpError> {
        self.connect(Some(ConnectionMode::Remote), Some(data_dir))
    }

    fn connect(
        self: &Arc<Self>,
        requested: Option<ConnectionMode>,
        launch_dir: Option<&Path>,
    ) -> Result<(), CdpError> {
        let revoke_gen = self.revoke_gen.load(Ordering::SeqCst);
        let revoked = || {
            self.revoke_gen.load(Ordering::SeqCst) != revoke_gen
                || self.disposed.load(Ordering::SeqCst)
        };
        #[cfg(test)]
        self.waiting_to_connect.fetch_add(1, Ordering::SeqCst);
        let _connect_guard = self.connect_lock.lock().unwrap();
        #[cfg(test)]
        self.waiting_to_connect.fetch_sub(1, Ordering::SeqCst);
        let cancelled = || CdpError::new("CDP connection cancelled by disconnect");
        let cancel_signal = Arc::new(CancelSignal::new());
        let discovery_generation = {
            let mut tr = self.transport_state.lock().unwrap();
            if revoked() {
                return Err(cancelled());
            }
            if tr.is_open()
                && requested.is_none_or(|mode| tr.connection_mode == Some(mode))
                && launch_dir.is_none()
            {
                self.capture.lock().unwrap().notify_activity();
                return Ok(());
            }
            tr.connecting = true;
            tr.connect_cancel = Some(Arc::clone(&cancel_signal));
            tr.connect_generation
        };

        let endpoint = self.resolve_endpoint(requested, launch_dir, revoked);
        let (generation, old_transport, url, mode) = {
            let mut tr = self.transport_state.lock().unwrap();
            if tr.connect_generation != discovery_generation || revoked() {
                tr.connect_cancel = None;
                return Err(cancelled());
            }
            let (url, mode) = match endpoint {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    tr.connecting = false;
                    tr.connect_cancel = None;
                    return Err(err);
                }
            };
            if launch_dir.is_some()
                && tr.is_open()
                && tr.connection_mode == Some(mode)
                && tr.endpoint.as_deref() == Some(url.as_str())
            {
                tr.connecting = false;
                tr.connect_cancel = None;
                if let Some(port) = tr.active_remote_port() {
                    self.last_remote_port.store(port, Ordering::Relaxed);
                    self.fallback_port_ready.store(port, Ordering::Relaxed);
                }
                self.capture.lock().unwrap().notify_activity();
                return Ok(());
            }
            let old = tr.transport.take();
            tr.connection_mode = None;
            tr.endpoint = None;
            tr.connected_port = None;
            if old.is_some() {
                self.reset_connection_state(true);
            }
            tr.connect_generation += 1;
            (tr.connect_generation, old, url, mode)
        };
        if let Some(old) = old_transport {
            old.close();
            self.notify_frame_waiters();
        }

        let weak = Arc::downgrade(self);
        let on_event = Arc::new(move |ev: TransportEvent| {
            let Some(client) = weak.upgrade() else { return };
            match ev {
                TransportEvent::Text(raw) => client.handle_incoming_message(generation, &raw),
                TransportEvent::Closed => client.handle_transport_closed(generation),
            }
        });

        let connect_res = match &self.ws_factory {
            Some(factory) => (factory)(&url, CONNECT_TIMEOUT, on_event),
            None => WsTransport::connect_with_cancel(
                &url,
                CONNECT_TIMEOUT,
                Some(cancel_signal.as_ref()),
                on_event,
            )
            .map(|ws| ws as Arc<dyn CdpTransport>),
        }
        .map_err(CdpError::new);
        let transport = {
            let mut tr = self.transport_state.lock().unwrap();
            tr.connect_cancel = None;
            if tr.connect_generation != generation || revoked() {
                drop(tr);
                if let Ok(late) = connect_res {
                    late.close();
                }
                return Err(cancelled());
            }
            tr.connecting = false;
            let transport = connect_res?;
            let connected_port = validate_loopback_ws_url(&url).ok().map(|(_, port, _)| port);
            tr.transport = Some(Arc::clone(&transport));
            tr.connection_mode = Some(mode);
            tr.endpoint = Some(url);
            tr.connected_port = connected_port;
            if mode == ConnectionMode::Remote {
                if let Some(port) = connected_port {
                    self.last_remote_port.store(port, Ordering::Relaxed);
                    self.fallback_port_ready.store(port, Ordering::Relaxed);
                }
            }
            tr.last_keepalive_at = Instant::now();
            self.tabs.lock().unwrap().set_paused(false);
            self.capture.lock().unwrap().notify_activity();
            transport
        };
        self.send_on_transport(
            transport.as_ref(),
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
            None,
        );
        Ok(())
    }

    fn resolve_endpoint(
        &self,
        requested: Option<ConnectionMode>,
        launch_dir: Option<&Path>,
        revoked: impl Fn() -> bool,
    ) -> Result<(String, ConnectionMode), CdpError> {
        if let Some(data_dir) = launch_dir {
            let url = launcher::launch_remote(
                data_dir,
                self.effective_debug_port(),
                self.effective_remote_port(),
                revoked,
            )
            .map_err(CdpError::new)?;
            return Ok((url, ConnectionMode::Remote));
        }
        if let Some(url) = &self.ws_url_override {
            return Ok((url.clone(), requested.unwrap_or(ConnectionMode::Personal)));
        }
        if requested != Some(ConnectionMode::Remote) {
            if let Some(url) = self.port_file_status().ws_url {
                return Ok((url, ConnectionMode::Personal));
            }
        }
        if requested != Some(ConnectionMode::Personal) {
            if let Some((port, url)) = self.probe_remote_endpoint() {
                self.last_remote_port.store(port, Ordering::Relaxed);
                return Ok((url, ConnectionMode::Remote));
            }
        }
        Err(CdpError::new(chrome_not_found_error(current_lang())))
    }

    fn handle_transport_closed(&self, generation: u64) {
        {
            let mut tr = self.transport_state.lock().unwrap();
            if tr.connect_generation != generation {
                return;
            }
            tr.connect_generation += 1;
            tr.connecting = false;
            let had_transport = tr.transport.take().is_some();
            tr.connection_mode = None;
            tr.endpoint = None;
            tr.connected_port = None;
            self.reset_connection_state(had_transport);
        }
        self.notify_frame_waiters();
    }

    fn handle_incoming_message(&self, generation: u64, raw: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(raw) else {
            return;
        };

        let tr = self.transport_state.lock().unwrap();
        let Some(transport) = tr.transport.as_ref() else {
            return;
        };
        if tr.connect_generation != generation || self.disposed.load(Ordering::SeqCst) {
            return;
        }

        if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
            let entry = { self.pending.lock().unwrap().remove(&id) };
            if let Some(entry) = entry {
                if let Some(err_obj) = msg.get("error") {
                    let message = err_obj
                        .get("message")
                        .and_then(|m| m.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| err_obj.to_string());
                    let code = err_obj.get("code").and_then(|c| c.as_i64());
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

        let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
            return;
        };
        let ack = (method == "Page.screencastFrame")
            .then(|| msg.pointer("/params/sessionId")?.as_i64())
            .flatten()
            .map(|frame_ack| (Arc::clone(transport), frame_ack));
        let wake = self.handle_target_event(method, &msg);
        drop(tr);

        if let Some((transport, frame_ack)) = ack {
            self.send_on_transport(
                transport.as_ref(),
                "Page.screencastFrameAck",
                json!({ "sessionId": frame_ack }),
                msg.get("sessionId").and_then(Value::as_str),
            );
        }
        if wake {
            self.notify_frame_waiters();
        }
    }

    fn handle_target_event(&self, method: &str, msg: &Value) -> bool {
        let params = msg.get("params");

        match method {
            "Page.screencastFrame" => {
                let Some(p) = params else { return false };
                let sid = msg.get("sessionId").and_then(|v| v.as_str());

                let Some(data) = p.get("data").and_then(|v| v.as_str()) else {
                    return false;
                };
                if data.is_empty() {
                    return false;
                }
                let vw = p
                    .pointer("/metadata/deviceWidth")
                    .and_then(|v| v.as_f64())
                    .map(|n| n.round() as u32)
                    .filter(|&n| n > 0)
                    .unwrap_or(1280);
                let vh = p
                    .pointer("/metadata/deviceHeight")
                    .and_then(|v| v.as_f64())
                    .map(|n| n.round() as u32)
                    .filter(|&n| n > 0)
                    .unwrap_or(800);
                let sx = p
                    .pointer("/metadata/scrollOffsetX")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let sy = p
                    .pointer("/metadata/scrollOffsetY")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);

                let mut tabs = self.tabs.lock().unwrap();
                let Some(tid) = sid.and_then(|session| tabs.target_for_session(session)) else {
                    return false;
                };
                if tabs.paused
                    || tabs.active_target_id.as_deref() != Some(&tid)
                    || tabs.is_recently_closed(&tid)
                {
                    return false;
                }
                let mut capture = self.capture.lock().unwrap();
                if capture.screencast_target_id.as_deref() != Some(&tid) {
                    return false;
                }
                capture.cache_viewport(&tid, vw, vh);
                capture.record_scroll_offset(&tid, sx, sy);
                capture.ingest_motion_frame(&tid, data, vw, vh)
            }
            "Page.javascriptDialogOpening" => {
                let Some(p) = params else { return false };
                let sid = msg.get("sessionId").and_then(|v| v.as_str());
                let dtype = p
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("alert")
                    .to_string();
                let message = p
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let default_prompt = p
                    .get("defaultPrompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let url = p
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.tabs
                    .lock()
                    .unwrap()
                    .open_dialog(sid, dtype, message, default_prompt, url)
            }
            "Page.javascriptDialogClosed" => {
                let sid = msg.get("sessionId").and_then(|v| v.as_str());
                self.tabs.lock().unwrap().close_dialog_for_session(sid)
            }
            "Target.targetDestroyed" => msg
                .pointer("/params/targetId")
                .and_then(Value::as_str)
                .is_some_and(|tid| self.handle_target_gone(tid, true)),
            "Target.detachedFromTarget" => {
                let sid = params
                    .and_then(|p| p.get("sessionId"))
                    .and_then(|v| v.as_str());
                let param_tid = params
                    .and_then(|p| p.get("targetId"))
                    .and_then(|v| v.as_str());
                if let Some(tid) = self.tabs.lock().unwrap().detach_session(sid, param_tid) {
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

    fn send_on_transport(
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
            if generation.is_some_and(|generation| generation != state.connect_generation) {
                return Err(CdpError::new("Chrome CDP connection changed"));
            }
            let transport = state
                .transport
                .as_ref()
                .filter(|transport| transport.is_open())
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

    pub fn warm_in_background(self: &Arc<Self>, quality_preset: Option<String>, rtt_ms: f64) {
        if self.disposed.load(Ordering::Acquire) || self.warming.swap(true, Ordering::AcqRel) {
            return;
        }
        let client = Arc::clone(self);
        let worker = thread::Builder::new()
            .name("chrome-stream-warm".to_string())
            .spawn(move || {
                if client.is_connected() {
                    client.warm_active_tab(quality_preset.as_deref(), rtt_ms);
                } else {
                    client.prewarm_readiness();
                }
                client.warming.store(false, Ordering::Release);
            });
        if worker.is_err() {
            self.warming.store(false, Ordering::Release);
        }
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
        capture::poll_frame(self, params)
    }

    pub fn dispatch_input_batch(
        self: &Arc<Self>,
        params: InputBatchParams,
    ) -> Result<Value, CdpError> {
        InputDispatcher::dispatch_batch(self, params)
    }
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::cdp::protocol::EventCallback;
    use crate::stream::dedup::base64_encode;
    use crate::stream::profiles::{PROFILE_HIGH, PROFILE_ULTRA};
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;

    type MockTransportHolder = Arc<Mutex<Option<Arc<MockTransport>>>>;

    struct MockState {
        tabs: Vec<TabInfo>,
        sent: Vec<Value>,
        session_to_target: HashMap<String, String>,
        next_sid: u64,
        next_tab: u64,
        shot_counter: u64,
        fail_attach_once: HashSet<String>,
        fail_click_for: HashSet<String>,
        fail_screencast_for: HashSet<String>,
        fail_eval_for: HashSet<String>,
        fail_layout_metrics_for: HashSet<String>,
        layout_metrics_vp: Option<(u32, u32)>,
        layout_metrics_scroll: Option<(f64, f64)>,
        auto_screencast_b64: Option<String>,
        empty_webp_shots: usize,
        deferred_screenshot: Option<mpsc::Sender<u64>>,
        popup_after_mouse_press: bool,
    }

    struct MockTransport {
        open: AtomicBool,
        state: Mutex<MockState>,
        on_event: EventCallback,
    }

    impl MockTransport {
        fn new(tabs: Vec<TabInfo>, on_event: EventCallback) -> Arc<Self> {
            Arc::new(Self {
                open: AtomicBool::new(true),
                state: Mutex::new(MockState {
                    tabs,
                    sent: Vec::new(),
                    session_to_target: HashMap::new(),
                    next_sid: 1,
                    next_tab: 100,
                    shot_counter: 0,
                    fail_attach_once: HashSet::new(),
                    fail_click_for: HashSet::new(),
                    fail_screencast_for: HashSet::new(),
                    fail_eval_for: HashSet::new(),
                    fail_layout_metrics_for: HashSet::new(),
                    layout_metrics_vp: None,
                    layout_metrics_scroll: None,
                    auto_screencast_b64: None,
                    empty_webp_shots: 0,
                    deferred_screenshot: None,
                    popup_after_mouse_press: false,
                }),
                on_event,
            })
        }

        fn push_event(&self, method: &str, params: Value, session_id: Option<&str>) {
            let mut msg = json!({ "method": method, "params": params });
            if let Some(sid) = session_id {
                msg["sessionId"] = json!(sid);
            }
            (self.on_event)(TransportEvent::Text(msg.to_string()));
        }

        fn reply(&self, id: u64, result: Value) {
            (self.on_event)(TransportEvent::Text(
                json!({ "id": id, "result": result }).to_string(),
            ));
        }

        fn error(&self, id: u64, code: i64, message: &str) {
            (self.on_event)(TransportEvent::Text(
                json!({ "id": id, "error": { "code": code, "message": message } }).to_string(),
            ));
        }
    }

    impl CdpTransport for MockTransport {
        fn send_text(&self, text: &str) -> Result<(), String> {
            if !self.is_open() {
                return Err("Chrome CDP connection closed".to_string());
            }
            let msg: Value = serde_json::from_str(text).unwrap();
            let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let method = msg
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let session_id = msg
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(String::from);

            let mut post_events: Vec<(String, Value, Option<String>)> = Vec::new();
            let reply_val: Result<Value, (i64, String)> = {
                let mut st = self.state.lock().unwrap();
                st.sent.push(msg);

                match method.as_str() {
                    "Target.setDiscoverTargets" => {
                        for tab in &st.tabs {
                            post_events.push((
                                "Target.targetCreated".into(),
                                json!({ "targetInfo": {
                                    "targetId": tab.target_id, "type": "page",
                                    "title": tab.title, "url": tab.url,
                                } }),
                                None,
                            ));
                        }
                        Ok(json!({}))
                    }
                    "Browser.getVersion"
                    | "Page.enable"
                    | "Emulation.setFocusEmulationEnabled"
                    | "Page.handleJavaScriptDialog"
                    | "Page.screencastFrameAck"
                    | "Page.stopScreencast"
                    | "Input.dispatchKeyEvent"
                    | "Input.insertText"
                    | "Page.reload" => Ok(json!({})),

                    "Target.getTargets" => {
                        let infos: Vec<Value> = st
                            .tabs
                            .iter()
                            .map(|t| {
                                json!({
                                    "targetId": t.target_id,
                                    "type": "page",
                                    "title": t.title,
                                    "url": t.url,
                                })
                            })
                            .collect();
                        Ok(json!({ "targetInfos": infos }))
                    }

                    "Target.createTarget" => {
                        st.next_tab += 1;
                        let tid = format!("tab-new-{}", st.next_tab);
                        let url = params
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("about:blank")
                            .to_string();
                        st.tabs.push(TabInfo {
                            target_id: tid.clone(),
                            title: if url == "about:blank" {
                                "New Tab".into()
                            } else {
                                url.clone()
                            },
                            url,
                        });
                        Ok(json!({ "targetId": tid }))
                    }

                    "Target.activateTarget" => {
                        let tid = params
                            .get("targetId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if st.tabs.iter().any(|t| t.target_id == tid) {
                            Ok(json!({}))
                        } else {
                            Err((-32000, "No target with given id found".into()))
                        }
                    }

                    "Target.closeTarget" => {
                        let tid = params
                            .get("targetId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let before = st.tabs.len();
                        st.tabs.retain(|t| t.target_id != tid);
                        if st.tabs.len() == before {
                            Err((-32000, "No target with given id found".into()))
                        } else {
                            post_events.push((
                                "Target.targetDestroyed".into(),
                                json!({ "targetId": tid }),
                                None,
                            ));
                            Ok(json!({ "success": true }))
                        }
                    }

                    "Target.attachToTarget" => {
                        let tid = params
                            .get("targetId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if st.fail_attach_once.remove(tid) {
                            st.tabs.retain(|t| t.target_id != tid);
                            Err((-32000, "No target with given id found".into()))
                        } else if st.tabs.iter().any(|t| t.target_id == tid) {
                            let sid = format!("sid-{}", st.next_sid);
                            st.next_sid += 1;
                            st.session_to_target.insert(sid.clone(), tid.to_string());
                            Ok(json!({ "sessionId": sid }))
                        } else {
                            Err((-32000, "No target with given id found".into()))
                        }
                    }

                    "Page.startScreencast" => {
                        let tid = session_id
                            .as_deref()
                            .and_then(|s| st.session_to_target.get(s))
                            .cloned()
                            .unwrap_or_default();
                        if !st.tabs.iter().any(|t| t.target_id == tid) {
                            Err((-32000, "No target with given id found".into()))
                        } else if st.fail_screencast_for.contains(&tid) {
                            Err((-32000, "Cannot capture chrome:// page".into()))
                        } else {
                            if let Some(b64) = st.auto_screencast_b64.clone() {
                                post_events.push((
                                    "Page.screencastFrame".into(),
                                    json!({
                                        "data": b64,
                                        "metadata": { "deviceWidth": 1280, "deviceHeight": 800 },
                                        "sessionId": 1,
                                    }),
                                    session_id.clone(),
                                ));
                            }
                            Ok(json!({}))
                        }
                    }

                    "Runtime.evaluate" => {
                        let tid = session_id
                            .as_deref()
                            .and_then(|s| st.session_to_target.get(s))
                            .cloned()
                            .unwrap_or_default();
                        if st.fail_eval_for.contains(&tid) {
                            Err((-32000, "Cannot evaluate on chrome:// page".into()))
                        } else {
                            Ok(json!({ "result": { "value": "[1440,900]" } }))
                        }
                    }

                    "Page.getLayoutMetrics" => {
                        let tid = session_id
                            .as_deref()
                            .and_then(|s| st.session_to_target.get(s))
                            .cloned()
                            .unwrap_or_default();
                        if st.fail_layout_metrics_for.contains(&tid) {
                            Err((-32000, "Layout metrics unavailable".into()))
                        } else {
                            let (w, h) = st.layout_metrics_vp.unwrap_or((1366, 768));
                            let (sx, sy) = st.layout_metrics_scroll.unwrap_or((0.0, 0.0));
                            Ok(json!({
                                "cssVisualViewport": { "pageX": sx, "pageY": sy, "clientWidth": w, "clientHeight": h },
                                "cssLayoutViewport": { "pageX": sx, "pageY": sy, "clientWidth": w, "clientHeight": h },
                            }))
                        }
                    }

                    "Page.captureScreenshot" => {
                        if let Some(waiting) = st.deferred_screenshot.take() {
                            waiting.send(id).unwrap();
                            return Ok(());
                        }
                        if params["format"] == "webp" && st.empty_webp_shots > 0 {
                            st.empty_webp_shots -= 1;
                            drop(st);
                            self.reply(id, json!({ "data": "" }));
                            return Ok(());
                        }
                        st.shot_counter += 1;
                        let n = st.shot_counter;
                        let tid = session_id
                            .as_deref()
                            .and_then(|s| st.session_to_target.get(s))
                            .cloned()
                            .unwrap_or_default();
                        let q = params.get("quality").and_then(|v| v.as_u64()).unwrap_or(50);
                        let raw = format!("shot:{tid}:{q}:{n}");
                        Ok(json!({ "data": base64_encode(raw.as_bytes()) }))
                    }

                    "Input.dispatchMouseEvent" => {
                        let tid = session_id
                            .as_deref()
                            .and_then(|s| st.session_to_target.get(s))
                            .cloned()
                            .unwrap_or_default();
                        if st.fail_click_for.contains(&tid)
                            || !st.tabs.iter().any(|t| t.target_id == tid)
                        {
                            st.tabs.retain(|t| t.target_id != tid);
                            Err((-32000, "No target with given id found".into()))
                        } else {
                            if params["type"] == "mousePressed" && st.popup_after_mouse_press {
                                st.popup_after_mouse_press = false;
                                st.tabs.push(tab("t-popup", "Popup", "https://popup.test"));
                                post_events.push((
                                    "Target.targetCreated".into(),
                                    json!({ "targetInfo": {
                                        "targetId": "t-popup", "type": "page", "openerId": tid,
                                    }}),
                                    None,
                                ));
                            }
                            Ok(json!({}))
                        }
                    }

                    _ => Ok(json!({})),
                }
            };

            match reply_val {
                Ok(v) => self.reply(id, v),
                Err((code, msg)) => self.error(id, code, &msg),
            }
            for (m, p, s) in post_events {
                self.push_event(&m, p, s.as_deref());
            }
            Ok(())
        }

        fn is_open(&self) -> bool {
            self.open.load(Ordering::SeqCst)
        }

        fn close(&self) {
            if self.open.swap(false, Ordering::SeqCst) {
                (self.on_event)(TransportEvent::Closed);
            }
        }
    }

    fn make_unconnected_mock_client(
        tabs: Vec<TabInfo>,
    ) -> (Arc<CdpClient>, MockTransportHolder, Arc<AtomicUsize>) {
        let holder: MockTransportHolder = Arc::new(Mutex::new(None));
        let dials = Arc::new(AtomicUsize::new(0));
        let h_clone = Arc::clone(&holder);
        let d_clone = Arc::clone(&dials);
        let factory: TransportFactory = Arc::new(move |_url, _timeout, on_event| {
            d_clone.fetch_add(1, Ordering::SeqCst);
            let t = MockTransport::new(tabs.clone(), on_event);
            *h_clone.lock().unwrap() = Some(Arc::clone(&t));
            Ok(t as Arc<dyn CdpTransport>)
        });
        let client = CdpClient::with_factory(
            PathBuf::from("/tmp/nonexistent-port-file"),
            9222,
            Some("ws://127.0.0.1:9222/devtools/browser/mock".into()),
            factory,
            false,
        );
        (client, holder, dials)
    }

    fn make_mock_client(tabs: Vec<TabInfo>) -> (Arc<CdpClient>, MockTransportHolder) {
        let (client, holder, _) = make_unconnected_mock_client(tabs);
        client.ensure_connected().unwrap();
        (client, holder)
    }

    fn tab(id: &str, title: &str, url: &str) -> TabInfo {
        TabInfo {
            target_id: id.into(),
            title: title.into(),
            url: url.into(),
        }
    }

    #[test]
    fn disconnect_and_dispose_cancel_a_pending_handshake() {
        for dispose in [false, true] {
            let (started_tx, started_rx) = mpsc::sync_channel(0);
            let (release_tx, release_rx) = mpsc::channel();
            let release = Mutex::new(Some(release_rx));
            let factory: TransportFactory = Arc::new(move |_, _, on_event| {
                let transport =
                    MockTransport::new(vec![tab("t1", "Home", "https://home.test")], on_event);
                let release = release.lock().unwrap().take();
                if let Some(release) = release {
                    started_tx.send(Arc::clone(&transport)).unwrap();
                    release.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                Ok(transport)
            });
            let client = CdpClient::with_factory(
                PathBuf::from("/tmp/nonexistent-port-file"),
                9222,
                Some("ws://127.0.0.1:9222/devtools/browser/mock".into()),
                factory,
                false,
            );
            client.pause();
            let pause_epoch = client.pause_epoch();
            let connecting_client = Arc::clone(&client);
            let attempt = thread::spawn(move || connecting_client.ensure_connected());
            let late = started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(client.is_connecting());
            if dispose {
                client.dispose();
            } else {
                client.disconnect();
            }
            assert!(!client.is_connecting());
            release_tx.send(()).unwrap();

            assert_eq!(
                attempt.join().unwrap().unwrap_err().message,
                "CDP connection cancelled by disconnect"
            );
            assert!(!late.is_open());
            assert!(late.state.lock().unwrap().sent.is_empty());
            assert!(!client.is_connected());
            assert!(!client.is_connecting());
            assert!(client.is_paused());
            assert_eq!(client.pause_epoch(), pause_epoch);

            if !dispose {
                client.ensure_connected().unwrap();
                client.resolve_target_id(None, true, true).unwrap();
                let epoch = client.tab_epoch();
                late.push_event(
                    "Target.targetCreated",
                    json!({ "targetInfo": { "targetId": "late", "type": "page", "openerId": "t1" } }),
                    None,
                );
                (late.on_event)(TransportEvent::Closed);
                assert!(client.is_connected());
                assert_eq!(client.active_target_id().as_deref(), Some("t1"));
                assert_eq!(client.tab_epoch(), epoch);
                client.dispose();
            }
        }
    }

    #[test]
    fn connect_requests_queued_before_revoke_cannot_reconnect() {
        let (client, _, dials) = make_unconnected_mock_client(vec![]);
        let lock = client.connect_lock.lock().unwrap();
        let queued: Vec<_> = (0..2)
            .map(|_| {
                let client = Arc::clone(&client);
                thread::spawn(move || client.ensure_connected())
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(2);
        while client.waiting_to_connect.load(Ordering::SeqCst) != queued.len() {
            assert!(Instant::now() < deadline, "connect requests did not queue");
            thread::yield_now();
        }
        client.disconnect();
        drop(lock);
        for request in queued {
            assert!(request
                .join()
                .unwrap()
                .unwrap_err()
                .message
                .contains("cancelled by disconnect"));
        }
        assert_eq!(dials.load(Ordering::SeqCst), 0);
        assert!(!client.is_connected());
        client.ensure_connected().unwrap();
        assert_eq!(dials.load(Ordering::SeqCst), 1);
    }

    fn assert_stale_input(result: &Value, active: &str, epoch: u64) {
        assert_eq!(result["ok"], false);
        for flag in ["staleTarget", "needsRefresh", "recoverable", "connected"] {
            assert_eq!(result[flag], true, "{flag}");
        }
        assert_eq!(result["activeTargetId"], active);
        assert_eq!(result["epoch"], epoch);
        assert!(result["tabs"].is_array());
        assert!(result["tabsHash"].is_string());
        assert!(result.get("dialog").is_some());
        assert!(result["paused"].is_boolean());
        for counter in ["pauseEpoch", "seq", "serverMs"] {
            assert!(result[counter].is_u64(), "{counter}");
        }
        assert_eq!(result["errorCode"], "tab_changed");
        assert!(result["error"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[test]
    fn missing_closed_and_mismatched_target_ids_do_not_send_input_to_the_active_tab() {
        let (client, holder) = make_mock_client(vec![
            tab("t1", "Live", "https://live.test"),
            tab("t2", "Closed", "https://closed.test"),
        ]);
        client.resolve_target_id(Some("t1"), true, true).unwrap();
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        // Chrome may still include a recently destroyed target in a concurrent list result.
        mock.push_event("Target.targetDestroyed", json!({ "targetId": "t2" }), None);

        for args in [
            json!({ "targetId": "missing", "events": [{ "action": "click" }, { "action": "type" }] }),
            json!({ "events": [{ "action": "type", "targetId": "t2", "text": "discard" }, { "action": "click" }] }),
            json!({ "targetId": "t2", "events": [{ "action": "click", "targetId": "t1" }, { "action": "disconnect" }] }),
        ] {
            let result = client
                .dispatch_input_batch(serde_json::from_value(args).unwrap())
                .unwrap();
            assert_stale_input(&result, "t1", client.tab_epoch());
            assert_eq!(result["tabs"].as_array().unwrap().len(), 1);
        }
        assert!(client.is_connected());

        assert!(!mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .any(|call| { call["method"].as_str().unwrap().starts_with("Input.") }));
        client.dispose();
    }

    #[test]
    fn stale_target_epoch_rejects_input_even_when_the_target_is_still_active() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Live", "https://live.test")]);
        client.resolve_target_id(Some("t1"), true, true).unwrap();
        let epoch = client.tab_epoch();
        let result = client
            .dispatch_input_batch(
                serde_json::from_value(json!({
                    "targetId": "t1",
                    "targetEpoch": epoch + 1,
                    "events": [{ "action": "click" }, { "action": "type", "text": "discard" }]
                }))
                .unwrap(),
            )
            .unwrap();
        assert_stale_input(&result, "t1", epoch);
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        assert!(!mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .any(|call| { call["method"].as_str().unwrap().starts_with("Input.") }));
        client.dispose();
    }

    #[test]
    fn a_popup_mid_batch_drops_remaining_input_even_without_an_explicit_epoch() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Live", "https://live.test")]);
        client.resolve_target_id(Some("t1"), true, true).unwrap();
        let old_epoch = client.tab_epoch();
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        mock.state.lock().unwrap().popup_after_mouse_press = true;

        let result = client
            .dispatch_input_batch(
                serde_json::from_value(json!({
                    "events": [
                        { "action": "mousedown", "targetId": "t1" },
                        { "action": "type", "text": "discard" },
                        { "action": "click", "targetId": "t-popup" },
                    ]
                }))
                .unwrap(),
            )
            .unwrap();
        assert_stale_input(&result, "t-popup", old_epoch + 1);
        let state = mock.state.lock().unwrap();
        let input_calls: Vec<_> = state
            .sent
            .iter()
            .filter(|call| call["method"].as_str().unwrap().starts_with("Input."))
            .collect();
        assert_eq!(input_calls.len(), 1);
        assert_eq!(input_calls[0]["params"]["type"], "mousePressed");
        let session = input_calls[0]["sessionId"].as_str().unwrap();
        assert_eq!(state.session_to_target[session], "t1");
        drop(state);
        client.dispose();
    }

    #[test]
    fn empty_browser_navigation_only_creates_a_tab_for_an_unbound_current_request() {
        let (client, holder) = make_mock_client(Vec::new());
        let epoch = client.tab_epoch();
        for args in [
            json!({ "targetId": "closed", "targetEpoch": epoch, "events": [{ "action": "navigate" }] }),
            json!({ "targetEpoch": epoch + 1, "events": [{ "action": "navigate" }] }),
        ] {
            let result = client
                .dispatch_input_batch(serde_json::from_value(args).unwrap())
                .unwrap();
            assert_eq!(result["staleTarget"], true);
            assert!(result["activeTargetId"].is_null());
        }
        let result = client
            .dispatch_input_batch(
                serde_json::from_value(json!({
                    "targetEpoch": epoch,
                    "events": [{ "action": "navigate", "url": "https://fresh.test" }]
                }))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["tabs"][0]["url"], "https://fresh.test");
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        assert_eq!(
            mock.state
                .lock()
                .unwrap()
                .sent
                .iter()
                .filter(|call| { call["method"] == "Target.createTarget" })
                .count(),
            1
        );
        client.dispose();
    }

    #[test]
    fn never_auto_dials_chrome_in_poll_frame_or_input_after_disconnect() {
        let (client, _holder, dials) =
            make_unconnected_mock_client(vec![tab("t1", "Home", "https://home.test")]);
        assert_eq!(dials.load(Ordering::SeqCst), 0);

        let f0 = client
            .poll_frame(PollFrameParams {
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f0["connected"], false);
        assert_eq!(dials.load(Ordering::SeqCst), 0);

        let in0 = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "click".into(),
                    x: Some(100.0),
                    y: Some(120.0),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(in0["connected"], false);
        assert_eq!(dials.load(Ordering::SeqCst), 0);

        client.ensure_connected().unwrap();
        assert_eq!(dials.load(Ordering::SeqCst), 1);

        let f1 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f1["connected"], true);

        client.disconnect();
        let f2 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f2["connected"], false);
        assert_eq!(dials.load(Ordering::SeqCst), 1);
        client.dispose();
    }

    #[test]
    fn tracks_and_resolves_javascript_modal_dialogs_without_deadlocking_poll() {
        let (client, holder) = make_mock_client(vec![tab("t1", "App", "https://app.test")]);
        client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();

        let sid = client.tabs.lock().unwrap().session_for("t1").unwrap();
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        assert!(mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .any(|m| m["method"] == "Page.enable"));

        mock.push_event(
            "Page.javascriptDialogOpening",
            json!({
                "type": "prompt",
                "message": "Enter verification code:",
                "defaultPrompt": "000000",
                "url": "https://app.test/login"
            }),
            Some(&sid),
        );

        let poll_with_dlg = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 200,
                force_refresh: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(poll_with_dlg["dialog"]["type"], "prompt");
        assert_eq!(
            poll_with_dlg["dialog"]["message"],
            "Enter verification code:"
        );
        assert_eq!(poll_with_dlg["dialog"]["defaultPrompt"], "000000");

        let res = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "dialog".into(),
                    accept: Some(true),
                    prompt_text: Some("123456".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert!(res["dialog"].is_null());
        assert!(res["serverMs"].as_u64().is_some());

        let sent = mock.state.lock().unwrap().sent.clone();
        let dlg_cmd = sent
            .iter()
            .find(|m| m["method"] == "Page.handleJavaScriptDialog")
            .expect("expected Page.handleJavaScriptDialog");
        assert_eq!(dlg_cmd["params"]["accept"], true);
        assert_eq!(dlg_cmd["params"]["promptText"], "123456");
        client.dispose();
    }

    #[test]
    fn stops_screencast_after_12s_idle_even_while_polling_and_resumes_on_input() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Feed", "https://feed.test")]);
        client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(client.screencast_target_id().as_deref(), Some("t1"));
        assert!(!client.is_screencast_idle_paused());

        client.rewind_capture_idle(Duration::from_secs(13));
        let idle_poll = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(idle_poll["screencastPausedIdle"], true);
        assert!(client.screencast_target_id().is_none());
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        assert!(mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .any(|m| m["method"] == "Page.stopScreencast"));

        let wake = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "scroll".into(),
                    x: Some(400.0),
                    y: Some(300.0),
                    delta_y: Some(120.0),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(wake["screencastPausedIdle"], false);
        assert_eq!(client.screencast_target_id().as_deref(), Some("t1"));
        client.dispose();
    }

    #[test]
    fn auto_follows_oauth_popups_and_periodically_refreshes_chrome_urls() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Login", "https://login.test")]);
        client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        let parent_epoch = client.tab_epoch();

        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        mock.state
            .lock()
            .unwrap()
            .tabs
            .push(tab("t-oauth", "OAuth", "chrome://inspect"));
        mock.state
            .lock()
            .unwrap()
            .fail_screencast_for
            .insert("t-oauth".into());
        mock.push_event(
            "Target.targetCreated",
            json!({
                "targetInfo": {
                    "targetId": "t-oauth",
                    "type": "page",
                    "title": "OAuth",
                    "url": "chrome://inspect",
                    "openerId": "t1"
                }
            }),
            None,
        );

        let old_input = client
            .dispatch_input_batch(
                serde_json::from_value(json!({
                    "targetId": "t1",
                    "targetEpoch": parent_epoch,
                    "events": [{ "action": "click" }, { "action": "type", "text": "discard" }]
                }))
                .unwrap(),
            )
            .unwrap();
        assert_stale_input(&old_input, "t-oauth", parent_epoch + 1);

        let f_pop = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f_pop["activeTargetId"], "t-oauth");
        assert_eq!(f_pop["popupSwitched"], true);
        let old_input = client
            .dispatch_input_batch(
                serde_json::from_value(json!({
                    "targetId": "t1",
                    "events": [{ "action": "type", "text": "discard" }]
                }))
                .unwrap(),
            )
            .unwrap();
        assert_stale_input(&old_input, "t-oauth", parent_epoch + 1);
        assert!(!mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .any(|call| { call["method"].as_str().unwrap().starts_with("Input.") }));
        let h1 = f_pop["frameHash"].as_str().unwrap().to_string();
        assert!(!h1.is_empty());

        client.capture.lock().unwrap().last_fallback_shot_at =
            Some(Instant::now() - Duration::from_secs(2));
        let f_next = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-oauth".into()),
                last_frame_hash: h1.clone(),
                quality_preset: "low".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f_next["changed"], true);
        assert_ne!(f_next["frameHash"].as_str().unwrap(), h1);
        client.dispose();
    }

    #[test]
    fn dispatches_clean_dblclick_drag_shortcuts_and_modifiers() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Editor", "https://editor.test")]);
        client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                target_epoch: None,
                events: vec![
                    InputEvent {
                        action: "click".into(),
                        x: Some(100.0),
                        y: Some(200.0),
                        button: Some("left".into()),
                        click_count: Some(2),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "mousedown".into(),
                        x: Some(10.0),
                        y: Some(20.0),
                        button: Some("left".into()),
                        buttons: Some(1),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "mousemove".into(),
                        x: Some(80.0),
                        y: Some(90.0),
                        button: Some("left".into()),
                        buttons: Some(1),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "mouseup".into(),
                        x: Some(80.0),
                        y: Some(90.0),
                        button: Some("left".into()),
                        buttons: Some(0),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "key".into(),
                        key: Some("Enter".into()),
                        modifiers: Some(8),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "key".into(),
                        key: Some("Undo".into()),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "key".into(),
                        key: Some("Redo".into()),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "key".into(),
                        key: Some("Cut".into()),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "key".into(),
                        key: Some("SelectAll".into()),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "key".into(),
                        key: Some("Copy".into()),
                        ..Default::default()
                    },
                    InputEvent {
                        action: "key".into(),
                        key: Some("Paste".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        let sent = holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .sent
            .clone();
        let dbl_presses: Vec<&Value> = sent
            .iter()
            .filter(|m| {
                m["method"] == "Input.dispatchMouseEvent"
                    && m["params"]["type"] == "mousePressed"
                    && m["params"]["x"] == 100
            })
            .collect();
        assert_eq!(dbl_presses.len(), 1);
        assert_eq!(dbl_presses[0]["params"]["clickCount"], 2);

        assert!(sent.iter().any(|m| {
            m["method"] == "Input.dispatchMouseEvent"
                && m["params"]["type"] == "mouseMoved"
                && m["params"]["x"] == 80
                && m["params"]["buttons"] == 1
        }));
        assert!(sent.iter().any(|m| {
            m["method"] == "Input.dispatchKeyEvent"
                && m["params"]["type"] == "rawKeyDown"
                && m["params"]["key"] == "Enter"
                && m["params"]["modifiers"] == 8
        }));
        for cmd in ["undo", "redo", "cut", "selectAll", "copy", "paste"] {
            assert!(sent.iter().any(|m| {
                m["method"] == "Input.dispatchKeyEvent"
                    && m["params"]["commands"]
                        .as_array()
                        .map(|a| a.iter().any(|v| v == cmd))
                        .unwrap_or(false)
            }));
        }
        assert_eq!(edit_command_def_for_os("Undo", 4).unwrap().3, 4);
        assert_eq!(edit_command_def_for_os("Undo", 2).unwrap().3, 2);
        assert_eq!(edit_command_def_for_os("Redo", 2).unwrap().3, 10);
        client.dispose();
    }

    #[test]
    fn tab_close_lifecycle_handles_non_active_double_active_and_last_tab() {
        let (client, holder) = make_mock_client(vec![
            tab("t1", "One", "https://one.test"),
            tab("t2", "Two", "https://two.test"),
            tab("t3", "Three", "https://three.test"),
        ]);
        client
            .dispatch_input_batch(InputBatchParams {
                events: vec![InputEvent {
                    action: "switch_tab".into(),
                    target_id: Some("t2".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        let f1 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t2".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(client.active_target_id().as_deref(), Some("t2"));
        assert_eq!(client.screencast_target_id().as_deref(), Some("t2"));

        let r_non_active = client.close_tab(Some("t1"), None, None).unwrap();
        assert_eq!(r_non_active["connected"], true);
        assert_eq!(r_non_active["activeTargetId"], "t2");
        assert_eq!(client.screencast_target_id().as_deref(), Some("t2"));
        assert_eq!(r_non_active["seq"], f1["seq"]);

        let r_dup = client.close_tab(Some("t-nonexistent"), None, None).unwrap();
        assert_eq!(r_dup["staleTarget"], true);
        assert_eq!(r_dup["connected"], true);
        assert_eq!(r_dup["tabs"].as_array().unwrap().len(), 2);
        assert_eq!(r_dup["activeTargetId"], "t2");

        let r_active = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t2".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "close_tab".into(),
                    target_id: Some("t2".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r_active["connected"], true);
        assert_eq!(r_active["activeTargetId"], "t3");
        let ids: Vec<&str> = r_active["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["targetId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["t3"]);
        assert_eq!(client.screencast_target_id().as_deref(), Some("t3"));
        let sent = holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .sent
            .clone();
        assert!(
            !sent
                .iter()
                .any(|m| m["method"] == "Target.activateTarget"
                    || m["method"] == "Page.bringToFront"),
            "closing a tab must never call Target.activateTarget or Page.bringToFront"
        );
        assert!(sent.iter().any(|m| {
            m["method"] == "Emulation.setFocusEmulationEnabled" && m["params"]["enabled"] == true
        }));

        let r_last = client.close_tab(Some("t3"), None, None).unwrap();
        assert_eq!(r_last["connected"], true);
        assert_eq!(r_last["noTabs"], true);
        assert!(r_last["activeTargetId"].is_null());
        assert!(r_last["tabs"].as_array().unwrap().is_empty());
        assert!(client.screencast_target_id().is_none());
        let sent_after = holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .sent
            .clone();
        assert!(!sent_after
            .iter()
            .any(|m| m["method"] == "Target.createTarget"));
        client.dispose();
    }

    #[test]
    fn recovers_from_no_target_with_given_id_found_without_disconnecting() {
        let (client, holder) = make_mock_client(vec![
            tab("t1", "Dying", "https://dying.test"),
            tab("t2", "Live", "https://live.test"),
        ]);
        holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .fail_attach_once
            .insert("t1".into());

        let frame = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(frame["connected"], true);
        assert_eq!(frame["recovered"], true);
        assert_eq!(frame["activeTargetId"], "t2");
        assert!(client.is_connected());

        holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .fail_click_for
            .insert("t2".into());
        let inp = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t2".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "click".into(),
                    x: Some(50.0),
                    y: Some(60.0),
                    button: Some("left".into()),
                    click_count: Some(1),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(inp["ok"], false);
        assert_eq!(inp["connected"], true);
        assert_eq!(inp["staleTarget"], true);
        assert!(client.is_connected());
        client.dispose();
    }

    #[test]
    fn deduplicates_identical_frames_and_elides_unchanged_tabs() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Doc", "https://doc.test")]);
        let same_b64 = base64_encode(b"identical-jpeg-frame-bytes");
        let diff_b64 = base64_encode(b"changed-jpeg-frame-bytes");
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        mock.state.lock().unwrap().auto_screencast_b64 = Some(same_b64.clone());

        let f1 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f1["changed"], true);
        assert_eq!(f1["unchanged"], false);
        let h1 = f1["frameHash"].as_str().unwrap().to_string();
        let th1 = f1["tabsHash"].as_str().unwrap().to_string();
        let seq1 = f1["seq"].as_u64().unwrap();
        let stored = Arc::clone(
            client
                .capture
                .lock()
                .unwrap()
                .latest_frame
                .as_ref()
                .unwrap(),
        );

        let sid = client.tabs.lock().unwrap().session_for("t1").unwrap();
        mock.push_event(
            "Page.screencastFrame",
            json!({
                "data": same_b64,
                "metadata": { "deviceWidth": 1280, "deviceHeight": 800 },
                "sessionId": 2,
            }),
            Some(&sid),
        );
        assert_eq!(client.deduped_frames(), 1);

        let f2 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                since_seq: seq1,
                last_frame_hash: h1.clone(),
                known_tabs_hash: th1,
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f2["changed"], false);
        assert_eq!(f2["unchanged"], true);
        assert!(f2.get("imageDataUrl").is_none());
        assert_eq!(f2["imageBytes"], 0);
        assert!(f2.get("tabs").is_none());
        assert!(Arc::ptr_eq(
            &stored,
            client
                .capture
                .lock()
                .unwrap()
                .latest_frame
                .as_ref()
                .unwrap()
        ));

        mock.push_event(
            "Page.screencastFrame",
            json!({
                "data": diff_b64,
                "metadata": { "deviceWidth": 1280, "deviceHeight": 800 },
                "sessionId": 3,
            }),
            Some(&sid),
        );
        let f3 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                since_seq: seq1,
                last_frame_hash: h1.clone(),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f3["changed"], true);
        assert_ne!(f3["frameHash"].as_str().unwrap(), h1);
        client.dispose();
    }

    #[test]
    fn switches_auto_motion_profiles_only_after_confirming_rtt_samples() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Doc", "https://doc.test")]);
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        mock.state.lock().unwrap().auto_screencast_b64 = Some(base64_encode(b"motion"));

        for (rtt_ms, expected) in [
            (120.0, "high"),
            (240.0, "high"),
            (120.0, "high"),
            (180.0, "high"),
            (180.0, "medium"),
            (0.0, "medium"),
            (0.0, "medium"),
            (0.0, "high"),
        ] {
            let result = client
                .poll_frame(PollFrameParams {
                    quality_preset: "auto".into(),
                    rtt_ms,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(result["qualityApplied"], expected);
        }

        let state = mock.state.lock().unwrap();
        let qualities: Vec<_> = state
            .sent
            .iter()
            .filter(|call| call["method"] == "Page.startScreencast")
            .map(|call| call["params"]["quality"].as_u64().unwrap())
            .collect();
        assert_eq!(qualities, [84, 70, 84]);
    }

    #[test]
    fn long_poll_delivers_one_crisp_webp_and_input_wakes_it_for_a_new_settle() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Doc", "https://doc.test")]);
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        let motion_b64 = base64_encode(b"motion");
        mock.state.lock().unwrap().auto_screencast_b64 = Some(motion_b64.clone());
        let poll = |previous: &Value, wait_ms| PollFrameParams {
            quality_preset: "low".into(),
            since_seq: previous["seq"].as_u64().unwrap_or(0),
            last_frame_hash: previous["frameHash"].as_str().unwrap_or("").into(),
            wait_ms,
            ..Default::default()
        };

        let motion_at = Instant::now();
        let motion = client.poll_frame(poll(&Value::Null, 0)).unwrap();
        assert_eq!(motion["crisp"], false);
        assert_eq!(motion["format"], "jpeg");
        let crisp = client.poll_frame(poll(&motion, 1200)).unwrap();
        assert!(motion_at.elapsed() >= Duration::from_millis(380));
        assert!(motion_at.elapsed() < Duration::from_millis(1000));
        assert_eq!(crisp["crisp"], true);
        assert_eq!(crisp["format"], "webp");
        assert!(crisp["imageDataUrl"]
            .as_str()
            .unwrap()
            .starts_with("data:image/webp;base64,"));

        let sid = client.tabs.lock().unwrap().session_for("t1").unwrap();
        mock.push_event(
            "Page.screencastFrame",
            json!({ "data": motion_b64, "sessionId": 2 }),
            Some(&sid),
        );
        let stored = Arc::clone(
            client
                .capture
                .lock()
                .unwrap()
                .latest_frame
                .as_ref()
                .unwrap(),
        );
        let deduped = client.poll_frame(poll(&crisp, 40)).unwrap();
        assert_eq!(deduped["crisp"], true);
        assert_eq!(deduped["unchanged"], true);
        assert_eq!(deduped["imageDataUrl"], "");
        assert_eq!(deduped["imageBytes"], 0);
        assert!(Arc::ptr_eq(
            &stored,
            client
                .capture
                .lock()
                .unwrap()
                .latest_frame
                .as_ref()
                .unwrap()
        ));

        let boot = client.boot_snapshot(1, "test", None, 0.0);
        assert_eq!(boot["crisp"], true);
        assert_eq!(boot["format"], "webp");
        assert_eq!(boot["imageDataUrl"], crisp["imageDataUrl"]);

        let waiting = Arc::clone(&client);
        let params = poll(&crisp, 1200);
        let waiter = thread::spawn(move || waiting.poll_frame(params).unwrap());
        thread::sleep(Duration::from_millis(60));
        let before_input = Instant::now();
        client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                events: vec![InputEvent {
                    action: "click".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert!(!client.capture.lock().unwrap().latest_frame_is_crisp());

        let refreshed = waiter.join().unwrap();
        assert!(before_input.elapsed() >= Duration::from_millis(380));
        assert!(before_input.elapsed() < Duration::from_millis(1000));
        assert_eq!(refreshed["crisp"], true);
        assert_ne!(refreshed["frameHash"], crisp["frameHash"]);
        let state = mock.state.lock().unwrap();
        let shots: Vec<_> = state
            .sent
            .iter()
            .filter(|call| call["method"] == "Page.captureScreenshot")
            .collect();
        assert_eq!(shots.len(), 2);
        for shot in shots {
            assert_eq!(
                shot["params"],
                json!({
                    "format": "webp",
                    "quality": 86,
                    "fromSurface": true,
                    "clip": { "x": 0, "y": 0, "width": 1280, "height": 800, "scale": 1.0 }
                })
            );
        }
    }

    #[test]
    fn duplicate_jpeg_does_not_delay_settle_and_empty_webp_is_retried() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Doc", "https://example.test")]);
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        let jpeg = base64_encode(b"unchanged-motion");
        {
            let mut state = mock.state.lock().unwrap();
            state.auto_screencast_b64 = Some(jpeg.clone());
            state.empty_webp_shots = 1;
        }
        let poll = |seq| PollFrameParams {
            since_seq: seq,
            quality_preset: "low".into(),
            ..Default::default()
        };
        let motion = client.poll_frame(poll(0)).unwrap();
        assert_eq!(motion["format"], "jpeg");
        let seq = motion["seq"].as_u64().unwrap();
        let sid = client.tabs.lock().unwrap().session_for("t1").unwrap();
        thread::sleep(Duration::from_millis(390));
        mock.push_event(
            "Page.screencastFrame",
            json!({ "data": jpeg, "sessionId": 2 }),
            Some(&sid),
        );

        let first = client.poll_frame(poll(seq)).unwrap();
        assert_eq!(first["crisp"], false);
        // The first attempt was due even though a duplicate had just arrived.
        assert_eq!(mock.state.lock().unwrap().empty_webp_shots, 0);
        let recovered = client
            .poll_frame(PollFrameParams {
                wait_ms: 900,
                ..poll(seq)
            })
            .unwrap();
        assert_eq!(recovered["format"], "webp");
        assert_eq!(recovered["crisp"], true);
        let attempts = mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|msg| {
                msg["method"] == "Page.captureScreenshot" && msg["params"]["format"] == "webp"
            })
            .count();
        assert_eq!(attempts, 2);
    }

    #[test]
    fn late_fallback_and_settle_screenshots_cannot_replace_a_new_frame() {
        for force_refresh in [true, false] {
            let (client, holder) = make_mock_client(vec![tab("t1", "Doc", "https://example.test")]);
            let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
            mock.state.lock().unwrap().auto_screencast_b64 = Some(base64_encode(b"earlier"));
            let poll = |since_seq| PollFrameParams {
                since_seq,
                quality_preset: "low".into(),
                ..Default::default()
            };
            let initial = client.poll_frame(poll(0)).unwrap();
            let seq = initial["seq"].as_u64().unwrap();
            let (entered_tx, entered_rx) = mpsc::channel();
            mock.state.lock().unwrap().deferred_screenshot = Some(entered_tx);
            let waiting = Arc::clone(&client);
            let params = PollFrameParams {
                force_refresh,
                wait_ms: 900,
                ..poll(seq)
            };
            let pending = thread::spawn(move || waiting.poll_frame(params).unwrap());
            let shot_id = entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            let sid = client.tabs.lock().unwrap().session_for("t1").unwrap();
            let fresh = base64_encode(b"new-motion");
            mock.push_event(
                "Page.screencastFrame",
                json!({ "data": fresh, "sessionId": 2 }),
                Some(&sid),
            );
            mock.reply(
                shot_id,
                json!({ "data": base64_encode(b"stale-screenshot") }),
            );
            let frame = pending.join().unwrap();
            assert_eq!(
                frame["imageDataUrl"],
                format!("data:image/jpeg;base64,{fresh}")
            );
            assert_eq!(frame["seq"], seq + 1);
            assert_eq!(frame["crisp"], false);
        }
    }

    #[test]
    fn polling_an_old_target_preserves_the_current_active_target_and_epoch() {
        let (client, _) = make_mock_client(vec![
            tab("t1", "One", "https://one.test"),
            tab("t2", "Two", "https://two.test"),
        ]);
        let switched = client
            .dispatch_input_batch(InputBatchParams {
                events: vec![InputEvent {
                    action: "switch_tab".into(),
                    target_id: Some("t2".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        let frame = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(frame["activeTargetId"], "t2");
        assert_eq!(frame["epoch"], switched["epoch"]);
        assert_eq!(client.active_target_id().as_deref(), Some("t2"));
        assert_eq!(client.screencast_target_id().as_deref(), Some("t2"));
    }

    #[test]
    fn close_tab_rejects_missing_targets_and_stale_epochs_without_closing() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Doc", "https://example.test")]);
        let epoch = client.tab_epoch();
        let direct = client.close_tab(None, Some(epoch), None).unwrap();
        assert_stale_input(&direct, "t1", epoch);
        for (id, epoch_arg) in [
            (None, epoch),
            (Some("t1"), epoch - 1),
            (Some("gone"), epoch),
        ] {
            let result = client
                .dispatch_input_batch(InputBatchParams {
                    target_epoch: Some(epoch_arg),
                    events: vec![InputEvent {
                        action: "close_tab".into(),
                        target_id: id.map(String::from),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .unwrap();
            assert_stale_input(&result, "t1", epoch);
        }
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        assert!(!mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .any(|msg| msg["method"] == "Target.closeTarget"));
    }

    #[test]
    fn applies_ultra_profile_and_scales_fallback_screenshot() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Heavy", "https://heavy.test")]);
        client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "auto".into(),
                rtt_ms: 900.0,
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        let sent = holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .sent
            .clone();
        let sc = sent
            .iter()
            .find(|m| m["method"] == "Page.startScreencast")
            .unwrap();
        assert_eq!(sc["params"]["quality"], PROFILE_ULTRA.quality);
        assert_eq!(sc["params"]["maxWidth"], PROFILE_ULTRA.max_width);
        assert_eq!(sc["params"]["everyNthFrame"], 4);

        let shot = sent
            .iter()
            .find(|m| m["method"] == "Page.captureScreenshot")
            .unwrap();
        assert!(shot["params"]["clip"]["scale"].as_f64().unwrap() < 1.0);
        client.dispose();
    }

    #[test]
    fn drops_late_screencast_frame_from_previous_target_while_acking_chrome() {
        let (client, holder) = make_mock_client(vec![
            tab("t1", "One", "https://one.test"),
            tab("t2", "Two", "https://two.test"),
        ]);
        client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        let old_sid = client.tabs.lock().unwrap().session_for("t1").unwrap();
        client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "switch_tab".into(),
                    target_id: Some("t2".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        let seq_before = client.capture.lock().unwrap().frame_seq;

        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        mock.push_event(
            "Page.screencastFrame",
            json!({
                "data": base64_encode(b"stale-frame-from-t1"),
                "metadata": { "deviceWidth": 1280, "deviceHeight": 800 },
                "sessionId": 77,
            }),
            Some(&old_sid),
        );

        assert_eq!(client.capture.lock().unwrap().frame_seq, seq_before);
        assert!(client.capture.lock().unwrap().latest_frame.is_none());
        let sent = mock.state.lock().unwrap().sent.clone();
        assert!(sent
            .iter()
            .any(|m| m["method"] == "Page.screencastFrameAck" && m["params"]["sessionId"] == 77));
        drop(sent);
        client
            .poll_frame(PollFrameParams {
                quality_preset: "low".into(),
                ..Default::default()
            })
            .unwrap();
        let before_unknown = client.capture.lock().unwrap().frame_seq;
        mock.push_event(
            "Page.screencastFrame",
            json!({"data": base64_encode(b"unrouted"), "sessionId": 78}),
            Some("missing-session"),
        );
        assert_eq!(client.capture.lock().unwrap().frame_seq, before_unknown);
        assert!(mock.state.lock().unwrap().sent.iter().any(|msg| {
            msg["method"] == "Page.screencastFrameAck"
                && msg["sessionId"] == "missing-session"
                && msg["params"]["sessionId"] == 78
        }));
        client.dispose();
    }

    #[test]
    fn external_last_tab_destruction_enters_no_tabs_state_and_resumes_on_new_tab() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Only", "https://only.test")]);
        client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        mock.state.lock().unwrap().tabs.clear();
        mock.push_event("Target.targetDestroyed", json!({ "targetId": "t1" }), None);

        let empty = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(empty["connected"], true);
        assert_eq!(empty["noTabs"], true);
        assert!(empty["activeTargetId"].is_null());
        assert!(empty["tabs"].as_array().unwrap().is_empty());
        assert!(client.is_connected());
        let sent = mock.state.lock().unwrap().sent.clone();
        assert!(!sent.iter().any(|m| m["method"] == "Target.createTarget"));

        mock.state
            .lock()
            .unwrap()
            .tabs
            .push(tab("t2", "Fresh", "https://fresh.test"));
        mock.push_event(
            "Target.targetCreated",
            json!({ "targetInfo": { "targetId": "t2", "type": "page" } }),
            None,
        );

        let resumed = client
            .poll_frame(PollFrameParams {
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resumed["connected"], true);
        assert_eq!(resumed["noTabs"], false);
        assert_eq!(resumed["activeTargetId"], "t2");
        assert_eq!(resumed["page"]["url"], "https://fresh.test");
        client.dispose();
    }

    #[test]
    fn pause_stops_screencast_bumps_pause_epoch_and_resume_restarts() {
        let (client, holder) = make_mock_client(vec![tab("t1", "Live", "https://live.test")]);
        let initial = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(initial["pauseEpoch"], 0);
        assert_eq!(client.screencast_target_id().as_deref(), Some("t1"));

        let res = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "pause".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res["connected"], true);
        assert_eq!(res["paused"], true);
        assert_eq!(res["pauseEpoch"], 1);
        assert!(client.is_connected());
        assert!(client.is_paused());
        assert!(client.screencast_target_id().is_none());

        // Idempotent second pause keeps pause_epoch stable
        client.pause();
        assert_eq!(client.pause_epoch(), 1);

        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        let sc_before = mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|m| m["method"] == "Page.startScreencast")
            .count();
        let paused_poll = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(paused_poll["paused"], true);
        assert_eq!(paused_poll["pauseEpoch"], 1);
        let sc_after_pause = mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|m| m["method"] == "Page.startScreencast")
            .count();
        assert_eq!(sc_before, sc_after_pause);

        client.resume();
        assert!(!client.is_paused());
        assert_eq!(client.pause_epoch(), 2);
        let live_poll = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 40,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(live_poll["paused"], false);
        assert_eq!(live_poll["pauseEpoch"], 2);
        assert_eq!(client.screencast_target_id().as_deref(), Some("t1"));
        client.dispose();
    }

    #[test]
    fn boot_snapshot_and_warm_never_downgrade_active_high_screencast() {
        let (client, holder) = make_mock_client(vec![tab("t1", "HD", "https://hd.test")]);
        let f_hi = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "high".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f_hi["qualityApplied"], "high");
        assert_eq!(client.screencast_profile().as_deref(), Some("high"));

        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        let starts_before = mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|m| m["method"] == "Page.startScreencast")
            .count();
        let stops_before = mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|m| m["method"] == "Page.stopScreencast")
            .count();

        // Both boot_snapshot and direct warm_active_tab with "low" MUST NOT downgrade active "high"!
        let snap = client.boot_snapshot(1, "0.3.2", Some("low"), 0.0);
        client.warm_active_tab(Some("low"), 0.0);
        thread::sleep(Duration::from_millis(30));

        assert_eq!(snap["qualityApplied"], "high");
        assert_eq!(client.screencast_profile().as_deref(), Some("high"));
        let sent = mock.state.lock().unwrap().sent.clone();
        assert_eq!(
            sent.iter()
                .filter(|m| m["method"] == "Page.startScreencast")
                .count(),
            starts_before,
            "boot_snapshot/warm_active_tab must not restart active high screencast"
        );
        assert_eq!(
            sent.iter()
                .filter(|m| m["method"] == "Page.stopScreencast")
                .count(),
            stops_before,
            "boot_snapshot/warm_active_tab must not stop active high screencast"
        );
        client.dispose();
    }

    #[test]
    fn decouples_popup_trigger_from_capture_idle_uses_layout_metrics_and_dwell_hysteresis() {
        let (client, holder) = make_mock_client(vec![
            tab("t1", "Main", "https://main.test"),
            tab("t-chrome", "Inspect", "chrome://inspect"),
        ]);
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        {
            let mut st = mock.state.lock().unwrap();
            st.fail_screencast_for.insert("t-chrome".into());
            st.fail_eval_for.insert("t-chrome".into());
            st.layout_metrics_vp = Some((1366, 768));
        }

        // 1. Start high-quality screencast on t1; non-forced downgrade within dwell is suppressed,
        //    whereas forced refresh or post-dwell applies cleanly.
        client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "high".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(client.screencast_profile().as_deref(), Some("high"));

        let within_dwell = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                force_refresh: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(within_dwell["qualityApplied"], "high");
        assert_eq!(client.screencast_profile().as_deref(), Some("high"));

        // Rewinding past SCREENCAST_TIER_DWELL allows tier transition
        client.rewind_screencast_started_at(SCREENCAST_TIER_DWELL + Duration::from_secs(1));
        let post_dwell = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                force_refresh: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(post_dwell["qualityApplied"], "low");
        assert_eq!(client.screencast_profile().as_deref(), Some("low"));

        // Explicit force_refresh bypasses dwell immediately (e.g. user quality selector)
        let forced = client
            .poll_frame(PollFrameParams {
                target_id: Some("t1".into()),
                quality_preset: "high".into(),
                wait_ms: 20,
                force_refresh: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(forced["qualityApplied"], PROFILE_HIGH.name);
        assert_eq!(client.screencast_profile().as_deref(), Some("high"));

        // 2. Popup trigger is decoupled from capture_idle_at: poll/force_refresh does NOT arm
        //    last_popup_trigger_at, so an unrelated background tab without openerId must NOT steal focus.
        mock.state
            .lock()
            .unwrap()
            .tabs
            .push(tab("t-bg", "Background", "https://bg.test"));
        mock.push_event(
            "Target.targetCreated",
            json!({
                "targetInfo": {
                    "targetId": "t-bg",
                    "type": "page",
                    "title": "Background",
                    "url": "https://bg.test"
                }
            }),
            None,
        );
        assert_eq!(client.active_target_id().as_deref(), Some("t1"));

        // Real user click arms last_popup_trigger_at independently of capture_idle_at rewind
        client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t1".into()),
                target_epoch: None,
                events: vec![InputEvent {
                    action: "click".into(),
                    x: Some(40.0),
                    y: Some(50.0),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        client.rewind_capture_idle(Duration::from_secs(15));
        mock.state
            .lock()
            .unwrap()
            .tabs
            .push(tab("t-pop2", "Popup", "https://pop.test"));
        mock.push_event(
            "Target.targetCreated",
            json!({
                "targetInfo": {
                    "targetId": "t-pop2",
                    "type": "page",
                    "title": "Popup",
                    "url": "https://pop.test"
                }
            }),
            None,
        );
        assert_eq!(client.active_target_id().as_deref(), Some("t-pop2"));
        // Consume the popup_switched handoff on t-pop2 before explicitly switching to t-chrome
        let f_pop2 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-pop2".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f_pop2["popupSwitched"], true);

        client
            .dispatch_input_batch(InputBatchParams {
                events: vec![InputEvent {
                    action: "switch_tab".into(),
                    target_id: Some("t-chrome".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();

        // 3. Restricted chrome:// page where Runtime.evaluate fails falls back to Page.getLayoutMetrics.
        let restricted = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-chrome".into()),
                quality_preset: "low".into(),
                wait_ms: 20,
                force_refresh: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(restricted["activeTargetId"], "t-chrome");
        assert_eq!(restricted["page"]["viewportWidth"], 1366);
        assert_eq!(restricted["page"]["viewportHeight"], 768);
        let sent = mock.state.lock().unwrap().sent.clone();
        assert!(sent.iter().any(|m| m["method"] == "Page.getLayoutMetrics"));
        client.dispose();
    }

    #[test]
    fn new_tab_uses_chrome_newtab_in_background_and_never_steals_focus() {
        let (client, holder) = make_mock_client(vec![
            tab("t1", "One", "https://one.test"),
            tab("t2", "Two", "https://two.test"),
        ]);
        client
            .dispatch_input_batch(InputBatchParams {
                events: vec![InputEvent {
                    action: "new_tab".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        client
            .dispatch_input_batch(InputBatchParams {
                events: vec![InputEvent {
                    action: "switch_tab".into(),
                    target_id: Some("t2".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t2".into()),
                target_epoch: Some(client.tab_epoch()),
                events: vec![InputEvent {
                    action: "click".into(),
                    x: Some(40.0),
                    y: Some(40.0),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();

        let sent = holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .sent
            .clone();
        assert!(
            !sent
                .iter()
                .any(|m| m["method"] == "Target.activateTarget" || m["method"] == "Page.bringToFront"),
            "normal input, tab switch, and new_tab must never call Target.activateTarget or Page.bringToFront"
        );
        let create = sent
            .iter()
            .find(|m| m["method"] == "Target.createTarget")
            .expect("new_tab must call Target.createTarget");
        assert_eq!(create["params"]["url"], "chrome://newtab");
        assert_eq!(create["params"]["background"], true);
        assert!(sent
            .iter()
            .any(|m| m["method"] == "Emulation.setFocusEmulationEnabled"
                && m["params"]["enabled"] == true));
        client.dispose();
    }

    #[test]
    fn navigate_and_new_tab_reject_unsafe_schemes_and_local_paths_without_egress() {
        let (client, holder) = make_mock_client(vec![tab("t1", "One", "https://one.test")]);
        for bad_url in [
            "file:///etc/passwd",
            "  FILE:///private/secret",
            "data:text/html,<script>alert(1)</script>",
            "javascript:alert(1)",
            "view-source:https://one.test",
            "/etc/passwd",
            "~/secret-notes.md",
            "./local.html",
            "../parent.json",
            "C:\\Windows\\win.ini",
        ] {
            for action in ["navigate", "new_tab"] {
                let err = client
                    .dispatch_input_batch(InputBatchParams {
                        target_id: Some("t1".into()),
                        target_epoch: Some(client.tab_epoch()),
                        events: vec![InputEvent {
                            action: action.into(),
                            url: Some(bad_url.into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                    .unwrap_err();
                assert!(!err.message.contains("passwd"));
                assert!(!err.message.contains("secret"));
            }
        }
        let sent = holder
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .sent
            .clone();
        assert!(
            !sent
                .iter()
                .any(|m| m["method"] == "Page.navigate" || m["method"] == "Target.createTarget"),
            "rejected URLs must never reach Page.navigate or Target.createTarget: {sent:?}"
        );
        client.dispose();
    }

    #[test]
    fn wan_1hz_clock_gates_retina_crisp_bombs_caches_chrome_viewport_and_piggybacks_input_frame() {
        let (client, holder) = make_mock_client(vec![
            tab("t-ntp", "New Tab", "chrome://newtab/"),
            tab("t-app", "App", "https://app.test"),
        ]);
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());
        {
            let mut st = mock.state.lock().unwrap();
            st.fail_screencast_for.insert("t-ntp".into());
            st.fail_eval_for.insert("t-ntp".into());
            st.layout_metrics_vp = Some((1440, 900));
        }

        // 1. Restricted chrome://newtab at 300ms WAN skips Runtime.evaluate, caches Page.getLayoutMetrics,
        //    and clips fallback JPEG down to compact WAN bounds (<= 960x600, q <= 46).
        let f1 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-ntp".into()),
                quality_preset: "medium".into(),
                rtt_ms: 300.0,
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f1["changed"], true);
        assert_eq!(f1["format"], "jpeg");
        assert_eq!(f1["page"]["viewportWidth"], 1440);
        assert_eq!(f1["page"]["viewportHeight"], 900);

        client.capture.lock().unwrap().last_fallback_shot_at =
            Some(Instant::now() - Duration::from_millis(350));
        let f2 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-ntp".into()),
                since_seq: f1["seq"].as_u64().unwrap(),
                last_frame_hash: f1["frameHash"].as_str().unwrap().into(),
                quality_preset: "medium".into(),
                rtt_ms: 300.0,
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(f2["changed"], true);
        assert_eq!(
            f2["crisp"], false,
            "1Hz WAN updates must not fire 380ms crisp WebP bombs"
        );

        {
            let sent = mock.state.lock().unwrap().sent.clone();
            assert_eq!(
                sent.iter()
                    .filter(|m| m["method"] == "Runtime.evaluate")
                    .count(),
                0,
                "chrome:// URLs must skip guaranteed-to-fail Runtime.evaluate"
            );
            assert_eq!(
                sent.iter()
                    .filter(|m| m["method"] == "Page.getLayoutMetrics")
                    .count(),
                1,
                "cached viewport must reuse layout metrics across rapid fallback frames"
            );
            let shots: Vec<_> = sent
                .iter()
                .filter(|m| m["method"] == "Page.captureScreenshot")
                .collect();
            assert_eq!(shots.len(), 2);
            for s in &shots {
                assert_eq!(s["params"]["format"], "jpeg");
                assert!(s["params"]["quality"].as_u64().unwrap() <= 46);
                assert!(s["params"]["clip"]["scale"].as_f64().unwrap() <= 0.67);
            }
        }

        // 2. Switch to https://app.test with include_frame: true -> 1-RTT piggyback frame delivery!
        mock.state.lock().unwrap().auto_screencast_b64 = Some(base64_encode(b"app-initial"));
        let sw = client
            .dispatch_input_batch(InputBatchParams {
                include_frame: true,
                quality_preset: "low".into(),
                rtt_ms: 280.0,
                events: vec![InputEvent {
                    action: "switch_tab".into(),
                    target_id: Some("t-app".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sw["ok"], true);
        assert_eq!(sw["activeTargetId"], "t-app");
        assert_eq!(sw["changed"], true);
        assert!(sw["imageDataUrl"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,"));

        // Push post-click frame shortly after input starts -> piggyback waits <= 45ms and captures it in 1 call!
        let sid = client.tabs.lock().unwrap().session_for("t-app").unwrap();
        let mock_push = Arc::clone(&mock);
        let sid_push = sid.clone();
        let pusher = thread::spawn(move || {
            thread::sleep(Duration::from_millis(12));
            mock_push.push_event(
                "Page.screencastFrame",
                json!({
                    "data": base64_encode(b"after-click-pixels"),
                    "metadata": { "deviceWidth": 1440, "deviceHeight": 900 },
                    "sessionId": 9,
                }),
                Some(&sid_push),
            );
        });
        let clicked = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t-app".into()),
                target_epoch: Some(client.tab_epoch()),
                include_frame: true,
                since_seq: sw["seq"].as_u64().unwrap(),
                last_frame_hash: sw["frameHash"].as_str().unwrap().into(),
                quality_preset: "low".into(),
                rtt_ms: 280.0,
                events: vec![InputEvent {
                    action: "click".into(),
                    x: Some(120.0),
                    y: Some(80.0),
                    button: Some("left".into()),
                    click_count: Some(1),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        pusher.join().unwrap();
        assert_eq!(clicked["ok"], true);
        assert_eq!(clicked["changed"], true);
        assert_eq!(
            clicked["imageDataUrl"],
            format!(
                "data:image/jpeg;base64,{}",
                base64_encode(b"after-click-pixels")
            )
        );

        // Even 500ms after click at 280ms WAN RTT, settle deadline is 2500ms (no webp shot fired!)
        thread::sleep(Duration::from_millis(420));
        let post_500 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-app".into()),
                since_seq: clicked["seq"].as_u64().unwrap(),
                last_frame_hash: clicked["frameHash"].as_str().unwrap().into(),
                quality_preset: "low".into(),
                rtt_ms: 280.0,
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(post_500["crisp"], false);
        assert_eq!(post_500["unchanged"], true);
        assert!(
            !mock
                .state
                .lock()
                .unwrap()
                .sent
                .iter()
                .any(|m| m["method"] == "Page.captureScreenshot" && m["params"]["format"] == "webp"),
            "WAN session must not fire crisp WebP at 380ms settle delay"
        );

        // Ultra preset disables auto-crisp settle completely
        let _ = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-app".into()),
                quality_preset: "ultra".into(),
                rtt_ms: 900.0,
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        assert!(client
            .capture
            .lock()
            .unwrap()
            .settle_deadline("t-app")
            .is_none());
        client.dispose();
    }

    #[test]
    fn scrolled_crisp_clip_unmeasured_fallback_cache_and_single_rtt_hysteresis() {
        let (client, holder) = make_mock_client(vec![
            tab("t-unmeasured", "Restricted", "chrome://settings/"),
            tab("t-scroll", "Long Doc", "https://doc.test"),
        ]);
        let mock = Arc::clone(holder.lock().unwrap().as_ref().unwrap());

        // 1. Unmeasured fallback frame (when Page.getLayoutMetrics fails transiently) must NOT cache guess
        {
            let mut st = mock.state.lock().unwrap();
            st.fail_screencast_for.insert("t-unmeasured".into());
            st.fail_eval_for.insert("t-unmeasured".into());
            st.fail_layout_metrics_for.insert("t-unmeasured".into());
        }
        let fb1 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-unmeasured".into()),
                quality_preset: "low".into(),
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(fb1["page"]["viewportWidth"], 1280);
        assert!(
            client
                .capture
                .lock()
                .unwrap()
                .cached_viewport("t-unmeasured")
                .is_none(),
            "unmeasured fallback guess must never populate viewport cache"
        );
        // Once Page.getLayoutMetrics recovers on the next fallback shot, it measures & caches (1600, 900)
        {
            let mut st = mock.state.lock().unwrap();
            st.fail_layout_metrics_for.remove("t-unmeasured");
            st.layout_metrics_vp = Some((1600, 900));
        }
        thread::sleep(Duration::from_millis(260));
        let fb2 = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-unmeasured".into()),
                since_seq: fb1["seq"].as_u64().unwrap(),
                quality_preset: "low".into(),
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(fb2["page"]["viewportWidth"], 1600);
        assert_eq!(
            client
                .capture
                .lock()
                .unwrap()
                .cached_viewport("t-unmeasured"),
            Some((1600, 900))
        );

        // 2. Switch to scrolled page: 1 slow RTT input in auto mode must NOT prematurely downgrade tier (requires 2 samples)
        mock.state.lock().unwrap().auto_screencast_b64 = Some(base64_encode(b"doc-top"));
        let sw = client
            .dispatch_input_batch(InputBatchParams {
                include_frame: true,
                quality_preset: "auto".into(),
                rtt_ms: 30.0,
                events: vec![InputEvent {
                    action: "switch_tab".into(),
                    target_id: Some("t-scroll".into()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        // Prime AdaptiveProfile to high via 2 more fast samples
        for _ in 0..2 {
            let _ = client
                .poll_frame(PollFrameParams {
                    target_id: Some("t-scroll".into()),
                    since_seq: sw["seq"].as_u64().unwrap(),
                    quality_preset: "auto".into(),
                    rtt_ms: 30.0,
                    wait_ms: 0,
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(client.capture.lock().unwrap().active_profile.name, "high");

        // Single slow input batch (rtt=950ms) must record only ONE sample -> stays on "high" instead of double-sampling downgrade
        let one_slow = client
            .dispatch_input_batch(InputBatchParams {
                target_id: Some("t-scroll".into()),
                target_epoch: Some(client.tab_epoch()),
                include_frame: true,
                quality_preset: "auto".into(),
                rtt_ms: 950.0,
                events: vec![InputEvent {
                    action: "mousemove".into(),
                    x: Some(40.0),
                    y: Some(40.0),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(one_slow["qualityApplied"], "high");

        // 3. Scrolled page crisp WebP capture must offset clip.x / clip.y by layout scroll (pageX, pageY)
        mock.state.lock().unwrap().layout_metrics_scroll = Some((120.0, 2200.0));
        let sid = client.tabs.lock().unwrap().session_for("t-scroll").unwrap();
        mock.push_event(
            "Page.screencastFrame",
            json!({
                "data": base64_encode(b"scrolled-motion"),
                "metadata": {
                    "deviceWidth": 1440,
                    "deviceHeight": 900,
                    "scrollOffsetX": 120.0,
                    "scrollOffsetY": 2200.0
                },
                "sessionId": 42,
            }),
            Some(&sid),
        );
        thread::sleep(Duration::from_millis(410));
        let crisp = client
            .poll_frame(PollFrameParams {
                target_id: Some("t-scroll".into()),
                quality_preset: "medium".into(),
                rtt_ms: 40.0,
                wait_ms: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(crisp["crisp"], true);
        let webp_shot = mock
            .state
            .lock()
            .unwrap()
            .sent
            .iter()
            .rev()
            .find(|m| m["method"] == "Page.captureScreenshot" && m["params"]["format"] == "webp")
            .cloned()
            .expect("expected settled WebP screenshot");
        assert_eq!(webp_shot["params"]["clip"]["x"], 120);
        assert_eq!(webp_shot["params"]["clip"]["y"], 2200);
        assert_eq!(webp_shot["params"]["clip"]["width"], 1440);
        assert_eq!(webp_shot["params"]["clip"]["height"], 900);
        client.dispose();
    }

    #[test]
    fn disconnect_cancels_real_ws_handshake_immediately_and_releases_connect_lock() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            // Connection 1: hold HTTP upgrade open simulating Chrome's Allow dialog.
            let (mut s1, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = s1.read(&mut req);
            accepted_tx.send(()).unwrap();
            s1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut eof_buf = [0u8; 16];
            let closed = matches!(s1.read(&mut eof_buf), Ok(0));
            assert!(closed, "first handshake TCP socket must close on cancel");

            // Connection 2: immediately upgrade so we prove connect_lock was released!
            let (mut s2, _) = listener.accept().unwrap();
            let mut req2 = [0u8; 2048];
            let n = s2.read(&mut req2).unwrap();
            let req_str = String::from_utf8_lossy(&req2[..n]);
            let key = req_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = crate::cdp::protocol::expected_ws_accept(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            s2.write_all(resp.as_bytes()).unwrap();
            let _ = s2.flush();
            thread::sleep(Duration::from_millis(120));
        });

        let client =
            CdpClient::with_real_ws(format!("ws://127.0.0.1:{port}/devtools/browser/live"));
        let bg = Arc::clone(&client);
        let started = Instant::now();
        let attempt = thread::spawn(move || bg.ensure_connected());
        accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(client.is_connecting());

        client.disconnect();
        let err = attempt.join().unwrap().unwrap_err();
        assert!(err.message.contains("cancelled by disconnect"));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "disconnect did not abort real TCP handshake promptly: {:?}",
            started.elapsed()
        );
        assert!(!client.is_connecting());

        // Follow-up connect succeeds immediately (connect_lock is NOT held for 65s).
        client.ensure_connected().unwrap();
        assert!(client.is_connected());
        client.dispose();
        server.join().unwrap();
    }
}
