use crate::local_io::{effective_uid, owned_directory, read_bounded_line, socket_parent};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
#[cfg(not(test))]
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_PROBE_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_HANDOFF_RESPONSE_BYTES: usize = 512 * 1024;
const FD_SENTINEL: u8 = b'F';

#[repr(C)]
struct CmsgBuf {
    _align: [usize; 0],
    buf: [u8; 64],
}

pub fn send_fd(stream: &UnixStream, fd: RawFd) -> io::Result<()> {
    let mut byte = [FD_SENTINEL];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut cmsg_storage = CmsgBuf {
        _align: [],
        buf: [0u8; 64],
    };
    // SAFETY: CMSG_SPACE/CMSG_LEN compute standard POSIX ancillary sizes for one RawFd.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as _) } as usize;
    let cmsg_len = unsafe { libc::CMSG_LEN(std::mem::size_of::<RawFd>() as _) };
    if space > cmsg_storage.buf.len() {
        return Err(io::Error::other("SCM_RIGHTS control buffer too small"));
    }
    // SAFETY: msghdr is valid when zero-initialized and populated with live stack buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_storage.buf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;

    // SAFETY: msg_control points to aligned writable storage of size `space`.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("Missing SCM_RIGHTS control header"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = cmsg_len as _;
        std::ptr::copy_nonoverlapping(
            &fd as *const RawFd as *const u8,
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<RawFd>(),
        );
        msg.msg_controllen = cmsg_len as _;
    }

    loop {
        // SAFETY: stream fd and msg pointers remain valid for the duration of sendmsg.
        let rc = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 1 {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "Short sendmsg during FD handoff",
        ));
    }
}

// `msg_controllen` and `cmsg_len` are `u32` on macOS/musl and `usize` on Linux glibc.
#[allow(clippy::unnecessary_cast)]
pub fn recv_fd(stream: &UnixStream) -> io::Result<OwnedFd> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut cmsg_storage = CmsgBuf {
        _align: [],
        buf: [0u8; 64],
    };
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    let mut msg: libc::msghdr;
    loop {
        cmsg_storage.buf.fill(0);
        // SAFETY: zeroed msghdr populated with valid stack buffers.
        msg = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_storage.buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_storage.buf.len() as _;

        // SAFETY: stream fd and msg buffers are valid for recvmsg.
        let rc = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, flags) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF waiting for handed-off FD",
            ));
        }
        break;
    }

    let mut received: Option<OwnedFd> = None;
    let truncated = (msg.msg_flags & libc::MSG_CTRUNC) != 0;
    let ctrl_start = cmsg_storage.buf.as_ptr() as usize;
    let ctrl_len = (msg.msg_controllen as usize).min(cmsg_storage.buf.len());
    let ctrl_end = ctrl_start.saturating_add(ctrl_len);
    // SAFETY: walk kernel-populated cmsg headers strictly clamped within `ctrl_end`.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let cmsg_addr = cmsg as usize;
            if cmsg_addr < ctrl_start || cmsg_addr >= ctrl_end {
                break;
            }
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let data_addr = data_ptr as usize;
                let cmsg_end = cmsg_addr
                    .saturating_add((*cmsg).cmsg_len as usize)
                    .min(ctrl_end);
                let data_len = cmsg_end.saturating_sub(data_addr);
                let count = data_len / std::mem::size_of::<RawFd>();
                for i in 0..count {
                    let mut raw_fd: RawFd = -1;
                    std::ptr::copy_nonoverlapping(
                        data_ptr.add(i * std::mem::size_of::<RawFd>()),
                        &mut raw_fd as *mut RawFd as *mut u8,
                        std::mem::size_of::<RawFd>(),
                    );
                    if raw_fd >= 0 {
                        let fd_flags = libc::fcntl(raw_fd, libc::F_GETFD);
                        if fd_flags >= 0 {
                            let _ = libc::fcntl(raw_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                        }
                        let owned = OwnedFd::from_raw_fd(raw_fd);
                        if received.is_none() {
                            received = Some(owned);
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    if truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Truncated control message during FD handoff",
        ));
    }
    if byte[0] != FD_SENTINEL {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected sentinel byte during FD handoff",
        ));
    }
    received.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Missing SCM_RIGHTS descriptor in FD handoff",
        )
    })
}

pub fn verify_same_user(stream: &UnixStream) -> io::Result<()> {
    verify_peer_uid(stream, effective_uid())
}

