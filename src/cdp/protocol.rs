use crate::cdp::discovery::validate_loopback_ws_url;
pub use crate::cdp::wake::CancelSignal;
use crate::cdp::wake::{poll_fd_or_wake, PollOutcome, WakePipe};
use crate::stream::dedup::{base64_encode, Sha1};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub const MAX_WS_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const HANDOFF_QUIESCE_TIMEOUT: Duration = Duration::from_millis(1500);
const REUSABLE_BUF_SHRINK_THRESHOLD: usize = 2 * 1024 * 1024;
const STACK_WRITE_MAX_PAYLOAD: usize = 512;

#[derive(Debug, Clone, Copy)]
pub enum TransportEvent<'a> {
    Text(&'a str),
    Closed,
}

pub type EventCallback = Arc<dyn Fn(TransportEvent<'_>) + Send + Sync>;

pub trait CdpTransport: Send + Sync {
    fn send_text(&self, text: &str) -> Result<(), String>;
    fn is_open(&self) -> bool;
    fn close(&self);
    fn take_handoff(&self) -> Option<(TcpStream, Vec<u8>)> {
        None
    }
}

pub type TransportFactory = Arc<
    dyn Fn(&str, Duration, EventCallback) -> Result<Arc<dyn CdpTransport>, String> + Send + Sync,
>;

#[allow(dead_code)]
pub fn default_ws_factory() -> TransportFactory {
    Arc::new(|url, timeout, on_event| {
        let ws = WsTransport::connect(url, timeout, on_event)?;
        Ok(ws as Arc<dyn CdpTransport>)
    })
}

enum HandoffState {
    Running,
    Requested,
    Taken(TcpStream, Vec<u8>),
    Closed,
}

type HandoffSlot = Arc<(Mutex<HandoffState>, Condvar)>;

pub struct WsTransport {
    writer: Arc<Mutex<TcpStream>>,
    open: Arc<AtomicBool>,
    wake: Option<Arc<WakePipe>>,
    handoff: HandoffSlot,
}

impl WsTransport {
    pub fn connect(
        ws_url: &str,
        handshake_timeout: Duration,
        on_event: EventCallback,
    ) -> Result<Arc<Self>, String> {
        Self::connect_with_cancel(ws_url, handshake_timeout, None, on_event)
    }

    pub fn connect_with_cancel(
        ws_url: &str,
        handshake_timeout: Duration,
        cancel: Option<&CancelSignal>,
        on_event: EventCallback,
    ) -> Result<Arc<Self>, String> {
        const CANCELLED_ERR: &str = "CDP connection cancelled by disconnect";
        if cancel.is_some_and(CancelSignal::is_cancelled) {
            return Err(CANCELLED_ERR.to_string());
        }
        let (host, port, path) = validate_loopback_ws_url(ws_url)?;
        let addr_str = if host == "::1" {
            format!("[::1]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let addr: SocketAddr = addr_str
            .parse()
            .map_err(|e| format!("Invalid loopback address {addr_str}: {e}"))?;

        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| {
                format!("Unable to connect to Chrome DevTools WebSocket ({addr_str}): {e}")
            })?;
        if cancel.is_some_and(CancelSignal::is_cancelled) {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(CANCELLED_ERR.to_string());
        }
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        // Chrome holds the HTTP upgrade response open while waiting for the user's "Allow" click.
        let _ = stream.set_read_timeout(Some(handshake_timeout));

        let mut key_bytes = [0u8; 16];
        getrandom::fill(&mut key_bytes)
            .map_err(|e| format!("Failed generating WebSocket key: {e}"))?;
        let sec_key = base64_encode(&key_bytes);

        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {addr_str}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {sec_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("WebSocket upgrade write failed: {e}"))?;
        stream
            .flush()
            .map_err(|e| format!("WebSocket upgrade flush failed: {e}"))?;

        let (headers, residual) =
            read_http_response_headers_cancellable(&mut stream, handshake_timeout, cancel)
                .map_err(|e| {
                    if e == CANCELLED_ERR {
                        e
                    } else if e.contains("timed out")
                        || e.contains("Resource temporarily unavailable")
                    {
                        format!(
                            "Timed out waiting for Chrome DevTools handshake ({}s). If Chrome displayed an Allow remote debugging dialog, click Allow and retry.",
                            handshake_timeout.as_secs()
                        )
                    } else {
                        format!("WebSocket handshake failed: {e}")
                    }
                })?;

        verify_handshake_response(&headers, &sec_key)?;
        Self::from_adopted(stream, residual, on_event)
    }

    pub fn from_adopted(
        stream: TcpStream,
        residual: Vec<u8>,
        on_event: EventCallback,
    ) -> Result<Arc<Self>, String> {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_read_timeout(None);
        let reader_stream = stream
            .try_clone()
            .map_err(|e| format!("Failed cloning WebSocket TCP stream: {e}"))?;

        let writer = Arc::new(Mutex::new(stream));
        let open = Arc::new(AtomicBool::new(true));
        let wake = WakePipe::new().ok().map(Arc::new);
        let handoff: HandoffSlot = Arc::new((Mutex::new(HandoffState::Running), Condvar::new()));

        let reader_writer = Arc::clone(&writer);
        let reader_open = Arc::clone(&open);
        let reader_wake = wake.clone();
        let reader_handoff = Arc::clone(&handoff);
        thread::Builder::new()
            .name("chrome-stream-ws".to_string())
            .spawn(move || {
                run_reader_loop(
                    reader_stream,
                    residual,
                    reader_writer,
                    reader_open,
                    reader_wake,
                    reader_handoff,
                    on_event,
                );
            })
            .map_err(|e| format!("Failed spawning WebSocket reader thread: {e}"))?;

        Ok(Arc::new(Self {
            writer,
            open,
            wake,
            handoff,
        }))
    }
}

impl CdpTransport for WsTransport {
    fn send_text(&self, text: &str) -> Result<(), String> {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| "WebSocket writer lock poisoned".to_string())?;
        if !self.is_open() {
            return Err("Chrome CDP connection closed".to_string());
        }
        if let Err(e) = write_client_frame(&mut *guard, 0x1, text.as_bytes()) {
            self.open.store(false, Ordering::SeqCst);
            return Err(format!("Chrome CDP connection closed: {e}"));
        }
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    fn close(&self) {
        let was_open = self.open.swap(false, Ordering::SeqCst);
        let mut writer = self.writer.lock().unwrap_or_else(|err| err.into_inner());
        if was_open {
            let _ = write_client_frame(&mut *writer, 0x8, &[]);
        }
        let _ = writer.shutdown(Shutdown::Both);
        if let Some(wake) = &self.wake {
            wake.wake();
        }
    }

    fn take_handoff(&self) -> Option<(TcpStream, Vec<u8>)> {
        let wake = self.wake.as_ref()?;
        if !self.is_open() {
            return None;
        }
        let (lock, cv) = &*self.handoff;
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(*st, HandoffState::Running) {
                return None;
            }
            *st = HandoffState::Requested;
        }
        wake.wake();

        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = cv
            .wait_timeout_while(guard, HANDOFF_QUIESCE_TIMEOUT, |st| {
                matches!(*st, HandoffState::Requested)
            })
            .unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *guard, HandoffState::Running) {
            HandoffState::Taken(stream, residual) => {
                *guard = HandoffState::Closed;
                drop(guard);
                let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
                if !self.open.swap(false, Ordering::SeqCst) {
                    let _ = stream.shutdown(Shutdown::Both);
                    return None;
                }
                Some((stream, residual))
            }
            HandoffState::Closed => {
                *guard = HandoffState::Closed;
                None
            }
            HandoffState::Requested | HandoffState::Running => {
                wake.drain();
                None
            }
        }
    }
}

