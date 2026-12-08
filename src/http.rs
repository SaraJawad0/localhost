//! HTTP/1.1 request parsing and response serialisation.
//!
//! Parsing is incremental and allocation-light: `parse_head` is called until the
//! full header block has arrived, then `parse_body` is called until the body
//! (Content-Length or chunked) is complete. Both are pure functions over a byte
//! slice, which makes them easy to unit test.

use crate::util::{find_subslice, http_date};

pub const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 100;

#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    pub method: String,
    /// Raw request target as sent by the client.
    pub target: String,
    /// Path component (still percent-encoded).
    pub path: String,
    pub query: String,
    /// `HTTP/1.0` or `HTTP/1.1`
    pub version: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct Request {
    pub head: Head,
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Parse<T> {
    /// More bytes are needed.
    Incomplete,
    /// Parsed value and number of bytes consumed from the input.
    Done(T, usize),
    /// Protocol error; the status code to answer with.
    Err(u16),
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Host header without the port (handles `[::1]:80`).
    pub fn host(&self) -> Option<&str> {
        let h = self.header("host")?.trim();
        if let Some(rest) = h.strip_prefix('[') {
            return rest.split(']').next();
        }
        Some(h.split(':').next().unwrap_or(h))
    }

    pub fn keep_alive(&self) -> bool {
        let c = self
            .header("connection")
            .map(|v| v.to_ascii_lowercase())
            .unwrap_or_default();
        if self.version == "HTTP/1.0" {
            c.contains("keep-alive")
        } else {
            !c.contains("close")
        }
    }

    pub fn is_chunked(&self) -> bool {
        self.header("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false)
    }

    pub fn expects_continue(&self) -> bool {
        self.header("expect")
            .map(|v| v.eq_ignore_ascii_case("100-continue"))
            .unwrap_or(false)
    }

    pub fn content_length(&self) -> Result<Option<usize>, u16> {
        let mut found: Option<usize> = None;
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("content-length") {
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(400);
                }
                let n: usize = v.parse().map_err(|_| 413u16)?;
                if let Some(prev) = found {
                    if prev != n {
                        return Err(400);
                    }
                }
                found = Some(n);
            }
        }
        Ok(found)
    }
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                        | b'_' | b'`' | b'|' | b'~'
                )
        })
}

fn is_http_version(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == 8 && v.starts_with("HTTP/") && b[5].is_ascii_digit() && b[6] == b'.' && b[7].is_ascii_digit()
}

fn split_target(t: &str) -> Option<(String, String)> {
    if t.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let t = t.split('#').next().unwrap_or("");
    let t = if t.starts_with('/') || t == "*" {
        t
    } else if let Some(r) = t.strip_prefix("http://").or_else(|| t.strip_prefix("https://")) {
        match r.find('/') {
            Some(i) => &r[i..],
            None => "/",
        }
    } else {
        return None;
    };
    let (p, q) = t.split_once('?').unwrap_or((t, ""));
    Some((p.to_string(), q.to_string()))
}

fn parse_head_text(text: &str) -> Result<Head, u16> {
    let mut lines = text.split("\r\n");
    let req_line = lines.next().ok_or(400u16)?;
    let parts: Vec<&str> = req_line.split(' ').collect();
    if parts.len() != 3 {
        return Err(400);
    }
    let (method, target, version) = (parts[0], parts[1], parts[2]);
    if method.is_empty() || method.len() > 16 || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(400);
    }
    match version {
        "HTTP/1.1" | "HTTP/1.0" => {}
        v if is_http_version(v) => return Err(505),
        _ => return Err(400),
    }
    let (path, query) = split_target(target).ok_or(400u16)?;

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(400); // obsolete line folding
        }
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        if !is_token(name) {
            return Err(400);
        }
        headers.push((name.to_string(), value.trim().to_string()));
        if headers.len() > MAX_HEADERS {
            return Err(400);
        }
    }
    let head = Head {
        method: method.to_string(),
        target: target.to_string(),
        path,
        query,
        version: version.to_string(),
        headers,
    };
    if head.version == "HTTP/1.1" && head.header("host").is_none() {
        return Err(400);
    }
    Ok(head)
}

/// Tries to parse a request line + headers from the start of `buf`.
pub fn parse_head(buf: &[u8]) -> Parse<Head> {
    // Tolerate stray CRLFs before the request line (RFC 7230 §3.5).
    let mut start = 0;
    while buf[start..].starts_with(b"\r\n") {
        start += 2;
    }
    let rest = &buf[start..];
    let end = match find_subslice(rest, b"\r\n\r\n", 0) {
        Some(e) => e,
        None => {
            return if rest.len() > MAX_HEAD {
                Parse::Err(400)
            } else {
                Parse::Incomplete
            }
        }
    };
    if end > MAX_HEAD {
        return Parse::Err(400);
    }
    let text = match std::str::from_utf8(&rest[..end]) {
        Ok(t) => t,
        Err(_) => return Parse::Err(400),
    };
    match parse_head_text(text) {
        Ok(h) => Parse::Done(h, start + end + 4),
        Err(c) => Parse::Err(c),
    }
}

