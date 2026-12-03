use crate::cdp::capture;
use crate::cdp::client::CdpClient;
#[cfg(not(test))]
use crate::cdp::discovery::is_loopback_port_alive;
use crate::cdp::discovery::{
    discover_port_file, probe_debug_port_ws_url, validate_loopback_ws_url, PortFileStatus,
};
use crate::cdp::launcher;
use crate::cdp::protocol::{CancelSignal, CdpTransport, TransportEvent, WsTransport};
use crate::cdp::snapshot::CdpError;
use crate::cdp::targets;
use crate::i18n::{chrome_not_found_error, current_lang};
use crate::stream::dedup::{base64_decode, base64_encode};
use serde::Serialize;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(65);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);
const CANCELLED_ERR: &str = "CDP connection cancelled by disconnect";

pub struct ExportedSession {
    pub stream: TcpStream,
    pub meta: Value,
    pub revoke_gen: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ConnectionMode {
    Personal,
    Remote,
}

pub(crate) struct TransportState {
    pub(crate) transport: Option<Arc<dyn CdpTransport>>,
    pub(crate) connecting: bool,
    pub(crate) connect_cancel: Option<Arc<CancelSignal>>,
    pub(crate) connection_mode: Option<ConnectionMode>,
    pub(crate) endpoint: Option<String>,
    pub(crate) connected_port: Option<u16>,
    pub(crate) connect_generation: u64,
    pub(crate) last_keepalive_at: Instant,
}

impl TransportState {
    pub(crate) fn new() -> Self {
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

    pub(crate) fn connection_mode(&self) -> Option<ConnectionMode> {
        self.connection_mode.filter(|_| self.is_open())
    }

    pub(crate) fn active_remote_port(&self) -> Option<u16> {
        (self.connection_mode() == Some(ConnectionMode::Remote))
            .then_some(self.connected_port)
            .flatten()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.transport.as_ref().is_some_and(|t| t.is_open())
    }
}

impl CdpClient {
    pub fn port_file_status(&self) -> PortFileStatus {
        discover_port_file(&self.port_files)
    }

    pub(crate) fn probe_remote_endpoint(&self) -> Option<(u16, String)> {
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
        if !(pf.valid && pf.port == Some(debug_port)) {
            if let Some(url) = probe_debug_port_ws_url(debug_port) {
                return Some((debug_port, url));
            }
        }
        None
    }

    /// Background non-blocking Chrome readiness probe (never triggers Chrome's Allow dialog).
    pub fn prewarm_readiness(&self) {
        if self.port_file_status().valid {
            self.fallback_port_ready.store(0, Ordering::Relaxed);
            return;
        }
        let port = self.probe_remote_endpoint().map(|(p, _)| p).unwrap_or(0);
        self.fallback_port_ready.store(port, Ordering::Relaxed);
    }

