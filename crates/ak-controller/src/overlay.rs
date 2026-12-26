//! Pod 网络的二层交换机和跨宿主机的覆盖网络（overlay）。
//!
//! 每台宿主机上跑一个交换机（`akd --pod-net`，或者没有控制面的机器上跑 `ak-podnet`）：本机的内核节点用
//! QEMU 的 `-netdev dgram` 把 Pod 网卡的以太网帧经 UDP 发到它的 **本地端口**。交换机之间经 **覆盖端口** 互相转发，
//! 帧外面套一层 VXLAN 头（RFC 7348：8 字节，flags 0x08，24 位 VNI），和 Linux 的 VXLAN / flannel 的 vxlan 后端
//! 一样是“UDP 里装以太网帧”。
//!
//! - 学习：从本地端口进来的帧按源 MAC 记成“本地的这个节点”，从覆盖端口进来的记成“对面那台宿主机”；
//! - 单播：目的 MAC 学到过就只发给它（本地节点直接发，远端宿主机套上 VXLAN 头发过去）；
//! - 广播 / 组播 / 没学到的地址（ARP 请求就是这种）：发给所有本地节点和所有对等宿主机；
//!   从对等宿主机来的这种帧只发给本地节点，不再转给别的对等宿主机（全互联，水平分割，不会绕圈）；
//! - VNI 不对、不是 VXLAN 的包丢掉；学到的地址 5 分钟没再出现就忘掉。
//!
//! 配了预共享密钥（`--pod-net-key` / `--key`）时，宿主机之间的每个 VXLAN 包再用 ChaCha20-Poly1305 封一层，
//! 认证不过、重放的包和明文包都丢掉，见 `overlay_crypto.rs`；没配时覆盖网络是明文，只按对等宿主机的地址过滤。
//!
//! 每个节点的 /24 由控制面按节点编号分配（10.244.<编号>.0/24），全集群唯一，所以不同宿主机上的节点和 Pod
//! 地址不会冲突，同一个 10.244.0.0/16 二层网段跨过了宿主机。
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// VXLAN 头的长度。
pub const VXLAN_HDR: usize = 8;
/// 默认的 VNI。
pub const DEFAULT_VNI: u32 = 1;
/// 学到的地址多久不出现就忘掉。
const AGE: Duration = Duration::from_secs(300);

/// 给以太网帧套上 VXLAN 头。
pub fn encap(vni: u32, frame: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(VXLAN_HDR + frame.len());
    v.extend_from_slice(&[0x08, 0, 0, 0]);
    v.extend_from_slice(&[(vni >> 16) as u8, (vni >> 8) as u8, vni as u8, 0]);
    v.extend_from_slice(frame);
    v
}

/// 拆开 VXLAN 包：(VNI, 以太网帧)。不是 VXLAN（I 位没置）或太短时返回 None。
pub fn decap(pkt: &[u8]) -> Option<(u32, &[u8])> {
    if pkt.len() < VXLAN_HDR + 14 || pkt[0] & 0x08 == 0 {
        return None;
    }
    let vni = (u32::from(pkt[4]) << 16) | (u32::from(pkt[5]) << 8) | u32::from(pkt[6]);
    Some((vni, &pkt[VXLAN_HDR..]))
}

fn mac(b: &[u8]) -> [u8; 6] {
    let mut m = [0u8; 6];
    m.copy_from_slice(&b[..6]);
    m
}

pub fn mac_text(m: &[u8; 6]) -> String {
    m.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// 一个 MAC 在哪：本机的一个节点（它的 UDP 地址），或者一台对等宿主机（它的覆盖端口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    Local(SocketAddr),
    Remote(SocketAddr),
}

/// 要发出去的一个包：发给谁、是不是要套 VXLAN 头。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    Local(SocketAddr, Vec<u8>),
    Remote(SocketAddr, Vec<u8>),
}

/// 交换机的转发逻辑（不碰 socket，方便测试）。
#[derive(Debug)]
pub struct Switch {
    pub vni: u32,
    pub peers: Vec<SocketAddr>,
    locals: Vec<SocketAddr>,
    table: HashMap<[u8; 6], (Port, Instant)>,
    pub stats: Stats,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub local_in: u64,
    pub overlay_in: u64,
    pub overlay_out: u64,
    pub dropped: u64,
}

impl Switch {
    pub fn new(vni: u32, peers: Vec<SocketAddr>) -> Switch {
        Switch {
            vni,
            peers,
            locals: Vec::new(),
            table: HashMap::new(),
            stats: Stats::default(),
        }
    }