/// Tries to extract the request body from `buf` (the bytes right after the head).
/// `max` is the configured client body limit; exceeding it yields 413 as early as possible.
pub fn parse_body(head: &Head, buf: &[u8], max: usize) -> Parse<Vec<u8>> {
    if head.header("transfer-encoding").is_some() {
        if !head.is_chunked() {
            return Parse::Err(501);
        }
        if head.header("content-length").is_some() {
            return Parse::Err(400); // request-smuggling guard
        }
        return decode_chunked(buf, max);
    }
    match head.content_length() {
        Err(c) => Parse::Err(c),
        Ok(None) => Parse::Done(Vec::new(), 0),
        Ok(Some(n)) => {
            if n > max {
                Parse::Err(413)
            } else if buf.len() >= n {
                Parse::Done(buf[..n].to_vec(), n)
            } else {
                Parse::Incomplete
            }
        }
    }
}

/// Decodes a `Transfer-Encoding: chunked` body.
pub fn decode_chunked(buf: &[u8], max: usize) -> Parse<Vec<u8>> {
    let mut pos = 0;
    let mut out = Vec::new();
    loop {
        let eol = match find_subslice(buf, b"\r\n", pos) {
            Some(e) => e,
            None => {
                return if buf.len() - pos > 64 {
                    Parse::Err(400)
                } else {
                    Parse::Incomplete
                }
            }
        };
        let line = match std::str::from_utf8(&buf[pos..eol]) {
            Ok(l) => l,
            Err(_) => return Parse::Err(400),
        };
        let size_str = line.split(';').next().unwrap_or("").trim();
        if size_str.is_empty() || size_str.len() > 8 || !size_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Parse::Err(400);
        }
        let size = match usize::from_str_radix(size_str, 16) {
            Ok(s) => s,
            Err(_) => return Parse::Err(400),
        };
        pos = eol + 2;
        if size == 0 {
            // optional trailers, terminated by an empty line
            loop {
                match find_subslice(buf, b"\r\n", pos) {
                    None => {
                        return if buf.len() - pos > 8192 {
                            Parse::Err(400)
                        } else {
                            Parse::Incomplete
                        }
                    }
                    Some(e) if e == pos => return Parse::Done(out, e + 2),
                    Some(e) => pos = e + 2,
                }
            }
        }
        if out.len() + size > max {
            return Parse::Err(413);
        }
        if buf.len() < pos + size + 2 {
            return Parse::Incomplete;
        }
        out.extend_from_slice(&buf[pos..pos + size]);
        if &buf[pos + size..pos + size + 2] != b"\r\n" {
            return Parse::Err(400);
        }
        pos += size + 2;
    }
}

// ---------------------------------------------------------------- responses

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "Unknown",
    }
}

pub fn error_page_html(status: u16) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{0} {1}</title></head>\n\
         <body style=\"font-family:sans-serif;text-align:center;margin-top:10%\">\n\
         <h1>{0} {1}</h1><hr><p>localhost</p></body></html>\n",
        status,
        reason(status)
    )
}

impl Response {
    pub fn new(status: u16) -> Self {
        Response { status, headers: Vec::new(), body: Vec::new() }
    }

    pub fn with_body(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Response {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: body.into(),
        }
    }

    pub fn html(status: u16, body: impl Into<String>) -> Self {
        Self::with_body(status, "text/html; charset=utf-8", body.into().into_bytes())
    }

