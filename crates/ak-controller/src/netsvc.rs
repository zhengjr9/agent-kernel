//! 集群网络服务：集群 DNS、发往 ClusterIP 的 HTTP（相当于 kube-proxy）、HTTPS 出站。
//!
//! **集群 DNS**（`akd --dns 0.0.0.0:5353`，相当于 CoreDNS）：UDP 和 TCP（同一个端口；TCP 按 RFC 1035 每条消息前面
//! 带两字节长度，一条连接上可以连着问）。UDP 回答超过 512 字节（查询里带 EDNS 时按它声明的大小，最多 4096）时
//! 只回问题段并置 TC 位，客户端改用 TCP 拿完整的回答；上游的 UDP 回答被截断时也改用 TCP 去问上游。
//! - A：`<svc>.<ns>.svc.cluster.local` → Service 的 ClusterIP；无头服务（`clusterIP: None`）→ 后端里
//!   正在运行的 Pod 的 IP；`<pod>.<svc>.<ns>.svc.cluster.local` → 那个 Pod 的 IP（StatefulSet 的固定名字）；
//!   `a-b-c-d.<ns>.pod.cluster.local` → a.b.c.d（这个命名空间里有 Pod 用这个地址时）；
//!   `kubernetes.default.svc.cluster.local` → 10.96.0.1（API 服务器）；
//!   `<svc>.<ns>.svc.clusterset.local` → 多集群服务的虚拟 IP（ServiceImport 的 `spec.ips`，见 `mcs.rs`）；
//! - SRV：`_<端口名>._<协议>.<svc>.<ns>.svc.cluster.local` → 这个命名端口（目标是 Service 的名字，
//!   无头服务是每个后端 Pod），`<svc>.<ns>.svc.cluster.local` 的 SRV 列出所有端口；附加段带目标的 A 记录；
//! - PTR：`d.c.b.a.in-addr.arpa` → ClusterIP 反查 Service 名字，Pod IP 反查 `a-b-c-d.<ns>.pod.cluster.local`；
//! - AAAA（双栈，见 `dualstack.rs`）：Service 的 IPv6 ClusterIP、无头服务后端和 Pod 的 IPv6 地址；
//!   `ip6.arpa` 的 PTR 反查 IPv6 的 ClusterIP 和 Pod 地址；只有 IPv6 的 Service 没有 A 记录；
//! - 其他类型（和没有 IPv6 地址的名字的 AAAA）：名字存在时回空答案；
//! - 其他名字转发给上游 DNS（`--dns-upstream`，默认取 `/etc/resolv.conf` 的第一个 nameserver），
//!   结果按记录的 TTL 缓存（最多 5 分钟，没有记录的否定回答缓存 10 秒）。
//!
//! 节点在 WELCOME 里拿到 DNS 端口（`dns=`），和控制面同一个地址。Agent 的 `http` 工具按 k8s 的 search
//! 规则补全短名（`web` → `web.<ns>.svc.cluster.local`）。
//!
//! **ClusterIP**：Agent 的 `http` 工具发往 Service 段（10.96.0.0/16）的请求经链路交给控制面（`HTTP mode=service`），
//! 控制面按 ClusterIP 和端口找到 Service，像 `call` 一样用后端 Deployment 的模板起一个一次性 Pod：
//! 请求体在 `REQUEST`，方法和路径在 `REQUEST_METHOD`、`REQUEST_PATH`，Pod 的输出就是响应体（200），
//! Pod 失败是 502。集群外的客户端用 `…/services/<名>/proxy/<路径>`（`kubectl get --raw`）走同一条路。
//!
//! **HTTPS 出站**（`HTTP mode=egress`）：节点内核里没有 TLS，`https://` 的请求由控制面代发：rustls 做 TLS，
//! 证书按 Mozilla 根证书（webpki-roots）校验，`--egress-ca` 可以再加信任的 CA。
use crate::state::State;
use crate::Shared;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

/// API 服务器的 ClusterIP（`kubernetes.default`）。
pub const API_CLUSTER_IP: [u8; 4] = [10, 96, 0, 1];
const TTL: u32 = 5;
const MAX_BODY: usize = 96 * 1024;

/// `a-b-c-d` → 地址
fn dashed_ip(s: &str) -> Option<[u8; 4]> {
    ak_proto::dns::parse_ipv4(&s.replace('-', "."))
}

fn pod_ip_namespaces(s: &State, ip: [u8; 4]) -> Vec<String> {
    let want = format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
    let mut v: Vec<String> = s
        .tasks
        .values()
        .filter(|t| {
            t.phase == crate::state::Phase::Running && t.pod_ip.as_deref() == Some(want.as_str())
        })
        .map(|t| t.meta.namespace.clone())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// 按集群状态解析名字。Some(Ok(地址)) / Some(Err(NXDOMAIN)) / None（不是集群域名）。
pub fn cluster_lookup(s: &State, name: &str) -> Option<Result<Vec<[u8; 4]>, ()>> {
    // 多集群服务：`<svc>.<ns>.svc.clusterset.local` → ServiceImport 的虚拟 IP（见 mcs.rs）
    if let Some(r) = crate::mcs::clusterset_lookup(s, name) {
        return Some(r);
    }
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    if let Some(rest) = n.strip_suffix(".pod.cluster.local") {
        // Pod 的 A 记录（CoreDNS 的 pods verified）：这个命名空间里真有 Pod 用这个地址
        let (ip, ns) = rest.split_once('.')?;
        return Some(
            dashed_ip(ip)
                .filter(|ip| pod_ip_namespaces(s, *ip).iter().any(|n| n == ns))
                .map(|ip| vec![ip])
                .ok_or(()),
        );
    }
    let rest = n.strip_suffix(".svc.cluster.local")?;
    let parts: Vec<&str> = rest.split('.').collect();
    let ip = |s: &str| ak_proto::dns::parse_ipv4(s);
    Some(match parts.as_slice() {
        ["kubernetes", "default"] => Ok(vec![API_CLUSTER_IP]),
        [svc, ns] => match s.services.get(&(ns.to_string(), svc.to_string())) {
            None => Err(()),
            // ExternalName：名字存在、只有 CNAME（见 external_target）
            Some(sv) if sv.external_name.is_some() => Ok(vec![]),
            // 只有 IPv6 的 Service（`ipFamilies: [IPv6]`）：名字存在，没有 A 记录
            Some(sv) if !sv.net.has(crate::dualstack::Family::V4) => Ok(vec![]),
            Some(sv) => match &sv.cluster_ip {
                // 双栈：IPv4 的 ClusterIP（主地址族是 IPv6 时是第二个地址）
                Some(_) => Ok(crate::dualstack::cluster_ips(sv)
                    .iter()
                    .filter_map(|c| ip(c))
                    .collect()),
                None => {
                    // 无头服务：选择器选中的、正在运行的 Pod
                    let ips: Vec<[u8; 4]> = s
                        .tasks
                        .values()
                        .filter(|t| {
                            t.meta.namespace == *ns
                                && t.phase == crate::state::Phase::Running
                                && selected(sv, t)
                        })
                        .filter_map(|t| t.pod_ip.as_deref().or(t.host_ip.as_deref()).and_then(ip))
                        .collect();
                    if ips.is_empty() {
                        Err(())
                    } else {
                        Ok(ips)
                    }
                }
            },
        },
        [pod, svc, ns] if s.services.contains_key(&(ns.to_string(), svc.to_string())) => s
            .find_pod(ns, pod)
            .and_then(|id| s.tasks.get(&id))
            .and_then(|t| t.pod_ip.as_deref().or(t.host_ip.as_deref()).and_then(ip))
            .map(|a| vec![a])
            .ok_or(()),
        _ => Err(()),
    })
}

/// `<svc>.<ns>.svc.cluster.local` 是 ExternalName Service 时返回它指向的名字。
pub fn external_target(s: &State, name: &str) -> Option<String> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rest = n.strip_suffix(".svc.cluster.local")?;
    let (svc, ns) = rest.split_once('.')?;
    if ns.contains('.') {
        return None;
    }
    s.services
        .get(&(ns.to_string(), svc.to_string()))?
        .external_name
        .clone()
}

