//! TLS（rustls，ring 做密码学后端）：客户端接口（`https://`，可以要求客户端证书，和 etcd 的
//! `--cert-file --key-file --trusted-ca-file --client-cert-auth` 一样）和副本之间的连接
//! （`--peer-cert-file --peer-key-file --peer-trusted-ca-file --peer-client-cert-auth`）。
//!
//! 客户端连接上读和写在不同的线程里（HTTP/2 的读线程、写的线程），rustls 的一条连接却是一个对象：
//! [`TlsSock`] 把它放在锁里，读的一侧锁外从套接字读密文、锁里交给 rustls 解出明文；写的一侧锁里加密、
//! 写到套接字（另一个句柄）。握手在接受连接的线程里先做完。
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// 客户端地址和副本地址的协议（`http` 或 `https`），`member list` 里的地址用它。一个进程一个集群。
static CLIENT_SCHEME: OnceLock<&'static str> = OnceLock::new();
static PEER_SCHEME: OnceLock<&'static str> = OnceLock::new();

pub fn set_schemes(client_https: bool, peer_https: bool) {
    let _ = CLIENT_SCHEME.set(if client_https { "https" } else { "http" });
    let _ = PEER_SCHEME.set(if peer_https { "https" } else { "http" });
}

pub fn client_scheme() -> &'static str {
    CLIENT_SCHEME.get().copied().unwrap_or("http")
}

pub fn peer_scheme() -> &'static str {
    PEER_SCHEME.get().copied().unwrap_or("http")
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    // ring 后端没有后量子密钥交换（所以被标成 deprecated），但不需要 cmake / C++ 工具链
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

fn certs(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let c: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("read {path}: {e}"))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse {path}: {e}"))?;
    if c.is_empty() {
        return Err(format!("no certificate in {path}"));
    }
    Ok(c)
}

fn key(path: &str) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_file(path).map_err(|e| format!("read {path}: {e}"))
}

fn roots(ca: &str) -> Result<Arc<rustls::RootCertStore>, String> {
    let mut r = rustls::RootCertStore::empty();
    for c in certs(ca)? {
        r.add(c).map_err(|e| format!("{ca}: {e}"))?;
    }
    Ok(Arc::new(r))
}

/// 服务端配置。`ca` 有时校验客户端证书：`require` 时没有证书的连接握手失败（etcd 的
/// `--client-cert-auth`），否则证书可选（带了就校验，etcd 没开 client-cert-auth 但给了 CA 时也这样）。
pub fn server_config(
    cert: &str,
    key_file: &str,
    ca: Option<&str>,
    require: bool,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let p = provider();
    let b = rustls::ServerConfig::builder_with_provider(p.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let b = match ca {
        None => b.with_no_client_auth(),
        Some(ca) => {
            let v = rustls::server::WebPkiClientVerifier::builder_with_provider(roots(ca)?, p);
            let v = if require {
                v
            } else {
                v.allow_unauthenticated()
            };
            b.with_client_cert_verifier(v.build().map_err(|e| format!("client CA: {e}"))?)
        }
    };
    let mut cfg = b
        .with_single_cert(certs(cert)?, key(key_file)?)
        .map_err(|e| format!("certificate/key: {e}"))?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// 客户端配置（副本之间、转给主副本的请求）：按 `ca` 校验对方，带上自己的证书（有的话）。
pub fn client_config(
    ca: &str,
    cert: Option<(&str, &str)>,
    alpn: &[&[u8]],
) -> Result<Arc<rustls::ClientConfig>, String> {
    let b = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots(ca)?);
    let mut cfg = match cert {
        Some((c, k)) => b
            .with_client_auth_cert(certs(c)?, key(k)?)
            .map_err(|e| format!("client certificate: {e}"))?,
        None => b.with_no_client_auth(),
    };
    cfg.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
    Ok(Arc::new(cfg))
}

/// `host:port` 的服务器名（IP 地址按 IP 的 SAN 校验）
pub fn server_name(addr: &str) -> Result<ServerName<'static>, String> {
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(addr);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(host.to_string()).map_err(|e| format!("{addr}: {e}"))
}

/// 用 TLS 连一个地址（同步握手完），返回可以直接读写的流。
pub fn connect(
    cfg: &Arc<rustls::ClientConfig>,
    addr: &str,
    timeout: Duration,
) -> io::Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
    let sa = addr
        .parse()
        .map_err(|_| io::Error::other(format!("bad address {addr}")))?;
    let mut tcp = TcpStream::connect_timeout(&sa, timeout)?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(timeout));
    let name = server_name(addr).map_err(io::Error::other)?;
    let mut c = rustls::ClientConnection::new(cfg.clone(), name).map_err(io::Error::other)?;
    while c.is_handshaking() {
        c.complete_io(&mut tcp)?;
    }
    let _ = tcp.set_read_timeout(None);
    Ok(rustls::StreamOwned::new(c, tcp))
}

/// 服务端一侧握手：返回握好的连接。
pub fn accept(
    cfg: &Arc<rustls::ServerConfig>,
    mut tcp: TcpStream,
) -> io::Result<(rustls::ServerConnection, TcpStream)> {
    let mut c = rustls::ServerConnection::new(cfg.clone()).map_err(io::Error::other)?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    while c.is_handshaking() {
        c.complete_io(&mut tcp)?;
    }
    let _ = tcp.set_read_timeout(None);
    Ok((c, tcp))
}

// ------------------------------------------------------------------ 客户端连接

/// 一条客户端连接：明文或者 TLS。可以 `try_clone` 给另一个线程（读和写分开）。
pub enum Sock {
    Plain(TcpStream),
    Tls(TlsSock),
}