fn read_http_response_headers_cancellable(
    stream: &mut TcpStream,
    timeout: Duration,
    cancel: Option<&CancelSignal>,
) -> Result<(String, Vec<u8>), String> {
    const CANCELLED_ERR: &str = "CDP connection cancelled by disconnect";
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if cancel.is_some_and(CancelSignal::is_cancelled) {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(CANCELLED_ERR.to_string());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for HTTP response headers".to_string());
        }
        let has_wake = if let Some(wake_rd) = cancel.and_then(CancelSignal::wake_fd) {
            match poll_fd_or_wake(stream.as_raw_fd(), wake_rd, Some(remaining))
                .map_err(|e| e.to_string())?
            {
                PollOutcome::Woken => {
                    if cancel.is_some_and(CancelSignal::is_cancelled) {
                        let _ = stream.shutdown(Shutdown::Both);
                        return Err(CANCELLED_ERR.to_string());
                    }
                    continue;
                }
                PollOutcome::Timeout => {
                    return Err("timed out waiting for HTTP response headers".to_string());
                }
                PollOutcome::Readable => true,
            }
        } else {
            false
        };
        let n = if has_wake {
            let _ = stream.set_nonblocking(true);
            let res = stream.read(&mut chunk);
            let _ = stream.set_nonblocking(false);
            match res {
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        } else {
            let read_wait = if cancel.is_some() {
                remaining.min(Duration::from_millis(100))
            } else {
                remaining
            };
            let _ = stream.set_read_timeout(Some(read_wait));
            match stream.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if cancel.is_some()
                        && matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        if n == 0 {
            return Err("EOF during WebSocket handshake".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
            let residual = buf[pos + 4..].to_vec();
            return Ok((headers, residual));
        }
        if buf.len() > 16_384 {
            return Err("WebSocket handshake header exceeded 16 KiB".to_string());
        }
    }
}

fn verify_handshake_response(headers: &str, sec_key: &str) -> Result<(), String> {
    let mut lines = headers.lines();
    let status = lines.next().unwrap_or("");
    if !status.contains(" 101 ") && !status.ends_with(" 101") {
        return Err(format!(
            "Expected HTTP 101 Switching Protocols, got: {status}"
        ));
    }
    let expected_accept = expected_ws_accept(sec_key);
    let got_accept = lines.find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("sec-websocket-accept")
            .then(|| v.trim())
    });
    match got_accept {
        Some(actual) if actual == expected_accept => Ok(()),
        Some(actual) => Err(format!(
            "Sec-WebSocket-Accept mismatch: expected {expected_accept}, got {actual}"
        )),
        None => Err("Missing Sec-WebSocket-Accept header in handshake response".to_string()),
    }
}