    /// 学到的地址（测试和日志用）。
    pub fn lookup(&self, m: &[u8; 6]) -> Option<Port> {
        self.table.get(m).map(|(p, _)| *p)
    }

    /// 学一个源地址；第一次学到（或者换了位置）时返回 true。
    fn learn(&mut self, src: [u8; 6], at: Port, now: Instant) -> bool {
        if src[0] & 1 != 0 {
            return false;
        }
        let new = self.table.get(&src).map(|(p, _)| *p) != Some(at);
        self.table.insert(src, (at, now));
        new
    }

    fn known(&mut self, dst: &[u8; 6], now: Instant) -> Option<Port> {
        match self.table.get(dst) {
            Some((p, t)) if now.duration_since(*t) < AGE => Some(*p),
            Some(_) => {
                self.table.remove(dst);
                None
            }
            None => None,
        }
    }

    /// 本机节点发来的帧。返回要发出去的包和（第一次学到时）学到的地址。
    pub fn from_local(
        &mut self,
        from: SocketAddr,
        frame: &[u8],
        now: Instant,
    ) -> (Vec<Out>, Option<[u8; 6]>) {
        if frame.len() < 14 {
            self.stats.dropped += 1;
            return (Vec::new(), None);
        }
        self.stats.local_in += 1;
        if !self.locals.contains(&from) {
            self.locals.push(from);
        }
        let (dst, src) = (mac(&frame[0..6]), mac(&frame[6..12]));
        let learned = self.learn(src, Port::Local(from), now).then_some(src);
        let out = match self.known(&dst, now) {
            Some(Port::Local(to)) if dst[0] & 1 == 0 => {
                if to == from {
                    Vec::new()
                } else {
                    vec![Out::Local(to, frame.to_vec())]
                }
            }
            Some(Port::Remote(peer)) if dst[0] & 1 == 0 => {
                vec![Out::Remote(peer, encap(self.vni, frame))]
            }
            _ => {
                let mut v: Vec<Out> = self
                    .locals
                    .iter()
                    .filter(|l| **l != from)
                    .map(|l| Out::Local(*l, frame.to_vec()))
                    .collect();
                let pkt = encap(self.vni, frame);
                v.extend(self.peers.iter().map(|p| Out::Remote(*p, pkt.clone())));
                v
            }
        };
        self.stats.overlay_out +=
            out.iter().filter(|o| matches!(o, Out::Remote(..))).count() as u64;
        (out, learned)
    }

    /// 对等宿主机经覆盖端口发来的包。
    pub fn from_overlay(
        &mut self,
        from: SocketAddr,
        pkt: &[u8],
        now: Instant,
    ) -> (Vec<Out>, Option<[u8; 6]>) {
        // 只认配置过的对等宿主机（覆盖端口不对外）
        let Some(peer) = self
            .peers
            .iter()
            .copied()
            .find(|p| p.ip() == from.ip() && p.port() == from.port())
        else {
            self.stats.dropped += 1;
            return (Vec::new(), None);
        };
        let Some((vni, frame)) = decap(pkt) else {
            self.stats.dropped += 1;
            return (Vec::new(), None);
        };
        if vni != self.vni {
            self.stats.dropped += 1;
            return (Vec::new(), None);
        }
        self.stats.overlay_in += 1;
        let (dst, src) = (mac(&frame[0..6]), mac(&frame[6..12]));
        let learned = self.learn(src, Port::Remote(peer), now).then_some(src);
        let out = match self.known(&dst, now) {
            Some(Port::Local(to)) if dst[0] & 1 == 0 => vec![Out::Local(to, frame.to_vec())],
            // 目的地址在别的对等宿主机上：全互联下它会直接收到，不再转（水平分割）
            Some(Port::Remote(_)) if dst[0] & 1 == 0 => Vec::new(),
            _ => self
                .locals
                .iter()
                .map(|l| Out::Local(*l, frame.to_vec()))
                .collect(),
        };
        (out, learned)
    }
}

/// 交换机的配置。
#[derive(Debug, Clone)]
pub struct Config {
    /// 覆盖网络的预共享密钥（None 表示明文 VXLAN，见 `overlay_crypto.rs`）
    pub key: Option<crate::overlay_crypto::KeySource>,
    /// 本机节点接的 UDP 地址
    pub local: String,
    /// 覆盖端口（对等宿主机发 VXLAN 包到这里）；None 表示只有本机
    pub overlay: Option<String>,
    pub peers: Vec<SocketAddr>,
    pub vni: u32,
    /// 日志里的名字
    pub name: String,
}

