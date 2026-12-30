//! 控制面自己发的 HTTPS 请求（OIDC 的发现文档和 JWKS、CRD 的版本转换 webhook、聚合 API 的转发）。
//!
//! 一次请求一条连接（`Connection: close`），整个请求（连接、握手、发送、读回答）不超过给的时间；
//! 服务端证书用给的 CA（PEM）校验，没给时用 Mozilla 根证书和 `--egress-ca`（`netsvc::tls_config`）。
//! 也能发明文 HTTP（`http://`，只给测试和集群里的地址用）。
use std::io::{Read, Write};
use std::time::{Duration, Instant};

pub struct Response {
    pub code: u16,
    /// 回答头（名字小写）
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// 一个请求
pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    /// 额外的请求头
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    /// PEM 格式的 CA
    pub ca: Option<&'a [u8]>,
    /// 客户端证书和私钥（PEM），聚合 API 用
    pub client_cert: Option<(&'a [u8], &'a [u8])>,
    pub timeout: Duration,
    /// 不校验服务端证书（APIService 的 insecureSkipTLSVerify）
    pub insecure: bool,
}

/// URL → (是不是 https, 主机, 端口, 路径和查询)
pub fn parse_url(u: &str) -> Result<(bool, String, u16, String), String> {
    let (tls, rest) = if let Some(r) = u.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = u.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("unsupported URL {u:?} (want http:// or https://)"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if hostport.contains('@') {
        return Err("user info is not allowed in URLs".into());
    }
    let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
        let (h, p) = h.split_once(']').ok_or("bad IPv6 address in URL")?;
        let port = match p.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| "bad port in URL")?,
            None if tls => 443,
            None => 80,
        };
        (h.to_string(), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| "bad port in URL")?),
            None => (hostport.to_string(), if tls { 443 } else { 80 }),
        }
    };
    if host.is_empty() {
        return Err(format!("URL {u:?} has no host"));
    }
    Ok((tls, host, port, path))
}

#[derive(Debug)]
struct NoVerify;

#[allow(deprecated)]
impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            m,
            c,
            d,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            d,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn client_config(r: &Request) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    if r.ca.is_none() && r.client_cert.is_none() && !r.insecure {
        return Ok(crate::netsvc::tls_config());
    }
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let b = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let b = if r.insecure {
        b.dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(NoVerify))
    } else {
        let mut roots = rustls::RootCertStore::empty();
        match r.ca {
            Some(pem) => {
                for c in rustls::pki_types::CertificateDer::pem_slice_iter(pem) {
                    let c = c.map_err(|e| format!("CA bundle: {e}"))?;
                    roots.add(c).map_err(|e| format!("CA bundle: {e}"))?;
                }
                if roots.is_empty() {
                    return Err("CA bundle has no certificates".into());
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        b.with_root_certificates(roots)
    };
    let cfg = match r.client_cert {
        Some((cert, key)) => {
            let chain: Vec<rustls::pki_types::CertificateDer<'static>> =
                rustls::pki_types::CertificateDer::pem_slice_iter(cert)
                    .collect::<Result<_, _>>()
                    .map_err(|e| format!("client certificate: {e}"))?;
            let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(key)
                .map_err(|e| format!("client key: {e}"))?;
            b.with_client_auth_cert(chain, key)
                .map_err(|e| format!("client certificate: {e}"))?
        }
        None => b.with_no_client_auth(),
    };
    Ok(std::sync::Arc::new(cfg))
}

fn left(deadline: Instant) -> Result<Duration, String> {
    let d = deadline.saturating_duration_since(Instant::now());
    if d.is_zero() {
        Err("context deadline exceeded".into())
    } else {
        Ok(d)
    }
}

fn io_err(e: std::io::Error) -> String {
    if matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ) {
        "context deadline exceeded".into()
    } else {
        e.to_string()
    }
}

/// 回答收全了没有（有 Content-Length 的按长度，chunked 的按结尾的 0 块）
fn complete(resp: &[u8]) -> bool {
    let Some(split) = resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&resp[..split]).to_ascii_lowercase();
    if head.contains("transfer-encoding: chunked") {
        return resp.ends_with(b"0\r\n\r\n");
    }
    head.lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .is_some_and(|n| resp.len() >= split + 4 + n)
}