pub fn expected_ws_accept(sec_key: &str) -> String {
    let mut h = Sha1::new();
    h.update(sec_key.as_bytes());
    h.update(WS_GUID.as_bytes());
    base64_encode(&h.finalize())
}

fn write_client_frame<W: Write>(writer: &mut W, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut mask = [0u8; 4];
    getrandom::fill(&mut mask).map_err(|e| io::Error::other(format!("CSPRNG failed: {e}")))?;
    let len = payload.len();

    // Zero-allocation single-syscall fast path for small control/CDP frames (<= 512 B).
    if len <= STACK_WRITE_MAX_PAYLOAD {
        let mut stack = [0u8; 14 + STACK_WRITE_MAX_PAYLOAD];
        stack[0] = 0x80 | (opcode & 0x0F);
        let mut pos = 2;
        if len < 126 {
            stack[1] = 0x80 | (len as u8);
        } else {
            stack[1] = 0x80 | 126;
            stack[2..4].copy_from_slice(&(len as u16).to_be_bytes());
            pos = 4;
        }
        stack[pos..pos + 4].copy_from_slice(&mask);
        pos += 4;
        for (i, &b) in payload.iter().enumerate() {
            stack[pos + i] = b ^ mask[i & 3];
        }
        writer.write_all(&stack[..pos + len])?;
        return writer.flush();
    }

    let mut frame = Vec::with_capacity(14 + len);
    frame.push(0x80 | (opcode & 0x0F));
    if len <= 65_535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, &b)| b ^ mask[i & 3]));
    writer.write_all(&frame)?;
    writer.flush()
}

struct PrefixedReader<R: Read> {
    prefix: Vec<u8>,
    pos: usize,
    inner: R,
}

