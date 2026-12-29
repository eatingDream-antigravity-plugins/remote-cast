use crate::local_io::effective_uid;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_PORT_FILE_BYTES: u64 = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortFileStatus {
    pub exists: bool,
    pub valid: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permission_denied: bool,
    pub port: Option<u16>,
    pub ws_url: Option<String>,
    pub updated_at: Option<String>,
    pub path: String,
}

impl PortFileStatus {
    /// Privacy-safe summary for MCP responses and SSR boot payloads:
    /// omits local filesystem paths and raw DevTools browser WebSocket tokens.
    pub fn public_summary(&self) -> Value {
        let mut summary = json!({
            "exists": self.exists,
            "valid": self.valid,
            "stale": self.stale,
            "port": self.port,
            "updatedAt": self.updated_at,
        });
        if self.permission_denied {
            summary["permissionDenied"] = json!(true);
        }
        summary
    }
}

/// Fast loopback TCP liveness check (`127.0.0.1:<port>` then `[::1]:<port>`).
/// Prevents stale `DevToolsActivePort` files left behind after Chrome exits from
/// reporting false readiness or blocking fallback to `127.0.0.1:9222`.
pub fn is_loopback_port_alive(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    if TcpStream::connect_timeout(&v4, Duration::from_millis(120)).is_ok() {
        return true;
    }
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&v6, Duration::from_millis(80)).is_ok()
}

fn empty_port_status(
    path_str: String,
    exists: bool,
    permission_denied: bool,
    updated_at: Option<String>,
) -> PortFileStatus {
    PortFileStatus {
        exists,
        valid: false,
        stale: false,
        permission_denied,
        port: None,
        ws_url: None,
        updated_at,
        path: path_str,
    }
}

fn format_modified_at(meta: &std::fs::Metadata) -> Option<String> {
    meta.modified()
        .ok()
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub fn read_port_file(path: &Path) -> PortFileStatus {
    let path_str = path.to_string_lossy().to_string();
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return empty_port_status(path_str, false, false, None);
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            let updated_at = std::fs::symlink_metadata(path)
                .ok()
                .and_then(|meta| format_modified_at(&meta));
            return empty_port_status(path_str, true, true, updated_at);
        }
        Err(_) => return empty_port_status(path_str, true, false, None),
    };

    let Ok(meta) = file.metadata() else {
        return empty_port_status(path_str, true, false, None);
    };

    let updated_at = format_modified_at(&meta);

    if !meta.is_file() || meta.uid() != effective_uid() || (meta.mode() & 0o022 != 0) {
        return empty_port_status(path_str, true, false, updated_at);
    }

    let mut raw = String::new();
    match file.take(MAX_PORT_FILE_BYTES + 1).read_to_string(&mut raw) {
        Ok(_) if raw.len() as u64 <= MAX_PORT_FILE_BYTES => {}
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return empty_port_status(path_str, true, true, updated_at);
        }
        _ => return empty_port_status(path_str, true, false, updated_at),
    }

    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let port = lines
        .first()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0);
    let ws_path = lines.get(1).copied().unwrap_or("");
    let candidate = port.map(|p| format!("ws://127.0.0.1:{p}{ws_path}"));
    let syntax_valid = ws_path.starts_with('/')
        && candidate
            .as_deref()
            .map(|u| validate_loopback_ws_url(u).is_ok())
            .unwrap_or(false);

    let alive = syntax_valid && port.map(is_loopback_port_alive).unwrap_or(false);
    let stale = syntax_valid && !alive;

    PortFileStatus {
        exists: true,
        valid: alive,
        stale,
        permission_denied: false,
        port: if syntax_valid { port } else { None },
        ws_url: if alive { candidate } else { None },
        updated_at,
        path: path_str,
    }
}