pub(crate) fn verify_peer_uid(stream: &UnixStream, uid: libc::uid_t) -> io::Result<()> {
    if peer_uid(stream)? != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Relay peer must belong to the current user",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred points to len writable bytes and the socket fd is valid.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid relay peer credentials",
        ));
    }
    // SAFETY: successful getsockopt initialized the complete structure.
    Ok(unsafe { cred.assume_init() }.uid)
}

#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: both output pointers and the socket fd are valid.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

pub(crate) fn connect_socket(sock_path: &Path) -> io::Result<UnixStream> {
    owned_directory(socket_parent(sock_path), false)?;
    let metadata = fs::symlink_metadata(sock_path)?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != effective_uid()
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe relay socket",
        ));
    }
    let stream = UnixStream::connect(sock_path)?;
    verify_same_user(&stream)?;
    Ok(stream)
}

/// Quick one-shot probe used by doctor and relay startup deduplication.
pub fn probe_relay_ping(sock_path: &Path) -> io::Result<Value> {
    let mut stream = connect_socket(sock_path)?;
    stream.set_read_timeout(Some(Duration::from_millis(600)))?;
    stream.set_write_timeout(Some(Duration::from_millis(400)))?;
    writeln!(
        stream,
        "{}",
        json!({ "id": 0, "method": "ping", "params": {} })
    )?;
    read_probe_reply(&mut BufReader::new(stream))
}

pub fn read_probe_reply(reader: &mut impl BufRead) -> io::Result<Value> {
    let mut line = Vec::new();
    read_bounded_line(reader, &mut line, MAX_PROBE_RESPONSE_BYTES)?;
    let mut parsed: Value = serde_json::from_slice(&line)?;
    if parsed["id"] == 0 && parsed["result"]["ok"] == true {
        return Ok(parsed["result"].take());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid relay probe reply",
    ))
}

pub fn should_recycle_relay(ping: &Value, expected_version: &str) -> bool {
    let connected = ping
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let connecting = ping
        .get("connecting")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if connected || connecting {
        return false;
    }
    let version = ping.get("version").and_then(Value::as_str).unwrap_or("");
    version != expected_version
}

pub fn should_handoff_relay(ping: &Value, expected_version: &str) -> bool {
    let connected = ping
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let connecting = ping
        .get("connecting")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let handoff = ping
        .get("handoff")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let version = ping.get("version").and_then(Value::as_str).unwrap_or("");
    connected && !connecting && handoff && version != expected_version
}

pub fn export_session_from_relay(sock_path: &Path) -> io::Result<(OwnedFd, Value)> {
    let mut stream = connect_socket(sock_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    writeln!(
        stream,
        "{}",
        json!({ "id": 0, "method": "export_session", "params": {} })
    )?;
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    read_bounded_line(&mut reader, &mut line, MAX_HANDOFF_RESPONSE_BYTES)?;
    let mut parsed: Value = serde_json::from_slice(&line)?;
    if parsed["id"] != 0 || parsed["result"]["ok"] != true || !parsed["result"]["meta"].is_object()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            parsed["error"]
                .as_str()
                .unwrap_or("Relay declined live session export"),
        ));
    }
    let meta = parsed["result"]["meta"].take();
    let mut stream = reader.into_inner();
    stream.write_all(b"R")?;
    stream.flush()?;
    let fd = recv_fd(&stream)?;
    stream.write_all(b"A")?;
    let _ = stream.flush();
    Ok((fd, meta))
}

