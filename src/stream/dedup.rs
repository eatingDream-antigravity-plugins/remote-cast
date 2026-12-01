use crate::stream::profiles::TabInfo;

/// Pure-Rust FIPS 180-4 SHA-1 used for RFC 6455 WebSocket handshake verification
/// and fast content deduplication hashing of screencast frames & tab lists.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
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

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn base64_encode(input: &[u8]) -> String {
    encode_b64_with(input, B64_STD, true)
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("Invalid base64 length".into());
    }
    let decode_byte = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let chunk_count = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunk_count;
        let a = decode_byte(chunk[0]).ok_or("Invalid base64 character")?;
        let b = decode_byte(chunk[1]).ok_or("Invalid base64 character")?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err("Invalid base64 padding".into());
            }
            out.push((a << 2) | (b >> 4));
        } else {
            let c = decode_byte(chunk[2]).ok_or("Invalid base64 character")?;
            if chunk[3] == b'=' {
                if !is_last {
                    return Err("Invalid base64 padding".into());
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            } else {
                let d = decode_byte(chunk[3]).ok_or("Invalid base64 character")?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

pub fn base64url_no_pad(input: &[u8]) -> String {
    encode_b64_with(input, B64_URL, false)
}

fn encode_b64_with(input: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(alphabet[((n >> 18) & 0x3F) as usize] as char);
        out.push(alphabet[((n >> 12) & 0x3F) as usize] as char);
        out.push(alphabet[((n >> 6) & 0x3F) as usize] as char);
        out.push(alphabet[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(alphabet[((n >> 18) & 0x3F) as usize] as char);
        out.push(alphabet[((n >> 12) & 0x3F) as usize] as char);
        if pad {
            out.push('=');
            out.push('=');
        }
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(alphabet[((n >> 18) & 0x3F) as usize] as char);
        out.push(alphabet[((n >> 12) & 0x3F) as usize] as char);
        out.push(alphabet[((n >> 6) & 0x3F) as usize] as char);
        if pad {
            out.push('=');
        }
    }
    out
}

pub fn hash_frame_data(data: &str) -> String {
    if data.is_empty() {
        return String::new();
    }
    let raw = if data.starts_with("data:") {
        match data.find(',') {
            Some(idx) => &data[idx + 1..],
            None => data,
        }
    } else {
        data
    };
    let digest = sha1(raw.as_bytes());
    let encoded = base64url_no_pad(&digest);
    encoded.chars().take(16).collect()
}

pub fn hash_tabs(tabs: &[TabInfo]) -> String {
    if tabs.is_empty() {
        return "empty".to_string();
    }
    let mut buf = String::with_capacity(tabs.len() * 64);
    for (idx, t) in tabs.iter().enumerate() {
        if idx > 0 {
            buf.push('\n');
        }
        buf.push_str(&t.target_id);
        buf.push('\t');
        buf.push_str(&t.title);
        buf.push('\t');
        buf.push_str(&t.url);
    }
    let digest = sha1(buf.as_bytes());
    base64url_no_pad(&digest).chars().take(12).collect()
}

pub fn is_target_gone_error(msg: &str, cdp_code: Option<i64>) -> bool {
    if cdp_code == Some(-32001) {
        return true;
    }
    let low = msg.to_ascii_lowercase();
    if low.contains("no target with given id")
        || low.contains("target closed")
        || low.contains("session with given id not found")
        || low.contains("inspected target navigated or closed")
        || low.contains("cannot find context with specified id")
        || low.contains("detached while handling command")
    {
        return true;
    }
    if low.contains("target")
        && (low.contains("not found") || low.contains("destroyed") || low.contains("closed"))
    {
        return true;
    }
    false
}

#[cfg(test)]
pub fn is_disconnected_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("chrome cdp connection closed")
        || low.contains("relay connection closed")
        || low.contains("websocket closed")
        || low.contains("econnrefused")
        || low.contains("connection refused")
        || low.contains("devtoolsactiveport")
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
    if low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("chrome://")
        || low.starts_with("about:")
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
    if s.starts_with('/') || s.starts_with('\\') {
        return true;
    }
    if let Some(after_tilde) = s.strip_prefix('~') {
        if after_tilde.is_empty() || after_tilde.starts_with('/') || after_tilde.starts_with('\\') {
            return true;
        }
        if let Some(sep_idx) = after_tilde.find(['/', '\\']) {
            let user = &after_tilde[..sep_idx];
            if !user.is_empty() && !user.chars().any(char::is_whitespace) {
                return true;
            }
        }
    }
    if s == "."
        || s == ".."
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with(".\\")
        || s.starts_with("..\\")
    {
        return true;
    }
    let bytes = s.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/' || bytes[2] == b'\\')
}

fn has_non_web_scheme(s: &str) -> bool {
    let Some((scheme, _rest)) = s.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn split_authority_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, after) = rest.split_once(']')?;
        if ipv6.is_empty() {
            return None;
        }
        if after.is_empty() {
            return Some((ipv6, None));
        }
        let port = after.strip_prefix(':')?;
        if port.parse::<u16>().ok().filter(|&p| p > 0).is_some() {
            return Some((ipv6, Some(port)));
        }
        return None;
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => {
            if p.parse::<u16>().ok().filter(|&port| port > 0).is_some() {
                Some((h, Some(p)))
            } else {
                None
            }
        }
        _ => Some((authority, None)),
    }
}

fn is_bare_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.parse::<u8>().is_ok())
}