/// Scans candidate `DevToolsActivePort` locations in priority order and returns the first live
/// Chrome instance (or the first existing/stale status if none is listening).
pub fn discover_port_file(candidates: &[PathBuf]) -> PortFileStatus {
    let mut first_existing: Option<PortFileStatus> = None;
    let mut first_status: Option<PortFileStatus> = None;

    for path in candidates {
        let st = read_port_file(path);
        if st.valid {
            return st;
        }
        if st.exists && first_existing.is_none() {
            first_existing = Some(st.clone());
        }
        if first_status.is_none() {
            first_status = Some(st);
        }
    }

    first_existing
        .or(first_status)
        .unwrap_or_else(|| read_port_file(Path::new("DevToolsActivePort")))
}

/// Strictly validates that a CDP WebSocket URL targets loopback only (SSRF guard).
pub fn validate_loopback_ws_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("Only loopback ws:// CDP URLs are allowed: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };

    let (host, port_str) = if authority.starts_with('[') {
        let end = authority
            .find(']')
            .ok_or_else(|| format!("Invalid IPv6 authority in URL: {url}"))?;
        let host = &authority[1..end];
        let port_part = authority[end + 1..]
            .strip_prefix(':')
            .ok_or_else(|| format!("Missing port in URL: {url}"))?;
        (host, port_part)
    } else {
        authority
            .rsplit_once(':')
            .ok_or_else(|| format!("Missing port in URL: {url}"))?
    };

    let is_loopback =
        host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "::1";
    if !is_loopback {
        return Err(format!("Refusing non-loopback CDP host: {host}"));
    }

    let port = port_str
        .parse::<u16>()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("Invalid CDP port: {port_str}"))?;

    if path
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err("Invalid characters in CDP WebSocket path".to_string());
    }

    let connect_host = if host == "::1" { "::1" } else { "127.0.0.1" };
    Ok((connect_host.to_string(), port, path.to_string()))
}

/// Discovers a browser WebSocket served by the configured loopback port.
pub fn probe_debug_port_ws_url(port: u16) -> Option<String> {
    probe_ipv4_debug_port_ws_url(port)
        .or_else(|| probe_debug_address(SocketAddr::from((Ipv6Addr::LOCALHOST, port))))
}