pub fn adopt_session_into_relay(sock_path: &Path, fd: RawFd, meta: &Value) -> io::Result<()> {
    let mut stream = connect_socket(sock_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    writeln!(
        stream,
        "{}",
        json!({ "id": 0, "method": "adopt_session", "params": meta })
    )?;
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    read_bounded_line(&mut reader, &mut line, MAX_PROBE_RESPONSE_BYTES)?;
    let parsed: Value = serde_json::from_slice(&line)?;
    if parsed["id"] != 0 || parsed["result"]["ready"] != true {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            parsed["error"]
                .as_str()
                .unwrap_or("New relay declined session adoption"),
        ));
    }
    let stream = reader.into_inner();
    send_fd(&stream, fd)?;
    let mut reader = BufReader::new(stream);
    read_bounded_line(&mut reader, &mut line, MAX_PROBE_RESPONSE_BYTES)?;
    let done: Value = serde_json::from_slice(&line)?;
    if done["id"] != 0 || done["result"]["adopted"] != true {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            done["error"]
                .as_str()
                .unwrap_or("New relay failed adopting Chrome session"),
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ShutdownOutcome {
    Stopping,
    ActiveSession,
    Unsupported,
    Error,
}

fn is_unknown_method_error(err: &Value) -> bool {
    let msg = err
        .as_str()
        .or_else(|| err.get("message").and_then(Value::as_str))
        .unwrap_or("");
    let lower = msg.to_ascii_lowercase();
    lower.contains("unknown relay method")
        || lower.contains("unknown method")
        || lower.contains("method not found")
}

pub(crate) fn parse_shutdown_response(parsed: &Value) -> ShutdownOutcome {
    if parsed["id"] != 0 {
        return ShutdownOutcome::Error;
    }
    if let Some(err) = parsed.get("error").filter(|e| !e.is_null()) {
        return if is_unknown_method_error(err) {
            ShutdownOutcome::Unsupported
        } else {
            ShutdownOutcome::Error
        };
    }
    let result = &parsed["result"];
    if result["ok"] == true && result["stopping"] == true {
        return ShutdownOutcome::Stopping;
    }
    if result["reason"] == "active_session" || result["connected"] == true {
        return ShutdownOutcome::ActiveSession;
    }
    ShutdownOutcome::Error
}

pub(crate) fn send_shutdown_rpc(sock_path: &Path) -> io::Result<ShutdownOutcome> {
    let mut stream = connect_socket(sock_path)?;
    stream.set_read_timeout(Some(Duration::from_millis(600)))?;
    stream.set_write_timeout(Some(Duration::from_millis(400)))?;
    writeln!(
        stream,
        "{}",
        json!({ "id": 0, "method": "shutdown", "params": {} })
    )?;
    let mut line = Vec::new();
    read_bounded_line(
        &mut BufReader::new(stream),
        &mut line,
        MAX_PROBE_RESPONSE_BYTES,
    )?;
    let parsed: Value = serde_json::from_slice(&line)?;
    Ok(parse_shutdown_response(&parsed))
}

pub(crate) fn wait_for_relay_exit(
    sock_path: &Path,
    old_pid: Option<u64>,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let is_gone = || {
        if !sock_path.exists() {
            return true;
        }
        match probe_relay_ping(sock_path) {
            Ok(ping) => old_pid.is_some_and(|old| {
                ping.get("pid")
                    .and_then(Value::as_u64)
                    .is_some_and(|new_pid| new_pid != old)
            }),
            Err(err) => matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ),
        }
    };
    while Instant::now() < deadline {
        if is_gone() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    is_gone()
}

pub(crate) fn is_relay_command_line(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    for (idx, _) in trimmed.match_indices("relay") {
        let before = &trimmed[..idx];
        if !before.ends_with(char::is_whitespace) {
            continue;
        }
        let after = &trimmed[idx + "relay".len()..];
        if !after.is_empty() && !after.starts_with(char::is_whitespace) {
            continue;
        }
        let exe = before.trim_end();
        let exe = exe
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| exe.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(exe);
        if exe == "chrome-stream-mcp" {
            return true;
        }
        if exe.ends_with("/chrome-stream-mcp")
            && (!exe.contains(char::is_whitespace) || (exe.starts_with('/') && !exe.contains(" /")))
        {
            return true;
        }
    }
    false
}

#[cfg(not(test))]
fn ps_program() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "/bin/ps"
    }
    #[cfg(not(target_os = "macos"))]
    {
        if Path::new("/bin/ps").exists() {
            "/bin/ps"
        } else {
            "/usr/bin/ps"
        }
    }
}

#[cfg(not(test))]
fn verify_relay_process(pid: libc::pid_t) -> bool {
    let Ok(output) = Command::new(ps_program())
        .args(["-o", "uid=,command=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout.lines().find(|l| !l.trim().is_empty()) else {
        return false;
    };
    let mut parts = line.trim_start().splitn(2, char::is_whitespace);
    let (Some(uid_str), Some(cmd)) = (parts.next(), parts.next()) else {
        return false;
    };
    let Ok(uid) = uid_str.trim().parse::<u32>() else {
        return false;
    };
    uid == effective_uid() as u32 && is_relay_command_line(cmd)
}

#[cfg(not(test))]
pub(crate) fn terminate_legacy_relay(ping: &Value) -> bool {
    let Some(raw_pid) = ping.get("pid").and_then(Value::as_u64) else {
        return false;
    };
    let Ok(pid) = libc::pid_t::try_from(raw_pid) else {
        return false;
    };
    if pid <= 1 || pid as u32 == std::process::id() || !verify_relay_process(pid) {
        return false;
    }
    // SAFETY: pid > 1, != current PID, and verified via ps to match effective_uid() and `chrome-stream-mcp` `relay`.
    unsafe { libc::kill(pid, libc::SIGTERM) == 0 }
}
