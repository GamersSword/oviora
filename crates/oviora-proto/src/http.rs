//! Minimal HTTP/1.1 header and response parser matching PS4/PS5 discovery and registration framing.

use crate::types::ProtoError;

/// A parsed `Key: Value` header entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHeader {
    pub key: String,
    pub value: String,
}

/// A parsed HTTP/1.1 status line and header list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub code: i32,
    /// Headers in wire order (first header appearing in the packet is index 0).
    pub headers: Vec<HttpHeader>,
}

impl HttpResponse {
    /// Returns the first header value matching `key` (exact case-sensitive match).
    pub fn first_header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.key == key)
            .map(|h| h.value.as_str())
    }

    /// Returns the last header value matching `key` (exact case-sensitive match).
    pub fn last_header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|h| h.key == key)
            .map(|h| h.value.as_str())
    }
}

/// Finds the byte offset immediately after the first `\r\n\r\n` header terminator.
///
/// Matches the 4-state transition machine used by `chiaki_recv_http_header`.
pub fn find_http_header_end(buf: &[u8]) -> Option<usize> {
    // 0 = "", 1 = "\r", 2 = "\r\n", 3 = "\r\n\r", 4 = "\r\n\r\n"
    const TRANSITIONS_R: [u8; 4] = [1, 1, 3, 1];
    const TRANSITIONS_N: [u8; 4] = [0, 2, 0, 4];

    let mut state: u8 = 0;
    for (idx, &b) in buf.iter().enumerate() {
        state = match b {
            b'\r' => TRANSITIONS_R[state as usize],
            b'\n' => TRANSITIONS_N[state as usize],
            _ => 0,
        };
        if state == 4 {
            return Some(idx + 1);
        }
    }
    None
}

/// Parses line-delimited `Key: Value` or `Key:Value` headers (CRLF or LF, stopping at NUL).
///
/// Returns headers in wire order while enforcing the exact validation rules of
/// `chiaki_http_header_parse`.
pub fn parse_http_headers(buf: &[u8]) -> Result<Vec<HttpHeader>, ProtoError> {
    let mut headers = Vec::new();
    let mut key_start: usize = 0;
    let mut key_end: usize = 0;
    let mut value_start: Option<usize> = None;

    let mut i = 0;
    let end = buf.len();
    while i < end {
        let c = buf[i];
        if c == 0 {
            break;
        }

        if let Some(v_start) = value_start {
            if c == b'\r' || c == b'\n' {
                if v_start == i {
                    return Err(ProtoError::InvalidData);
                }
                let key = String::from_utf8_lossy(&buf[key_start..key_end]).into_owned();
                let value = String::from_utf8_lossy(&buf[v_start..i]).into_owned();
                headers.push(HttpHeader { key, value });
                key_start = i + 1;
                value_start = None;
            }
        } else if c == b':' {
            if key_start == i {
                return Err(ProtoError::InvalidData);
            }
            key_end = i;
            i += 1;
            if i == end {
                return Err(ProtoError::InvalidData);
            }
            if buf[i] == b' ' {
                i += 1;
            }
            if i == end {
                return Err(ProtoError::InvalidData);
            }
            value_start = Some(i);
            // Note: matches the C loop where `buf++` advances past the first value byte on the next
            // iteration! If `buf[i]` itself is `\r` or `\n`, wait: in C, after setting `value_ptr = buf`,
            // the `for` loop executes `buf++` BEFORE testing the value byte!
            // That means a 1-byte value whose byte is `\r` or `\n` would NOT be caught at `i`,
            // whereas a normal byte is consumed on the next iteration. Wait: let's match C carefully!
            // In C:
            //   *buf = '\0'; buf++; if (buf==end) FAIL; if (*buf==' ') buf++; if (buf==end) FAIL;
            //   value_ptr = buf;
            //   // end of loop body -> buf++!
            // Wait: if the value is empty, e.g. "Key: \n", then *buf is '\n', value_ptr points to '\n',
            // then `buf++` advances past '\n'! Next char is treated as part of value until NEXT '\n' or end!
            // And if "Key: \r\n", value_ptr points to '\r', `buf++` advances to '\n', then `c == '\n'` sees
            // `value_ptr != buf` (value is "\r")!
            // Wait: if "Key: a\n", value_ptr points to 'a', `buf++` advances to '\n', then `c == '\n'`
            // records key="Key", value="a"!
            // So advancing `i += 1` at the end of the loop matches C 100% identically!
        } else if c == b'\r' || c == b'\n' {
            if key_start + 1 < i {
                return Err(ProtoError::InvalidData);
            }
            key_start = i + 1;
        }

        i += 1;
    }

    Ok(headers)
}

