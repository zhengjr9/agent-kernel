//! 联邦访问成员集群 API 的小 HTTP/1.1 客户端（`http://` 或 `https://`，令牌认证），
//! 也给网关之间的双向 TLS 请求用。
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const MAX_RESP: usize = 64 * 1024 * 1024;

/// 一个成员集群的 API：地址、令牌、校验 HTTPS 用的 CA。
#[derive(Clone)]
pub struct Member {
    pub name: String,
    pub endpoint: String,
    pub token: Option<String>,
    pub tls: Option<Arc<rustls::ClientConfig>>,
}

impl Member {
    pub fn new(
        name: &str,
        endpoint: &str,
        token: Option<String>,
        ca: Option<&str>,
    ) -> Result<Member, String> {
        let tls = if endpoint.starts_with("tunnel://") {
            // 拉模式：请求经成员连上来的隧道发（见 tunnel.rs）
            None
        } else if endpoint.starts_with("https://") {
            Some(super::ca::client_config(ca, None)?)
        } else if endpoint.starts_with("http://") {
            None
        } else {
            return Err(format!(
                "apiEndpoint {endpoint:?} must start with http:// or https://"
            ));
        };
        Ok(Member {
            name: name.into(),
            endpoint: endpoint.trim_end_matches('/').to_string(),
            token,
            tls,
        })
    }

    pub fn req(&self, method: &str, path: &str, body: &str) -> Result<(u16, String), String> {
        if self.endpoint.starts_with("tunnel://") {
            return super::tunnel::request(&self.name, method, path, body);
        }
        let hostport = self
            .endpoint
            .split_once("://")
            .map(|x| x.1)
            .unwrap_or(&self.endpoint);
        let host = hostport
            .rsplit_once(':')
            .map(|x| x.0)
            .unwrap_or(hostport)
            .trim_matches(['[', ']']);
        let mut headers = vec![];
        if let Some(t) = &self.token {
            headers.push(("Authorization".to_string(), format!("Bearer {t}")));
        }
        if !body.is_empty() {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        let tls = self.tls.as_ref().map(|c| (c.clone(), host.to_string()));
        request(hostport, tls, method, path, &headers, body.as_bytes(), 10)
            .map(|(c, _, b)| (c, b))
            .map_err(|e| format!("{}: {e}", self.name))
    }

    /// 只要 2xx；404 是 Ok(None)。
    pub fn get(&self, path: &str) -> Result<Option<crate::json::Json>, String> {
        let (code, body) = self.req("GET", path, "")?;
        match code {
            200..=299 => crate::json::Json::parse(&body)
                .map(Some)
                .map_err(|e| format!("{}: GET {path}: {e}", self.name)),
            404 => Ok(None),
            c => Err(format!(
                "{}: GET {path}: HTTP {c}: {}",
                self.name,
                msg(&body)
            )),
        }
    }
}

/// 从 k8s 的 Status 里取 message。
pub fn msg(body: &str) -> String {
    crate::json::Json::parse(body)
        .ok()
        .and_then(|j| j.get("message").and_then(|m| m.str()).map(String::from))
        .unwrap_or_else(|| body.chars().take(300).collect())
}

/// 发一个请求，返回 (状态码, 响应头, 响应体)。`tls` 是 (配置, 校验证书用的服务器名)。
pub fn request(
    hostport: &str,
    tls: Option<(Arc<rustls::ClientConfig>, String)>,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout_secs: u64,
) -> Result<(u16, Vec<(String, String)>, String), String> {
    let addrs: Vec<_> = hostport
        .to_socket_addrs()
        .map_err(|e| format!("{hostport}: {e}"))?
        .collect();
    let mut last = format!("{hostport}: no address");
    let mut tcp = None;
    for a in &addrs {
        match TcpStream::connect_timeout(a, Duration::from_secs(2)) {
            Ok(t) => {
                tcp = Some(t);
                break;
            }
            Err(e) => last = format!("connect {a}: {e}"),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    tcp.set_read_timeout(Some(Duration::from_secs(timeout_secs)))
        .ok();
    tcp.set_write_timeout(Some(Duration::from_secs(timeout_secs)))
        .ok();
    let _ = tcp.set_nodelay(true);
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: ak-fed\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut raw = Vec::new();
    match tls {
        None => {
            tcp.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
            tcp.write_all(body).map_err(|e| e.to_string())?;
            read_all(&mut tcp, &mut raw)?;
        }
        Some((cfg, sni)) => {
            let sn = rustls::pki_types::ServerName::try_from(sni.clone())
                .map_err(|_| format!("invalid server name {sni}"))?;
            let mut conn = rustls::ClientConnection::new(cfg, sn).map_err(|e| e.to_string())?;
            let mut s = rustls::Stream::new(&mut conn, &mut tcp);
            s.write_all(head.as_bytes())
                .and_then(|_| s.write_all(body))
                .map_err(|e| format!("tls: {e}"))?;
            read_all(&mut s, &mut raw)?;
        }
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let code: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    let hdrs: Vec<(String, String)> = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let rest = &raw[split + 4..];
    let chunked = hdrs
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        dechunk(rest)
    } else {
        rest.to_vec()
    };
    Ok((code, hdrs, String::from_utf8_lossy(&body).into_owned()))
}

fn read_all<R: Read>(r: &mut R, out: &mut Vec<u8>) -> Result<(), String> {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_RESP {
                    return Err("response too large".into());
                }
            }
            // 有的服务端不发 close_notify 就断开
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) if !out.is_empty() && e.kind() == std::io::ErrorKind::ConnectionReset => {
                return Ok(())
            }
            Err(e) => return Err(format!("read: {e}")),
        }
    }
}

fn dechunk(mut s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(i) = s.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let n = usize::from_str_radix(
            String::from_utf8_lossy(&s[..i])
                .split(';')
                .next()
                .unwrap_or("")
                .trim(),
            16,
        )
        .unwrap_or(0);
        if n == 0 || s.len() < i + 2 + n {
            break;
        }
        out.extend_from_slice(&s[i + 2..i + 2 + n]);
        s = &s[(i + 4 + n).min(s.len())..];
    }
    out
}
