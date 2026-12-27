//! OCI distribution（Docker Registry HTTP API v2）客户端：清单、blob、认证。
//!
//! - 传输：`https://`（rustls，证书按 Mozilla 根证书和 `--egress-ca` 校验，和节点的 HTTPS 出站一样），
//!   `localhost` / `127.*` 和 `--insecure-registry` 列出的仓库用明文 HTTP（和 Docker 的规矩一样）；
//! - 认证：先不带凭据请求，回 401 时按 `WWW-Authenticate` 走：`Bearer realm=…,service=…,scope=…` 向令牌服务
//!   要令牌（有 imagePullSecrets 的用户名和密码时用 Basic 认证去要），`Basic` 直接带用户名和密码重试；
//! - 重定向（blob 常被重定向到对象存储）：最多 5 次，换了主机时不带 Authorization。
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// 一个 blob 最多多大
pub const MAX_BLOB: usize = 512 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Creds {
    pub user: String,
    pub pass: String,
}

#[derive(Debug)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// 路径和查询串
    pub path: String,
}

impl Url {
    pub fn parse(u: &str) -> Result<Url, String> {
        let (https, rest) = if let Some(r) = u.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = u.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(format!("unsupported URL {u}"));
        };
        let (hp, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match hp.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (
                h.trim_matches(['[', ']']).to_string(),
                p.parse().map_err(|_| format!("bad port in {u}"))?,
            ),
            _ => (hp.to_string(), if https { 443 } else { 80 }),
        };
        Ok(Url {
            https,
            host,
            port,
            path: path.to_string(),
        })
    }

    fn hostport(&self) -> String {
        if (self.https && self.port == 443) || (!self.https && self.port == 80) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// 相对这个 URL 解析 Location
    fn join(&self, loc: &str) -> Result<Url, String> {
        if loc.starts_with("http://") || loc.starts_with("https://") {
            return Url::parse(loc);
        }
        if loc.starts_with('/') {
            return Ok(Url {
                path: loc.to_string(),
                ..self.clone()
            });
        }
        let base = self.path.rsplit_once('/').map(|(b, _)| b).unwrap_or("");
        Ok(Url {
            path: format!("{base}/{loc}"),
            ..self.clone()
        })
    }
}

fn b64(data: &[u8]) -> String {
    crate::json::b64_encode(data)
}

pub fn urlencode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// 发一个请求，读完整个响应（`Connection: close`）。
pub fn request(url: &Url, headers: &[(String, String)], max: usize) -> Result<Resp, String> {
    let addrs: Vec<SocketAddr> = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| format!("{}: {e}", url.host))?
        .collect();
    let mut last = format!("{}: no address", url.host);
    let mut tcp = None;
    for a in &addrs {
        match TcpStream::connect_timeout(a, Duration::from_secs(10)) {
            Ok(t) => {
                tcp = Some(t);
                break;
            }
            Err(e) => last = format!("dial tcp {a}: {e}"),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    tcp.set_read_timeout(Some(Duration::from_secs(60))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(30))).ok();
    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: akd-image-puller\r\nConnection: close\r\n",
        url.path,
        url.hostport()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    let raw = if url.https {
        let server = rustls::pki_types::ServerName::try_from(url.host.clone())
            .map_err(|_| format!("invalid host name {}", url.host))?;
        let mut conn = rustls::ClientConnection::new(crate::netsvc::tls_config(), server)
            .map_err(|e| format!("tls: {e}"))?;
        let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
        tls.write_all(req.as_bytes())
            .map_err(|e| format!("tls: {e}"))?;
        read_all(&mut tls, max)?
    } else {
        tcp.write_all(req.as_bytes())
            .map_err(|e| format!("write to {}: {e}", url.hostport()))?;
        read_all(&mut tcp, max)?
    };
    parse_response(&raw)
}

fn read_all(r: &mut dyn Read, max: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > max + 64 * 1024 {
                    return Err(format!("response is larger than {max} bytes"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read: {e}")),
        }
    }
    Ok(out)
}

pub fn parse_response(raw: &[u8]) -> Result<Resp, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let body = &raw[split + 4..];
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if chunked {
        dechunk(body)?
    } else {
        match headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse::<usize>().ok())
        {
            Some(n) if n <= body.len() => body[..n].to_vec(),
            Some(n) => {
                return Err(format!(
                    "connection closed after {} of {n} bytes",
                    body.len()
                ))
            }
            None => body.to_vec(),
        }
    };
    Ok(Resp {
        status,
        headers,
        body,
    })
}

fn dechunk(mut s: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let i = s
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("truncated chunked body")?;
        let size = std::str::from_utf8(&s[..i]).unwrap_or("").trim();
        let n = usize::from_str_radix(size.split(';').next().unwrap_or(""), 16)
            .map_err(|_| "bad chunk size")?;
        let rest = &s[i + 2..];
        if n == 0 {
            return Ok(out);
        }
        if rest.len() < n {
            return Err("truncated chunked body".into());
        }
        out.extend_from_slice(&rest[..n]);
        s = rest.get(n + 2..).unwrap_or(&[]);
    }
}

/// `WWW-Authenticate` 的参数：`Bearer realm="…",service="…"` → ("bearer", [(realm, …), …])
pub fn parse_challenge(h: &str) -> (String, Vec<(String, String)>) {
    let h = h.trim();
    let (scheme, rest) = h.split_once(' ').unwrap_or((h, ""));
    let mut params = Vec::new();
    let mut rest = rest.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq]
            .trim()
            .trim_start_matches(',')
            .trim()
            .to_ascii_lowercase();
        rest = &rest[eq + 1..];
        let val;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            val = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            val = rest[..end].trim().to_string();
            rest = &rest[end..];
        }
        rest = rest.trim_start_matches(',').trim();
        params.push((key, val));
    }
    (scheme.to_ascii_lowercase(), params)
}