    pub fn builtin_error(status: u16) -> Self {
        Self::html(status, error_page_html(status))
    }

    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }

    /// Serialises the response. For HEAD requests the body is omitted but
    /// Content-Length still describes the entity that GET would return.
    pub fn serialize(&self, head_only: bool, keep_alive: bool) -> Vec<u8> {
        let bodyless = self.status == 204 || self.status == 304 || (100..200).contains(&self.status);
        let mut out = Vec::with_capacity(256 + if head_only { 0 } else { self.body.len() });
        out.extend_from_slice(format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status)).as_bytes());
        for (k, v) in &self.headers {
            let lk = k.to_ascii_lowercase();
            if matches!(lk.as_str(), "content-length" | "connection" | "date" | "server" | "transfer-encoding") {
                continue; // managed by the server itself
            }
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("Date: {}\r\n", http_date(std::time::SystemTime::now())).as_bytes());
        out.extend_from_slice(b"Server: localhost-rs\r\n");
        out.extend_from_slice(if keep_alive { b"Connection: keep-alive\r\n" } else { b"Connection: close\r\n" });
        if !bodyless {
            out.extend_from_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        if !head_only && !bodyless {
            out.extend_from_slice(&self.body);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(raw: &str) -> Head {
        match parse_head(raw.as_bytes()) {
            Parse::Done(h, _) => h,
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn parses_get() {
        let raw = "GET /index.html?a=1&b=2 HTTP/1.1\r\nHost: example.com:8080\r\nAccept: */*\r\n\r\n";
        match parse_head(raw.as_bytes()) {
            Parse::Done(h, used) => {
                assert_eq!(used, raw.len());
                assert_eq!(h.method, "GET");
                assert_eq!(h.path, "/index.html");
                assert_eq!(h.query, "a=1&b=2");
                assert_eq!(h.host(), Some("example.com"));
                assert_eq!(h.header("ACCEPT"), Some("*/*"));
                assert!(h.keep_alive());
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn parses_post_content_length() {
        let h = head("POST /up HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\n");
        assert_eq!(h.method, "POST");
        assert_eq!(parse_body(&h, b"hel", 100), Parse::Incomplete);
        assert_eq!(parse_body(&h, b"helloEXTRA", 100), Parse::Done(b"hello".to_vec(), 5));
    }

    #[test]
    fn parses_delete() {
        let h = head("DELETE /f.txt HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(h.method, "DELETE");
        assert_eq!(parse_body(&h, b"", 10), Parse::Done(vec![], 0));
    }

    #[test]
    fn parses_chunked() {
        let h = head("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n");
        let body = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_body(&h, body, 100), Parse::Done(b"hello world".to_vec(), body.len()));
        // incomplete at every possible prefix
        for i in 0..body.len() {
            assert_eq!(parse_body(&h, &body[..i], 100), Parse::Incomplete, "prefix {}", i);
        }
        // chunk extensions and trailers are tolerated
        let body2 = b"3;ext=1\r\nabc\r\n0\r\nX-Trailer: 1\r\n\r\n";
        assert_eq!(parse_body(&h, body2, 100), Parse::Done(b"abc".to_vec(), body2.len()));
    }

    #[test]
    fn rejects_bad_chunks() {
        let h = head("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert_eq!(parse_body(&h, b"zz\r\n", 100), Parse::Err(400));
        assert_eq!(parse_body(&h, b"3\r\nabcXX", 100), Parse::Err(400));
        assert_eq!(parse_body(&h, b"a\r\n0123456789\r\n0\r\n\r\n", 5), Parse::Err(413));
    }

    #[test]
    fn body_limit_gives_413_early() {
        let h = head("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 1000\r\n\r\n");
        assert_eq!(parse_body(&h, b"", 999), Parse::Err(413));
    }

    #[test]
    fn malformed_requests_give_400() {
        for raw in [
            "GET\r\n\r\n",
            "GET / \r\n\r\n",
            "get / HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET / HTTP/1.1\r\n\r\n", // missing Host
            "GET / HTTP/1.1\r\nHost: x\r\nBad Header: 1\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nNoColon\r\n\r\n",
            "GET noslash HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET / FTP/1.1\r\nHost: x\r\n\r\n",
        ] {
            assert_eq!(parse_head(raw.as_bytes()), Parse::Err(400), "{:?}", raw);
        }
        assert_eq!(parse_head(b"GET / HTTP/2.0\r\nHost: x\r\n\r\n"), Parse::Err(505));
    }

    #[test]
    fn conflicting_content_lengths_rejected() {
        let h = head("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n");
        assert_eq!(h.content_length(), Err(400));
        let h = head("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: -1\r\n\r\n");
        assert_eq!(h.content_length(), Err(400));
    }

    #[test]
    fn incomplete_head_and_oversize() {
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nHo"), Parse::Incomplete);
        let big = vec![b'a'; MAX_HEAD + 10];
        assert_eq!(parse_head(&big), Parse::Err(400));
    }

    #[test]
    fn keep_alive_rules() {
        assert!(!head("GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").keep_alive());
        assert!(!head("GET / HTTP/1.0\r\n\r\n").keep_alive());
        assert!(head("GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n").keep_alive());
    }

    #[test]
    fn serialises_response() {
        let r = Response::with_body(200, "text/plain", "hi");
        let s = String::from_utf8(r.serialize(false, true)).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("Content-Length: 2\r\n"));
        assert!(s.contains("Connection: keep-alive\r\n"));
        assert!(s.ends_with("\r\n\r\nhi"));
        let h = String::from_utf8(r.serialize(true, false)).unwrap();
        assert!(h.contains("Content-Length: 2\r\n") && h.ends_with("\r\n\r\n"));
        let n = String::from_utf8(Response::new(204).serialize(false, true)).unwrap();
        assert!(!n.contains("Content-Length"));
    }
}