    fn effective_fallback_port(&self) -> u16 {
        #[cfg(not(test))]
        {
            if self.ws_factory.is_some()
                || crate::kit::test_guard::ensure_not_in_test("fallback port probe").is_err()
            {
                return self.fallback_port_ready.load(Ordering::Relaxed);
            }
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

    fn build_public_port_file(&self, probe_fallback: bool) -> Value {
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
            let fb_port = if probe_fallback {
                self.effective_fallback_port()
            } else {
                self.fallback_port_ready.load(Ordering::Relaxed)
            };
            if fb_port > 0 {
                summary["valid"] = json!(true);
                summary["stale"] = json!(false);
                summary["port"] = json!(fb_port);
                summary["fallback"] = json!(true);
            }
        }
        summary
    }

    /// Privacy-safe port summary for MCP/UI payloads (never leaks local paths or browser WS UUID).
    pub fn public_port_file(&self) -> Value {
        self.build_public_port_file(true)
    }

    /// Non-blocking port summary for urgent control replies (`disconnect`) using cached fallback state.
    pub fn public_port_file_cached(&self) -> Value {
        self.build_public_port_file(false)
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
            (
                tr.connection_mode.take(),
                tr.endpoint.take(),
                tr.connected_port.take(),
            )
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

        let meta = json!({
            "connectionMode": mode_str,
            "endpoint": endpoint,
            "connectedPort": connected_port,
            "paused": paused,
            "pauseEpoch": pause_epoch,
            "tabEpoch": tab_epoch,
            "activeTargetId": active_target_id,
            "frameSeq": frame_seq,
            "nextId": self.next_id.load(Ordering::SeqCst),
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
        if peer.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST)
            && peer.ip() != IpAddr::V6(Ipv6Addr::LOCALHOST)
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

        let next_id = meta.get("nextId").and_then(Value::as_u64).unwrap_or(1);
        self.next_id
            .fetch_max(next_id.saturating_add(64), Ordering::SeqCst);
        {
            let mut ts = self.tabs.lock().unwrap();
            ts.reset_on_disconnect(false);
            ts.paused = meta.get("paused").and_then(Value::as_bool).unwrap_or(false);
            ts.pause_epoch = meta.get("pauseEpoch").and_then(Value::as_u64).unwrap_or(0);
            ts.tab_epoch = meta
                .get("tabEpoch")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1);
            ts.active_target_id = meta
                .get("activeTargetId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from);
            if let Some(map) = meta.get("sessions").and_then(Value::as_object) {
                for (tid, sid) in map.iter().take(256) {
                    if let Some(sid_str) = sid.as_str().filter(|s| !s.is_empty()) {
                        if targets::is_valid_target_id(tid) {
                            ts.record_attach(tid, sid_str);
                        }
                    }
                }
            }
            ts.focused_session = meta
                .get("focusedSession")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && ts.target_for_session(s).is_some())
                .map(String::from);
        }
        {
            let mut cap = self.capture.lock().unwrap();
            cap.reset_on_disconnect();
            let frame_seq = meta.get("frameSeq").and_then(Value::as_u64).unwrap_or(0);
            cap.frame_seq = cap.frame_seq.max(frame_seq);
            cap.notify_activity();
        }

        let on_event = self.make_event_callback(generation);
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
        let disc_payload = format!(
            r#"{{"id":{disc_id},"method":"Target.setDiscoverTargets","params":{{"discover":true}}}}"#
        );
        if let Err(err) = transport.send_text(&disc_payload) {
            self.disconnect();
            return Err(format!("Adopted Chrome WebSocket write failed: {err}"));
        }
        self.notify_frame_waiters();
        Ok(())
    }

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

        let cancel_signal = Arc::new(CancelSignal::new());
        let discovery_generation = {
            let mut tr = self.transport_state.lock().unwrap();
            if revoked() {
                return Err(CdpError::new(CANCELLED_ERR));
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
                return Err(CdpError::new(CANCELLED_ERR));
            }
            let (url, mode) = match endpoint {
                Ok(ep) => ep,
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

        let on_event = self.make_event_callback(generation);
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
                return Err(CdpError::new(CANCELLED_ERR));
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

    pub(crate) fn handle_transport_closed(&self, generation: u64) {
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

    fn make_event_callback(
        self: &Arc<Self>,
        generation: u64,
    ) -> crate::cdp::protocol::EventCallback {
        let weak = Arc::downgrade(self);
        Arc::new(move |ev: TransportEvent<'_>| {
            let Some(client) = weak.upgrade() else { return };
            match ev {
                TransportEvent::Text(raw) => client.handle_incoming_message(generation, raw),
                TransportEvent::Closed => client.handle_transport_closed(generation),
            }
        })
    }

    pub fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        self.disconnect();
    }

    pub(crate) fn keepalive_tick(self: &Arc<Self>) {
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

    /// Keeps background tabs compositing & focus-responsive via `Emulation.setFocusEmulationEnabled`
    /// without calling `Target.activateTarget` or `Page.bringToFront`.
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
}
