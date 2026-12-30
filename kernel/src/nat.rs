//! Pod 到集群外的出站流量：在节点上做源地址转换（masquerade），经节点的上联网卡（net.rs，QEMU user 网络
//! 或者真的网卡）发出去。
//!
//! - 每个 Pod 的网络命名空间有一条默认路由，网关是节点在 Pod 网络上的地址（podnet.rs）。Pod 发往
//!   Pod 网络（10.244.0.0/16）以外的 IPv4 包到了网桥，不交给节点的命名空间，交给这里（[`outbound`]）；
//! - TCP / UDP 按 (协议, Pod 地址:端口, 对方地址:端口) 分配上联地址上的一个端口（[`PORT_LO`]..=[`PORT_HI`]），
//!   改源地址和源端口、重算校验和，从上联网卡发给网关（网关的 MAC 从上联网卡收到的包里学）；ICMP 回显按标识符映射；
//! - 上联网卡收到的发往这些端口的包（[`inbound`]，net.rs 的收包在交给 smoltcp 之前先问这里）改回 Pod 的地址和端口，
//!   交给 Pod 的命名空间；
//! - NetworkPolicy 的出站规则（Pod 的 `egress` 白名单：`ipBlock`、端口）在建映射时检查：不允许的 TCP 连接
//!   回一个 RST（程序马上看到 ECONNREFUSED），UDP 和 ICMP 丢掉；
//! - 映射空闲太久就去掉：TCP 连接 5 分钟（还没建立好的 30 秒，两边都 FIN 或者 RST 以后 10 秒），UDP 和 ICMP 60 秒。
//!
//! 只有 IPv4（上联网络只有 IPv4）；没有上联网卡或者它还没拿到地址的节点不转（包丢掉，程序连接超时）。
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

pub const PORT_LO: u16 = 30000;
pub const PORT_HI: u16 = 39999;
const TCP_IDLE_MS: u64 = 300_000;
const SYN_IDLE_MS: u64 = 30_000;
const FIN_LINGER_MS: u64 = 10_000;
const UDP_IDLE_MS: u64 = 60_000;
/// 记日志的新映射最多这么多条（之后只计数）
const LOG_MAX: u64 = 32;

const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMP: u8 = 1;

#[derive(Clone)]
struct Map {
    proto: u8,
    pod: [u8; 4],
    pod_port: u16,
    dst: [u8; 4],
    dst_port: u16,
    nat_port: u16,
    last: u64,
    /// TCP：看到 SYN-ACK 了（建立了）、两个方向的 FIN、RST 的时刻
    established: bool,
    fin_out: bool,
    fin_in: bool,
    closed_at: u64,
    /// Pod 的命名空间的 MAC（回来的包发给它）
    pod_mac: [u8; 6],
    /// 网关（节点在 Pod 网络上的地址）的 MAC：回来的包的源 MAC
    gw_mac: [u8; 6],
}

#[derive(Default)]
struct Nat {
    maps: Vec<Map>,
    by_port: BTreeMap<(u8, u16), usize>,
    next: u16,
    /// 上联网卡那边网关的 MAC（从收到的包里学）
    uplink_gw: Option<[u8; 6]>,
    /// Pod 的出站白名单（Pod 地址 → NetworkPolicy 的 egress 列表；没有的不受约束）
    policies: BTreeMap<[u8; 4], String>,
    logged: u64,
    out_pkts: u64,
    in_pkts: u64,
    denied: u64,
}

static mut NAT: Option<Nat> = None;

fn nat() -> &'static mut Nat {
    unsafe {
        let n = &mut *core::ptr::addr_of_mut!(NAT);
        n.get_or_insert_with(|| Nat {
            next: PORT_LO,
            ..Nat::default()
        })
    }
}

/// Pod 的出站白名单（NetworkPolicy 的 egress，RUN 的 `egress=`）：容器开始时设、结束时清
pub fn set_policy(pod: [u8; 4], list: Option<String>) {
    match list {
        Some(l) => {
            nat().policies.insert(pod, l);
        }
        None => {
            nat().policies.remove(&pod);
        }
    }
}

fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn wr16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}

fn sum(mut acc: u32, data: &[u8]) -> u32 {
    let mut i = 0;
    while i + 1 < data.len() {
        acc += u32::from(u16::from_be_bytes([data[i], data[i + 1]]));
        i += 2;
    }
    if i < data.len() {
        acc += u32::from(data[i]) << 8;
    }
    acc
}

fn fold(mut acc: u32) -> u16 {
    while acc >> 16 != 0 {
        acc = (acc & 0xffff) + (acc >> 16);
    }
    !(acc as u16)
}

/// 重算 IPv4 头和 TCP / UDP / ICMP 的校验和（`ip` 是从 IPv4 头开始的包）
fn fix_checksums(ip: &mut [u8]) {
    let ihl = ((ip[0] & 0xf) as usize) * 4;
    let total = (rd16(ip, 2) as usize).min(ip.len());
    wr16(ip, 10, 0);
    let c = fold(sum(0, &ip[..ihl]));
    wr16(ip, 10, c);
    let proto = ip[9];
    let (src, dst) = (
        [ip[12], ip[13], ip[14], ip[15]],
        [ip[16], ip[17], ip[18], ip[19]],
    );
    let seg = &mut ip[ihl..total];
    let off = match proto {
        TCP if seg.len() >= 20 => 16,
        UDP if seg.len() >= 8 => {
            // UDP 的校验和 0 表示没算：保持不算
            if rd16(seg, 6) == 0 {
                return;
            }
            6
        }
        ICMP if seg.len() >= 8 => {
            wr16(seg, 2, 0);
            let c = fold(sum(0, seg));
            wr16(seg, 2, c);
            return;
        }
        _ => return,
    };
    wr16(seg, off, 0);
    let mut acc = sum(0, &src);
    acc = sum(acc, &dst);
    acc += u32::from(proto);
    acc += seg.len() as u32;
    let mut c = fold(sum(acc, seg));
    if proto == UDP && c == 0 {
        c = 0xffff;
    }
    wr16(seg, off, c);
}

/// 发往这个地址的包算不算集群外的（Pod 网络、回环、链路本地、组播以外的）
pub fn external(dst: [u8; 4]) -> bool {
    !(dst[0] == 10 && dst[1] == 244)
        && dst[0] != 127
        && !(dst[0] == 169 && dst[1] == 254)
        && dst[0] < 224
        && dst != [0, 0, 0, 0]
}

/// 端口 / 标识符：TCP、UDP 是端口，ICMP 回显是标识符
fn ports(proto: u8, l4: &[u8]) -> Option<(u16, u16)> {
    match proto {
        TCP | UDP if l4.len() >= 8 => Some((rd16(l4, 0), rd16(l4, 2))),
        // 只转回显请求（8）和回显回答（0）
        ICMP if l4.len() >= 8 && (l4[0] == 8 || l4[0] == 0) => Some((rd16(l4, 4), 0)),
        _ => None,
    }
}

impl Nat {
    fn alloc_port(&mut self, proto: u8) -> Option<u16> {
        for _ in 0..=(PORT_HI - PORT_LO) {
            let p = self.next;
            self.next = if self.next >= PORT_HI {
                PORT_LO
            } else {
                self.next + 1
            };
            if !self.by_port.contains_key(&(proto, p)) {
                return Some(p);
            }
        }
        None
    }

    fn expire(&mut self, now: u64) {
        let before = self.maps.len();
        self.maps.retain(|m| {
            let idle = now.saturating_sub(m.last);
            match m.proto {
                TCP if m.closed_at != 0 => now.saturating_sub(m.closed_at) < FIN_LINGER_MS,
                TCP if !m.established => idle < SYN_IDLE_MS,
                TCP => idle < TCP_IDLE_MS,
                _ => idle < UDP_IDLE_MS,
            }
        });
        if self.maps.len() != before {
            self.by_port = self
                .maps
                .iter()
                .enumerate()
                .map(|(i, m)| ((m.proto, m.nat_port), i))
                .collect();
        }
    }
}