impl<R: Read> PrefixedReader<R> {
    fn new(prefix: Vec<u8>, inner: R) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }

    fn buffered_len(&self) -> usize {
        self.prefix.len().saturating_sub(self.pos)
    }

    fn into_parts(self) -> (R, Vec<u8>) {
        let residual = if self.pos < self.prefix.len() {
            self.prefix[self.pos..].to_vec()
        } else {
            Vec::new()
        };
        (self.inner, residual)
    }

    fn read_exact_bytes(&mut self, mut dst: &mut [u8]) -> io::Result<()> {
        while !dst.is_empty() {
            if self.pos < self.prefix.len() {
                let take = (self.prefix.len() - self.pos).min(dst.len());
                dst[..take].copy_from_slice(&self.prefix[self.pos..self.pos + take]);
                self.pos += take;
                dst = &mut dst[take..];
                continue;
            }
            let n = self.inner.read(dst)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF reading WebSocket frame",
                ));
            }
            dst = &mut dst[n..];
        }
        Ok(())
    }
}

/// Reads one RFC 6455 frame directly into reusable `payload` buffer, strictly enforcing
/// `MAX_WS_MESSAGE_BYTES` (32 MiB) before allocating.
fn read_frame_into<R: Read>(
    reader: &mut PrefixedReader<R>,
    payload: &mut Vec<u8>,
) -> io::Result<(bool, u8)> {
    let mut head = [0u8; 2];
    reader.read_exact_bytes(&mut head)?;
    let fin = (head[0] & 0x80) != 0;
    let opcode = head[0] & 0x0F;
    let masked = (head[1] & 0x80) != 0;
    let len_code = head[1] & 0x7F;

    let payload_len: usize = match len_code {
        0..=125 => len_code as usize,
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact_bytes(&mut ext)?;
            u16::from_be_bytes(ext) as usize
        }
        _ => {
            let mut ext = [0u8; 8];
            reader.read_exact_bytes(&mut ext)?;
            let raw_len = u64::from_be_bytes(ext);
            if raw_len > MAX_WS_MESSAGE_BYTES as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "WebSocket frame exceeded safety limit",
                ));
            }
            raw_len as usize
        }
    };

    if payload_len > MAX_WS_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebSocket frame exceeded safety limit",
        ));
    }

    let mask_key = if masked {
        let mut m = [0u8; 4];
        reader.read_exact_bytes(&mut m)?;
        Some(m)
    } else {
        None
    };

    payload.clear();
    payload.resize(payload_len, 0);
    if payload_len > 0 {
        reader.read_exact_bytes(payload)?;
    }
    if let Some(m) = mask_key {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
    }
    Ok((fin, opcode))
}

