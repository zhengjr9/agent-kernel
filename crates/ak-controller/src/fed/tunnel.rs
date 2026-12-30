//! 拉模式（`Cluster.spec.syncMode: Pull`）：成员集群从里面往外连联邦，联邦经这条连接访问成员的 API。
//!
//! 推模式里联邦要能连到每个成员的 API、拿着成员的管理员令牌；拉模式里成员在 NAT / 防火墙后面也行，
//! 联邦不存成员的凭据：
//!
//! ```text
//!  成员 akd --fed-pull ADDR ──TLS（按联邦 CA 校验 tunnel.fed.ak.agent）──▶ 联邦 akd --fed-tunnel ADDR
//!     第一行：AK-TUNNEL/1 <集群> <加入令牌>              联邦核对 Secret fed-system/<集群>-pull 里的令牌
//!     ◀── 请求帧 {id, method, path, body}               联邦控制器的每次 Member::req 都变成一帧
//!     ──▶ 回答帧 {id, code, body}                       成员在本地按 `--fed-pull-as` 的身份执行（默认管理员）
//! ```
//!
//! 帧是 4 字节小端长度加 JSON。一条连接上一次一个请求（联邦这边按集群加锁），成员这边一个线程依次执行。
//! 成员断开（或者 30 秒没有请求）就重连；联邦这边连接断了，这个集群的请求报 “not connected”，健康探测失败。
//! 联邦高可用时成员连所有副本（`--fed-pull` 写几个地址），只有主副本的控制器会发请求。
use crate::json::Json;
use crate::Shared;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 隧道服务端证书的名字（成员按它校验联邦）
pub const SERVER_NAME: &str = "tunnel.fed.ak.agent";
/// 联邦写给 akctl 看的隧道地址（ConfigMap `fed-system/fed-tunnel`）
pub const CONFIGMAP: &str = "fed-tunnel";

type Conn = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// 连上来的成员：集群名 → 连接（一次一个请求）
static TUNNELS: Mutex<BTreeMap<String, Arc<Mutex<Option<Conn>>>>> = Mutex::new(BTreeMap::new());
/// 这个联邦副本的隧道监听地址（ensure_setup 写进 ConfigMap）
pub static ADDR: Mutex<Option<String>> = Mutex::new(None);

fn frame(w: &mut dyn Write, j: &Json) -> std::io::Result<()> {
    let b = j.to_string();
    w.write_all(&(b.len() as u32).to_le_bytes())?;
    w.write_all(b.as_bytes())?;
    w.flush()
}

fn read_frame(r: &mut dyn Read) -> std::io::Result<Json> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    if n > 64 << 20 {
        return Err(std::io::Error::other("tunnel frame too large"));
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b)?;
    Json::parse(&String::from_utf8_lossy(&b)).map_err(std::io::Error::other)
}

fn s(v: &str) -> Json {
    Json::Str(v.to_string())
}

/// 联邦这边：经隧道发一个请求给成员 `cluster`。
pub fn request(
    cluster: &str,
    method: &str,
    path: &str,
    body: &str,
) -> Result<(u16, String), String> {
    let slot = TUNNELS
        .lock()
        .unwrap()
        .get(cluster)
        .cloned()
        .ok_or_else(|| {
            format!("{cluster}: not connected (pull mode: the member connects to the federation)")
        })?;
    let mut g = slot.lock().unwrap();
    let Some(conn) = g.as_mut() else {
        return Err(format!("{cluster}: not connected"));
    };
    let req = Json::Obj(vec![
        ("method".into(), s(method)),
        ("path".into(), s(path)),
        ("body".into(), s(body)),
    ]);
    let r = frame(conn, &req).and_then(|_| read_frame(conn));
    match r {
        Ok(j) => Ok((
            j.get("code").and_then(Json::u64).unwrap_or(502) as u16,
            j.get("body").and_then(Json::str).unwrap_or("").to_string(),
        )),
        Err(e) => {
            *g = None;
            Err(format!("{cluster}: tunnel: {e}"))
        }
    }
}

pub fn connected(cluster: &str) -> bool {
    TUNNELS
        .lock()
        .unwrap()
        .get(cluster)
        .is_some_and(|c| c.lock().unwrap().is_some())
}

