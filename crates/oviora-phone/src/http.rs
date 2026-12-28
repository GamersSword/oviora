//! HTTP/1.1 by hand, only what the page and the phone app need: GET, one request per connection.

/// The request's path and query (`None`: not a GET)
pub(crate) fn target(request: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = request.windows(2).position(|w| w == b"\r\n")?;
    let parts: Vec<&[u8]> = request[..end].split(|&b| b == b' ').collect();
    if parts.len() < 3 || parts[0] != b"GET" {
        return None;
    }
    let t = parts[1];
    Some(match t.iter().position(|&b| b == b'?') {
        Some(q) => (&t[..q], &t[q + 1..]),
        None => (t, b""),
    })
}

/// The first `name=` of a query, percent-decoded ("" when there is none)
pub(crate) fn query_value(query: &[u8], name: &str) -> Vec<u8> {
    query
        .split(|&b| b == b'&')
        .map(|item| match item.iter().position(|&b| b == b'=') {
            Some(e) => (decode(&item[..e]), &item[e + 1..]),
            None => (decode(item), &b""[..]),
        })
        .find(|(n, _)| n == name.as_bytes())
        .map(|(_, v)| decode(v))
        .unwrap_or_default()
}

fn decode(s: &[u8]) -> Vec<u8> {
    let hex = |b: Option<&u8>| b.and_then(|&b| (b as char).to_digit(16)).map(|d| d as u8);
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%'
            && let (Some(h), Some(l)) = (hex(s.get(i + 1)), hex(s.get(i + 2)))
        {
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

pub(crate) fn response(status: &str, kind: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// `retry`: a dropped stream comes back after 1 s (a browser does it by itself)
pub(crate) const STREAM_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
    Cache-Control: no-store\r\nX-Accel-Buffering: no\r\nConnection: keep-alive\r\n\r\nretry: 1000\n\n";

pub(crate) fn json(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

pub(crate) fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        assert_eq!(target(b"GET /olay?k=a HTTP/1.1\r\nHost: x\r\n\r\n"), Some((&b"/olay"[..], &b"k=a"[..])));
        assert_eq!(target(b"GET / HTTP/1.1\r\n\r\n"), Some((&b"/"[..], &b""[..])));
        assert_eq!(target(b"GET /\r\n\r\n"), None);
        assert_eq!(target(b"POST / HTTP/1.1\r\n\r\n"), None);
        assert_eq!(query_value(b"a=1&k=x%2Dy%5f&k=2", "k"), b"x-y_");
        assert_eq!(query_value(b"%6B=v=w", "k"), b"v=w");
        assert_eq!(query_value(b"k=%4", "k"), b"%4");
        assert_eq!(query_value(b"k", "k"), b"");
        assert_eq!(html_escape("<a & \"b\">"), "&lt;a &amp; &quot;b&quot;&gt;");
    }
}