/// 解析 CNAME 的目标（最多跟 4 层，防止 ExternalName 互相指向）：集群名字查集群状态，别的名字用本机解析器。
fn resolve_target(st: &Shared, target: &str, depth: u8) -> Vec<(String, [u8; 4])> {
    if depth > 4 {
        return Vec::new();
    }
    let (next, local) = {
        let s = st.lock().unwrap();
        (external_target(&s, target), cluster_lookup(&s, target))
    };
    if let Some(n) = next {
        return resolve_target(st, &n, depth + 1);
    }
    match local {
        Some(Ok(ips)) => ips.into_iter().map(|ip| (target.to_string(), ip)).collect(),
        Some(Err(())) => Vec::new(),
        None => {
            use std::net::ToSocketAddrs;
            (target, 0)
                .to_socket_addrs()
                .map(|it| {
                    let mut v: Vec<(String, [u8; 4])> = Vec::new();
                    for a in it {
                        if let std::net::IpAddr::V4(ip) = a.ip() {
                            if !v.iter().any(|(_, x)| *x == ip.octets()) {
                                v.push((target.to_string(), ip.octets()));
                            }
                        }
                    }
                    v
                })
                .unwrap_or_default()
        }
    }
}

/// 节点自己没有上联网卡（只有 Pod 网卡、链路走串口）时，agent 经控制面解析名字（RESOLVE）。
/// 集群里的名字按 Pod 的命名空间补全；别的名字用控制面所在机器的解析器。
pub fn resolve_for_node(s: &State, name: &str, ns: &str) -> Result<[u8; 4], String> {
    if let Some(ip) = ak_proto::dns::parse_ipv4(name) {
        return Ok(ip);
    }
    for c in ak_proto::dns::candidates(name, ns) {
        if let Some(t) = external_target(s, &c) {
            // ExternalName：再解析一次目标（目标是集群名字时查集群状态）
            if let Some(Ok(ips)) = cluster_lookup(s, &t) {
                if let Some(ip) = ips.first() {
                    return Ok(*ip);
                }
            }
            return resolve_for_node(s, &t, ns);
        }
        if let Some(Ok(ips)) = cluster_lookup(s, &c) {
            if let Some(ip) = ips.first() {
                return Ok(*ip);
            }
        }
    }
    use std::net::ToSocketAddrs;
    (name, 0)
        .to_socket_addrs()
        .map_err(|_| format!("{name}: no such host"))?
        .find_map(|a| match a.ip() {
            std::net::IpAddr::V4(v) => Some(v.octets()),
            _ => None,
        })
        .ok_or_else(|| format!("{name}: no such host"))
}

fn upstream_from_resolv_conf() -> Option<SocketAddr> {
    let text = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|a| a.trim().parse::<std::net::IpAddr>().ok())
        .find(|a| a.is_ipv4())
        .map(|a| SocketAddr::new(a, 53))
}

/// SRV：`_<端口名>._<协议>.<svc>.<ns>.svc.cluster.local`，或者 `<svc>.<ns>.svc.cluster.local`（所有端口）。
/// 返回 (应答, 附加的 A 记录)；None 是名字不存在。
pub fn srv_lookup(s: &State, name: &str) -> Option<(Vec<Record>, Vec<(String, [u8; 4])>)> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rest = n.strip_suffix(".svc.cluster.local")?;
    let parts: Vec<&str> = rest.split('.').collect();
    let (port_name, proto, svc, ns) = match parts.as_slice() {
        [p, pr, svc, ns] if p.starts_with('_') && pr.starts_with('_') => {
            (Some(&p[1..]), Some(pr[1..].to_ascii_uppercase()), *svc, *ns)
        }
        [svc, ns] => (None, None, *svc, *ns),
        _ => return None,
    };
    let sv = s.services.get(&(ns.to_string(), svc.to_string()))?;
    let ports: Vec<&crate::k8s::ServicePort> = sv
        .ports
        .iter()
        .filter(|p| !p.name.is_empty() || port_name.is_none())
        .filter(|p| port_name.is_none_or(|w| p.name == w))
        .filter(|p| {
            proto
                .as_deref()
                .is_none_or(|w| p.protocol.eq_ignore_ascii_case(w))
        })
        .collect();
    if ports.is_empty() && port_name.is_some() {
        return None;
    }
    let svc_name = format!("{svc}.{ns}.svc.cluster.local");
    let mut answers = Vec::new();
    let mut extra = Vec::new();
    let ip = |x: &str| ak_proto::dns::parse_ipv4(x);
    match &sv.cluster_ip {
        Some(c) => {
            for p in &ports {
                answers.push(Record::Srv {
                    priority: 0,
                    weight: 100,
                    port: p.port as u16,
                    target: svc_name.clone(),
                });
            }
            if let Some(a) = ip(c) {
                extra.push((svc_name, a));
            }
        }
        None => {
            // 无头服务：每个后端 Pod 一条，目标是 `<pod>.<svc>.<ns>.svc.cluster.local`
            for t in s.tasks.values().filter(|t| {
                t.meta.namespace == ns && t.phase == crate::state::Phase::Running && selected(sv, t)
            }) {
                let Some(a) = t.pod_ip.as_deref().or(t.host_ip.as_deref()).and_then(ip) else {
                    continue;
                };
                let target = format!("{}.{svc_name}", t.meta.name);
                for p in &ports {
                    answers.push(Record::Srv {
                        priority: 0,
                        weight: 100,
                        port: p.target as u16,
                        target: target.clone(),
                    });
                }
                extra.push((target, a));
            }
        }
    }
    Some((answers, extra))
}