/// 隧道的服务端证书：联邦 CA 签（CA 在主副本上生成以后经状态复制到每个副本）
fn server_config(st: &Shared) -> Option<Arc<rustls::ServerConfig>> {
    static CACHE: Mutex<Option<(String, Arc<rustls::ServerConfig>)>> = Mutex::new(None);
    let ca = super::secret_data(st, super::NS, super::CA_SECRET)?;
    let (crt, key) = (ca.get("tls.crt")?.clone(), ca.get("tls.key")?.clone());
    let mut g = CACHE.lock().unwrap();
    if let Some((k, c)) = g.as_ref() {
        if *k == crt {
            return Some(c.clone());
        }
    }
    let (sc, sk) = super::ca::issue(
        &crt,
        &key,
        SERVER_NAME,
        &[SERVER_NAME.to_string()],
        &[],
        crate::state::unix_now(),
        10 * 365 * 86400,
    )
    .ok()?;
    let cfg = server_config_plain(&sc, &sk)?;
    *g = Some((crt, cfg.clone()));
    Some(cfg)
}

fn server_config_plain(cert: &str, key: &str) -> Option<Arc<rustls::ServerConfig>> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert.as_bytes())
        .collect::<Result<_, _>>()
        .ok()?;
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).ok()?;
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .ok()
        .map(Arc::new)
}

/// 常数时间比较
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |x, (p, q)| x | (p ^ q)) == 0
}

/// `akd --federation NAME --fed-tunnel ADDR`：收成员连上来的隧道。
pub fn serve(l: TcpListener, st: Shared) {
    *ADDR.lock().unwrap() = l.local_addr().ok().map(|a| a.to_string());
    for c in l.incoming() {
        let Ok(tcp) = c else { continue };
        let st = st.clone();
        std::thread::spawn(move || {
            let peer = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(15)));
            let Some(cfg) = server_config(&st) else {
                return;
            };
            let Ok(sc) = rustls::ServerConnection::new(cfg) else {
                return;
            };
            let mut conn = rustls::StreamOwned::new(sc, tcp);
            // 第一行：AK-TUNNEL/1 <集群> <令牌>
            let mut line = Vec::new();
            let mut b = [0u8; 1];
            while line.len() < 512 {
                match conn.read(&mut b) {
                    Ok(1) if b[0] == b'\n' => break,
                    Ok(1) => line.push(b[0]),
                    _ => return,
                }
            }
            let line = String::from_utf8_lossy(&line).to_string();
            let f: Vec<&str> = line.split_whitespace().collect();
            let (cluster, token) = match f.as_slice() {
                ["AK-TUNNEL/1", c, t] => (c.to_string(), t.to_string()),
                _ => return,
            };
            let want = super::secret_data(&st, super::NS, &format!("{cluster}-pull"))
                .and_then(|d| d.get("token").cloned())
                .unwrap_or_default();
            let pull = {
                let s = st.lock().unwrap();
                s.custom
                    .get(super::CRD_CLUSTERS)
                    .and_then(|m| m.get(&(String::new(), cluster.clone())))
                    .is_some_and(|o| {
                        o.obj.at(&["spec", "syncMode"]).and_then(Json::str) == Some("Pull")
                    })
            };
            if want.is_empty() || !pull || !same(&want, &token) {
                eprintln!("[fed] tunnel from {peer} refused: cluster {cluster:?} is not a pull-mode member or the token is wrong");
                let _ = conn.write_all(b"ERR not a pull-mode member, or the join token is wrong\n");
                let _ = conn.flush();
                return;
            }
            if conn.write_all(b"OK\n").and_then(|_| conn.flush()).is_err() {
                return;
            }
            let _ = conn.sock.set_read_timeout(Some(Duration::from_secs(20)));
            eprintln!("[fed] cluster {cluster} connected its tunnel from {peer} (pull mode)");
            let slot = Arc::new(Mutex::new(Some(conn)));
            TUNNELS.lock().unwrap().insert(cluster, slot);
        });
    }
}