/// 给 Pod 回一个 TCP RST（策略不允许的连接）：交给它的命名空间
fn reset_to_pod(frame: &[u8], ihl: usize) {
    let ip = &frame[14..];
    let l4 = &ip[ihl..];
    if l4.len() < 20 || l4[13] & 0x04 != 0 {
        return;
    }
    let seq = u32::from_be_bytes([l4[4], l4[5], l4[6], l4[7]]);
    let payload = (rd16(ip, 2) as usize).saturating_sub(ihl + ((l4[12] >> 4) as usize) * 4);
    let syn_fin = u32::from(l4[13] & 0x03 != 0);
    let mut f = Vec::with_capacity(54);
    f.extend_from_slice(&frame[6..12]); // 目的 MAC：Pod
    f.extend_from_slice(&frame[0..6]); // 源 MAC：网关
    f.extend_from_slice(&[0x08, 0x00]);
    let mut h = [0u8; 40];
    h[0] = 0x45;
    wr16(&mut h, 2, 40);
    h[8] = 64;
    h[9] = TCP;
    h[12..16].copy_from_slice(&ip[16..20]);
    h[16..20].copy_from_slice(&ip[12..16]);
    wr16(&mut h, 20, rd16(l4, 2));
    wr16(&mut h, 22, rd16(l4, 0));
    h[28..32].copy_from_slice(&seq.wrapping_add(payload as u32 + syn_fin).to_be_bytes());
    h[32] = 5 << 4;
    h[33] = 0x14; // RST | ACK
    fix_checksums(&mut h);
    f.extend_from_slice(&h);
    if let Some(pn) = crate::podnet::get() {
        pn.inject([ip[12], ip[13], ip[14], ip[15]], f);
    }
}