/// Decodes a byte slice of RFC 6455 frames using the exact production frame & fragmentation
/// decoder and `MAX_WS_MESSAGE_BYTES` (32 MiB) limit. Exposed for fuzzing & property testing.
pub fn decode_ws_stream(bytes: &[u8]) -> io::Result<Vec<String>> {
    let mut reader = PrefixedReader::new(Vec::new(), io::Cursor::new(bytes));
    let mut frame_buf = Vec::new();
    let mut frag_buf = Vec::new();
    let mut frag_opcode: Option<u8> = None;
    let mut out = Vec::new();

    loop {
        if reader.inner.position() as usize >= bytes.len() {
            break;
        }
        let (fin, opcode) = read_frame_into(&mut reader, &mut frame_buf)?;
        match opcode {
            0x8 => break,
            0x9 | 0xA => {}
            0x1 | 0x2 => {
                if fin {
                    if opcode == 0x1 {
                        if let Ok(text) = std::str::from_utf8(&frame_buf) {
                            out.push(text.to_string());
                        }
                    }
                } else {
                    frag_opcode = Some(opcode);
                    frag_buf.clear();
                    frag_buf.extend_from_slice(&frame_buf);
                }
            }
            0x0 if frag_opcode.is_some() => {
                if frag_buf.len().saturating_add(frame_buf.len()) > MAX_WS_MESSAGE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Fragmented WebSocket message exceeded safety limit",
                    ));
                }
                frag_buf.extend_from_slice(&frame_buf);
                if fin {
                    let op = frag_opcode.take();
                    if op == Some(0x1) {
                        if let Ok(text) = std::str::from_utf8(&frag_buf) {
                            out.push(text.to_string());
                        }
                    }
                    frag_buf.clear();
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn run_reader_loop(
    stream: TcpStream,
    residual: Vec<u8>,
    writer: Arc<Mutex<TcpStream>>,
    open: Arc<AtomicBool>,
    wake: Option<Arc<WakePipe>>,
    handoff: HandoffSlot,
    on_event: EventCallback,
) {
    let mut reader_opt = Some(PrefixedReader::new(residual, stream));
    let mut frame_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut frag_buf: Vec<u8> = Vec::new();
    let mut frag_opcode: Option<u8> = None;

    let try_complete_handoff = |reader: &mut Option<PrefixedReader<TcpStream>>| -> bool {
        let (lock, cv) = &*handoff;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*st, HandoffState::Requested) {
            if let Some(r) = reader.take() {
                let (tcp, rem) = r.into_parts();
                *st = HandoffState::Taken(tcp, rem);
                cv.notify_all();
                return true;
            }
        }
        false
    };

    loop {
        if frag_opcode.is_none() && try_complete_handoff(&mut reader_opt) {
            return;
        }
        let r = reader_opt.as_mut().expect("reader present while running");
        if r.buffered_len() == 0 {
            if let Some(pipe) = &wake {
                match poll_fd_or_wake(r.inner.as_raw_fd(), pipe.read_fd(), None) {
                    Ok(PollOutcome::Woken) => {
                        pipe.drain();
                        if frag_opcode.is_none() && try_complete_handoff(&mut reader_opt) {
                            return;
                        }
                        if !open.load(Ordering::SeqCst) {
                            break;
                        }
                        continue;
                    }
                    Ok(PollOutcome::Readable) => {}
                    Ok(PollOutcome::Timeout) => continue,
                    Err(_) => break,
                }
            }
        }
        let r = reader_opt.as_mut().expect("reader present while running");
        let Ok((fin, opcode)) = read_frame_into(r, &mut frame_buf) else {
            break;
        };
        match opcode {
            0x8 => {
                if let Ok(mut guard) = writer.lock() {
                    let _ = write_client_frame(&mut *guard, 0x8, &[]);
                }
                break;
            }
            0x9 => {
                if let Ok(mut guard) = writer.lock() {
                    let _ = write_client_frame(&mut *guard, 0xA, &frame_buf);
                }
            }
            0xA => {}
            0x1 | 0x2 => {
                if fin {
                    if opcode == 0x1 {
                        if let Ok(text) = std::str::from_utf8(&frame_buf) {
                            on_event(TransportEvent::Text(text));
                        }
                    }
                } else {
                    frag_opcode = Some(opcode);
                    frag_buf.clear();
                    frag_buf.extend_from_slice(&frame_buf);
                }
            }
            0x0 if frag_opcode.is_some() => {
                if frag_buf.len().saturating_add(frame_buf.len()) > MAX_WS_MESSAGE_BYTES {
                    break;
                }
                frag_buf.extend_from_slice(&frame_buf);
                if fin {
                    let op = frag_opcode.take();
                    if op == Some(0x1) {
                        if let Ok(text) = std::str::from_utf8(&frag_buf) {
                            on_event(TransportEvent::Text(text));
                        }
                    }
                    frag_buf.clear();
                    if frag_buf.capacity() > REUSABLE_BUF_SHRINK_THRESHOLD {
                        frag_buf.shrink_to(64 * 1024);
                    }
                }
            }
            _ => {}
        }
        if frame_buf.capacity() > REUSABLE_BUF_SHRINK_THRESHOLD {
            frame_buf.clear();
            frame_buf.shrink_to(256 * 1024);
        }
    }

    {
        let (lock, cv) = &*handoff;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*slot, HandoffState::Taken(..)) {
            *slot = HandoffState::Closed;
        }
        cv.notify_all();
    }
    open.store(false, Ordering::SeqCst);
    on_event(TransportEvent::Closed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn read_http_response_headers(stream: &mut TcpStream) -> Result<(String, Vec<u8>), String> {
        read_http_response_headers_cancellable(stream, Duration::from_secs(5), None)
    }

    fn read_frame<R: Read>(reader: &mut PrefixedReader<R>) -> io::Result<(bool, u8, Vec<u8>)> {
        let mut buf = Vec::new();
        let (fin, op) = read_frame_into(reader, &mut buf)?;
        Ok((fin, op, buf))
    }

    fn owned_event(ev: TransportEvent<'_>) -> Option<String> {
        match ev {
            TransportEvent::Text(t) => Some(t.to_string()),
            TransportEvent::Closed => None,
        }
    }

    #[test]
    fn close_shuts_down_read_side_after_a_websocket_write_error() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let stream = TcpStream::from(OwnedFd::from(stream));
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let transport = WsTransport {
            writer: Arc::new(Mutex::new(stream)),
            open: Arc::new(AtomicBool::new(true)),
            wake: None,
            handoff: Arc::new((Mutex::new(HandoffState::Running), Condvar::new())),
        };
        transport
            .writer
            .lock()
            .unwrap()
            .shutdown(Shutdown::Write)
            .unwrap();
        assert!(transport.send_text("write fails").is_err());
        assert!(!transport.is_open());
        let mut read_side = transport.writer.lock().unwrap().try_clone().unwrap();
        read_side
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        transport.close();
        transport.close();

        let _ = peer.write_all(b"new bytes");
        let result = read_side.read(&mut [0]);
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|err| err.kind() == io::ErrorKind::NotConnected)
        );
    }

    fn write_server_frame(stream: &mut TcpStream, fin: bool, opcode: u8, payload: &[u8]) {
        let mut head = Vec::new();
        head.push(if fin { 0x80 } else { 0x00 } | (opcode & 0x0F));
        let len = payload.len();
        if len < 126 {
            head.push(len as u8);
        } else if len <= 65_535 {
            head.push(126);
            head.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            head.push(127);
            head.extend_from_slice(&(len as u64).to_be_bytes());
        }
        stream.write_all(&head).unwrap();
        stream.write_all(payload).unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn rfc6455_loopback_handshake_fragmented_frames_and_ping_pong() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (req, _) = read_http_response_headers(&mut sock).unwrap();
            let key = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = expected_ws_accept(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();

            let mut pr = PrefixedReader::new(Vec::new(), sock.try_clone().unwrap());
            let (_, op, payload) = read_frame(&mut pr).unwrap();
            assert_eq!(op, 0x1);
            assert_eq!(String::from_utf8(payload).unwrap(), r#"{"id":1}"#);

            write_server_frame(&mut sock, true, 0x9, b"hi");
            let (_, pong_op, pong_payload) = read_frame(&mut pr).unwrap();
            assert_eq!(pong_op, 0xA);
            assert_eq!(pong_payload, b"hi");

            write_server_frame(&mut sock, false, 0x1, b"{\"ok\":");
            write_server_frame(&mut sock, true, 0x0, b"true}");
            write_server_frame(&mut sock, true, 0x8, &[]);
        });

        let (tx, rx) = mpsc::channel();
        let ws = WsTransport::connect(
            &format!("ws://127.0.0.1:{port}/devtools/browser/test"),
            Duration::from_secs(5),
            Arc::new(move |ev| {
                let _ = tx.send(owned_event(ev));
            }),
        )
        .unwrap();

        ws.send_text(r#"{"id":1}"#).unwrap();
        let mut got_text = None;
        let mut got_closed = false;
        for _ in 0..4 {
            match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
                Some(t) => got_text = Some(t),
                None => {
                    got_closed = true;
                    break;
                }
            }
        }
        assert_eq!(got_text.as_deref(), Some(r#"{"ok":true}"#));
        assert!(got_closed);
        assert!(!ws.is_open());
        server.join().unwrap();
    }

    #[test]
    fn connect_with_cancel_aborts_blocked_handshake_immediately_and_closes_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (eof_tx, eof_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (_req, _) = read_http_response_headers(&mut sock).unwrap();
            accepted_tx.send(()).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut buf = [0u8; 64];
            let res = sock.read(&mut buf);
            let _ = eof_tx.send(matches!(res, Ok(0)));
        });

        let cancel = Arc::new(CancelSignal::new());
        let cancel_bg = Arc::clone(&cancel);
        let started = Instant::now();
        let handle = thread::spawn(move || {
            WsTransport::connect_with_cancel(
                &format!("ws://127.0.0.1:{port}/devtools/browser/blocked"),
                Duration::from_secs(65),
                Some(cancel_bg.as_ref()),
                Arc::new(|_| {}),
            )
        });

        accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.cancel();

        let err = handle
            .join()
            .unwrap()
            .err()
            .expect("cancel must return Err");
        assert!(err.contains("cancelled by disconnect"), "unexpected: {err}");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(eof_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        server.join().unwrap();
    }

    #[test]
    fn take_handoff_and_from_adopted_preserve_live_websocket_without_close_event() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (req, _) = read_http_response_headers(&mut sock).unwrap();
            let key = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = expected_ws_accept(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();

            let mut pr = PrefixedReader::new(Vec::new(), sock.try_clone().unwrap());
            let (_, _, p1) = read_frame(&mut pr).unwrap();
            assert_eq!(String::from_utf8(p1).unwrap(), r#"{"id":1}"#);
            write_server_frame(&mut sock, true, 0x1, br#"{"id":1,"result":{"v":1}}"#);

            let (_, _, p2) = read_frame(&mut pr).unwrap();
            assert_eq!(String::from_utf8(p2).unwrap(), r#"{"id":2}"#);
            write_server_frame(&mut sock, true, 0x1, br#"{"id":2,"result":{"v":2}}"#);
            write_server_frame(&mut sock, true, 0x8, &[]);
        });

        let (tx1, rx1) = mpsc::channel();
        let ws1 = WsTransport::connect(
            &format!("ws://127.0.0.1:{port}/devtools/browser/handoff"),
            Duration::from_secs(5),
            Arc::new(move |ev| {
                let _ = tx1.send(owned_event(ev));
            }),
        )
        .unwrap();
        ws1.send_text(r#"{"id":1}"#).unwrap();
        assert_eq!(
            rx1.recv_timeout(Duration::from_secs(2)).unwrap().as_deref(),
            Some(r#"{"id":1,"result":{"v":1}}"#)
        );

        let (handed_tcp, residual) = ws1.take_handoff().expect("handoff must succeed");
        drop(ws1);
        assert!(rx1.try_recv().is_err());

        let (tx2, rx2) = mpsc::channel();
        let ws2 = WsTransport::from_adopted(
            handed_tcp,
            residual,
            Arc::new(move |ev| {
                let _ = tx2.send(owned_event(ev));
            }),
        )
        .unwrap();
        ws2.send_text(r#"{"id":2}"#).unwrap();
        assert_eq!(
            rx2.recv_timeout(Duration::from_secs(2)).unwrap().as_deref(),
            Some(r#"{"id":2,"result":{"v":2}}"#)
        );
        server.join().unwrap();
    }

    #[test]
    fn from_adopted_delivers_non_empty_residual_frame_before_subsequent_socket_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut pr = PrefixedReader::new(Vec::new(), sock.try_clone().unwrap());
            let (_, _, p) = read_frame(&mut pr).unwrap();
            assert_eq!(String::from_utf8(p).unwrap(), r#"{"id":2}"#);
            write_server_frame(&mut sock, true, 0x1, br#"{"from":"socket"}"#);
            write_server_frame(&mut sock, true, 0x8, &[]);
        });

        let client = TcpStream::connect(addr).unwrap();
        let residual_payload = br#"{"from":"residual"}"#;
        let mut residual = vec![0x81u8, residual_payload.len() as u8];
        residual.extend_from_slice(residual_payload);

        let (tx, rx) = mpsc::channel();
        let ws = WsTransport::from_adopted(
            client,
            residual,
            Arc::new(move |ev| {
                let _ = tx.send(owned_event(ev));
            }),
        )
        .unwrap();

        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap().as_deref(),
            Some(r#"{"from":"residual"}"#)
        );
        ws.send_text(r#"{"id":2}"#).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap().as_deref(),
            Some(r#"{"from":"socket"}"#)
        );
        server.join().unwrap();
    }
}
