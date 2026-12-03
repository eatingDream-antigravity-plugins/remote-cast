use crate::stream::profiles::TabInfo;

/// Streaming FIPS 180-4 SHA-1 hasher with zero heap allocation (64-byte stack block buffer).
pub struct Sha1 {
    state: [u32; 5],
    block: [u8; 64],
    block_len: usize,
    total_len: u64,
}

impl Sha1 {
    pub const fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let blk = self.block;
                compress_block(&mut self.state, &blk);
                self.block_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for chunk in chunks {
            compress_block(&mut self.state, chunk);
        }
        if !rem.is_empty() {
            self.block[..rem.len()].copy_from_slice(rem);
            self.block_len = rem.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let blk = self.block;
            compress_block(&mut self.state, &blk);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.block;
        compress_block(&mut self.state, &blk);

        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn compress_block(state: &mut [u32; 5], chunk: &[u8; 64]) {
    let mut w = [0u32; 80];
    for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*word);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (i, &wi) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
            _ => (b ^ c ^ d, 0xCA62_C1D6u32),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

/// Pure-Rust zero-allocation FIPS 180-4 SHA-1 for RFC 6455 WebSocket handshake
/// verification and content deduplication hashing of screencast frames & tab lists.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finalize()
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn base64_encode(input: &[u8]) -> String {
    encode_b64_with(input, B64_STD, true)
}

pub fn base64url_no_pad(input: &[u8]) -> String {
    encode_b64_with(input, B64_URL, false)
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("Invalid base64 length".into());
    }
    let val = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let last_idx = chunks.len() - 1;
    for (idx, chunk) in chunks.iter().enumerate() {
        let a = val(chunk[0]).ok_or("Invalid base64 character")?;
        let b = val(chunk[1]).ok_or("Invalid base64 character")?;
        if chunk[2] == b'=' {
            if idx != last_idx || chunk[3] != b'=' {
                return Err("Invalid base64 padding".into());
            }
            out.push((a << 2) | (b >> 4));
        } else {
            let c = val(chunk[2]).ok_or("Invalid base64 character")?;
            if chunk[3] == b'=' {
                if idx != last_idx {
                    return Err("Invalid base64 padding".into());
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            } else {
                let d = val(chunk[3]).ok_or("Invalid base64 character")?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

fn encode_b64_with(input: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for &[b0, b1, b2] in chunks {
        let n = ((b0 as usize) << 16) | ((b1 as usize) << 8) | (b2 as usize);
        out.push(alphabet[(n >> 18) & 0x3F]);
        out.push(alphabet[(n >> 12) & 0x3F]);
        out.push(alphabet[(n >> 6) & 0x3F]);
        out.push(alphabet[n & 0x3F]);
    }
    match rem {
        [b0] => {
            let n = (*b0 as usize) << 16;
            out.push(alphabet[(n >> 18) & 0x3F]);
            out.push(alphabet[(n >> 12) & 0x3F]);
            if pad {
                out.extend_from_slice(b"==");
            }
        }
        [b0, b1] => {
            let n = ((*b0 as usize) << 16) | ((*b1 as usize) << 8);
            out.push(alphabet[(n >> 18) & 0x3F]);
            out.push(alphabet[(n >> 12) & 0x3F]);
            out.push(alphabet[(n >> 6) & 0x3F]);
            if pad {
                out.push(b'=');
            }
        }
        _ => {}
    }
    // SAFETY: B64_STD / B64_URL and '=' are strictly ASCII.
    unsafe { String::from_utf8_unchecked(out) }
}

/// 256-byte compile-time lookup table for ASCII base64 bytes (`[A-Za-z0-9+/=]`).
pub const SAFE_B64_LUT: [bool; 256] = {
    let mut lut = [false; 256];
    let mut i = 0usize;
    while i < 256 {
        let b = i as u8;
        lut[i] = b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
        i += 1;
    }
    lut
};

/// Returns `true` when `bytes` is non-empty and consists solely of ASCII base64 characters.
#[inline]
pub fn is_safe_base64_bytes(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| SAFE_B64_LUT[b as usize])
}

/// Returns `true` when `url` is a safe ASCII image data URL (`data:image/{jpeg|webp|png};base64,...`)
/// requiring zero JSON string escaping.
pub fn is_safe_base64_data_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("data:image/jpeg;base64,")
        .or_else(|| url.strip_prefix("data:image/webp;base64,"))
        .or_else(|| url.strip_prefix("data:image/png;base64,"))
    else {
        return false;
    };
    is_safe_base64_bytes(rest.as_bytes())
}

pub fn hash_frame_data(data: &str) -> String {
    if data.is_empty() {
        return String::new();
    }
    let raw = if data.starts_with("data:") {
        data.find(',').map_or(data, |idx| &data[idx + 1..])
    } else {
        data
    };
    let digest = sha1(raw.as_bytes());
    // 12 digest bytes encode cleanly to exact 16 base64url characters with zero extra allocation.
    encode_b64_with(&digest[..12], B64_URL, false)
}

pub fn hash_tabs(tabs: &[TabInfo]) -> String {
    if tabs.is_empty() {
        return "empty".to_string();
    }
    let mut h = Sha1::new();
    for (idx, t) in tabs.iter().enumerate() {
        if idx > 0 {
            h.update(b"\n");
        }
        h.update(t.target_id.as_bytes());
        h.update(b"\t");
        h.update(t.title.as_bytes());
        h.update(b"\t");
        h.update(t.url.as_bytes());
    }
    let digest = h.finalize();
    // 9 digest bytes encode cleanly to exact 12 base64url characters.
    encode_b64_with(&digest[..9], B64_URL, false)
}

pub fn is_target_gone_error(msg: &str, cdp_code: Option<i64>) -> bool {
    if cdp_code == Some(-32001) {
        return true;
    }
    let low = msg.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "no target with given id",
        "target closed",
        "session with given id not found",
        "inspected target navigated or closed",
        "cannot find context with specified id",
        "detached while handling command",
    ];
    PATTERNS.iter().any(|p| low.contains(p))
        || (low.contains("target")
            && (low.contains("not found") || low.contains("destroyed") || low.contains("closed")))
}

#[cfg(test)]
pub fn is_disconnected_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    [
        "chrome cdp connection closed",
        "relay connection closed",
        "websocket closed",
        "econnrefused",
        "connection refused",
        "devtoolsactiveport",
    ]
    .iter()
    .any(|p| low.contains(p))
}

pub fn normalize_url(raw: &str) -> Result<String, &'static str> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok("about:blank".to_string());
    }
    if s.chars().any(char::is_control) {
        return Err("Navigation URL must not contain control characters");
    }
    let low = s.to_ascii_lowercase();
    if ["http://", "https://", "chrome://", "about:"]
        .iter()
        .any(|p| low.starts_with(p))
    {
        return Ok(s.to_string());
    }
    if is_local_filesystem_path(s) {
        return Err("Local filesystem paths are not allowed in navigation");
    }
    if !s.chars().any(char::is_whitespace) {
        if is_local_or_ip_authority(s) {
            return Ok(format!("http://{s}"));
        }
        if looks_like_host(s) {
            return Ok(format!("https://{s}"));
        }
    }
    if has_non_web_scheme(s) {
        return Err("Unsupported or unsafe URL scheme");
    }
    Ok(format!(
        "https://www.google.com/search?q={}",
        url_encode_query(s)
    ))
}