/// 网桥上 Pod 命名空间发出的一帧：发往集群外的 IPv4 包在这里转出去，返回 true（帧被拿走了）
pub fn outbound(frame: &[u8]) -> bool {
    if frame.len() < 34 || rd16(frame, 12) != 0x0800 {
        return false;
    }
    let ip = &frame[14..];
    let ihl = ((ip[0] & 0xf) as usize) * 4;
    if ip[0] >> 4 != 4 || ihl < 20 || ip.len() < ihl + 8 {
        return false;
    }
    let dst = [ip[16], ip[17], ip[18], ip[19]];
    if !external(dst) {
        return false;
    }
    let src = [ip[12], ip[13], ip[14], ip[15]];
    let proto = ip[9];
    let Some((sport, dport)) = ports(proto, &ip[ihl..]) else {
        return true; // 别的协议、分片：丢掉
    };
    let Some(net) = crate::net::get() else {
        return true;
    };
    let Some(up_ip) = net.ip else {
        return true;
    };
    let now = crate::clock::millis();
    let n = nat();
    n.expire(now);
    let key = |m: &Map| {
        m.proto == proto
            && m.pod == src
            && m.pod_port == sport
            && m.dst == dst
            && (proto == ICMP || m.dst_port == dport)
    };
    let i = match n.maps.iter().position(key) {
        Some(i) => i,
        None => {
            // 新的流：先看 NetworkPolicy 的出站规则
            if let Some(list) = n.policies.get(&src) {
                let port = if proto == ICMP { 0 } else { dport };
                let pname = match proto {
                    TCP => "tcp",
                    UDP => "udp",
                    _ => "icmp",
                };
                if !ak_proto::policy::allows_p(list, dst, port, pname) {
                    n.denied += 1;
                    if n.logged < LOG_MAX {
                        n.logged += 1;
                        crate::println!(
                            "[nat]  pod {}.{}.{}.{} -> {}.{}.{}.{}:{dport} denied by NetworkPolicy egress",
                            src[0], src[1], src[2], src[3], dst[0], dst[1], dst[2], dst[3]
                        );
                    }
                    if proto == TCP {
                        reset_to_pod(frame, ihl);
                    }
                    return true;
                }
            }
            // TCP 只从 SYN 开始建映射（中途的包是已经去掉的旧连接的）
            if proto == TCP && ip[ihl + 13] & 0x12 != 0x02 {
                return true;
            }
            let Some(p) = n.alloc_port(proto) else {
                return true;
            };
            let mut pod_mac = [0u8; 6];
            pod_mac.copy_from_slice(&frame[6..12]);
            let mut gw_mac = [0u8; 6];
            gw_mac.copy_from_slice(&frame[0..6]);
            n.maps.push(Map {
                proto,
                pod: src,
                pod_port: sport,
                dst,
                dst_port: dport,
                nat_port: p,
                last: now,
                established: false,
                fin_out: false,
                fin_in: false,
                closed_at: 0,
                pod_mac,
                gw_mac,
            });
            let i = n.maps.len() - 1;
            n.by_port.insert((proto, p), i);
            if n.logged < LOG_MAX {
                n.logged += 1;
                let up = up_ip.octets();
                crate::println!(
                    "[nat]  pod {}.{}.{}.{}:{sport} -> {}.{}.{}.{}:{dport} {} via {}.{}.{}.{}:{p}",
                    src[0],
                    src[1],
                    src[2],
                    src[3],
                    dst[0],
                    dst[1],
                    dst[2],
                    dst[3],
                    match proto {
                        TCP => "tcp",
                        UDP => "udp",
                        _ => "icmp",
                    },
                    up[0],
                    up[1],
                    up[2],
                    up[3]
                );
            }
            i
        }
    };
    let m = &mut n.maps[i];
    m.last = now;
    if proto == TCP {
        let fl = ip[ihl + 13];
        if fl & 0x01 != 0 {
            m.fin_out = true;
        }
        if (fl & 0x04 != 0 || (m.fin_out && m.fin_in)) && m.closed_at == 0 {
            m.closed_at = now;
        }
    }
    let nat_port = m.nat_port;
    // 改写：源地址 → 上联地址，源端口（ICMP 的标识符）→ 映射的端口；以太网头换成上联网卡的
    let mut out = Vec::with_capacity(frame.len());
    out.extend_from_slice(&n.uplink_gw.unwrap_or([0xff; 6]));
    out.extend_from_slice(&net.mac());
    out.extend_from_slice(&[0x08, 0x00]);
    out.extend_from_slice(ip);
    let ipo = &mut out[14..];
    ipo[12..16].copy_from_slice(&up_ip.octets());
    match proto {
        ICMP => wr16(&mut ipo[ihl..], 4, nat_port),
        _ => wr16(&mut ipo[ihl..], 0, nat_port),
    }
    fix_checksums(ipo);
    n.out_pkts += 1;
    net.send_raw(&out);
    true
}

static UPLINK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 节点有没有能用的上联网卡（拿到了地址）：没有时集群外的 TCP 连接经控制面转（linuxrelay.rs）
pub fn has_uplink() -> bool {
    UPLINK.load(core::sync::atomic::Ordering::Relaxed) != 0
}

/// Pod 的 NetworkPolicy 出站规则允不允许连 `dst:port`（经控制面转的连接用；不允许的记一笔日志）
pub fn allowed(pod: [u8; 4], dst: [u8; 4], port: u16, tcp: bool) -> bool {
    let n = nat();
    let Some(list) = n.policies.get(&pod) else {
        return true;
    };
    if ak_proto::policy::allows_p(list, dst, port, if tcp { "tcp" } else { "udp" }) {
        return true;
    }
    n.denied += 1;
    if n.logged < LOG_MAX {
        n.logged += 1;
        crate::println!(
            "[nat]  pod {}.{}.{}.{} -> {}.{}.{}.{}:{port} {} denied by NetworkPolicy egress",
            pod[0],
            pod[1],
            pod[2],
            pod[3],
            dst[0],
            dst[1],
            dst[2],
            dst[3],
            if tcp { "tcp" } else { "udp" }
        );
    }
    false
}

