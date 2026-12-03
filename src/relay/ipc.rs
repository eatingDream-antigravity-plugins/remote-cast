use crate::config::Config;
use crate::local_io::read_bounded_line;
#[cfg(not(test))]
use crate::local_io::{create_private_directory, socket_parent};
#[cfg(not(test))]
use crate::relay::handoff::terminate_legacy_relay;
pub use crate::relay::handoff::{
    adopt_session_into_relay, export_session_from_relay, probe_relay_ping, read_probe_reply,
    recv_fd, send_fd, should_handoff_relay, should_recycle_relay, verify_same_user,
    MAX_HANDOFF_RESPONSE_BYTES, MAX_PROBE_RESPONSE_BYTES,
};
use crate::relay::handoff::{
    connect_socket, send_shutdown_rpc, wait_for_relay_exit, ShutdownOutcome,
};
use crate::stream::dedup::SAFE_B64_LUT;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
#[cfg(not(test))]
use std::os::unix::process::CommandExt;
#[cfg(not(test))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(not(test))]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_RPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Relay RPC response carrying either a plain JSON `Value` or a metadata `Value`
/// paired with an out-of-band `Arc<str>` image data URL to avoid copying 150+ KiB
/// frames through `serde_json::Value` trees.
#[derive(Debug, Clone)]
pub enum RelayReply {
    Value(Value),
    WithImage {
        meta: Value,
        image_data_url: Arc<str>,
    },
}

impl RelayReply {
    pub fn into_value(self) -> Value {
        match self {
            Self::Value(val) => val,
            Self::WithImage {
                mut meta,
                image_data_url,
            } => {
                meta["imageDataUrl"] = json!(image_data_url.as_ref());
                meta
            }
        }
    }

    pub fn split(self) -> (Value, Option<Arc<str>>) {
        match self {
            Self::Value(val) => (val, None),
            Self::WithImage {
                meta,
                image_data_url,
            } => (meta, Some(image_data_url)),
        }
    }
}

pub trait RelayBackend: Send + Sync {
    fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String>;