fn is_local_or_ip_authority(s: &str) -> bool {
    let authority = s.split(['/', '?', '#']).next().unwrap_or("");
    let Some((host, _port)) = split_authority_host_port(authority) else {
        return false;
    };
    if authority.starts_with('[') {
        return host.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let low = host.to_ascii_lowercase();
    if low == "localhost" || low.ends_with(".localhost") {
        return true;
    }
    is_bare_ipv4(host)
}

fn looks_like_host(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = s.split(['/', '?', '#']).next().unwrap_or("");
    let Some((host, _port)) = split_authority_host_port(authority) else {
        return false;
    };
    let Some((prefix, tld)) = host.rsplit_once('.') else {
        return false;
    };
    !prefix.is_empty()
        && tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                out.push('%');
                let hi = b >> 4;
                let lo = b & 0x0F;
                out.push(hex_char(hi));
                out.push(hex_char(lo));
            }
        }
    }
    out
}

fn hex_char(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        _ => (b'A' + (n - 10)) as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_and_frame_tab_hashing_deduplicates_reliably() {
        // RFC 6455 Section 1.3 handshake accept vector & NIST empty string
        let combined = b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
        assert_eq!(
            base64_encode(&sha1(combined)),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        let empty = sha1(b"");
        let hex: String = empty.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "da39a3ee5e6b4b0d3255bfef95601890afd80709");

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

        assert_eq!(
            normalize_url("example.com/docs").unwrap(),
            "https://example.com/docs"
        );
        assert_eq!(
            normalize_url("example.com:8443/app").unwrap(),
            "https://example.com:8443/app"
        );
        assert_eq!(normalize_url("localhost").unwrap(), "http://localhost");
        assert_eq!(
            normalize_url("localhost:3000").unwrap(),
            "http://localhost:3000"
        );
        assert_eq!(
            normalize_url("localhost:3000/api?x=1").unwrap(),
            "http://localhost:3000/api?x=1"
        );
        assert_eq!(
            normalize_url("dev.localhost:5173").unwrap(),
            "http://dev.localhost:5173"
        );
        assert_eq!(normalize_url("127.0.0.1").unwrap(), "http://127.0.0.1");
        assert_eq!(
            normalize_url("127.0.0.1:8080/health").unwrap(),
            "http://127.0.0.1:8080/health"
        );
        assert_eq!(normalize_url("[::1]").unwrap(), "http://[::1]");
        assert_eq!(
            normalize_url("[::1]:5173/ui").unwrap(),
            "http://[::1]:5173/ui"
        );
        assert_eq!(normalize_url("192.0.2.10").unwrap(), "http://192.0.2.10");
        assert_eq!(
            normalize_url("203.0.113.5:8080/status").unwrap(),
            "http://203.0.113.5:8080/status"
        );
        assert_eq!(
            normalize_url("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_url("chrome://inspect/#remote-debugging").unwrap(),
            "chrome://inspect/#remote-debugging"
        );
        assert_eq!(
            normalize_url("rust cdp").unwrap(),
            "https://www.google.com/search?q=rust%20cdp"
        );
        assert_eq!(
            normalize_url("~alice notes").unwrap(),
            "https://www.google.com/search?q=~alice%20notes"
        );
        assert_eq!(
            normalize_url("~ 1/2 cup flour").unwrap(),
            "https://www.google.com/search?q=~%201%2F2%20cup%20flour"
        );
        assert_eq!(normalize_url("about:blank").unwrap(), "about:blank");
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