/// 上联网卡拿到 / 丢了地址（net.rs 的 DHCP）：(地址, 网关)
pub fn set_uplink(ip: Option<[u8; 4]>, router: Option<[u8; 4]>) {
    let v = match ip {
        Some(a) => {
            (u64::from(u32::from_be_bytes(a)) << 32)
                | u64::from(u32::from_be_bytes(router.unwrap_or([0; 4])))
        }
        None => 0,
    };
    UPLINK.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// 上联网卡收到的一帧：是 NAT 映射的回包就改回 Pod 的地址、交给 Pod 的命名空间，返回 true。
/// 顺便从发给节点的包里学网关的 MAC。
pub fn inbound(frame: &[u8]) -> bool {
    let v = UPLINK.load(core::sync::atomic::Ordering::Relaxed);
    if v == 0 {
        return false;
    }
    let up_ip = Some(((v >> 32) as u32).to_be_bytes());
    let router = Some((v as u32).to_be_bytes()).filter(|r| *r != [0; 4]);
    if frame.len() < 34 || rd16(frame, 12) != 0x0800 {
        return false;
    }
    let ip = &frame[14..];
    let ihl = ((ip[0] & 0xf) as usize) * 4;
    if ip[0] >> 4 != 4 || ihl < 20 || ip.len() < ihl + 8 {
        return false;
    }
    let n = nat();
    let src = [ip[12], ip[13], ip[14], ip[15]];
    // 网关的 MAC：网关自己发来的包，或者别的网段来的包（经网关转过来的）
    if Some(src) == router || up_ip.is_some_and(|u| u[..3] != src[..3]) {
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&frame[6..12]);
        n.uplink_gw = Some(mac);
    }
    if Some([ip[16], ip[17], ip[18], ip[19]]) != up_ip || n.maps.is_empty() {
        return false;
    }
    let proto = ip[9];
    let Some((sport, dport)) = ports(proto, &ip[ihl..]) else {
        return false;
    };
    let nat_port = if proto == ICMP { sport } else { dport };
    if !(PORT_LO..=PORT_HI).contains(&nat_port) {
        return false;
    }
    let Some(&i) = n.by_port.get(&(proto, nat_port)) else {
        return false;
    };
    let now = crate::clock::millis();
    let m = &mut n.maps[i];
    if m.dst != src || (proto != ICMP && m.dst_port != sport) {
        return false;
    }
    m.last = now;
    if proto == TCP {
        let fl = ip[ihl + 13];
        if fl & 0x12 == 0x12 {
            m.established = true;
        }
        if fl & 0x01 != 0 {
            m.fin_in = true;
        }
        if (fl & 0x04 != 0 || (m.fin_out && m.fin_in)) && m.closed_at == 0 {
            m.closed_at = now;
        }
    }
    let (pod, pod_port, pod_mac, gw_mac) = (m.pod, m.pod_port, m.pod_mac, m.gw_mac);
    let mut f = Vec::with_capacity(frame.len());
    f.extend_from_slice(&pod_mac);
    f.extend_from_slice(&gw_mac);
    f.extend_from_slice(&[0x08, 0x00]);
    f.extend_from_slice(ip);
    let ipo = &mut f[14..];
    ipo[16..20].copy_from_slice(&pod);
    match proto {
        ICMP => wr16(&mut ipo[ihl..], 4, pod_port),
        _ => wr16(&mut ipo[ihl..], 2, pod_port),
    }
    fix_checksums(ipo);
    n.in_pkts += 1;
    if let Some(pn) = crate::podnet::get() {
        pn.inject(pod, f);
    }
    true
}