pub fn probe_ipv4_debug_port_ws_url(port: u16) -> Option<String> {
    probe_debug_address(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

fn probe_debug_address(addr: SocketAddr) -> Option<String> {
    if addr.port() == 0 {
        return None;
    }
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_millis(300)))
        .ok()?;
    let request = format!(
        "GET /json/version HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;

    let read_deadline = Instant::now() + Duration::from_millis(400);
    let mut resp = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    while resp.len() < 32_768 {
        let remaining = read_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        stream.set_read_timeout(Some(remaining)).ok()?;
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => resp.extend_from_slice(&chunk[..n]),
        }
    }

    let text = std::str::from_utf8(&resp).ok()?;
    let (headers, body) = text.split_once("\r\n\r\n")?;
    let status = headers
        .lines()
        .next()?
        .split_whitespace()
        .collect::<Vec<_>>();
    if !matches!(status.as_slice(), ["HTTP/1.0" | "HTTP/1.1", "200", ..]) {
        return None;
    }
    let json = serde_json::from_str::<Value>(body.trim()).ok()?;
    let ws_url = json.get("webSocketDebuggerUrl")?.as_str()?;
    let (host, port, path) = validate_loopback_ws_url(ws_url).ok()?;
    (host == addr.ip().to_string() && port == addr.port() && path.starts_with("/devtools/browser/"))
        .then(|| ws_url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::thread;

    #[test]
    fn validates_only_loopback_ws_urls() {
        assert_eq!(
            validate_loopback_ws_url("ws://127.0.0.1:9222/devtools/browser/abc").unwrap(),
            ("127.0.0.1".into(), 9222, "/devtools/browser/abc".into())
        );
        assert_eq!(
            validate_loopback_ws_url("ws://localhost:9222/devtools/browser/abc").unwrap(),
            ("127.0.0.1".into(), 9222, "/devtools/browser/abc".into())
        );
        assert_eq!(
            validate_loopback_ws_url("ws://[::1]:9222/devtools/browser/abc").unwrap(),
            ("::1".into(), 9222, "/devtools/browser/abc".into())
        );
        // Reject remote / private non-loopback targets (SSRF) & header injection
        assert!(validate_loopback_ws_url("ws://169.254.169.254:80/latest").is_err());
        assert!(validate_loopback_ws_url("ws://10.0.0.5:9222/devtools/browser/x").is_err());
        assert!(validate_loopback_ws_url("ws://[::ffff:169.254.169.254]:80/x").is_err());
        assert!(validate_loopback_ws_url("ws://evil.com@127.0.0.1:9222/x").is_err());
        assert!(validate_loopback_ws_url("wss://example.com:443/ws").is_err());
        assert!(validate_loopback_ws_url("ws://127.0.0.1:9222/a\r\nX-Injected: 1").is_err());
        assert!(validate_loopback_ws_url("ws://127.0.0.1:9222/a\t/b").is_err());
    }

    #[test]
    fn parses_port_file_probes_liveness_and_falls_back_when_stale() {
        let dir =
            std::env::temp_dir().join(format!("chrome-stream-port-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let live_pf = dir.join("DevToolsActivePort");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_port = listener.local_addr().unwrap().port();
        fs::write(
            &live_pf,
            format!("{live_port}\n/devtools/browser/test-id\n"),
        )
        .unwrap();
        fs::set_permissions(&live_pf, fs::Permissions::from_mode(0o600)).unwrap();

        let st = read_port_file(&live_pf);
        assert!(st.exists && st.valid && !st.stale);
        assert_eq!(st.port, Some(live_port));
        assert_eq!(
            st.ws_url.as_deref(),
            Some(format!("ws://127.0.0.1:{live_port}/devtools/browser/test-id").as_str())
        );
        let summary = st.public_summary();
        assert_eq!(summary["exists"], true);
        assert_eq!(summary["valid"], true);
        assert_eq!(summary["stale"], false);
        assert_eq!(summary["port"], live_port);
        assert!(summary.get("permissionDenied").is_none());
        assert!(summary.get("path").is_none());
        assert!(summary.get("wsUrl").is_none());

        // Drop listener -> port becomes dead/stale!
        drop(listener);
        let stale_st = read_port_file(&live_pf);
        assert!(stale_st.exists);
        assert!(
            !stale_st.valid,
            "stale DevToolsActivePort must NOT report valid=true"
        );
        assert!(stale_st.stale);
        assert!(stale_st.ws_url.is_none());

        // Spin up a mock :debug_port `/json/version` server and verify stale port file falls back!
        let fb_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fb_port = fb_listener.local_addr().unwrap().port();
        let expected_fb_ws = format!("ws://127.0.0.1:{fb_port}/devtools/browser/fallback-ok");
        let expected_clone = expected_fb_ws.clone();
        let srv = thread::spawn(move || {
            if let Ok((mut conn, _)) = fb_listener.accept() {
                let mut buf = [0u8; 512];
                let _ = conn.read(&mut buf);
                let body = format!(r#"{{"webSocketDebuggerUrl":"{expected_clone}"}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = conn.write_all(resp.as_bytes());
            }
        });

        let resolved = discover_port_file(std::slice::from_ref(&live_pf))
            .ws_url
            .or_else(|| probe_debug_port_ws_url(fb_port));
        assert_eq!(resolved.as_deref(), Some(expected_fb_ws.as_str()));
        let _ = srv.join();

        // Multi-path scan skips stale first candidate and picks live second candidate!
        let live2_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live2_port = live2_listener.local_addr().unwrap().port();
        let snap_pf = dir.join("SnapDevToolsActivePort");
        fs::write(
            &snap_pf,
            format!("{live2_port}\n/devtools/browser/snap-id\n"),
        )
        .unwrap();
        fs::set_permissions(&snap_pf, fs::Permissions::from_mode(0o600)).unwrap();
        let multi = discover_port_file(&[live_pf.clone(), snap_pf]);
        assert!(multi.valid && !multi.stale);
        assert_eq!(multi.port, Some(live2_port));
        drop(live2_listener);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_port_file_rejects_symlinks_unsafe_modes_and_oversized_files() {
        let dir = std::env::temp_dir().join(format!(
            "chrome-stream-port-sec-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let real_pf = dir.join("RealPort");
        fs::write(&real_pf, format!("{port}\n/devtools/browser/real-id\n")).unwrap();
        fs::set_permissions(&real_pf, fs::Permissions::from_mode(0o600)).unwrap();

        // Symlink must be rejected by O_NOFOLLOW
        let link_pf = dir.join("LinkPort");
        symlink(&real_pf, &link_pf).unwrap();
        let link_st = read_port_file(&link_pf);
        assert!(link_st.exists);
        assert!(!link_st.valid);
        assert!(link_st.ws_url.is_none());

        // Group/world-writable mode must be rejected (mode & 0o022 != 0)
        let writable_pf = dir.join("WritablePort");
        fs::write(
            &writable_pf,
            format!("{port}\n/devtools/browser/bad-mode\n"),
        )
        .unwrap();
        fs::set_permissions(&writable_pf, fs::Permissions::from_mode(0o666)).unwrap();
        let mode_st = read_port_file(&writable_pf);
        assert!(mode_st.exists);
        assert!(!mode_st.valid);
        assert!(mode_st.ws_url.is_none());

        // Files exceeding 4096 bytes must be rejected
        let big_pf = dir.join("BigPort");
        let padding = "a".repeat(5000);
        fs::write(&big_pf, format!("{port}\n/devtools/browser/{padding}\n")).unwrap();
        fs::set_permissions(&big_pf, fs::Permissions::from_mode(0o600)).unwrap();
        let big_st = read_port_file(&big_pf);
        assert!(big_st.exists);
        assert!(!big_st.valid);
        assert!(big_st.ws_url.is_none());

        drop(listener);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_port_file_reports_permission_denied_and_serializes_conditionally() {
        let normal = empty_port_status("/fixture/DevToolsActivePort".into(), false, false, None);
        let normal_json = serde_json::to_value(&normal).unwrap();
        assert!(normal_json.get("permissionDenied").is_none());
        assert!(normal.public_summary().get("permissionDenied").is_none());

        let denied = empty_port_status("/fixture/DevToolsActivePort".into(), true, true, None);
        let denied_json = serde_json::to_value(&denied).unwrap();
        assert_eq!(denied_json["permissionDenied"], true);
        let denied_summary = denied.public_summary();
        assert_eq!(denied_summary["exists"], true);
        assert_eq!(denied_summary["valid"], false);
        assert_eq!(denied_summary["stale"], false);
        assert_eq!(denied_summary["permissionDenied"], true);
        assert!(denied_summary.get("path").is_none());
        assert!(denied_summary.get("wsUrl").is_none());

        // Real filesystem PermissionDenied check (skipped only if running as root uid 0).
        if effective_uid() != 0 {
            let dir = std::env::temp_dir().join(format!(
                "chrome-stream-port-perm-test-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();

            let unreadable = dir.join("DevToolsActivePort");
            fs::write(&unreadable, "9222\n/devtools/browser/denied-id\n").unwrap();
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();

            let st = read_port_file(&unreadable);
            assert!(st.exists);
            assert!(!st.valid);
            assert!(!st.stale);
            assert!(st.permission_denied);
            assert!(st.port.is_none());
            assert!(st.ws_url.is_none());
            assert!(st.updated_at.is_some());
            assert_eq!(st.public_summary()["permissionDenied"], true);

            let discovered = discover_port_file(&[dir.join("MissingPort"), unreadable.clone()]);
            assert!(discovered.exists);
            assert!(discovered.permission_denied);

            let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600));
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