/// PTR：`d.c.b.a.in-addr.arpa` → ClusterIP 的 Service 名字，或者 Pod IP 的 `a-b-c-d.<ns>.pod.cluster.local`。
/// None 是不归集群管的地址（转发上游），Some(vec![]) 是集群地址但没有对应的名字。
pub fn ptr_lookup(s: &State, name: &str) -> Option<Vec<Record>> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rev = n.strip_suffix(".in-addr.arpa")?;
    let o: Vec<&str> = rev.split('.').collect();
    let [d, c, b, a] = o.as_slice() else {
        return None;
    };
    let ip = ak_proto::dns::parse_ipv4(&format!("{a}.{b}.{c}.{d}"))?;
    let text = format!("{a}.{b}.{c}.{d}");
    if ak_proto::dns::is_service_ip(ip) {
        if ip == API_CLUSTER_IP {
            return Some(vec![Record::Ptr(
                "kubernetes.default.svc.cluster.local".into(),
            )]);
        }
        return Some(
            s.services
                .values()
                .filter(|sv| sv.cluster_ip.as_deref() == Some(text.as_str()))
                .map(|sv| {
                    Record::Ptr(format!(
                        "{}.{}.svc.cluster.local",
                        sv.meta.name, sv.meta.namespace
                    ))
                })
                .collect(),
        );
    }
    if ak_proto::dns::is_pod_ip(ip) {
        return Some(
            pod_ip_namespaces(s, ip)
                .into_iter()
                .map(|ns| Record::Ptr(format!("{a}-{b}-{c}-{d}.{ns}.pod.cluster.local")))
                .collect(),
        );
    }
    None
}

/// 上游 DNS 的结果缓存：(名字, 类型) → (响应, 过期时间)。
static CACHE: std::sync::Mutex<
    Option<std::collections::HashMap<(String, u16), (Vec<u8>, std::time::Instant)>>,
> = std::sync::Mutex::new(None);

fn cached(name: &str, ty: u16, q: &[u8]) -> Option<Vec<u8>> {
    let mut c = CACHE.lock().unwrap();
    let m = c.get_or_insert_with(Default::default);
    let key = (name.to_ascii_lowercase(), ty);
    match m.get(&key) {
        Some((r, until)) if *until > std::time::Instant::now() => {
            let mut r = r.clone();
            // 换成这次查询的 id
            r[..2].copy_from_slice(q.get(..2)?);
            Some(r)
        }
        Some(_) => {
            m.remove(&key);
            None
        }
        None => None,
    }
}

fn remember(name: &str, ty: u16, r: &[u8]) {
    if r.len() < 12 {
        return;
    }
    let rcode = r[3] & 0x0f;
    if rcode != ak_proto::dns::NOERROR && rcode != ak_proto::dns::NXDOMAIN {
        return;
    }
    let secs = match ak_proto::dns::min_ttl(r) {
        Some(t) => u64::from(t).min(300),
        None => 10,
    };
    if secs == 0 {
        return;
    }
    let mut c = CACHE.lock().unwrap();
    let m = c.get_or_insert_with(Default::default);
    if m.len() > 4096 {
        m.clear();
    }
    m.insert(
        (name.to_ascii_lowercase(), ty),
        (
            r.to_vec(),
            std::time::Instant::now() + Duration::from_secs(secs),
        ),
    );
}

use ak_proto::dns::Record;

/// 回答一个查询（集群名字自己答，其他转发上游）。
pub fn answer(st: &Shared, q: &[u8], upstream: Option<SocketAddr>) -> Option<Vec<u8>> {
    use ak_proto::dns::{response_records, NOERROR, NXDOMAIN, TYPE_PTR, TYPE_SRV};
    let (_, name, ty) = ak_proto::dns::parse_query(q)?;
    let ext = {
        let s = st.lock().unwrap();
        external_target(&s, &name)
    };
    if let Some(target) = ext {
        // ExternalName：CNAME，A 查询再附上目标的地址（和 CoreDNS 一样）
        let mut recs = vec![ak_proto::dns::Record::Cname(target.clone())];
        if ty == ak_proto::dns::TYPE_A {
            recs.extend(
                resolve_target(st, &target, 0)
                    .into_iter()
                    .map(|(n, ip)| ak_proto::dns::Record::NamedA(n, ip)),
            );
        }
        return response_records(q, NOERROR, &recs, &[], TTL);
    }
    if ty == TYPE_SRV {
        let s = st.lock().unwrap();
        // clusterset 名字的 SRV 见 mcs.rs
        if let Some(r) = srv_lookup(&s, &name).or_else(|| crate::mcs::clusterset_srv(&s, &name)) {
            return response_records(q, NOERROR, &r.0, &r.1, TTL);
        }
    }
    if ty == TYPE_PTR {
        let s = st.lock().unwrap();
        // IPv4 的 in-addr.arpa 和 IPv6 的 ip6.arpa（双栈的 ClusterIP 和 Pod 地址）
        if let Some(r) = ptr_lookup(&s, &name).or_else(|| crate::dualstack::ptr6_lookup(&s, &name))
        {
            let code = if r.is_empty() { NXDOMAIN } else { NOERROR };
            return response_records(q, code, &r, &[], TTL);
        }
    }
    if ty == ak_proto::dns::TYPE_AAAA {
        // 双栈：Service 的 IPv6 ClusterIP、无头服务的后端和 Pod 的 IPv6 地址
        let s = st.lock().unwrap();
        if let Some(ips) = crate::dualstack::aaaa_lookup(&s, &name) {
            let recs: Vec<Record> = ips.into_iter().map(Record::Aaaa).collect();
            return response_records(q, NOERROR, &recs, &[], TTL);
        }
    }
    let local = {
        let s = st.lock().unwrap();
        cluster_lookup(&s, &name)
    };
    match local {
        Some(Ok(ips)) if ty == ak_proto::dns::TYPE_A => {
            ak_proto::dns::response(q, ak_proto::dns::NOERROR, &ips, TTL)
        }
        // 集群名字的其他记录类型：名字存在，但没有这种记录
        Some(Ok(_)) => ak_proto::dns::response(q, ak_proto::dns::NOERROR, &[], TTL),
        Some(Err(())) => ak_proto::dns::response(q, ak_proto::dns::NXDOMAIN, &[], TTL),
        None => {
            if let Some(r) = cached(&name, ty, q) {
                return Some(r);
            }
            let Some(up) = upstream else {
                return ak_proto::dns::response(q, ak_proto::dns::SERVFAIL, &[], 0);
            };
            match forward(q, up) {
                Some(r) => {
                    remember(&name, ty, &r);
                    Some(r)
                }
                None => ak_proto::dns::response(q, ak_proto::dns::SERVFAIL, &[], 0),
            }
        }
    }
}

fn forward(q: &[u8], up: SocketAddr) -> Option<Vec<u8>> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    s.send_to(q, up).ok()?;
    let mut buf = [0u8; 1500];
    let (n, _) = s.recv_from(&mut buf).ok()?;
    // id 对得上才转回去
    let r = (buf.get(..2) == q.get(..2)).then(|| buf[..n].to_vec())?;
    // 上游的 UDP 回答被截断（TC 位）：改用 TCP 再问一次
    if r.get(2).is_some_and(|b| b & 0x02 != 0) {
        if let Some(full) = forward_tcp(q, up) {
            return Some(full);
        }
    }
    Some(r)
}

fn forward_tcp(q: &[u8], up: SocketAddr) -> Option<Vec<u8>> {
    let mut c = TcpStream::connect_timeout(&up, Duration::from_secs(2)).ok()?;
    c.set_read_timeout(Some(Duration::from_secs(3))).ok();
    write_msg(&mut c, q).ok()?;
    let r = read_msg(&mut c).ok()??;
    (r.get(..2) == q.get(..2)).then_some(r)
}