pub struct TlsSock {
    /// 这个句柄自己的套接字（读的一侧和写的一侧各一个）
    tcp: TcpStream,
    conn: Arc<Mutex<rustls::ServerConnection>>,
    /// 从套接字读来、还没交给 rustls 的密文
    pending: Vec<u8>,
    at: usize,
}

impl Sock {
    pub fn tls(conn: rustls::ServerConnection, tcp: TcpStream) -> Sock {
        Sock::Tls(TlsSock {
            tcp,
            conn: Arc::new(Mutex::new(conn)),
            pending: Vec::new(),
            at: 0,
        })
    }

    pub fn try_clone(&self) -> io::Result<Sock> {
        Ok(match self {
            Sock::Plain(s) => Sock::Plain(s.try_clone()?),
            Sock::Tls(t) => Sock::Tls(TlsSock {
                tcp: t.tcp.try_clone()?,
                conn: t.conn.clone(),
                pending: Vec::new(),
                at: 0,
            }),
        })
    }

    pub fn tcp(&self) -> &TcpStream {
        match self {
            Sock::Plain(s) => s,
            Sock::Tls(t) => &t.tcp,
        }
    }

    pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.tcp().set_write_timeout(d)
    }

    pub fn shutdown(&self) {
        if let Sock::Tls(t) = self {
            if let Ok(mut c) = t.conn.lock() {
                c.send_close_notify();
                let mut tcp = &t.tcp;
                let _ = c.write_tls(&mut tcp);
            }
        }
        let _ = self.tcp().shutdown(std::net::Shutdown::Both);
    }

    /// TLS 握手时商定的 ALPN（`h2` 就是 gRPC）
    pub fn alpn(&self) -> Option<Vec<u8>> {
        match self {
            Sock::Plain(_) => None,
            Sock::Tls(t) => t.conn.lock().unwrap().alpn_protocol().map(|a| a.to_vec()),
        }
    }

    /// 客户端证书（已校验过）的第一张的 CommonName（etcd 开了认证时把它当用户名）
    pub fn peer_cn(&self) -> Option<String> {
        match self {
            Sock::Plain(_) => None,
            Sock::Tls(t) => {
                let c = t.conn.lock().unwrap();
                let der = c.peer_certificates()?.first()?.as_ref().to_vec();
                common_name(&der)
            }
        }
    }

    pub fn is_tls(&self) -> bool {
        matches!(self, Sock::Tls(_))
    }
}

impl Read for Sock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Sock::Plain(s) => s.read(buf),
            Sock::Tls(t) => t.read(buf),
        }
    }
}

impl Write for Sock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Sock::Plain(s) => s.write(buf),
            Sock::Tls(t) => t.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Sock::Plain(s) => s.flush(),
            Sock::Tls(_) => Ok(()),
        }
    }
}

impl TlsSock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            {
                let mut c = self.conn.lock().unwrap();
                match c.reader().read(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    // 对方没发 close_notify 就断了：当成连接结束
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
                    Err(e) => return Err(e),
                }
                if self.at < self.pending.len() {
                    let mut sl = &self.pending[self.at..];
                    let n = c.read_tls(&mut sl)?;
                    self.at += n;
                    c.process_new_packets()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    // 要回的（比如 KeyUpdate 的回答、告警）马上写
                    let mut tcp = &self.tcp;
                    while c.wants_write() {
                        c.write_tls(&mut tcp)?;
                    }
                    continue;
                }
            }
            // 没有可解的了：锁外从套接字读（不挡着写的一侧）
            self.pending.resize(64 * 1024, 0);
            self.at = 0;
            let n = self.tcp.read(&mut self.pending)?;
            self.pending.truncate(n);
            if n == 0 {
                return Ok(0);
            }
        }
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut c = self.conn.lock().unwrap();
        let n = c.writer().write(buf)?;
        let mut tcp = &self.tcp;
        while c.wants_write() {
            c.write_tls(&mut tcp)?;
        }
        Ok(n)
    }
}

// ------------------------------------------------------------------ X.509 的 CommonName

/// DER 的一个 TLV：返回 (标签, 内容, 剩下的)
fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let l0 = *b.get(1)? as usize;
    let (len, hdr) = if l0 < 0x80 {
        (l0, 2)
    } else {
        let n = l0 & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let body = b.get(hdr..hdr + len)?;
    Some((tag, body, &b[hdr + len..]))
}

/// 证书 subject 里的 CN（OID 2.5.4.3）
pub fn common_name(der: &[u8]) -> Option<String> {
    let (_, cert, _) = tlv(der)?; // Certificate
    let (_, tbs, _) = tlv(cert)?; // TBSCertificate
    let mut rest = tbs;
    // [0] version（可选）、serial、signature、issuer、validity、subject
    let (t, _, r) = tlv(rest)?;
    rest = if t == 0xa0 { tlv(r)?.2 } else { r };
    let (_, _, r) = tlv(rest)?; // signature algorithm
    let (_, _, r) = tlv(r)?; // issuer
    let (_, _, r) = tlv(r)?; // validity
    let (_, mut subject, _) = tlv(r)?;
    let mut cn = None;
    while let Some((_, set, r)) = tlv(subject) {
        subject = r;
        let (_, atv, _) = tlv(set)?;
        let (_, oid, r) = tlv(atv)?;
        if oid == [0x55, 0x04, 0x03] {
            let (_, v, _) = tlv(r)?;
            cn = Some(String::from_utf8_lossy(v).into_owned());
        }
    }
    cn
}