fn dechunk(mut s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = s.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&s[..i]).unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(size.split(';').next().unwrap_or(""), 16) else {
            break;
        };
        if n == 0 || s.len() < i + 2 + n {
            break;
        }
        out.extend_from_slice(&s[i + 2..i + 2 + n]);
        s = s.get(i + 2 + n + 2..).unwrap_or(&[]);
    }
    out
}

fn exchange<S: Read + Write>(
    s: &mut S,
    head: &[u8],
    body: &[u8],
    deadline: Instant,
    set_timeout: &dyn Fn(Duration),
) -> Result<Vec<u8>, String> {
    s.write_all(head).map_err(io_err)?;
    s.write_all(body).map_err(io_err)?;
    s.flush().map_err(io_err)?;
    let mut resp = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        set_timeout(left(deadline)?);
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if resp.len() > 16 << 20 {
                    return Err("response is too large".into());
                }
                if complete(&resp) {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(io_err(e)),
        }
    }
    Ok(resp)
}

/// 发一个请求，读完整个回答。
pub fn send(r: &Request) -> Result<Response, String> {
    use std::net::ToSocketAddrs;
    let deadline = Instant::now() + r.timeout;
    let (tls, host, port, path) = parse_url(r.url)?;
    let addrs: Vec<std::net::SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("dial tcp: lookup {host}: {e}"))?
        .collect();
    let mut tcp = None;
    let mut last = format!("dial tcp: lookup {host}: no such host");
    for a in &addrs {
        match std::net::TcpStream::connect_timeout(a, left(deadline)?) {
            Ok(t) => {
                tcp = Some(t);
                break;
            }
            Err(e) => last = format!("dial tcp {a}: connect: {}", io_err(e)),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    let _ = tcp.set_nodelay(true);
    tcp.set_write_timeout(Some(left(deadline)?)).ok();
    let host_hdr = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut head = format!(
        "{} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: akd\r\nConnection: close\r\n",
        r.method
    );
    let has = |n: &str| r.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(n));
    if !has("accept") {
        head.push_str("Accept: application/json, */*\r\n");
    }
    for (k, v) in r.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !r.body.is_empty() || matches!(r.method, "POST" | "PUT" | "PATCH") {
        head.push_str(&format!("Content-Length: {}\r\n", r.body.len()));
    }
    head.push_str("\r\n");
    let raw = if tls {
        let cfg = client_config(r)?;
        let sn = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| format!("invalid server name {host}"))?;
        let mut conn = rustls::ClientConnection::new(cfg, sn).map_err(|e| format!("tls: {e}"))?;
        let t2 = tcp.try_clone().map_err(|e| e.to_string())?;
        let mut s = rustls::Stream::new(&mut conn, &mut tcp);
        exchange(&mut s, head.as_bytes(), r.body, deadline, &|d| {
            t2.set_read_timeout(Some(d)).ok();
        })
        .map_err(|e| format!("tls: {e}"))?
    } else {
        let t2 = tcp.try_clone().map_err(|e| e.to_string())?;
        exchange(&mut tcp, head.as_bytes(), r.body, deadline, &|d| {
            t2.set_read_timeout(Some(d)).ok();
        })?
    };
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.split("\r\n");
    let code: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let body = &raw[split + 4..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.eq_ignore_ascii_case("chunked"));
    Ok(Response {
        code,
        body: if chunked {
            dechunk(body)
        } else {
            body.to_vec()
        },
        headers,
    })
}

/// GET，回答不是 200 时出错
pub fn get(url: &str, ca: Option<&[u8]>, timeout: Duration) -> Result<String, String> {
    let r = send(&Request {
        method: "GET",
        url,
        headers: &[],
        body: &[],
        ca,
        client_cert: None,
        timeout,
        insecure: false,
    })?;
    if r.code != 200 {
        return Err(format!(
            "GET {url}: the server responded with status code {}: {}",
            r.code,
            r.text().chars().take(200).collect::<String>()
        ));
    }
    Ok(r.text())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            parse_url("https://issuer.example:8443/a/b?c=d").unwrap(),
            (true, "issuer.example".into(), 8443, "/a/b?c=d".into())
        );
        assert_eq!(
            parse_url("http://127.0.0.1").unwrap(),
            (false, "127.0.0.1".into(), 80, "/".into())
        );
        assert_eq!(
            parse_url("https://[::1]/x").unwrap(),
            (true, "::1".into(), 443, "/x".into())
        );
        assert!(parse_url("ftp://x").is_err());
        assert!(parse_url("https://u@x/").is_err());
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), b"abcde");
    }
}