fn write_msg(w: &mut impl Write, m: &[u8]) -> std::io::Result<()> {
    let mut out = (m.len() as u16).to_be_bytes().to_vec();
    out.extend_from_slice(m);
    w.write_all(&out)
}

/// 读一条带两字节长度的 DNS 消息；对方关了连接时返回 None。
fn read_msg(r: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 2];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut m = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut m)?;
    Ok(Some(m))
}

/// 问题段结束的位置（从第 12 字节起跳过名字，再加类型和类）。
fn question_end(m: &[u8]) -> Option<usize> {
    let mut i = 12;
    loop {
        let n = *m.get(i)? as usize;
        if n == 0 {
            return Some(i + 1 + 4).filter(|e| *e <= m.len());
        }
        if n & 0xC0 == 0xC0 {
            return Some(i + 2 + 4).filter(|e| *e <= m.len());
        }
        i += 1 + n;
    }
}

/// UDP 能回多大：查询带 EDNS（附加段里的 OPT 记录）时按它的“UDP 载荷大小”，否则 512。
fn udp_limit(q: &[u8]) -> usize {
    let ar = q
        .get(10..12)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .unwrap_or(0);
    if ar == 0 {
        return 512;
    }
    let Some(i) = question_end(q) else {
        return 512;
    };
    // OPT：根名字（0）、类型 41、类 = UDP 载荷大小
    match q.get(i..i + 5) {
        Some([0, 0, 41, a, b]) => (u16::from_be_bytes([*a, *b]) as usize).clamp(512, 4096),
        _ => 512,
    }
}

/// UDP 放不下：只留头部和问题段，置 TC 位，让客户端用 TCP 重问。
pub fn truncate_for_udp(q: &[u8], r: Vec<u8>) -> Vec<u8> {
    if r.len() <= udp_limit(q) {
        return r;
    }
    let Some(end) = question_end(&r) else {
        return r;
    };
    let mut t = r[..end].to_vec();
    t[2] |= 0x02;
    for b in &mut t[6..12] {
        *b = 0;
    }
    t
}

/// `--dns-upstream`（akd 启动时设一次；没设时取 `/etc/resolv.conf`）
static UPSTREAM: std::sync::OnceLock<Option<SocketAddr>> = std::sync::OnceLock::new();

pub fn set_upstream(up: Option<SocketAddr>) {
    let _ = UPSTREAM.set(up);
}

fn upstream() -> Option<SocketAddr> {
    UPSTREAM
        .get()
        .copied()
        .flatten()
        .or_else(upstream_from_resolv_conf)
}

/// 节点经链路送来的原始查询（镜像容器发给节点本地名字服务器的报文，`RESOLVE raw=`）：
/// 和集群 DNS 的端口上收到的一样回答（不管 akd 开没开 `--dns`）。`tcp` 时不按 UDP 截断；
/// `upstream_only`（`dnsPolicy: Default`）时不答集群里的名字，原样转给上游。
pub fn raw_answer(st: &Shared, q: &[u8], tcp: bool, upstream_only: bool) -> Option<Vec<u8>> {
    let r = if upstream_only {
        ak_proto::dns::parse_query(q)?;
        match upstream() {
            Some(up) => forward(q, up)
                .or_else(|| ak_proto::dns::response(q, ak_proto::dns::SERVFAIL, &[], 0))?,
            None => ak_proto::dns::response(q, ak_proto::dns::SERVFAIL, &[], 0)?,
        }
    } else {
        answer(st, q, upstream())?
    };
    Some(if tcp { r } else { truncate_for_udp(q, r) })
}

/// 集群 DNS 的 TCP 端（和 UDP 同一个端口）。
pub fn serve_dns_tcp(st: Shared, l: TcpListener, upstream: Option<SocketAddr>) {
    let upstream = upstream.or_else(upstream_from_resolv_conf);
    for c in l.incoming() {
        let Ok(mut c) = c else { continue };
        let st = st.clone();
        std::thread::spawn(move || {
            c.set_read_timeout(Some(Duration::from_secs(10))).ok();
            // 一条连接上可以连着问，空闲 10 秒或对方关掉为止
            while let Ok(Some(q)) = read_msg(&mut c) {
                let Some(r) = answer(&st, &q, upstream) else {
                    break;
                };
                if write_msg(&mut c, &r).is_err() {
                    break;
                }
            }
        });
    }
}

/// 集群 DNS 服务线程。
pub fn serve_dns(st: Shared, sock: UdpSocket, upstream: Option<SocketAddr>) {
    let upstream = upstream.or_else(upstream_from_resolv_conf);
    let sock = Arc::new(sock);
    loop {
        let mut buf = [0u8; 1500];
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let q = buf[..n].to_vec();
        let (st, sock) = (st.clone(), sock.clone());
        // 转发上游可能要等，每个查询一个线程，别堵住集群名字的查询
        std::thread::spawn(move || {
            if let Some(r) = answer(&st, &q, upstream) {
                let _ = sock.send_to(&truncate_for_udp(&q, r), from);
            }
        });
    }
}

// ------------------------------------------------------------------ ClusterIP → Service

#[derive(Clone)]
pub struct HttpReq {
    pub method: String,
    pub url: String,
    pub body: String,
}

pub fn port_of(url: &str) -> u16 {
    port_and_path(url).0
}

/// 把 URL 的端口换成 `port`（转给端点 Pod 时用端点的端口：自己监听端口的镜像容器按它转）
pub fn with_port(url: &str, port: u16) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    // IPv6 的 `[地址]:端口` 只去掉方括号后面的端口
    let host = match hostport.rfind(']') {
        Some(i) => &hostport[..=i],
        None => hostport.rsplit_once(':').map(|x| x.0).unwrap_or(hostport),
    };
    format!("{scheme}://{host}:{port}{path}")
}

fn port_and_path(url: &str) -> (u16, String) {
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let port = hostport
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
        .unwrap_or(80);
    (port, path)
}

/// 找 ClusterIP 对应的 Service：(命名空间, 名字)。
pub fn service_by_ip(s: &State, ip: &str, port: u16) -> Result<(String, String), String> {
    // 双栈：主地址和第二个地址族的地址都算（IPv6 按规范形式比较）
    let ip = &crate::dualstack::normalize(ip);
    let sv = s
        .services
        .values()
        .find(|v| crate::dualstack::cluster_ips(v).iter().any(|c| c == ip))
        .ok_or_else(|| format!("no service has cluster IP {ip} (connection refused)"))?;
    if !sv.ports.is_empty() && !sv.ports.iter().any(|p| p.port == u64::from(port)) {
        return Err(format!(
            "service {}/{} does not listen on port {port} (connection refused)",
            sv.meta.namespace, sv.meta.name
        ));
    }
    Ok((sv.meta.namespace.clone(), sv.meta.name.clone()))
}