/// 一个仓库的连接（同一次拉取里复用拿到的令牌）
pub struct Client {
    /// `https://主机[:端口]` 或 `http://…`
    pub base: String,
    pub repo: String,
    pub creds: Option<Creds>,
    auth: Option<String>,
}

impl Client {
    pub fn new(host: &str, insecure: bool, repo: &str, creds: Option<Creds>) -> Client {
        Client {
            base: format!("{}://{host}", if insecure { "http" } else { "https" }),
            repo: repo.to_string(),
            creds,
            auth: None,
        }
    }

    /// GET `/v2/<repo>/<what>`，处理认证和重定向
    pub fn get(&mut self, what: &str, accept: &[&str], max: usize) -> Result<Resp, String> {
        let url = Url::parse(&format!("{}/v2/{}/{what}", self.base, self.repo))?;
        let mut tried_auth = false;
        loop {
            let r = self.follow(&url, accept, max)?;
            if r.status == 401 && !tried_auth {
                tried_auth = true;
                let ch = r.header("www-authenticate").unwrap_or("").to_string();
                self.auth = Some(self.authorize(&ch)?);
                continue;
            }
            return Ok(r);
        }
    }

    fn follow(&self, start: &Url, accept: &[&str], max: usize) -> Result<Resp, String> {
        let mut url = start.clone();
        for _ in 0..6 {
            let mut h = Vec::new();
            if !accept.is_empty() {
                h.push(("Accept".to_string(), accept.join(", ")));
            }
            if let Some(a) = &self.auth {
                if url.host == start.host && url.port == start.port {
                    h.push(("Authorization".to_string(), a.clone()));
                }
            }
            let r = request(&url, &h, max)?;
            if matches!(r.status, 301 | 302 | 303 | 307 | 308) {
                let loc = r.header("location").ok_or("redirect without Location")?;
                url = url.join(loc)?;
                continue;
            }
            return Ok(r);
        }
        Err("too many redirects".into())
    }

    /// 按 401 的质询拿到 Authorization 头的值
    fn authorize(&self, challenge: &str) -> Result<String, String> {
        let (scheme, params) = parse_challenge(challenge);
        let get = |k: &str| params.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
        let basic = self
            .creds
            .as_ref()
            .map(|c| format!("Basic {}", b64(format!("{}:{}", c.user, c.pass).as_bytes())));
        match scheme.as_str() {
            "basic" => basic.ok_or_else(|| {
                "unauthorized: the registry wants a user name and password (add an imagePullSecret)".into()
            }),
            "bearer" => {
                let realm = get("realm").ok_or("Bearer challenge without realm")?;
                let mut q = Vec::new();
                if let Some(s) = get("service") {
                    q.push(format!("service={}", urlencode(&s)));
                }
                let scope = get("scope").unwrap_or_else(|| format!("repository:{}:pull", self.repo));
                q.push(format!("scope={}", urlencode(&scope)));
                let sep = if realm.contains('?') { '&' } else { '?' };
                let url = Url::parse(&format!("{realm}{sep}{}", q.join("&")))?;
                let mut h = Vec::new();
                if let Some(b) = &basic {
                    h.push(("Authorization".to_string(), b.clone()));
                }
                let r = request(&url, &h, 1 << 20)?;
                if r.status == 401 || r.status == 403 {
                    return Err(format!(
                        "unauthorized: the token service {} refused {} (HTTP {})",
                        url.host,
                        if basic.is_some() {
                            "the credentials from imagePullSecrets"
                        } else {
                            "anonymous access"
                        },
                        r.status
                    ));
                }
                if r.status != 200 {
                    return Err(format!("token service answered HTTP {}", r.status));
                }
                let j = crate::json::Json::parse(&String::from_utf8_lossy(&r.body))
                    .map_err(|e| format!("token service: {e}"))?;
                let tok = j
                    .get("token")
                    .or_else(|| j.get("access_token"))
                    .and_then(crate::json::Json::str)
                    .ok_or("token service answered without a token")?;
                Ok(format!("Bearer {tok}"))
            }
            "" => Err("unauthorized (HTTP 401 without WWW-Authenticate)".into()),
            s => Err(format!("unsupported authentication scheme {s}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_challenges() {
        let u = Url::parse("https://reg.example:5000/v2/x/manifests/1").unwrap();
        assert_eq!(
            (u.https, u.host.as_str(), u.port),
            (true, "reg.example", 5000)
        );
        assert_eq!(u.join("/a?b=1").unwrap().path, "/a?b=1");
        assert_eq!(
            u.join("http://s3.example/blob").unwrap(),
            Url {
                https: false,
                host: "s3.example".into(),
                port: 80,
                path: "/blob".into()
            }
        );
        let (s, p) = parse_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/busybox:pull""#,
        );
        assert_eq!(s, "bearer");
        assert_eq!(
            p[0],
            ("realm".into(), "https://auth.docker.io/token".into())
        );
        assert_eq!(p[2].1, "repository:library/busybox:pull");
        assert_eq!(parse_challenge("Basic realm=x").1[0].1, "x");
        assert_eq!(
            urlencode("repository:a/b:pull"),
            "repository%3Aa%2Fb%3Apull"
        );
    }

    #[test]
    fn responses() {
        let r =
            parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nX: y\r\n\r\nabcdef").unwrap();
        assert_eq!(
            (r.status, r.body.as_slice(), r.header("x")),
            (200, &b"abc"[..], Some("y"))
        );
        let r = parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!(r.body, b"abcde");
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nab").is_err());
    }
}