/// 成员这边：`akd --fed-pull ADDR[,ADDR…] --fed-cluster NAME --fed-pull-token T --fed-ca FILE [--fed-pull-as USER[:GROUP,…]]`。
pub fn start_member(
    st: Shared,
    addrs: Vec<String>,
    cluster: String,
    token: String,
    ca_pem: String,
    user: crate::auth::User,
) {
    for addr in addrs {
        let (st, cluster, token, ca_pem, user) = (
            st.clone(),
            cluster.clone(),
            token.clone(),
            ca_pem.clone(),
            user.clone(),
        );
        std::thread::spawn(move || {
            let mut last = String::new();
            loop {
                if st.lock().unwrap().is_leader() {
                    match member_session(&st, &addr, &cluster, &token, &ca_pem, &user) {
                        Ok(()) => last.clear(),
                        Err(e) if e != last => {
                            eprintln!("[fed-pull] {addr}: {e}");
                            last = e;
                        }
                        Err(_) => {}
                    }
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
}

fn member_session(
    st: &Shared,
    addr: &str,
    cluster: &str,
    token: &str,
    ca_pem: &str,
    user: &crate::auth::User,
) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    let cfg = super::ca::client_config(Some(ca_pem), None)?;
    let sa = addr
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("no address")?;
    let tcp = TcpStream::connect_timeout(&sa, Duration::from_secs(3)).map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    // 30 秒没有请求就重连（联邦重启了、换了副本也能发现）
    tcp.set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    let name = rustls::pki_types::ServerName::try_from(SERVER_NAME.to_string())
        .map_err(|e| e.to_string())?;
    let cc = rustls::ClientConnection::new(cfg, name).map_err(|e| e.to_string())?;
    let mut conn = rustls::StreamOwned::new(cc, tcp);
    conn.write_all(format!("AK-TUNNEL/1 {cluster} {token}\n").as_bytes())
        .and_then(|_| conn.flush())
        .map_err(|e| format!("tls: {e}"))?;
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while line.len() < 512 {
        match conn.read(&mut b) {
            Ok(1) if b[0] == b'\n' => break,
            Ok(1) => line.push(b[0]),
            Ok(_) => return Err("the federation closed the tunnel".into()),
            Err(e) => return Err(format!("tls: {e}")),
        }
    }
    let line = String::from_utf8_lossy(&line).to_string();
    if line != "OK" {
        return Err(format!("the federation refused the tunnel: {line}"));
    }
    eprintln!("[fed-pull] connected to the federation at {addr} as cluster {cluster}");
    loop {
        let req = match read_frame(&mut conn) {
            Ok(j) => j,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(());
            }
            Err(e) => return Err(format!("tunnel closed: {e}")),
        };
        let g = |k: &str| req.get(k).and_then(Json::str).unwrap_or("").to_string();
        let (method, target, body) = (g("method"), g("path"), g("body"));
        let (path, query) = crate::api::split_target(&target);
        let ctype = if method == "PATCH" {
            "application/merge-patch+json"
        } else {
            "application/json"
        };
        let r = crate::api::Req {
            method,
            path,
            query,
            body: body.clone(),
            raw: body.into_bytes(),
            ctype: ctype.into(),
            target,
            ..Default::default()
        };
        let (code, out) = crate::api::call_as(st, user.clone(), r);
        let resp = Json::Obj(vec![
            ("code".into(), Json::Num(code as f64)),
            ("body".into(), s(&out)),
        ]);
        frame(&mut conn, &resp).map_err(|e| format!("tunnel closed: {e}"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        let j = Json::Obj(vec![
            ("path".into(), s("/api/v1/nodes")),
            ("body".into(), s("é\n{}")),
        ]);
        frame(&mut buf, &j).unwrap();
        frame(&mut buf, &Json::Null).unwrap();
        let mut r = std::io::Cursor::new(buf);
        assert_eq!(read_frame(&mut r).unwrap(), j);
        assert_eq!(read_frame(&mut r).unwrap(), Json::Null);
        assert!(read_frame(&mut r).is_err());
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
        assert!(request("nowhere", "GET", "/", "")
            .unwrap_err()
            .contains("not connected"));
    }
}