/// 给一次发往 Service 的 HTTP 请求起一个处理它的 Pod；返回那个 Pod 的任务 id。
pub fn start_service_http(
    s: &mut State,
    ns: &str,
    svc: &str,
    req: &HttpReq,
    caller_node: &str,
    caller_task: u64,
) -> Result<u64, String> {
    let (_, path) = port_and_path(&req.url);
    let extra = vec![
        ("REQUEST_METHOD".to_string(), req.method.clone()),
        ("REQUEST_PATH".to_string(), path),
        ("REQUEST_URL".to_string(), req.url.clone()),
    ];
    let id = crate::k8s::start_call_with(s, ns, svc, &req.body, caller_node, caller_task, &extra)?;
    s.calls.get_mut(&id).unwrap().http = true;
    Ok(id)
}

// ------------------------------------------------------------------ Pod 网络、服务型 Pod

/// 第一个节点的 Pod 网段编号（`akd --pod-index-base`，默认 1）。几个集群的模拟节点在同一台机器上时
/// （`127.10.<编号>.0/24` 都在本机回环上）给每个集群一个不重叠的起点，比如多集群测试。
pub static POD_INDEX_BASE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// 节点的 Pod 网络地址：`l2` 是内核接的二层网段（10.244.0.0/16，akd 当交换机），`host` 是模拟节点
/// （127.10.0.0/16）。每个节点一个 /24：节点自己是 `.1`，节点上的 Pod 从 `.2` 到 `.254`（[`alloc_pod_ip`]）。
pub fn pod_ip(kind: &str, k: u32) -> String {
    // `l2/<名字>`、`host/<名字>`：名字区分不同的 Pod 网络（宿主机），地址段只看前半段
    let kind = kind.split('/').next().unwrap_or(kind);
    let (a, b) = if kind == "l2" { (10, 244) } else { (127, 10) };
    format!("{a}.{b}.{}.1", k.clamp(1, 254))
}

/// 节点的 Pod 网段（`10.244.3.0/24`）。
pub fn pod_cidr(node_ip: &str) -> Option<String> {
    let (net, _) = node_ip.rsplit_once('.')?;
    Some(format!("{net}.0/24"))
}

/// 给绑到 `node` 上的 Pod 分一个它自己的 IP：节点 /24 里没被没结束的 Pod 占着的最小地址。
/// 节点不在 Pod 网络里（或者地址用完了）时返回 None。
pub fn alloc_pod_ip(s: &State, node: &str) -> Option<String> {
    let base = s.nodes.get(node)?.pod_ip.clone()?;
    let (net, _) = base.rsplit_once('.')?;
    let used: std::collections::HashSet<&str> = s
        .tasks
        .values()
        .filter(|t| !t.phase.finished())
        .filter_map(|t| t.pod_ip.as_deref())
        .collect();
    (2..=254)
        .map(|h| format!("{net}.{h}"))
        .find(|ip| !used.contains(ip.as_str()))
}

/// 节点的 Pod 网段里还有没有空地址。
pub fn has_free_pod_ip(s: &State, node: &str) -> bool {
    s.nodes.get(node).is_some_and(|n| n.pod_ip.is_none()) || alloc_pod_ip(s, node).is_some()
}

/// 自己监听端口的镜像容器（`containerPort` + `image`）：端点是 Pod IP，调用方经 Pod 网络直连
pub fn image_server(t: &crate::state::Task) -> bool {
    t.spec.image.as_ref().is_some_and(|i| !i.ports.is_empty())
}

/// Service 的端点：后端 Deployment 里正在服务的 Pod，(Pod 任务 id, 节点, Pod IP, 端口)。
/// Service 的选择器选中这个 Pod（和 k8s 一样按 Pod 的标签，不管 Pod 是谁建的）。
pub fn selected(svc: &crate::k8s::Service, t: &crate::state::Task) -> bool {
    svc.external_name.is_none()
        && !svc.selector.is_empty()
        && crate::k8s::selects(&svc.selector, &t.meta.labels)
}

pub fn endpoints(
    s: &State,
    ns: &str,
    svc: &crate::k8s::Service,
) -> Vec<(u64, String, String, u16)> {
    let target = svc.ports.first().map(|p| p.target as u16);
    s.tasks
        .values()
        .filter(|t| {
            t.meta.namespace == ns
                && t.phase == crate::state::Phase::Running
                && t.reason.is_empty()
                && crate::lifecycle::ready(t)
                && (!t.spec.ports.is_empty() || image_server(t))
                && selected(svc, t)
        })
        .filter_map(|t| {
            // 镜像容器自己监听的端口（targetPort 没在它的端口里时就用 targetPort：Linux 程序可以监听任何端口）
            let port = match &t.spec.image {
                Some(im) if !im.ports.is_empty() => target.unwrap_or(im.ports[0].0),
                _ => target
                    .filter(|p| t.spec.ports.contains(p))
                    .unwrap_or(t.spec.ports[0]),
            };
            Some((t.id, t.node.clone()?, t.pod_ip.clone()?, port))
        })
        .collect()
}

/// v1 Endpoints：Service 的服务型 Pod 端点（按请求起 Pod 的后端没有常驻端点）。
pub fn endpoints_json(s: &State, svc: &crate::k8s::Service) -> String {
    use crate::json::Obj;
    let ns = &svc.meta.namespace;
    let eps = endpoints(s, ns, svc);
    let subsets = if eps.is_empty() {
        "[]".to_string()
    } else {
        let addrs = crate::json::arr(eps.iter().map(|(id, node, ip, _)| {
            let (name, uid) = s
                .tasks
                .get(id)
                .map(|t| (t.meta.name.clone(), t.meta.uid.clone()))
                .unwrap_or_default();
            Obj::new()
                .s("ip", ip)
                .s("nodeName", node)
                .raw(
                    "targetRef",
                    &Obj::new()
                        .s("kind", "Pod")
                        .s("namespace", ns)
                        .s("name", &name)
                        .s("uid", &uid)
                        .finish(),
                )
                .finish()
        }));
        let port = eps[0].3;
        let pname = svc
            .ports
            .first()
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let mut p = Obj::new();
        if !pname.is_empty() {
            p = p.s("name", &pname);
        }
        format!(
            "[{}]",
            Obj::new()
                .raw("addresses", &addrs)
                .raw(
                    "ports",
                    &format!("[{}]", p.n("port", port).s("protocol", "TCP").finish())
                )
                .finish()
        )
    };
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Endpoints")
        .raw(
            "metadata",
            &crate::k8s::meta_json(
                &crate::state::Meta {
                    // Endpoints 由 Service 推出来，uid 跟着 Service 的 uid
                    uid: crate::uid::derived(&[&svc.meta.uid, "Endpoints"]),
                    ..svc.meta.clone()
                },
                svc.created,
            ),
        )
        .raw("subsets", &subsets)
        .finish()
}

/// discovery.k8s.io/v1 EndpointSlice：每个 Service 一个（名字 `<svc>-ak`），内容和 Endpoints 一样。
pub fn endpointslice_name(svc: &str) -> String {
    format!("{svc}-ak")
}