fn is_local_filesystem_path(s: &str) -> bool {
    if s.starts_with(['/', '\\']) {
        return true;
    }
    if let Some(after) = s.strip_prefix('~') {
        if after.is_empty() || after.starts_with(['/', '\\']) {
            return true;
        }
        if let Some(idx) = after.find(['/', '\\']) {
            let user = &after[..idx];
            if !user.is_empty() && !user.chars().any(char::is_whitespace) {
                return true;
            }
        }
    }
    if matches!(s, "." | "..")
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|p| s.starts_with(p))
    {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || matches!(b[2], b'/' | b'\\'))
}

fn has_non_web_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn split_authority_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if authority.is_empty() {
        return None;
    }
    fn valid_port(p: &str) -> Option<&str> {
        p.parse::<u16>().ok().filter(|&n| n > 0).map(|_| p)
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, after) = rest.split_once(']')?;
        if ipv6.is_empty() {
            return None;
        }
        return if after.is_empty() {
            Some((ipv6, None))
        } else {
            Some((ipv6, Some(valid_port(after.strip_prefix(':')?)?)))
        };
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Some((h, Some(valid_port(p)?))),
        _ => Some((authority, None)),
    }
}

fn is_local_or_ip_authority(s: &str) -> bool {
    let authority = s.split(['/', '?', '#']).next().unwrap_or("");
    let Some((host, _)) = split_authority_host_port(authority) else {
        return false;
    };
    if authority.starts_with('[') {
        return host.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let low = host.to_ascii_lowercase();
    low == "localhost" || low.ends_with(".localhost") || host.parse::<std::net::Ipv4Addr>().is_ok()
}

fn looks_like_host(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = s.split(['/', '?', '#']).next().unwrap_or("");
    let Some((host, _)) = split_authority_host_port(authority) else {
        return false;
    };
    let Some((prefix, tld)) = host.rsplit_once('.') else {
        return false;
    };
    !prefix.is_empty()
        && tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

fn url_encode_query(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_streaming_and_frame_tab_hashing_match_rfc6455_and_deduplicate() {
        let combined = b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
        assert_eq!(
            base64_encode(&sha1(combined)),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        // Streaming chunked update must equal one-shot sha1 across block boundaries
        let mut h = Sha1::new();
        for chunk in combined.chunks(7) {
            h.update(chunk);
        }
        assert_eq!(h.finalize(), sha1(combined));

        let empty = sha1(b"");
        let hex: String = empty.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "da39a3ee5e6b4b0d3255bfef95601890afd80709");

        // Boundary lengths around 55, 56, 63, 64, 65, 128 bytes
        for len in [0usize, 1, 55, 56, 57, 63, 64, 65, 127, 128, 129, 513] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let one_shot = sha1(&data);
            let mut st = Sha1::new();
            for c in data.chunks(13) {
                st.update(c);
            }
            assert_eq!(st.finalize(), one_shot, "mismatch at len={len}");
        }

        let h1 = hash_frame_data("data:image/jpeg;base64,AAAA1234");
        let h2 = hash_frame_data("AAAA1234");
        let h3 = hash_frame_data("BBBB5678");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16);
        assert_ne!(h1, h3);

        let tabs = vec![TabInfo {
            target_id: "t1".into(),
            title: "Docs".into(),
            url: "https://example.com".into(),
        }];
        assert_eq!(hash_tabs(&tabs), hash_tabs(&tabs));
        assert_eq!(hash_tabs(&tabs).len(), 12);
        assert_eq!(hash_tabs(&[]), "empty");
    }

    #[test]
    fn error_classification_and_url_normalization() {
        assert!(is_target_gone_error(
            "No target with given id found",
            Some(-32000)
        ));
        assert!(is_target_gone_error(
            "Session with given id not found",
            Some(-32001)
        ));
        assert!(!is_target_gone_error("Chrome CDP connection closed", None));
        assert!(is_disconnected_error("Chrome CDP connection closed"));

        for (raw, expected) in [
            ("example.com/docs", "https://example.com/docs"),
            ("example.com:8443/app", "https://example.com:8443/app"),
            ("localhost", "http://localhost"),
            ("localhost:3000", "http://localhost:3000"),
            ("localhost:3000/api?x=1", "http://localhost:3000/api?x=1"),
            ("dev.localhost:5173", "http://dev.localhost:5173"),
            ("127.0.0.1", "http://127.0.0.1"),
            ("127.0.0.1:8080/health", "http://127.0.0.1:8080/health"),
            ("[::1]", "http://[::1]"),
            ("[::1]:5173/ui", "http://[::1]:5173/ui"),
            ("192.0.2.10", "http://192.0.2.10"),
            ("203.0.113.5:8080/status", "http://203.0.113.5:8080/status"),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
            (
                "chrome://inspect/#remote-debugging",
                "chrome://inspect/#remote-debugging",
            ),
            ("rust cdp", "https://www.google.com/search?q=rust%20cdp"),
            (
                "~alice notes",
                "https://www.google.com/search?q=~alice%20notes",
            ),
            (
                "~ 1/2 cup flour",
                "https://www.google.com/search?q=~%201%2F2%20cup%20flour",
            ),
            ("about:blank", "about:blank"),
        ] {
            assert_eq!(normalize_url(raw).unwrap(), expected, "raw={raw}");
        }
        for blocked in [
            "file:///etc/passwd",
            "  FILE:///etc/passwd",
            "data:text/html,hi",
            "  DaTa:text/plain;base64,SGVsbG8=",
            "chrome-extension://abc/page.html",
            "view-source:https://example.com",
            "  View-Source:http://localhost:3000",
            "javascript:alert(1)",
            "  JavaScript: void(0)",
            "/etc/passwd",
            "~/Documents/secret.txt",
            "~/My Documents/secret.txt",
            "~alice/Private Notes/secret.txt",
            "~alice\\Private Notes\\secret.txt",
            "./local-file.html",
            "../parent/secret.json",
            "C:\\Windows\\System32\\drivers\\etc\\hosts",
            "D:/private/notes.txt",
        ] {
            assert!(
                normalize_url(blocked).is_err(),
                "expected {blocked:?} to be rejected without Google Search egress"
            );
        }
    }

    #[test]
    fn base64_decode_round_trips_and_rejects_invalid_inputs() {
        for sample in [
            b"".as_slice(),
            b"a",
            b"ab",
            b"abc",
            b"hello world!",
            &[0, 255, 128, 1],
        ] {
            let enc = base64_encode(sample);
            assert_eq!(base64_decode(&enc).unwrap(), sample);
        }
        assert!(base64_decode("abc").is_err());
        assert!(base64_decode("ab=c").is_err());
        assert!(base64_decode("ab!d").is_err());
    }
}