/// `--pod-net-peer` 的值：`主机:端口`，可以用逗号分开写几个。
pub fn parse_peers(s: &str) -> Result<Vec<SocketAddr>, String> {
    use std::net::ToSocketAddrs;
    s.split(',')
        .filter(|x| !x.trim().is_empty())
        .map(|x| {
            x.trim()
                .to_socket_addrs()
                .map_err(|e| format!("pod network peer {x}: {e}"))?
                .next()
                .ok_or_else(|| format!("pod network peer {x}: no address"))
        })
        .collect()
}

/// 限速的日志：同一种原因 10 秒最多打一行。
struct Throttle {
    last: HashMap<&'static str, (Option<Instant>, u64)>,
}

impl Throttle {
    fn new() -> Throttle {
        Throttle {
            last: HashMap::new(),
        }
    }
    fn log(&mut self, name: &str, why: &'static str, msg: std::fmt::Arguments) {
        let now = Instant::now();
        let e = self.last.entry(why).or_insert((None, 0));
        if e.0
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10))
        {
            let more = if e.1 > 0 {
                format!(" ({} more like this since the last message)", e.1)
            } else {
                String::new()
            };
            eprintln!("[{name}] {msg}{more}");
            *e = (Some(now), 0);
        } else {
            e.1 += 1;
        }
    }
}

/// 计数日志多久打一次（有变化时）；环境变量 `AK_PODNET_STATS_SECS`，默认 30 秒，0 表示不打。
fn stats_interval() -> Option<Duration> {
    let s = std::env::var("AK_PODNET_STATS_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30);
    (s > 0).then(|| Duration::from_secs(s))
}

/// 一行计数：sent / received 是覆盖端口发出 / 收下的包，dropped-auth / dropped-replay 是认证失败 / 重放，
/// dropped-other 是别的原因（不是对等宿主机、VNI 不对、不是 VXLAN、帧太短）。
pub fn stats_line(st: &Stats, c: Option<&crate::overlay_crypto::Counters>) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let (auth, replay) = c.map_or((0, 0), |c| {
        (c.dropped_auth.load(Relaxed), c.dropped_replay.load(Relaxed))
    });
    format!(
        "overlay stats ({}): sent={} received={} dropped-auth={auth} dropped-replay={replay} dropped-other={} local-in={}",
        if c.is_some() {
            "chacha20-poly1305"
        } else {
            "plaintext"
        },
        st.overlay_out,
        st.overlay_in,
        st.dropped,
        st.local_in
    )
}