pub fn endpointslice_json(s: &State, svc: &crate::k8s::Service) -> String {
    use crate::json::Obj;
    let ns = &svc.meta.namespace;
    let eps = endpoints(s, ns, svc);
    let mode = crate::topohints::active(s, svc, &eps);
    let items = crate::json::arr(eps.iter().map(|(id, node, ip, _)| {
        let (name, uid) = s
            .tasks
            .get(id)
            .map(|t| (t.meta.name.clone(), t.meta.uid.clone()))
            .unwrap_or_default();
        Obj::new()
            .raw("addresses", &crate::json::str_arr(&[ip.clone()]))
            .raw(
                "conditions",
                r#"{"ready":true,"serving":true,"terminating":false}"#,
            )
            .s("nodeName", node)
            .raw(
                "targetRef",
                &Obj::new()
                    .s("kind", "Pod")
                    .s("namespace", ns)
                    .s("name", &name)
                    .s("uid", &uid)
                    .finish(),
            )
            // zone 和 hints（见 topohints.rs）
            .raw_items(crate::topohints::endpoint_fields(s, mode, node))
            .finish()
    }));
    let ports = match (eps.first(), svc.ports.first()) {
        (Some(e), Some(p)) => {
            let mut o = Obj::new();
            if !p.name.is_empty() {
                o = o.s("name", &p.name);
            }
            format!("[{}]", o.n("port", e.3).s("protocol", &p.protocol).finish())
        }
        _ => "[]".into(),
    };
    let mut meta = svc.meta.clone();
    meta.name = endpointslice_name(&svc.meta.name);
    meta.labels = vec![
        ("kubernetes.io/service-name".into(), svc.meta.name.clone()),
        (
            "endpointslice.kubernetes.io/managed-by".into(),
            "endpointslice-controller.k8s.io".into(),
        ),
    ];
    meta.owner = Some(("Service".into(), svc.meta.name.clone()));
    meta.owner_uid = svc.meta.uid.clone();
    meta.uid = crate::uid::derived(&[&svc.meta.uid, "EndpointSlice"]);
    Obj::new()
        .s("apiVersion", "discovery.k8s.io/v1")
        .s("kind", "EndpointSlice")
        .raw("metadata", &crate::k8s::meta_json(&meta, svc.created))
        .s("addressType", "IPv4")
        .raw("endpoints", &items)
        .raw("ports", &ports)
        .finish()
}

/// 选一个端点（轮流）。
pub fn pick_endpoint(s: &mut State, ns: &str, name: &str) -> Option<(u64, String, String, u16)> {
    let svc = s.services.get(&(ns.to_string(), name.to_string()))?.clone();
    let mut eps = endpoints(s, ns, &svc);
    // 拓扑提示：调用方是集群里的 Pod 时只在提示给它的区域（节点）的端点里选（见 topohints.rs）
    let caller = crate::topohints::caller_node(s);
    crate::topohints::filter(s, &svc, caller.as_deref(), &mut eps);
    // NodePort 的 externalTrafficPolicy: Local 和 sessionAffinity: ClientIP（见 svcaff.rs）
    let sticky = crate::svcaff::choose(s, ns, name, &mut eps, |e| e.0, |e| e.1.clone());
    if eps.is_empty() {
        return None;
    }
    let sv = s.services.get_mut(&(ns.to_string(), name.to_string()))?;
    sv.seq += 1;
    let ep = eps[sticky.unwrap_or((sv.seq as usize) % eps.len())].clone();
    crate::svcaff::remember(s, ns, name, ep.0);
    Some(ep)
}

/// 经节点链路把请求转给服务型 Pod（`INVOKE`），结果交给 `to`。
/// 按 Pod IP 和端口找服务型 Pod（每个 Pod 有自己的 IP；按节点地址访问时按端口找节点上的 Pod）。
pub fn pod_by_ip(s: &State, ip: &str, port: u16) -> Option<(u64, String)> {
    // IPv6 的 Pod 地址（fd00:10:244:k::h）按它对应的 IPv4 地址找
    let v4 = crate::dualstack::v4_of(ip);
    let ip = v4.as_deref().unwrap_or(ip);
    let running = |t: &&crate::state::Task| {
        t.phase == crate::state::Phase::Running && t.spec.ports.contains(&port)
    };
    s.tasks
        .values()
        .filter(running)
        .find(|t| t.pod_ip.as_deref() == Some(ip))
        .or_else(|| {
            s.tasks.values().filter(running).find(|t| {
                t.node
                    .as_deref()
                    .and_then(|n| s.nodes.get(n))
                    .is_some_and(|n| n.pod_ip.as_deref() == Some(ip))
            })
        })
        .and_then(|t| Some((t.id, t.node.clone()?)))
}

pub fn invoke(
    s: &mut State,
    pod: u64,
    node: &str,
    req: &HttpReq,
    source: &str,
    to: crate::state::Invoke,
) -> Result<(), String> {
    invoke_conn(s, pod, node, req, source, to, 0)
}