    fn call_reply(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<RelayReply, String> {
        self.call(method, params, timeout).map(RelayReply::Value)
    }

    fn warm(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Parses one NDJSON relay reply line. When the relay streams a trailing
/// `,"imageDataUrl":"data:image/..."}}` field, splices the validated base64 data URL
/// out into an `Arc<str>` so `serde_json` only parses the ~600-byte metadata envelope.
pub fn parse_relay_reply_line(
    line: &mut Vec<u8>,
    meta_buf: &mut Vec<u8>,
) -> Option<(u64, Result<RelayReply, String>)> {
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    if line.is_empty() {
        return None;
    }

    const KEY_PREFIX_LEN: usize = b",\"imageDataUrl\":\"".len();
    const IMAGE_PREFIXES: &[&[u8]] = &[
        b",\"imageDataUrl\":\"data:image/jpeg;base64,",
        b",\"imageDataUrl\":\"data:image/webp;base64,",
        b",\"imageDataUrl\":\"data:image/png;base64,",
    ];
    if line.len() > 44 && line.ends_with(b"\"}}") {
        let val_end = line.len() - 3;
        let mut b64_start = val_end;
        while b64_start > 0 && SAFE_B64_LUT[line[b64_start - 1] as usize] {
            b64_start -= 1;
        }
        if b64_start < val_end {
            if let Some(&prefix) = IMAGE_PREFIXES
                .iter()
                .find(|p| b64_start >= p.len() && &line[b64_start - p.len()..b64_start] == **p)
            {
                let cut = b64_start - prefix.len();
                let url_start = cut + KEY_PREFIX_LEN;
                // SAFETY: `prefix` is pure ASCII and every byte in `b64_start..val_end` matched `SAFE_B64_LUT`.
                let img_str = unsafe { std::str::from_utf8_unchecked(&line[url_start..val_end]) };
                meta_buf.clear();
                meta_buf.reserve(cut + 2);
                meta_buf.extend_from_slice(&line[..cut]);
                meta_buf.extend_from_slice(b"}}");
                if let Ok(mut parsed) = serde_json::from_slice::<Value>(meta_buf) {
                    let no_err = parsed.get("error").is_none() || parsed["error"].is_null();
                    if let (Some(id), Some(res_obj), true) =
                        (parsed["id"].as_u64(), parsed["result"].as_object(), no_err)
                    {
                        if !res_obj.contains_key("imageDataUrl") {
                            let image_data_url: Arc<str> = Arc::from(img_str);
                            let meta = parsed["result"].take();
                            return Some((
                                id,
                                Ok(RelayReply::WithImage {
                                    meta,
                                    image_data_url,
                                }),
                            ));
                        }
                    }
                }
            }
        }
    }

    let mut msg = serde_json::from_slice::<Value>(line).ok()?;
    let id = msg["id"].as_u64()?;
    let reply = match msg["error"].as_str() {
        Some(err) => Err(err.to_string()),
        None => Ok(RelayReply::Value(msg["result"].take())),
    };
    Some((id, reply))
}

#[derive(Serialize)]
struct RpcRequest<'a> {
    id: u64,
    method: &'a str,
    params: &'a Value,
}

type PendingReplies = HashMap<u64, mpsc::Sender<Result<RelayReply, String>>>;

struct ActiveConn {
    writer: Mutex<(UnixStream, Vec<u8>)>,
    open: AtomicBool,
    pending: Mutex<PendingReplies>,
}

/// Persistent multiplexed Unix-socket JSON-RPC client to the detached `chrome-stream-mcp relay` daemon.
/// Concurrent callers (e.g. long-polling `chrome_stream_frame` + fast `chrome_stream_input`) share one socket
/// without head-of-line blocking.
pub struct RelayClient {
    #[cfg(not(test))]
    data_dir: PathBuf,
    sock_path: PathBuf,
    #[cfg(not(test))]
    port_file: Option<PathBuf>,
    #[cfg(not(test))]
    debug_port: u16,
    auto_spawn: bool,
    connect_lock: Mutex<()>,
    conn: Mutex<Option<Arc<ActiveConn>>>,
    next_id: AtomicU64,
}

impl RelayClient {
    pub fn from_config(cfg: &Config) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(not(test))]
            data_dir: cfg.data_dir.clone(),
            sock_path: cfg.relay_sock.clone(),
            #[cfg(not(test))]
            port_file: cfg.port_files.first().cloned(),
            #[cfg(not(test))]
            debug_port: cfg.debug_port,
            auto_spawn: true,
            connect_lock: Mutex::new(()),
            conn: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    pub fn connect_only(sock_path: PathBuf) -> Arc<Self> {
        #[cfg(not(test))]
        let data_dir = sock_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Arc::new(Self {
            #[cfg(not(test))]
            data_dir,
            sock_path,
            #[cfg(not(test))]
            port_file: None,
            #[cfg(not(test))]
            debug_port: 9222,
            auto_spawn: false,
            connect_lock: Mutex::new(()),
            conn: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    #[cfg(test)]
    fn spawn_relay(&self) -> Result<(), String> {
        Err("Starting a relay process is disabled in test builds".into())
    }

    #[cfg(not(test))]
    fn spawn_relay(&self) -> Result<(), String> {
        crate::kit::test_guard::ensure_not_in_test("spawn relay")?;
        let sock_dir = socket_parent(&self.sock_path);
        create_private_directory(&self.data_dir)
            .map_err(|e| format!("Could not prepare relay data directory: {e}"))?;
        if sock_dir != self.data_dir {
            create_private_directory(sock_dir)
                .map_err(|e| format!("Could not prepare relay socket directory: {e}"))?;
        }
        let exe = std::env::current_exe()
            .map_err(|e| format!("Failed locating current executable for relay spawn: {e}"))?;
        let relay_data_dir = if sock_dir != self.data_dir {
            sock_dir
        } else {
            self.data_dir.as_path()
        };

        let mut cmd = Command::new(exe);
        cmd.arg("relay")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env("CHROME_STREAM_DATA_DIR", relay_data_dir)
            .env("CHROME_STREAM_RELAY_SOCK", &self.sock_path)
            .env(
                "CHROME_STREAM_CHROME_DEBUG_PORT",
                self.debug_port.to_string(),
            );
        if let Some(port_file) = &self.port_file {
            cmd.env("CHROME_STREAM_CHROME_PORT_FILE", port_file);
        }

        // Detach into a new session so `chrome-stream-mcp relay` survives MCP server reloads.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }

        cmd.spawn()
            .map_err(|e| format!("Failed spawning chrome-stream-mcp relay daemon: {e}"))?;
        Ok(())
    }

    fn attach_stream(&self, stream: UnixStream) -> Result<Arc<ActiveConn>, String> {
        let reader_stream = stream
            .try_clone()
            .map_err(|e| format!("Failed cloning relay Unix socket: {e}"))?;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let active = Arc::new(ActiveConn {
            writer: Mutex::new((stream, Vec::with_capacity(1024))),
            open: AtomicBool::new(true),
            pending: Mutex::new(HashMap::new()),
        });

        let connection = Arc::clone(&active);
        thread::Builder::new()
            .name("chrome-stream-ipc".to_string())
            .spawn(move || {
                let mut reader = BufReader::with_capacity(256 * 1024, reader_stream);
                let mut line = Vec::with_capacity(256 * 1024);
                let mut meta_buf = Vec::with_capacity(2048);
                let reason = loop {
                    match read_bounded_line(&mut reader, &mut line, MAX_RPC_RESPONSE_BYTES) {
                        Ok(0) => break "Local CDP relay connection closed".to_string(),
                        Err(err) => break format!("Local CDP relay response read failed: {err}"),
                        Ok(_) => {}
                    }
                    let Some((id, reply)) = parse_relay_reply_line(&mut line, &mut meta_buf) else {
                        continue;
                    };
                    let tx = connection.pending.lock().unwrap().remove(&id);
                    if let Some(tx) = tx {
                        let _ = tx.send(reply);
                    }
                };
                connection.open.store(false, Ordering::SeqCst);
                let _ = reader.get_ref().shutdown(Shutdown::Both);
                let drained = std::mem::take(&mut *connection.pending.lock().unwrap());
                for tx in drained.into_values() {
                    let _ = tx.send(Err(reason.clone()));
                }
            })
            .map_err(|e| format!("Failed spawning IPC reader thread: {e}"))?;

        *self.conn.lock().unwrap() = Some(Arc::clone(&active));
        Ok(active)
    }

    fn recycle_stale_relay(&self, ping: &Value) -> bool {
        let old_pid = ping.get("pid").and_then(Value::as_u64);
        match send_shutdown_rpc(&self.sock_path) {
            Ok(ShutdownOutcome::ActiveSession) => return true,
            Ok(ShutdownOutcome::Stopping) => {
                wait_for_relay_exit(&self.sock_path, old_pid, Duration::from_millis(1500));
                return false;
            }
            Ok(ShutdownOutcome::Unsupported) => {}
            Ok(ShutdownOutcome::Error) => return true,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return false;
            }
            Err(_) => return true,
        }

        #[cfg(not(test))]
        if terminate_legacy_relay(ping) {
            wait_for_relay_exit(&self.sock_path, old_pid, Duration::from_millis(1500));
        }
        #[cfg(test)]
        let _ = ping;
        false
    }

    pub fn warm_connection(&self) -> Result<(), String> {
        self.ensure_connected().map(|_| ())
    }

    fn ensure_connected(&self) -> Result<Arc<ActiveConn>, String> {
        self.ensure_connected_for_version(crate::config::RELAY_VERSION)
    }

    fn ensure_connected_for_version(
        &self,
        expected_version: &str,
    ) -> Result<Arc<ActiveConn>, String> {
        if let Some(active) = self.conn.lock().unwrap().as_ref() {
            if active.open.load(Ordering::SeqCst) {
                return Ok(Arc::clone(active));
            }
        }

        let _lock = self.connect_lock.lock().unwrap();
        if let Some(active) = self.conn.lock().unwrap().as_ref() {
            if active.open.load(Ordering::SeqCst) {
                return Ok(Arc::clone(active));
            }
        }

        let mut handoff_session: Option<(OwnedFd, Value, Option<u64>)> = None;
        if self.auto_spawn {
            match probe_relay_ping(&self.sock_path) {
                Ok(ping) => {
                    let keep_existing = if should_recycle_relay(&ping, expected_version) {
                        self.recycle_stale_relay(&ping)
                    } else if should_handoff_relay(&ping, expected_version) {
                        let old_pid = ping.get("pid").and_then(Value::as_u64);
                        match export_session_from_relay(&self.sock_path) {
                            Ok((fd, meta)) => {
                                let exited = wait_for_relay_exit(
                                    &self.sock_path,
                                    old_pid,
                                    Duration::from_millis(2500),
                                );
                                if !exited {
                                    eprintln!(
                                        "[chrome-stream-mcp] relay handoff warning: previous relay did not exit cleanly before respawn"
                                    );
                                }
                                handoff_session = Some((fd, meta, old_pid));
                                false
                            }
                            Err(_) => true,
                        }
                    } else {
                        true
                    };
                    if keep_existing {
                        match connect_socket(&self.sock_path) {
                            Ok(stream) => return self.attach_stream(stream),
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                                ) => {}
                            Err(err) => {
                                return Err(format!("Unable to connect to relay socket: {err}"))
                            }
                        }
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) => {}
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    return Err(format!("Unable to connect to relay socket: {err}"));
                }
                Err(_) => match connect_socket(&self.sock_path) {
                    Ok(stream) => return self.attach_stream(stream),
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) => {}
                    Err(err) => return Err(format!("Unable to connect to relay socket: {err}")),
                },
            }
        } else {
            let stream = connect_socket(&self.sock_path)
                .map_err(|err| format!("Unable to connect to relay socket: {err}"))?;
            return self.attach_stream(stream);
        }

        self.spawn_relay()?;
        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut last_err = String::from("Failed to start local CDP relay daemon");
        let mut attempt: u32 = 0;
        while Instant::now() < deadline {
            let sleep_ms = if attempt < 12 { 10 } else { 25 };
            attempt += 1;
            thread::sleep(Duration::from_millis(sleep_ms));
            if let Some((_, _, old_pid)) = &handoff_session {
                // Ensure we are talking to the replacement relay rather than a still-exiting old PID.
                match probe_relay_ping(&self.sock_path) {
                    Ok(ping)
                        if old_pid.is_some_and(|old| {
                            ping.get("pid").and_then(Value::as_u64) == Some(old)
                        }) =>
                    {
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        last_err = e.to_string();
                        continue;
                    }
                }
            }
            match connect_socket(&self.sock_path) {
                Ok(stream) => {
                    if let Some((handed_fd, meta, _)) = handoff_session.take() {
                        let mut adopted =
                            adopt_session_into_relay(&self.sock_path, handed_fd.as_raw_fd(), &meta);
                        if adopted.is_err() {
                            thread::sleep(Duration::from_millis(50));
                            adopted = adopt_session_into_relay(
                                &self.sock_path,
                                handed_fd.as_raw_fd(),
                                &meta,
                            );
                        }
                        if let Err(err) = adopted {
                            eprintln!(
                                "[chrome-stream-mcp] relay handoff warning: failed adopting Chrome session into upgraded relay: {err}"
                            );
                        }
                    }
                    return self.attach_stream(stream);
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(last_err)
    }
}

impl RelayBackend for RelayClient {
    fn warm(&self) -> Result<(), String> {
        self.warm_connection()
    }

    fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        self.call_reply(method, params, timeout)
            .map(RelayReply::into_value)
    }

    fn call_reply(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<RelayReply, String> {
        for attempt in 0..2 {
            let active = self.ensure_connected()?;
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::channel();
            {
                let mut pending = active.pending.lock().unwrap();
                if !active.open.load(Ordering::SeqCst) {
                    continue;
                }
                pending.insert(id, tx);
            }

            let write_res = {
                let mut guard = active.writer.lock().unwrap();
                let (ref mut stream, ref mut buf) = *guard;
                buf.clear();
                let ser = serde_json::to_writer(
                    &mut *buf,
                    &RpcRequest {
                        id,
                        method,
                        params: &params,
                    },
                )
                .map_err(io::Error::other);
                let result = ser.and_then(|_| {
                    buf.push(b'\n');
                    stream.write_all(buf)
                });
                if result.is_err() {
                    let _ = stream.shutdown(Shutdown::Both);
                }
                result
            };
            if let Err(e) = write_res {
                active.open.store(false, Ordering::SeqCst);
                active.pending.lock().unwrap().remove(&id);
                // Safe single retry on stale/restarted socket before request was delivered.
                if attempt == 0 {
                    continue;
                }
                return Err(format!("Local CDP relay connection closed: {e}"));
            }

            return match rx.recv_timeout(timeout) {
                Ok(res) => res,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    active.pending.lock().unwrap().remove(&id);
                    Err(format!("Relay timeout on {method}"))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    active.pending.lock().unwrap().remove(&id);
                    Err("Local CDP relay connection closed".to_string())
                }
            };
        }
        Err("Local CDP relay connection closed".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_io::effective_uid;
    use crate::relay::handoff::{is_relay_command_line, parse_shutdown_response, verify_peer_uid};
    use std::fs;
    use std::io::{BufRead, Cursor};

    #[test]
    fn rejects_untrusted_socket_parents_and_checks_peer_uid() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("csm-ipc-parent-{}", std::process::id()));
        let shared = root.join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        let unsafe_socket = shared.join("relay.sock");
        assert_eq!(
            connect_socket(&unsafe_socket).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let link = root.join("link");
        symlink(&shared, &link).unwrap();
        assert!(connect_socket(&link.join("relay.sock")).is_err());
        fs::remove_dir_all(root).unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        for side in [&client, &server] {
            verify_same_user(side).unwrap();
            assert_eq!(
                verify_peer_uid(side, effective_uid().wrapping_add(1))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn oversize_relay_replies_fail_with_an_explicit_limit_error() {
        let mut probe = Cursor::new(vec![b'x'; MAX_PROBE_RESPONSE_BYTES + 1]);
        let err = read_probe_reply(&mut probe).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("65536-byte limit"));

        let relay = RelayClient::connect_only(PathBuf::new());
        let (client, mut peer) = UnixStream::pair().unwrap();
        relay.attach_stream(client).unwrap();
        let responder = thread::spawn(move || {
            let mut request = String::new();
            BufReader::new(&peer).read_line(&mut request).unwrap();
            peer.write_all(&vec![b'x'; MAX_RPC_RESPONSE_BYTES + 1])
                .unwrap();
        });
        let err = relay
            .call("poll_frame", json!({}), Duration::from_secs(3))
            .unwrap_err();
        assert!(err.contains("16777216-byte limit"));
        responder.join().unwrap();
    }

    #[test]
    fn old_reader_eof_cannot_cancel_a_new_connections_pending_call() {
        fn read_request(stream: &UnixStream) -> Value {
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }

        let relay = RelayClient::connect_only(PathBuf::new());
        let (old_socket, old_peer) = UnixStream::pair().unwrap();
        relay.attach_stream(old_socket).unwrap();
        let old = Arc::clone(&relay);
        let old_rpc = thread::spawn(move || old.call("status", json!({}), Duration::from_secs(3)));
        assert_eq!(read_request(&old_peer)["method"], "status");

        let (new_socket, mut new_peer) = UnixStream::pair().unwrap();
        relay.attach_stream(new_socket).unwrap();
        let new_rpc = thread::spawn(move || relay.call("ping", json!({}), Duration::from_secs(3)));
        let req = read_request(&new_peer);
        assert_eq!(req["method"], "ping");
        drop(old_peer);
        assert!(old_rpc
            .join()
            .unwrap()
            .unwrap_err()
            .contains("connection closed"));

        writeln!(
            new_peer,
            "{}",
            json!({ "id": req["id"], "result": { "ok": true } })
        )
        .unwrap();
        assert_eq!(new_rpc.join().unwrap().unwrap()["ok"], true);
    }

    #[test]
    fn should_recycle_relay_checks_version_and_connected_state() {
        assert!(should_recycle_relay(
            &json!({ "ok": true, "version": "0.5.1", "connected": false }),
            "0.6.0"
        ));
        assert!(should_recycle_relay(
            &json!({ "ok": true, "connected": false }),
            "0.6.0"
        ));
        assert!(!should_recycle_relay(
            &json!({ "ok": true, "version": "0.5.1", "connected": true }),
            "0.6.0"
        ));
        assert!(!should_recycle_relay(
            &json!({ "ok": true, "version": "0.6.0", "connected": false }),
            "0.6.0"
        ));
        assert!(!should_recycle_relay(
            &json!({ "ok": true, "version": "0.6.0", "connected": true }),
            "0.6.0"
        ));
    }

    #[test]
    fn parse_shutdown_response_only_marks_unknown_method_as_unsupported() {
        assert_eq!(
            parse_shutdown_response(&json!({ "id": 0, "error": "Unknown relay method: shutdown" })),
            ShutdownOutcome::Unsupported
        );
        assert_eq!(
            parse_shutdown_response(
                &json!({ "id": 0, "error": "Relay busy: too many concurrent requests" })
            ),
            ShutdownOutcome::Error
        );
        assert_eq!(
            parse_shutdown_response(&json!({ "id": 0, "error": "Unexpected internal error" })),
            ShutdownOutcome::Error
        );
        assert_eq!(
            parse_shutdown_response(
                &json!({ "id": 0, "result": { "ok": true, "stopping": true } })
            ),
            ShutdownOutcome::Stopping
        );
        assert_eq!(
            parse_shutdown_response(
                &json!({ "id": 0, "result": { "ok": false, "reason": "active_session" } })
            ),
            ShutdownOutcome::ActiveSession
        );
    }

    #[test]
    fn recycle_stale_relay_keeps_existing_relay_on_busy_or_timeout() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("csm-ipc-recycle-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.join("relay.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut req = String::new();
            BufReader::new(&s1).read_line(&mut req).unwrap();
            writeln!(
                s1,
                "{}",
                json!({ "id": 0, "error": "Relay busy: too many concurrent requests" })
            )
            .unwrap();

            let (s2, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(800));
            drop(s2);
        });

        let client = RelayClient::connect_only(sock.clone());
        let ping = json!({ "ok": true, "pid": 4242, "version": "0.5.0", "connected": false });
        assert!(
            client.recycle_stale_relay(&ping),
            "busy error must keep existing relay instead of falling back to SIGTERM"
        );
        assert!(
            client.recycle_stale_relay(&ping),
            "read timeout must keep existing relay instead of falling back to SIGTERM"
        );

        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_relay_command_line_matches_exe_before_relay_and_rejects_false_positives() {
        assert!(is_relay_command_line(
            "/usr/local/bin/chrome-stream-mcp relay"
        ));
        assert!(is_relay_command_line("chrome-stream-mcp relay"));
        assert!(is_relay_command_line(
            "/Applications/My Tools/chrome-stream-mcp relay"
        ));
        assert!(is_relay_command_line(
            "/Users/demo/relay tools/chrome-stream-mcp relay"
        ));
        assert!(!is_relay_command_line(
            "rg relay /path/to/chrome-stream-mcp"
        ));
        assert!(!is_relay_command_line(
            "rg /path/to/chrome-stream-mcp relay"
        ));
        assert!(!is_relay_command_line(
            "/usr/local/bin/chrome-stream-mcp-dev relay"
        ));
        assert!(!is_relay_command_line(
            "/usr/local/bin/chrome-stream-mcp relay_helper"
        ));
        assert!(!is_relay_command_line(
            "/usr/local/bin/chrome-stream-mcp serve"
        ));
    }

    #[test]
    fn wait_for_relay_exit_returns_early_when_pid_changes() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("csm-ipc-pid-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.join("relay.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = String::new();
            BufReader::new(&s).read_line(&mut req).unwrap();
            writeln!(
                s,
                "{}",
                json!({ "id": 0, "result": { "ok": true, "pid": 9999, "version": "0.6.1", "connected": false } })
            )
            .unwrap();
        });

        let started = Instant::now();
        assert!(wait_for_relay_exit(
            &sock,
            Some(1234),
            Duration::from_millis(1500)
        ));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "should exit early when ping reports a different PID"
        );

        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_handoff_and_recycle_respect_connecting_and_handoff_flags() {
        assert!(!should_recycle_relay(
            &json!({ "ok": true, "version": "0.8.1", "connected": false, "connecting": true }),
            "0.8.3"
        ));
        assert!(should_handoff_relay(
            &json!({ "ok": true, "version": "0.8.3", "connected": true, "connecting": false, "handoff": true }),
            "0.8.4"
        ));
        assert!(!should_handoff_relay(
            &json!({ "ok": true, "version": "0.8.1", "connected": true, "connecting": false }),
            "0.8.4"
        ));
        assert!(!should_handoff_relay(
            &json!({ "ok": true, "version": "0.8.3", "connected": true, "connecting": true, "handoff": true }),
            "0.8.4"
        ));
        assert!(!should_handoff_relay(
            &json!({ "ok": true, "version": "0.8.4", "connected": true, "connecting": false, "handoff": true }),
            "0.8.4"
        ));
    }

    #[test]
    fn send_fd_and_recv_fd_transfer_live_tcp_socket_with_cloexec() {
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let peer_srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(b"ping").unwrap();
            let mut resp = [0u8; 4];
            s.read_exact(&mut resp).unwrap();
            assert_eq!(&resp, b"pong");
        });

        let client_tcp = TcpStream::connect(addr).unwrap();
        let (u1, u2) = UnixStream::pair().unwrap();
        send_fd(&u1, client_tcp.as_raw_fd()).unwrap();
        drop(client_tcp);

        let received = recv_fd(&u2).unwrap();
        // SAFETY: inspecting FD_CLOEXEC on a valid received OwnedFd.
        let fd_flags = unsafe { libc::fcntl(received.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(
            fd_flags & libc::FD_CLOEXEC,
            0,
            "received fd must have FD_CLOEXEC"
        );

        let mut adopted = TcpStream::from(received);
        let mut msg = [0u8; 4];
        adopted.read_exact(&mut msg).unwrap();
        assert_eq!(&msg, b"ping");
        adopted.write_all(b"pong").unwrap();
        peer_srv.join().unwrap();
    }

    #[test]
    fn parse_relay_reply_line_splices_trailing_image_and_resists_spoofed_titles() {
        let mut meta_buf = Vec::new();
        let mut line = br#"{"id":7,"result":{"changed":true,"title":"evil,\"imageDataUrl\":\"data:image/jpeg;base64,FAKE\"","imageDataUrl":"data:image/jpeg;base64,QUFB"}}"#.to_vec();
        let (id, reply) = parse_relay_reply_line(&mut line, &mut meta_buf).unwrap();
        assert_eq!(id, 7);
        match reply.unwrap() {
            RelayReply::WithImage {
                meta,
                image_data_url,
            } => {
                assert_eq!(meta["changed"], true);
                assert_eq!(image_data_url.as_ref(), "data:image/jpeg;base64,QUFB");
                assert!(meta["title"].as_str().unwrap().contains("FAKE"));
            }
            RelayReply::Value(v) => panic!("expected WithImage fast path, got {v}"),
        }

        // Nested object ending with imageDataUrl must NOT be mis-spliced into top-level result.
        let mut nested =
            br#"{"id":8,"result":{"nested":{"a":1,"imageDataUrl":"data:image/jpeg;base64,QUFB"}}}"#
                .to_vec();
        let (id2, reply2) = parse_relay_reply_line(&mut nested, &mut meta_buf).unwrap();
        assert_eq!(id2, 8);
        assert!(matches!(reply2.unwrap(), RelayReply::Value(_)));
    }
}