/// Parses an HTTP/1.1 response header block (`HTTP/1.1 <code> ...\n<headers>`).
///
/// Mirrors `chiaki_http_response_parse` exactly.
pub fn parse_http_response(buf: &[u8]) -> Result<HttpResponse, ProtoError> {
    const PREFIX: &[u8] = b"HTTP/1.1 ";

    if buf.len() < PREFIX.len() || &buf[..PREFIX.len()] != PREFIX {
        return Err(ProtoError::InvalidData);
    }

    let rest = &buf[PREFIX.len()..];
    let nl_pos = rest
        .iter()
        .position(|&b| b == b'\n')
        .ok_or(ProtoError::InvalidData)?;
    let line_len = nl_pos + 1;
    if rest.len() <= line_len {
        return Err(ProtoError::InvalidData);
    }

    let status_line_end = if nl_pos > 0 && rest[nl_pos - 1] == b'\r' {
        nl_pos - 1
    } else {
        nl_pos
    };
    let status_line = &rest[..status_line_end];

    let code = parse_status_code_strtol(status_line);
    if code == 0 {
        return Err(ProtoError::InvalidData);
    }

    let headers = parse_http_headers(&rest[line_len..])?;
    Ok(HttpResponse { code, headers })
}

/// Matches C `(int)strtol(buf, &endptr, 10)` on the status line slice (stops at NUL or non-digit).
fn parse_status_code_strtol(line: &[u8]) -> i32 {
    let slice = match line.iter().position(|&b| b == 0) {
        Some(pos) => &line[..pos],
        None => line,
    };
    let s = String::from_utf8_lossy(slice);
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, s) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };

    let mut acc: i64 = 0;
    for ch in s.chars() {
        let Some(d) = ch.to_digit(10) else {
            break;
        };
        acc = acc.saturating_mul(10).saturating_add(i64::from(d));
    }
    if neg {
        acc = acc.saturating_neg();
    }
    acc as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_end_detection() {
        assert_eq!(find_http_header_end(b"HTTP/1.1 200 OK\r\n\r\nbody"), Some(19));
        assert_eq!(find_http_header_end(b"HTTP/1.1 200 OK\r\n\r"), None);
        assert_eq!(find_http_header_end(b"\r\r\n\r\n"), Some(5));
        assert_eq!(find_http_header_end(b"\r\n\n\r\n\r\n"), Some(7));
    }

    #[test]
    fn parse_discovery_response_lf() {
        let raw = b"HTTP/1.1 200 Ok\nhost-id:AABBCCDDEEFF\nhost-name:PS5-LivingRoom\n";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.code, 200);
        assert_eq!(resp.first_header("host-id"), Some("AABBCCDDEEFF"));
        assert_eq!(resp.first_header("host-name"), Some("PS5-LivingRoom"));
    }

    #[test]
    fn parse_regist_response_crlf() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nRP-KeyType: 2\r\n\r\n";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.code, 200);
        assert_eq!(resp.first_header("Content-Length"), Some("128"));
        assert_eq!(resp.first_header("RP-KeyType"), Some("2"));
    }
}
