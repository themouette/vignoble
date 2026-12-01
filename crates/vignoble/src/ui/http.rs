use super::{ServerState, MAX_REQUEST_BODY_BYTES};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    time::Duration,
};

pub(super) struct HttpRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: HashMap<String, String>,
    pub(super) headers: HashMap<String, String>,
    pub(super) body: Vec<u8>,
}

pub(super) fn parse_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    let bytes_read = reader.read_line(&mut request_line)?;
    if bytes_read == 0 {
        return Ok(None);
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let method = parts[0].to_uppercase();
    let raw_target = parts[1];

    let (raw_path, raw_query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    let path = percent_decode(raw_path);
    let query = raw_query.map(parse_query_string).unwrap_or_default();

    let mut headers = HashMap::new();
    let mut content_length: usize = 0;
    loop {
        let mut header_line = String::new();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
        if let Some((k, v)) = header_line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().context("Invalid Content-Length header")?;
                if content_length > MAX_REQUEST_BODY_BYTES {
                    bail!(
                        "Request body too large ({} bytes exceeds {} byte limit)",
                        content_length,
                        MAX_REQUEST_BODY_BYTES
                    );
                }
            }
            headers.insert(key, val);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

pub(super) fn verify_local_api_auth(req: &HttpRequest, state: &ServerState) -> Result<()> {
    // Reject missing or non-loopback Host headers to prevent DNS rebinding.
    let Some(host) = req.headers.get("host") else {
        bail!("Forbidden: missing Host header");
    };
    let expected_host_1 = format!("127.0.0.1:{}", state.port);
    let expected_host_2 = format!("localhost:{}", state.port);
    if host != &expected_host_1
        && host != &expected_host_2
        && host != "127.0.0.1"
        && host != "localhost"
    {
        bail!("Forbidden host header");
    }

    if let Some(origin) = req.headers.get("origin") {
        let allowed_1 = format!("http://127.0.0.1:{}", state.port);
        let allowed_2 = format!("http://localhost:{}", state.port);
        if origin != &allowed_1 && origin != &allowed_2 {
            bail!("Forbidden cross-origin request");
        }
    }

    let provided = req
        .headers
        .get("x-vignoble-token")
        .or_else(|| req.query.get("token"));
    let Some(token) = provided else {
        bail!("Unauthorized: missing or invalid session token");
    };
    if !constant_time_eq(token.as_bytes(), state.auth_token.as_bytes()) {
        bail!("Unauthorized: missing or invalid session token");
    }

    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(super) fn parse_query_string(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(percent_decode(k), percent_decode(v));
            }
            None => {
                map.insert(percent_decode(pair), String::new());
            }
        }
    }
    map
}

pub(super) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(super) fn percent_encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub(super) fn build_remote_api_endpoint(
    api_segments: &[&str],
    query: &HashMap<String, String>,
) -> String {
    let base_path = if api_segments.is_empty() {
        "/api".to_string()
    } else {
        let encoded_segments: Vec<String> = api_segments
            .iter()
            .map(|seg| percent_encode_query_component(seg))
            .collect();
        format!("/api/{}", encoded_segments.join("/"))
    };
    let mut forwarded: Vec<(&String, &String)> = query
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "parcelle" | "token"))
        .collect();
    if forwarded.is_empty() {
        return base_path;
    }
    forwarded.sort_by_key(|(a, _)| *a);
    let qs: Vec<String> = forwarded
        .into_iter()
        .map(|(k, v)| {
            if v.is_empty() {
                percent_encode_query_component(k)
            } else {
                format!(
                    "{}={}",
                    percent_encode_query_component(k),
                    percent_encode_query_component(v)
                )
            }
        })
        .collect();
    format!("{}?{}", base_path, qs.join("&"))
}

pub(super) fn write_response(
    stream: &mut TcpStream,
    status_code: u16,
    status_text: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        status_code,
        status_text,
        content_type,
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

pub(super) fn write_json(stream: &mut TcpStream, status_code: u16, payload: &Value) -> Result<()> {
    let status_text = match status_code {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let bytes = serde_json::to_vec(payload)?;
    write_response(
        stream,
        status_code,
        status_text,
        "application/json; charset=utf-8",
        &bytes,
    )
}

pub(super) fn write_error(stream: &mut TcpStream, status_code: u16, message: &str) -> Result<()> {
    write_json(stream, status_code, &json!({ "error": message }))
}
