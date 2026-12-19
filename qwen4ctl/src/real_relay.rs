//! 受审的真模型转发层（仅 QWEN4CTL_ISOLATED_REAL_MODEL=1 时启用）。
//! 只监听 127.0.0.1 动态端口，只转发 /v1/models 与 /v1/chat/completions 到本机默认端口 18080；
//! 真实密钥只存在于本进程内存，仅当请求携带本次随机令牌时才补到上游 Authorization 头。
//! 日志只记方法/路径/状态/字节数，不记请求头、响应体或密钥。

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct RelayInfo {
    pub port: u16,
    pub token: String,
}

const UPSTREAM: &str = "127.0.0.1:18080";
const MAX_BODY: usize = 32 * 1024 * 1024;

fn endpoint_allowed(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or(path);
    p == "/v1/models" || p == "/v1/chat/completions"
}

fn bearer_matches(value: &str, token: &str) -> bool {
    let expected = format!("Bearer {token}");
    value.trim() == expected
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn log_line(log: &PathBuf, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "{line}");
    }
}

fn simple_response(client: &mut TcpStream, code: u16, reason: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = client.write_all(resp.as_bytes());
    let _ = client.flush();
}

pub fn start(real_key: String, log_path: PathBuf) -> Result<RelayInfo, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("转发层绑定失败: {e}"))?;
    let port = listener.local_addr().map_err(|e| format!("转发层地址失败: {e}"))?.port();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
    let token = format!("sk-relay-{:x}{:x}", std::process::id(), now);
    let key = Arc::new(real_key);
    let tok = Arc::new(token.clone());
    let log = Arc::new(log_path);
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(client) = conn else { continue };
            let (k, t, l) = (key.clone(), tok.clone(), log.clone());
            thread::spawn(move || {
                let _ = handle(client, &k, &t, &l);
            });
        }
    });
    Ok(RelayInfo { port, token })
}

fn read_chunked(client: &mut TcpStream, initial: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let mut raw = initial;
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut pos = 0usize;
    loop {
        // chunk size line
        let line_end = loop {
            if let Some(i) = find_sub(&raw[pos..], b"\r\n") {
                break pos + i;
            }
            let n = client.read(&mut tmp)?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chunk header eof"));
            }
            raw.extend_from_slice(&tmp[..n]);
        };
        let line = String::from_utf8_lossy(&raw[pos..line_end]);
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk size"))?;
        pos = line_end + 2;
        if size == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(size) > MAX_BODY {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "body too large"));
        }
        while raw.len() < pos + size + 2 {
            let n = client.read(&mut tmp)?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chunk body eof"));
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size + 2;
    }
}

fn handle(mut client: TcpStream, real_key: &str, token: &str, log: &PathBuf) -> std::io::Result<()> {
    let _ = client.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(60)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(i) = find_sub(&buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 64 * 1024 {
            simple_response(&mut client, 431, "Request Header Fields Too Large", "header too large");
            return Ok(());
        }
        let n = client.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let log_path = path.split('?').next().unwrap_or(&path).to_string();
    if !matches!(method.as_str(), "GET" | "POST") || !endpoint_allowed(&path) {
        log_line(log, &format!("{{\"method\":\"{method}\",\"path\":\"{log_path}\",\"status\":404,\"note\":\"rejected\"}}"));
        simple_response(&mut client, 404, "Not Found", "relay only forwards /v1/models and /v1/chat/completions");
        return Ok(());
    }
    let initial = buf[header_end + 4..].to_vec();
    let body = if headers.get("transfer-encoding").map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false) {
        read_chunked(&mut client, initial)?
    } else {
        let cl = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        if cl > MAX_BODY {
            simple_response(&mut client, 413, "Payload Too Large", "body too large");
            return Ok(());
        }
        let mut b = initial;
        while b.len() < cl {
            let n = client.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            b.extend_from_slice(&tmp[..n]);
        }
        b.truncate(cl);
        b
    };
    let authorized = headers
        .get("authorization")
        .map(|v| bearer_matches(v, token))
        .unwrap_or(false);
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {UPSTREAM}\r\nConnection: close\r\n");
    for k in ["content-type", "accept"] {
        if let Some(v) = headers.get(k) {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    if authorized {
        req.push_str(&format!("Authorization: Bearer {real_key}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    let mut up = match TcpStream::connect_timeout(&UPSTREAM.parse().unwrap(), Duration::from_secs(5)) {
        Ok(s) => s,
        Err(_) => {
            log_line(log, &format!("{{\"method\":\"{method}\",\"path\":\"{log_path}\",\"status\":502,\"note\":\"upstream_unreachable\"}}"));
            simple_response(&mut client, 502, "Bad Gateway", "upstream 18080 unreachable");
            return Ok(());
        }
    };
    let _ = up.set_read_timeout(Some(Duration::from_secs(600)));
    let _ = up.set_write_timeout(Some(Duration::from_secs(30)));
    if up.write_all(req.as_bytes()).is_err() || up.write_all(&body).is_err() || up.flush().is_err() {
        log_line(log, &format!("{{\"method\":\"{method}\",\"path\":\"{log_path}\",\"status\":502,\"note\":\"upstream_write_failed\"}}"));
        simple_response(&mut client, 502, "Bad Gateway", "upstream write failed");
        return Ok(());
    }
    let mut resp = Vec::new();
    up.read_to_end(&mut resp)?;
    let status: u16 = resp
        .split(|&b| b == b'\n')
        .next()
        .and_then(|l| std::str::from_utf8(l).ok())
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    log_line(
        log,
        &format!(
            "{{\"ts\":{ts},\"method\":\"{method}\",\"path\":\"{log_path}\",\"status\":{status},\"auth_injected\":{authorized},\"req_bytes\":{},\"resp_bytes\":{}}}",
            body.len(),
            resp.len()
        ),
    );
    client.write_all(&resp)?;
    client.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_only_allows_model_endpoints() {
        assert!(endpoint_allowed("/v1/models"));
        assert!(endpoint_allowed("/v1/chat/completions?x=1"));
        assert!(!endpoint_allowed("/v1/chat/completions/../../etc"));
        assert!(!endpoint_allowed("http://example.com/v1/models"));
        assert!(!endpoint_allowed("/v1/files"));
    }

    #[test]
    fn relay_token_must_match_exactly() {
        assert!(bearer_matches("Bearer abc123", "abc123"));
        assert!(!bearer_matches("Bearer abc1234", "abc123"));
        assert!(!bearer_matches("abc123", "abc123"));
        assert!(!bearer_matches("", ""));
    }
}