/// 一条连接上的会话：按行的端口一条连接转多次，`conn` 让 Pod 看到同一个 `REQUEST_CONN`。
static NEXT_CONN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// 给控制面这一侧的连接（NodePort、port-forward）分一个连接号，和节点自己的连接号不重。
pub fn new_conn() -> u32 {
    0x8000_0000 | NEXT_CONN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub fn invoke_conn(
    s: &mut State,
    pod: u64,
    node: &str,
    req: &HttpReq,
    source: &str,
    to: crate::state::Invoke,
    conn: u32,
) -> Result<(), String> {
    let n = s.nodes.get(node).ok_or("endpoint node is gone")?;
    s.next_invoke += 1;
    let call = s.next_invoke;
    let (port, path) = port_and_path(&req.url);
    let line = ak_proto::Line::new("INVOKE")
        .num("task", pod)
        .num("call", call)
        .kv("method", &req.method)
        .text("path", &path)
        .text("body", &req.body)
        .text("source", source);
    // 请求的端口（自己监听端口的镜像容器按它转到对应的端口；AgentScript 的服务型 Pod 不看）
    let line = line.num("port", u64::from(port));
    // 发起方是集群里的 Pod（控制面按任务号认出它）：带上它自己的地址，服务方的 `REQUEST_PEER` 和
    // NetworkPolicy 看到的是发起方 Pod 的 IP（和它直连时一样）
    let caller_ip = match &to {
        crate::state::Invoke::Task { task, .. } => s.tasks.get(task).and_then(|t| t.pod_ip.clone()),
        _ => None,
    };
    let line = match caller_ip {
        Some(ip) => line.kv("peer", &ip),
        None => line,
    };
    let line = if conn != 0 {
        line.num("conn", u64::from(conn))
    } else {
        line
    }
    .finish();
    if !n.send(line) {
        return Err("endpoint node is not connected".into());
    }
    crate::lanes::remember(format!("invoke:{call}"));
    s.invokes.insert(call, to);
    Ok(())
}

pub fn finish_invoke(s: &mut State, call: u64, code: u16, body: &str) {
    match s.invokes.remove(&call) {
        Some(crate::state::Invoke::Task { node, task }) => {
            if let Some(n) = s.nodes.get(&node) {
                n.send(crate::lanes::recall(
                    &format!("invoke:{call}"),
                    ak_proto::Line::new("ANSWER")
                        .num("task", task)
                        .text("text", &format!("{code}\n{body}"))
                        .finish(),
                ));
            }
        }
        Some(crate::state::Invoke::Waiter(w)) => {
            crate::lanes::forget(&format!("invoke:{call}"));
            let _ = w.send((code, body.to_string()));
        }
        None => {}
    }
}

/// `命名空间/Pod 名`（NetworkPolicy 和 `X-AK-Source` 用的写法）。
pub fn pod_ref(s: &State, task: u64) -> String {
    s.tasks
        .get(&task)
        .map(|t| format!("{}/{}", t.meta.namespace, t.meta.name))
        .unwrap_or_default()
}

// ------------------------------------------------------------------ HTTPS 出站

static EGRESS_CA: std::sync::Mutex<Vec<rustls::pki_types::CertificateDer<'static>>> =
    std::sync::Mutex::new(Vec::new());

/// `--egress-ca`：再信任这些 CA（PEM）。
pub fn add_egress_ca(path: &std::path::Path) -> Result<usize, String> {
    use rustls::pki_types::pem::PemObject;
    let certs: Vec<_> = rustls::pki_types::CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("read {}: {e}", path.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    let n = certs.len();
    EGRESS_CA.lock().unwrap().extend(certs);
    Ok(n)
}

pub(crate) fn tls_config() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for c in EGRESS_CA.lock().unwrap().iter() {
        let _ = roots.add(c.clone());
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// 代发一个 `https://` 请求，返回 (状态码, 响应体)。
pub fn https(
    method: &str,
    url: &str,
    body: &str,
    egress: Option<&str>,
) -> Result<(u16, String), String> {
    use std::io::{Read, Write};
    let rest = url
        .strip_prefix("https://")
        .ok_or("only https:// URLs go through the egress")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>().map_err(|_| format!("bad port in {url}"))?,
        ),
        None => (hostport, 443),
    };
    let server = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| format!("invalid host name {host}"))?;
    let mut conn =
        rustls::ClientConnection::new(tls_config(), server).map_err(|e| format!("tls: {e}"))?;
    use std::net::ToSocketAddrs;
    // 名字可能同时有 IPv6 和 IPv4 地址（localhost → ::1、127.0.0.1）：依次试，哪个连得上用哪个
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("{host}: no such host"));
    }
    // NetworkPolicy：只连白名单放行的地址
    let addrs: Vec<SocketAddr> = match egress {
        None => addrs,
        Some(list) => addrs
            .into_iter()
            .filter(|a| match a.ip() {
                std::net::IpAddr::V4(v) => ak_proto::policy::allows(list, v.octets(), port),
                _ => false,
            })
            .collect(),
    };
    if addrs.is_empty() {
        return Err(format!("egress to {host}:{port} denied by NetworkPolicy"));
    }
    let mut last = String::new();
    let mut tcp = None;
    for a in &addrs {
        match std::net::TcpStream::connect_timeout(a, Duration::from_secs(5)) {
            Ok(t) => {
                tcp = Some(t);
                break;
            }
            Err(e) => last = format!("connection to {a} failed: {e}"),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    tcp.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let ctype = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    write!(
        tls,
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: ak-egress\r\nConnection: close\r\nContent-Length: {}\r\n{ctype}\r\n{body}",
        body.len()
    )
    .map_err(|e| format!("tls: {e}"))?;
    let mut resp = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if resp.len() > MAX_BODY + 8192 {
                    return Err(format!("response is larger than {MAX_BODY} bytes"));
                }
            }
            // 有的服务器不发 close_notify 就断开
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("tls: {e}")),
        }
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&resp[..split]).into_owned();
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    let raw = &resp[split + 4..];
    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let body = if chunked { dechunk(raw) } else { raw.to_vec() };
    Ok((code, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = s.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&s[..i]).unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(size.split(';').next().unwrap_or(""), 16) else {
            break;
        };
        let rest = &s[i + 2..];
        if n == 0 || rest.len() < n {
            break;
        }
        out.extend_from_slice(&rest[..n]);
        s = rest.get(n + 2..).unwrap_or(&[]);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn with_port_rewrites_the_port() {
        assert_eq!(
            with_port("http://10.96.0.10/x?y=1", 8080),
            "http://10.96.0.10:8080/x?y=1"
        );
        assert_eq!(
            with_port("tcp://10.96.0.10:80", 9000),
            "tcp://10.96.0.10:9000"
        );
        assert_eq!(
            with_port("http://[fd00::1]:80/a", 81),
            "http://[fd00::1]:81/a"
        );
        assert_eq!(
            port_and_path(&with_port("http://a.b/c", 7)),
            (7, "/c".to_string())
        );
    }

    fn dnsq(edns: Option<u16>) -> Vec<u8> {
        let mut q = vec![
            0x42,
            0x42,
            1,
            0,
            0,
            1,
            0,
            0,
            0,
            0,
            0,
            u8::from(edns.is_some()),
        ];
        q.extend_from_slice(b"\x03web\x03svc\x00\x00\x01\x00\x01");
        if let Some(sz) = edns {
            q.extend_from_slice(&[0, 0, 41]);
            q.extend_from_slice(&sz.to_be_bytes());
            q.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        }
        q
    }

    #[test]
    fn udp_truncation_sets_tc_and_keeps_the_question() {
        let q = dnsq(None);
        let qend = question_end(&q).unwrap();
        let mut r = q[..qend].to_vec();
        r[2] |= 0x80;
        r[7] = 40;
        r.extend(std::iter::repeat_n(7u8, 600));
        let t = truncate_for_udp(&q, r.clone());
        assert_eq!(t.len(), qend);
        assert!(t[2] & 0x02 != 0 && t[7] == 0);
        // EDNS 声明 1232 字节：600 多字节的回答原样回
        assert_eq!(truncate_for_udp(&dnsq(Some(1232)), r.clone()), r);
        assert_eq!(udp_limit(&dnsq(Some(100))), 512);
        // TCP 帧
        let mut buf = Vec::new();
        write_msg(&mut buf, &q).unwrap();
        assert_eq!(read_msg(&mut buf.as_slice()).unwrap().unwrap(), q);
        assert!(read_msg(&mut (&[] as &[u8])).unwrap().is_none());
    }

    use super::*;

    #[test]
    fn cluster_names_resolve_from_state() {
        let st = crate::new_state();
        let r = crate::k8s_api::route(
            &crate::api::Req {
                method: "POST".into(),
                path: "/api/v1/namespaces/default/services".into(),
                body: r#"{"metadata":{"name":"web"},"spec":{"selector":{"app":"web"},"ports":[{"port":80}]}}"#.into(),
                ..Default::default()
            },
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let q = ak_proto::dns::query(7, "web.default.svc.cluster.local").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 7).unwrap(),
            vec![[10, 96, 0, 10]]
        );
        let q = ak_proto::dns::query(8, "nope.default.svc.cluster.local").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(ak_proto::dns::parse_response(&r, 8), Err("no such host"));
        let q = ak_proto::dns::query(9, "kubernetes.default.svc.cluster.local").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 9).unwrap(),
            vec![API_CLUSTER_IP]
        );
        // 外部名字：没有上游时 SERVFAIL，有上游时转发
        let q = ak_proto::dns::query(10, "example.com").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 10),
            Err("DNS server failure")
        );
        let fake = UdpSocket::bind("127.0.0.1:0").unwrap();
        let up = fake.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 512];
            let (n, from) = fake.recv_from(&mut b).unwrap();
            let r = ak_proto::dns::response(&b[..n], 0, &[[93, 184, 216, 34]], 60).unwrap();
            fake.send_to(&r, from).unwrap();
        });
        let r = answer(&st, &q, Some(up)).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 10).unwrap(),
            vec![[93, 184, 216, 34]]
        );
        // ClusterIP + 端口 → Service
        let s = st.lock().unwrap();
        assert_eq!(
            service_by_ip(&s, "10.96.0.10", 80).unwrap(),
            ("default".to_string(), "web".to_string())
        );
        assert!(service_by_ip(&s, "10.96.0.10", 8080).is_err());
        assert_eq!(
            port_and_path("http://web/a?b=1"),
            (80, "/a?b=1".to_string())
        );
    }

    fn typed(id: u16, name: &str, ty: u16) -> Vec<u8> {
        let mut q = ak_proto::dns::query(id, name).unwrap();
        let n = q.len();
        q[n - 4..n - 2].copy_from_slice(&ty.to_be_bytes());
        q
    }

    /// 应答段里每条记录的 (类型, rdata)。
    fn records(r: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let an = u16::from_be_bytes([r[6], r[7]]) as usize;
        let mut i = 12;
        while r[i] != 0 {
            i += 1 + r[i] as usize;
        }
        i += 5;
        let mut out = Vec::new();
        for _ in 0..an {
            i += 2; // 压缩指针
            let ty = u16::from_be_bytes([r[i], r[i + 1]]);
            let len = u16::from_be_bytes([r[i + 8], r[i + 9]]) as usize;
            out.push((ty, r[i + 10..i + 10 + len].to_vec()));
            i += 10 + len;
        }
        out
    }

    #[test]
    fn raw_queries_from_image_containers() {
        // 镜像容器的查询经链路原样送来（RESOLVE raw=）：集群名字照样答；dnsPolicy: Default 的直接问上游
        let st = crate::new_state();
        let r = crate::k8s_api::route(
            &crate::api::Req {
                method: "POST".into(),
                path: "/api/v1/namespaces/default/services".into(),
                body: r#"{"metadata":{"name":"web"},"spec":{"selector":{"app":"web"},"ports":[{"port":80}]}}"#.into(),
                ..Default::default()
            },
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        // 假的上游：收到什么都回一个 A 记录 192.0.2.7
        let up = UdpSocket::bind("127.0.0.1:0").unwrap();
        let up_addr = up.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 1500];
            while let Ok((n, from)) = up.recv_from(&mut b) {
                let r = ak_proto::dns::response(&b[..n], 0, &[[192, 0, 2, 7]], 60).unwrap();
                let _ = up.send_to(&r, from);
            }
        });
        set_upstream(Some(up_addr));
        let q = ak_proto::dns::query(3, "web.default.svc.cluster.local").unwrap();
        let r = raw_answer(&st, &q, false, false).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 3).unwrap(),
            vec![[10, 96, 0, 10]]
        );
        // Default：集群名字也直接问上游
        let r = raw_answer(&st, &q, true, true).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 3).unwrap(),
            vec![[192, 0, 2, 7]]
        );
        // 不是 DNS 报文：不回答
        assert!(raw_answer(&st, b"junk", false, false).is_none());
    }

    #[test]
    fn srv_ptr_aaaa_and_upstream_cache() {
        use ak_proto::dns::{TYPE_AAAA, TYPE_PTR, TYPE_SRV};
        let st = crate::new_state();
        let r = crate::k8s_api::route(
            &crate::api::Req {
                method: "POST".into(),
                path: "/api/v1/namespaces/default/services".into(),
                body: r#"{"metadata":{"name":"web"},"spec":{"selector":{"app":"web"},"ports":[{"name":"http","port":80,"targetPort":8080},{"name":"metrics","port":9090}]}}"#.into(),
                ..Default::default()
            },
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        // 命名端口的 SRV：端口 80，目标是 Service 的名字，附加段有它的 A 记录
        let q = typed(1, "_http._tcp.web.default.svc.cluster.local", TYPE_SRV);
        let r = answer(&st, &q, None).unwrap();
        let recs = records(&r);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].0, TYPE_SRV);
        assert_eq!(&recs[0].1[..6], &[0, 0, 0, 100, 0, 80]);
        assert_eq!(u16::from_be_bytes([r[10], r[11]]), 1);
        // 不写端口名：所有端口
        let r = answer(
            &st,
            &typed(2, "web.default.svc.cluster.local", TYPE_SRV),
            None,
        )
        .unwrap();
        assert_eq!(records(&r).len(), 2);
        // 没有的端口名：NXDOMAIN
        let r = answer(
            &st,
            &typed(3, "_grpc._tcp.web.default.svc.cluster.local", TYPE_SRV),
            None,
        )
        .unwrap();
        assert_eq!(r[3] & 0x0f, ak_proto::dns::NXDOMAIN);
        // PTR：ClusterIP 反查 Service，API 地址反查 kubernetes.default
        let r = answer(&st, &typed(4, "10.0.96.10.in-addr.arpa", TYPE_PTR), None).unwrap();
        let recs = records(&r);
        assert_eq!(recs[0].0, TYPE_PTR);
        assert_eq!(
            recs[0].1,
            b"\x03web\x07default\x03svc\x07cluster\x05local\x00".to_vec()
        );
        let r = answer(&st, &typed(5, "1.0.96.10.in-addr.arpa", TYPE_PTR), None).unwrap();
        assert_eq!(records(&r).len(), 1);
        let r = answer(&st, &typed(6, "99.0.96.10.in-addr.arpa", TYPE_PTR), None).unwrap();
        assert_eq!(r[3] & 0x0f, ak_proto::dns::NXDOMAIN);
        // AAAA：名字存在，没有记录
        let r = answer(
            &st,
            &typed(7, "web.default.svc.cluster.local", TYPE_AAAA),
            None,
        )
        .unwrap();
        assert_eq!(
            (r[3] & 0x0f, records(&r).len()),
            (ak_proto::dns::NOERROR, 0)
        );
        // 上游的结果按 TTL 缓存：上游只回答一次，第二次没有上游也能答
        let fake = UdpSocket::bind("127.0.0.1:0").unwrap();
        let up = fake.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 512];
            let (n, from) = fake.recv_from(&mut b).unwrap();
            let r = ak_proto::dns::response(&b[..n], 0, &[[1, 2, 3, 4]], 60).unwrap();
            fake.send_to(&r, from).unwrap();
        });
        let q = ak_proto::dns::query(20, "cache-test.example.org").unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&answer(&st, &q, Some(up)).unwrap(), 20).unwrap(),
            vec![[1, 2, 3, 4]]
        );
        let q = ak_proto::dns::query(21, "cache-test.example.org").unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&answer(&st, &q, None).unwrap(), 21).unwrap(),
            vec![[1, 2, 3, 4]]
        );
    }
}
