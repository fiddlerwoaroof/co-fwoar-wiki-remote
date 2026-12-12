//! The little of HTTP/1.1 that `moldable/http/1` carries: one request written
//! whole to a stream, one response read whole from it.

use anyhow::{Result, anyhow, bail};

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// A request's bytes. No `Accept-Encoding`: the answer comes as it is.
pub fn request(method: &str, path: &str, bearer: Option<&str>, body: &[u8]) -> Vec<u8> {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: wiki\r\nAccept: application/json\r\n");
    if let Some(token) = bearer {
        head.push_str(&format!("Authorization: Bearer {}\r\n", token.trim()));
    }
    if !body.is_empty() || method != "GET" {
        head.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A whole response's bytes -> its status and body. The body is what the
/// headers say: `Content-Length` of it, or its chunks, or else all that came.
pub fn parse_response(raw: &[u8]) -> Result<Response> {
    let end = find(raw, b"\r\n\r\n").ok_or_else(|| anyhow!("empty or truncated answer"))?;
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| anyhow!("malformed answer"))?;
    let rest = &raw[end + 4..];
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.strip_prefix("HTTP/1."))
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| anyhow!("malformed answer"))?;
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
        if name == "content-length" {
            length = value.parse::<usize>().ok();
        } else if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        } else if name == "content-encoding" && !value.eq_ignore_ascii_case("identity") {
            bail!("the answer is encoded ({value}), which was not asked for");
        }
    }
    let body = if chunked {
        unchunk(rest)?
    } else {
        match length {
            Some(n) if n > rest.len() => bail!("truncated answer: {} of {n} bytes", rest.len()),
            Some(n) => rest[..n].to_vec(),
            None => rest.to_vec(),
        }
    };
    Ok(Response { status, body })
}

fn unchunk(mut rest: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = find(rest, b"\r\n").ok_or_else(|| anyhow!("truncated chunked answer"))?;
        let size_text = std::str::from_utf8(&rest[..eol]).map_err(|_| anyhow!("malformed chunk size"))?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16).map_err(|_| anyhow!("malformed chunk size"))?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if rest.len() < size + 2 {
            bail!("truncated chunked answer");
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_says_its_length_and_its_bearer() {
        let r = String::from_utf8(request("POST", "/mcp", Some(" tok \n"), b"{}")).unwrap();
        assert!(r.starts_with("POST /mcp HTTP/1.1\r\n"));
        assert!(r.contains("\r\nAuthorization: Bearer tok\r\n"));
        assert!(r.contains("\r\nContent-Length: 2\r\n"));
        assert!(r.ends_with("\r\n\r\n{}"));
        assert!(!r.to_ascii_lowercase().contains("accept-encoding"));
        // a POST with nothing to say still says so: the server reads by length
        let empty = String::from_utf8(request("POST", "/api/pair", None, b"")).unwrap();
        assert!(empty.contains("Content-Length: 0\r\n"));
        assert!(!empty.contains("Authorization"));
    }

    #[test]
    fn a_response_is_read_by_its_length() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ncontent-length: 2\r\n\r\n{}trailing").unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, b"{}".as_slice()));
        let none = parse_response(b"HTTP/1.1 202 Accepted\r\n\r\n").unwrap();
        assert_eq!((none.status, none.body.len()), (202, 0));
        let unsized_ = parse_response(b"HTTP/1.1 403 Forbidden\r\n\r\nthis device is not paired").unwrap();
        assert_eq!(unsized_.text(), "this device is not paired");
    }

    #[test]
    fn a_short_or_malformed_response_is_an_error_not_a_body() {
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{}").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2").is_err());
        assert!(parse_response(b"garbage\r\n\r\n").is_err());
        assert!(parse_response(b"").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\nxx").is_err());
    }

    #[test]
    fn a_chunked_response_is_put_together() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4;x=y\r\n\":1}\r\n0\r\n\r\n").unwrap();
        assert_eq!(r.text(), "{\"a\":1}");
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nab\r\n").is_err());
    }
}