/// 跑交换机（一直跑）。
pub fn serve(cfg: Config) -> Result<(), String> {
    use crate::overlay_crypto::{Crypto, Drop, KeySource, Opener, SEALED_TYPE};
    use std::sync::{Arc, Mutex};
    let crypto = match &cfg.key {
        Some(src) => Some(Arc::new(Crypto::new(src.load()?))),
        None => None,
    };
    let local = UdpSocket::bind(&cfg.local).map_err(|e| format!("bind {}: {e}", cfg.local))?;
    let overlay = match &cfg.overlay {
        Some(a) => Some(UdpSocket::bind(a).map_err(|e| format!("bind {a}: {e}"))?),
        None => None,
    };
    eprintln!(
        "[{}] pod network switch on udp://{} (10.244.0.0/16){}",
        cfg.name,
        cfg.local,
        match &cfg.overlay {
            Some(a) => format!(
                ", overlay udp://{a} vni {} peers {:?}, {}",
                cfg.vni,
                cfg.peers.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
                match &crypto {
                    Some(c) => format!(
                        "encrypted and authenticated with ChaCha20-Poly1305 ({})",
                        c.keys().describe()
                    ),
                    None => "PLAINTEXT: overlay packets are neither encrypted nor authenticated \
                             (set --pod-net-key to encrypt)"
                        .into(),
                }
            ),
            None => String::new(),
        }
    );
    // 密钥文件每 2 秒看一次，内容变了就换上（换密钥不用重启）
    if let (Some(c), Some(KeySource::File(path))) = (crypto.clone(), cfg.key.clone()) {
        let name = cfg.name.clone();
        let src = KeySource::File(path);
        std::thread::spawn(move || {
            let mut last = src.read().ok();
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let now = src.read();
                if now.as_ref().ok() == last.as_ref() {
                    continue;
                }
                match now.and_then(|t| {
                    crate::overlay_crypto::KeySet::parse(&t)
                        .map(|k| (t, k))
                        .map_err(|e| format!("{src:?}: {e}"))
                }) {
                    Ok((t, k)) => {
                        eprintln!("[{name}] pod network keys reloaded: {}", k.describe());
                        c.set_keys(k);
                        last = Some(t);
                    }
                    Err(e) => {
                        eprintln!(
                            "[{name}] pod network key file not reloaded, keeping the old keys: {e}"
                        );
                        // 同一个错误只报一次
                        last = src.read().ok();
                    }
                }
            }
        });
    }
    let sw = Arc::new(Mutex::new(Switch::new(cfg.vni, cfg.peers.clone())));
    let local = Arc::new(local);
    let overlay = overlay.map(Arc::new);
    fn send(
        local: &UdpSocket,
        overlay: Option<&UdpSocket>,
        crypto: Option<&Crypto>,
        outs: Vec<Out>,
    ) {
        for o in outs {
            match o {
                Out::Local(to, f) => {
                    let _ = local.send_to(&f, to);
                }
                Out::Remote(to, p) => {
                    if let Some(ov) = overlay {
                        let _ = match crypto {
                            Some(c) => ov.send_to(&c.seal(&p), to),
                            None => ov.send_to(&p, to),
                        };
                    }
                }
            }
        }
    }
    fn log(name: &str, m: Option<[u8; 6]>, where_: std::fmt::Arguments) {
        if let Some(m) = m {
            eprintln!("[{name}] learned {} {where_}", mac_text(&m));
        }
    }
    if let Some(every) = stats_interval().filter(|_| overlay.is_some()) {
        let (sw, crypto, name) = (sw.clone(), crypto.clone(), cfg.name.clone());
        std::thread::spawn(move || {
            let mut last = String::new();
            loop {
                std::thread::sleep(every);
                let line = stats_line(
                    &sw.lock().unwrap().stats,
                    crypto.as_ref().map(|c| &c.counters),
                );
                if line != last {
                    eprintln!("[{name}] {line}");
                    last = line;
                }
            }
        });
    }
    if let Some(ov) = overlay.clone() {
        let (sw, local, name, crypto) =
            (sw.clone(), local.clone(), cfg.name.clone(), crypto.clone());
        let mut opener = Opener::new(cfg.peers.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            let mut throttle = Throttle::new();
            loop {
                let Ok((n, from)) = ov.recv_from(&mut buf) else {
                    continue;
                };
                let pkt = &buf[..n];
                let opened;
                let vxlan: &[u8] = match &crypto {
                    Some(c) => match opener.open(c, from, pkt) {
                        Ok(v) => {
                            opened = v;
                            &opened
                        }
                        // 不是对等宿主机：交给交换机去丢（记在 dropped-other 里）
                        Err(Drop::NotPeer) => pkt,
                        Err(d) => {
                            let why = match d {
                                Drop::Replay => "replay",
                                Drop::Plaintext => "plaintext",
                                _ => "auth",
                            };
                            throttle.log(
                                &name,
                                why,
                                format_args!("dropped overlay packet from {from}: {}", d.text()),
                            );
                            continue;
                        }
                    },
                    None => {
                        if pkt.first() == Some(&SEALED_TYPE) {
                            throttle.log(&name, "sealed", format_args!(
                                "dropped encrypted overlay packet from {from}: this switch has no --pod-net-key"
                            ));
                        }
                        pkt
                    }
                };
                let (outs, learned) = sw.lock().unwrap().from_overlay(from, vxlan, Instant::now());
                log(&name, learned, format_args!("via peer {from}"));
                send(&local, Some(&ov), crypto.as_deref(), outs);
            }
        });
    }
    let mut buf = [0u8; 2048];
    loop {
        let Ok((n, from)) = local.recv_from(&mut buf) else {
            continue;
        };
        let (outs, learned) = sw
            .lock()
            .unwrap()
            .from_local(from, &buf[..n], Instant::now());
        log(&cfg.name, learned, format_args!("on local node {from}"));
        send(&local, overlay.as_deref(), crypto.as_deref(), outs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(dst: [u8; 6], src: [u8; 6]) -> Vec<u8> {
        let mut f = dst.to_vec();
        f.extend_from_slice(&src);
        f.extend_from_slice(&[0x08, 0x00]);
        f.extend_from_slice(b"payload");
        f
    }
    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }
    const BCAST: [u8; 6] = [0xff; 6];
    const M1: [u8; 6] = [0x52, 0x54, 0, 0xa4, 0, 1];
    const M2: [u8; 6] = [0x52, 0x54, 0, 0xa4, 0, 2];
    const M3: [u8; 6] = [0x52, 0x54, 0, 0xa4, 0, 3];

    #[test]
    fn vxlan_header_round_trips() {
        let f = frame(M1, M2);
        let p = encap(0x123456, &f);
        assert_eq!(&p[..8], &[0x08, 0, 0, 0, 0x12, 0x34, 0x56, 0]);
        assert_eq!(decap(&p), Some((0x123456, &f[..])));
        assert_eq!(decap(&f), None, "a bare frame is not VXLAN");
        assert_eq!(decap(&p[..10]), None);
    }

    #[test]
    fn two_hosts_learn_and_forward() {
        let (pa, pb) = (a("10.0.0.1:4789"), a("10.0.0.2:4789"));
        let mut sa = Switch::new(7, vec![pb]);
        let mut sb = Switch::new(7, vec![pa]);
        let (n1, n2, n3) = (
            a("127.0.0.1:1001"),
            a("127.0.0.1:1002"),
            a("127.0.0.1:2001"),
        );
        let t = Instant::now();
        // 主机 A 上的 n1 发 ARP 广播：发给 A 上的别的节点（还没有）和对等宿主机 B
        let (out, learned) = sa.from_local(n1, &frame(BCAST, M1), t);
        assert_eq!(learned, Some(M1));
        assert_eq!(out.len(), 1);
        let Out::Remote(to, pkt) = &out[0] else {
            panic!("{out:?}")
        };
        assert_eq!(*to, pb);
        // B 收到：学到 M1 在 A，发给 B 本地的节点（n3 先注册过一次）
        sb.from_local(n3, &frame(BCAST, M3), t);
        let (out, learned) = sb.from_overlay(pa, pkt, t);
        assert_eq!(learned, Some(M1));
        assert_eq!(out, vec![Out::Local(n3, frame(BCAST, M1))]);
        assert_eq!(sb.lookup(&M1), Some(Port::Remote(pa)));
        // n3 单播回 M1：B 套上 VXLAN 头只发给 A
        let (out, _) = sb.from_local(n3, &frame(M1, M3), t);
        assert_eq!(out, vec![Out::Remote(pa, encap(7, &frame(M1, M3)))]);
        // A 收到后只交给 n1；A 上又来一个 n2，单播给 M1 只发 n1
        let Out::Remote(_, pkt) = &out[0] else {
            panic!()
        };
        let (out, _) = sa.from_overlay(pb, pkt, t);
        assert_eq!(out, vec![Out::Local(n1, frame(M1, M3))]);
        let (out, _) = sa.from_local(n2, &frame(M1, M2), t);
        assert_eq!(out, vec![Out::Local(n1, frame(M1, M2))]);
        // 从对等宿主机来的广播不再转给别的对等宿主机
        let mut sc = Switch::new(7, vec![pa, pb]);
        let (out, _) = sc.from_overlay(pa, &encap(7, &frame(BCAST, M1)), t);
        assert!(out.iter().all(|o| matches!(o, Out::Local(..))), "{out:?}");
    }

    #[test]
    fn foreign_packets_are_dropped_and_entries_age_out() {
        let pa = a("10.0.0.1:4789");
        let mut s = Switch::new(7, vec![pa]);
        let t = Instant::now();
        // 不是配置过的对等宿主机、VNI 不对、不是 VXLAN：都丢掉
        assert!(s
            .from_overlay(a("10.9.9.9:4789"), &encap(7, &frame(BCAST, M1)), t)
            .0
            .is_empty());
        assert!(s
            .from_overlay(pa, &encap(8, &frame(BCAST, M1)), t)
            .0
            .is_empty());
        assert!(s.from_overlay(pa, &frame(BCAST, M1), t).0.is_empty());
        assert_eq!(s.stats.dropped, 3);
        assert_eq!(s.lookup(&M1), None);
        // 学到的地址过了 5 分钟再用时当没学到（泛洪）
        let n1 = a("127.0.0.1:1");
        s.from_local(n1, &frame(BCAST, M1), t);
        let later = t + Duration::from_secs(301);
        let (out, _) = s.from_local(a("127.0.0.1:2"), &frame(M1, M2), later);
        assert!(out.len() >= 2, "{out:?}");
    }
}
