//! `type: LoadBalancer` 的 Service：akd 自带的负载均衡控制器（相当于 MetalLB 的二层模式，只是“宣告”
//! 地址的方式是在 akd 所在的宿主机上绑这个地址，不发 ARP / BGP）。
//!
//! **分配**（[`reconcile`]，每轮调和都跑）：地址池是 `akd --lb-pool` 和 ConfigMap `kube-system/akd-loadbalancer`
//! 的 `addresses`（逗号、空白或换行分开，每项是 `a.b.c.d`、`a.b.c.d-e.f.g.h` 或 `a.b.c.d/n`；两处的并集，
//! ConfigMap 改了马上生效）。`loadBalancerClass` 不写或是 `ak.agent/lb` 的 Service 归这里管，别的类留给
//! 别的控制器（状态不写）。`spec.loadBalancerIP` 写了就只分这个地址（要在池里、没被占），否则从池里按顺序
//! 分第一个空的；分不到时 `status.loadBalancer` 是空的（kubectl 显示 `<pending>`），记一条
//! `AllocationFailed` 事件，池里有空地址以后下一轮自动分上。Service 删掉、改成别的类型、地址不在池里了
//! （池改了）就释放，地址马上可以给别的 Service。分到了写 `status.loadBalancer.ingress[{ip, ipMode: VIP}]`，
//! 事件 `IPAllocated`。和 Kubernetes 一样 LoadBalancer 同时是 NodePort（`allocateLoadBalancerNodePorts: false`
//! 时不分节点端口）。
//!
//! **转发**（[`serve`]，“speaker”）：akd 在每个分到的地址上给每个 Service 端口开一个监听（TCP 和 UDP），
//! 连上来的流量和节点端口一样转给 Service 的端点（服务型 Pod 经它所在节点的链路，HTTP 端口没有服务型
//! Pod 时按请求起 Pod）。地址要是这台宿主机自己的地址才绑得上：测试用 127.0.0.0/8 里的地址（Linux 上整个
//! 127/8 都在回环上，不要 root）；真正部署时把池里的地址加到宿主机的网卡上（`ip addr add`，或者用
//! `net.ipv4.ip_nonlocal_bind=1` 再由路由器 / ARP 把地址引到这台机器），akd 不改宿主机的网络配置。
//! 绑不上的地址打一行日志、记一条 `LoadBalancerBindFailed` 事件，每 10 秒再试。只有主副本转发。
//!
//! **`externalTrafficPolicy`**：`Cluster`（默认）时任何节点上的端点都行，Pod 看不到客户端的地址
//! （`REQUEST_PEER` 为空，相当于 kube-proxy 的 SNAT），NetworkPolicy 把它当集群外的来源；`Local` 时只用
//! “本地”节点上的端点——宣告地址的就是 akd 这台宿主机，所以本地是指链路从这台宿主机连上来的节点
//! （同一台机器上的 QEMU 节点和模拟节点；别的宿主机上的节点不算），没有本地端点时拒绝连接；客户端的地址
//! 保留下来（Pod 的 `REQUEST_PEER` 是客户端地址），NetworkPolicy 的 `ipBlock` 按它判断。
use crate::json::{Json, Obj};
use crate::state::State;
use crate::Shared;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// 我们处理的 `loadBalancerClass`（不写也算我们的）。
pub const CLASS: &str = "ak.agent/lb";
/// 地址池的 ConfigMap（`data.addresses`）。
pub const POOL_CM_NS: &str = "kube-system";
pub const POOL_CM_NAME: &str = "akd-loadbalancer";

/// `type: LoadBalancer` 的设置和分配结果（`Service::lb`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lb {
    /// `spec.loadBalancerClass`
    pub class: Option<String>,
    /// `spec.loadBalancerIP`（要这个地址）
    pub want_ip: Option<String>,
    /// `spec.externalTrafficPolicy: Local`
    pub local: bool,
    /// `spec.allocateLoadBalancerNodePorts`（默认 true）
    pub node_ports: bool,
    /// 分到的地址（`status.loadBalancer.ingress`）
    pub ingress: Vec<String>,
    /// 上次分不到地址的原因（同一个原因只记一次事件）
    pub pending: String,
}

impl Lb {
    /// 归 akd 的负载均衡控制器管。
    pub fn ours(&self) -> bool {
        self.class.as_deref().is_none_or(|c| c == CLASS)
    }
}

/// `spec.type: LoadBalancer` 时解析 LoadBalancer 的字段；别的类型返回 None。
/// `old` 是改之前的设置（分到的地址留着）。
pub fn parse_spec(j: &Json, old: Option<&Lb>) -> Result<Option<Lb>, String> {
    if j.at(&["spec", "type"]).and_then(Json::str) != Some("LoadBalancer") {
        return Ok(None);
    }
    let class = j
        .at(&["spec", "loadBalancerClass"])
        .and_then(Json::str)
        .filter(|c| !c.is_empty())
        .map(String::from);
    if let (Some(o), Some(c)) = (old, &class) {
        if o.class.as_ref() != Some(c) {
            return Err("spec.loadBalancerClass: Invalid value: may not change once set".into());
        }
    }
    let want_ip = j
        .at(&["spec", "loadBalancerIP"])
        .and_then(Json::str)
        .filter(|c| !c.is_empty())
        .map(String::from);
    if let Some(w) = &want_ip {
        if ak_proto::dns::parse_ipv4(w).is_none() {
            return Err(format!(
                "spec.loadBalancerIP: Invalid value: {w:?}: must be a valid IPv4 address"
            ));
        }
    }
    let local = match j.at(&["spec", "externalTrafficPolicy"]).and_then(Json::str) {
        None | Some("Cluster") => false,
        Some("Local") => true,
        Some(p) => {
            return Err(format!(
                "spec.externalTrafficPolicy: Unsupported value: {p:?}: supported values: \"Cluster\", \"Local\""
            ))
        }
    };
    let node_ports = j
        .at(&["spec", "allocateLoadBalancerNodePorts"])
        .and_then(Json::bool)
        .unwrap_or(true);
    let mut lb = Lb {
        class,
        want_ip,
        local,
        node_ports,
        ..Default::default()
    };
    if let Some(o) = old {
        lb.ingress = o.ingress.clone();
        lb.pending = o.pending.clone();
    }
    Ok(Some(lb))
}

// ------------------------------------------------------------------ 地址池

/// 一段地址（含两端）。
pub type Range = (u32, u32);

static POOL_FLAG: Mutex<Vec<Range>> = Mutex::new(Vec::new());

/// `akd --lb-pool`
pub fn set_flag_pool(text: &str) -> Result<(), String> {
    *POOL_FLAG.lock().unwrap() = parse_pool(text)?;
    Ok(())
}

fn u32_ip(v: u32) -> String {
    let b = v.to_be_bytes();
    format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
}

fn ip_u32(s: &str) -> Option<u32> {
    ak_proto::dns::parse_ipv4(s).map(u32::from_be_bytes)
}

/// 解析地址池：`a.b.c.d`、`a.b.c.d-e.f.g.h`、`a.b.c.d/n`，逗号、空白或换行分开（`#` 开头的行是注释）。
/// 只有 IPv4（akd 所在的宿主机上能绑的 IPv6 地址只有 `::1`）。
pub fn parse_pool(text: &str) -> Result<Vec<Range>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        for item in line.split(|c: char| c == ',' || c.is_whitespace()) {
            if item.is_empty() {
                continue;
            }
            let bad = || format!("load balancer pool: bad address range {item:?}");
            let r = if let Some((a, b)) = item.split_once('-') {
                let (a, b) = (ip_u32(a).ok_or_else(bad)?, ip_u32(b).ok_or_else(bad)?);
                if b < a {
                    return Err(bad());
                }
                (a, b)
            } else if let Some((net, len)) = item.split_once('/') {
                let n = ip_u32(net).ok_or_else(bad)?;
                let len: u32 = len.parse().ok().filter(|l| *l <= 32).ok_or_else(bad)?;
                let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
                let first = n & mask;
                let last = first | !mask;
                // /31 和 /32 整段都能用；更大的段去掉网络地址和广播地址
                if len >= 31 {
                    (first, last)
                } else {
                    (first + 1, last - 1)
                }
            } else {
                let a = ip_u32(item).ok_or_else(bad)?;
                (a, a)
            };
            out.push(r);
        }
    }
    Ok(out)
}

/// 现在的地址池：`--lb-pool` 加上 ConfigMap（ConfigMap 写错了时只用 `--lb-pool`）。
pub fn pool(s: &State) -> Vec<Range> {
    let mut v = POOL_FLAG.lock().unwrap().clone();
    if let Some(cm) = s
        .configmaps
        .get(&(POOL_CM_NS.to_string(), POOL_CM_NAME.to_string()))
    {
        if let Some((_, text)) = cm.data.iter().find(|(k, _)| k == "addresses") {
            if let Ok(r) = parse_pool(text) {
                v.extend(r);
            }
        }
    }
    v
}

fn in_pool(pool: &[Range], ip: u32) -> bool {
    pool.iter().any(|(a, b)| (*a..=*b).contains(&ip))
}

/// 已经分出去的地址（不算 `except` 这个 Service）。
fn used(s: &State, except: &(String, String)) -> HashSet<u32> {
    s.services
        .iter()
        .filter(|(k, _)| *k != except)
        .filter_map(|(_, v)| v.lb.as_ref())
        .flat_map(|l| l.ingress.iter())
        .filter_map(|ip| ip_u32(ip))
        .collect()
}

/// 一轮分配：给没有地址的 LoadBalancer Service 分地址，释放不该再占着的地址。
pub fn reconcile(s: &mut State) {
    let pool = pool(s);
    let keys: Vec<(String, String)> = s
        .services
        .iter()
        .filter(|(_, v)| v.lb.as_ref().is_some_and(Lb::ours))
        .map(|(k, _)| k.clone())
        .collect();
    for key in keys {
        let lb = s.services[&key].lb.clone().unwrap();
        let taken = used(s, &key);
        // 已经分到的地址：还在池里、和要的地址一致、没被别人占着就留着
        let keep = lb.ingress.first().and_then(|ip| ip_u32(ip)).filter(|ip| {
            in_pool(&pool, *ip)
                && !taken.contains(ip)
                && lb.want_ip.as_deref().is_none_or(|w| ip_u32(w) == Some(*ip))
        });
        if keep.is_some() {
            continue;
        }
        let had = lb.ingress.first().cloned();
        let pick: Result<u32, String> = match &lb.want_ip {
            Some(w) => {
                let v = ip_u32(w).unwrap_or(0);
                if !in_pool(&pool, v) {
                    Err(format!("requested IP {w} is not in the load balancer pool"))
                } else if taken.contains(&v) {
                    Err(format!("requested IP {w} is already in use by another service"))
                } else {
                    Ok(v)
                }
            }
            None => pool
                .iter()
                .flat_map(|(a, b)| *a..=*b)
                .take(65536)
                .find(|ip| !taken.contains(ip))
                .ok_or_else(|| {
                    if pool.is_empty() {
                        "no load balancer pool is configured (akd --lb-pool or ConfigMap kube-system/akd-loadbalancer)".to_string()
                    } else {
                        "no available IPs in the load balancer pool".to_string()
                    }
                }),
        };
        let obj = Some(crate::state::ObjRef::of(s, "Service", &key.0, &key.1));
        match pick {
            Ok(ip) => {
                let text = u32_ip(ip);
                if let Some(l) = s.services.get_mut(&key).and_then(|v| v.lb.as_mut()) {
                    l.ingress = vec![text.clone()];
                    l.pending.clear();
                }
                let msg = match had {
                    Some(old) => format!("Assigned IP {text} (was {old})"),
                    None => format!("Assigned IP {text}"),
                };
                s.event_for(obj, "", "loadbalancer-controller", "IPAllocated", &msg);
            }
            Err(why) => {
                let changed = lb.pending != why || !lb.ingress.is_empty();
                if let Some(l) = s.services.get_mut(&key).and_then(|v| v.lb.as_mut()) {
                    l.ingress.clear();
                    l.pending = why.clone();
                }
                if changed {
                    let msg = match had {
                        Some(old) => format!("Failed to allocate IP: {why} (released {old})"),
                        None => format!("Failed to allocate IP: {why}"),
                    };
                    s.event_for(obj, "", "loadbalancer-controller", "AllocationFailed", &msg);
                }
            }
        }
    }
}

// ------------------------------------------------------------------ Service 的 JSON

/// spec 里 LoadBalancer 的字段。
pub fn spec_fields(o: Obj, lb: &Lb) -> Obj {
    let o = o
        .s(
            "externalTrafficPolicy",
            if lb.local { "Local" } else { "Cluster" },
        )
        .b("allocateLoadBalancerNodePorts", lb.node_ports)
        .opt_s("loadBalancerIP", lb.want_ip.as_deref())
        .opt_s("loadBalancerClass", lb.class.as_deref());
    o
}

/// `status.loadBalancer`：分到地址时是 `{"ingress":[{"ip":…,"ipMode":"VIP"}]}`，没分到是 `{}`。
pub fn status_json(lb: &Lb) -> String {
    if lb.ingress.is_empty() {
        return "{}".into();
    }
    Obj::new()
        .raw(
            "ingress",
            &crate::json::arr(
                lb.ingress
                    .iter()
                    .map(|ip| Obj::new().s("ip", ip).s("ipMode", "VIP").finish()),
            ),
        )
        .finish()
}

/// `kubectl get svc` 的 EXTERNAL-IP 列。
pub fn external_ip_text(svc: &crate::k8s::Service) -> String {
    // ExternalName 的这一列是目标名字（和 kubectl 一样）
    if let Some(n) = &svc.external_name {
        return n.clone();
    }
    match &svc.lb {
        Some(l) if !l.ingress.is_empty() => l.ingress.join(","),
        Some(_) => "<pending>".into(),
        None => "<none>".into(),
    }
}

pub fn persist_json(lb: &Lb) -> String {
    Obj::new()
        .opt_s("class", lb.class.as_deref())
        .opt_s("want_ip", lb.want_ip.as_deref())
        .b("local", lb.local)
        .b("node_ports", lb.node_ports)
        .raw("ingress", &crate::json::str_arr(&lb.ingress))
        .finish()
}

pub fn persist_from(j: Option<&Json>) -> Option<Lb> {
    let j = j?;
    if matches!(j, Json::Null) {
        return None;
    }
    Some(Lb {
        class: j.get("class").and_then(Json::str).map(String::from),
        want_ip: j.get("want_ip").and_then(Json::str).map(String::from),
        local: j.get("local").and_then(Json::bool).unwrap_or(false),
        node_ports: j.get("node_ports").and_then(Json::bool).unwrap_or(true),
        ingress: j
            .get("ingress")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|x| x.str().map(String::from))
            .collect(),
        pending: String::new(),
    })
}

// ------------------------------------------------------------------ 哪些节点是“本地”的

/// 节点的链路是从哪个地址连上来的（网关在 HELLO 时记下）。
static NODE_PEERS: Mutex<Option<HashMap<String, IpAddr>>> = Mutex::new(None);

/// 网关收到 HELLO：记下节点链路的对端地址。
pub fn note_node_peer(node: &str, peer: &str) {
    let Ok(sa) = peer.parse::<SocketAddr>() else {
        return;
    };
    NODE_PEERS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(node.to_string(), sa.ip());
}

/// 这个地址是不是这台宿主机自己的（回环，或者能绑上）。
fn host_address(ip: IpAddr) -> bool {
    ip.is_loopback() || TcpListener::bind((ip, 0)).is_ok()
}

/// `externalTrafficPolicy: Local` 的“本地”节点：链路从 akd 这台宿主机连上来的节点。
pub fn node_is_local(node: &str) -> bool {
    let peer = NODE_PEERS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(node).copied());
    peer.is_some_and(host_address)
}

/// 给一条连接选端点：(Pod, 节点, 端口, 协议)。`local` 时只用本地节点上的。
pub fn pick(
    s: &mut State,
    ns: &str,
    name: &str,
    local: bool,
    is_local: &dyn Fn(&str) -> bool,
) -> Option<(u64, String, u16, &'static str)> {
    let svc = s.services.get(&(ns.to_string(), name.to_string()))?.clone();
    let mut eps: Vec<_> = crate::netsvc::endpoints(s, ns, &svc)
        .into_iter()
        .filter(|e| !local || is_local(&e.1))
        .collect();
    // sessionAffinity: ClientIP（客户端地址由 admit 放进 svcaff::with_client）
    let sticky = crate::svcaff::choose(s, ns, name, &mut eps, |e| e.0, |e| e.1.clone());
    if eps.is_empty() {
        return None;
    }
    let sv = s.services.get_mut(&(ns.to_string(), name.to_string()))?;
    sv.seq += 1;
    let (pod, node, _, port) = eps[sticky.unwrap_or((sv.seq as usize) % eps.len())].clone();
    crate::svcaff::remember(s, ns, name, pod);
    let proto = s
        .tasks
        .get(&pod)
        .map(|t| t.spec.port_proto(port))
        .unwrap_or("http");
    Some((pod, node, port, proto))
}

// ------------------------------------------------------------------ speaker：在分到的地址上转发

/// 监听的键：(地址, 端口, 是不是 UDP)。
type Key = (Ipv4Addr, u16, bool);

/// 地址:端口 → (命名空间, Service, Local)
fn lookup(s: &State, ip: Ipv4Addr, port: u16, udp: bool) -> Option<(String, String, bool)> {
    let text = ip.to_string();
    s.services.iter().find_map(|((ns, name), v)| {
        let l = v.lb.as_ref()?;
        if !l.ingress.contains(&text) {
            return None;
        }
        v.ports
            .iter()
            .any(|p| p.port == u64::from(port) && (p.protocol == "UDP") == udp)
            .then(|| (ns.clone(), name.clone(), l.local))
    })
}

/// 按分到的地址开关监听，一直跑。
pub fn serve(st: Shared) {
    let mut open: HashMap<Key, Arc<AtomicBool>> = HashMap::new();
    // 绑不上的：事件只记一次，10 秒以后再试（地址后来加到了网卡上，或者高可用时占着它的副本退位了）
    let mut failed: HashMap<Key, std::time::Instant> = HashMap::new();
    loop {
        let want: HashMap<Key, (String, String)> = {
            let s = st.lock().unwrap();
            s.services
                .iter()
                .filter_map(|(k, v)| Some((k, v, v.lb.as_ref()?)))
                .flat_map(|(k, v, l)| {
                    l.ingress
                        .iter()
                        .filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
                        .flat_map(move |ip| {
                            v.ports
                                .iter()
                                .map(move |p| ((ip, p.port as u16, p.protocol == "UDP"), k.clone()))
                        })
                })
                .collect()
        };
        open.retain(|k, stop| {
            let keep = want.contains_key(k);
            if !keep {
                stop.store(true, Ordering::Relaxed);
                eprintln!(
                    "[akd] loadBalancer {}:{}{} closed",
                    k.0,
                    k.1,
                    if k.2 { "/UDP" } else { "" }
                );
            }
            keep
        });
        failed.retain(|k, _| want.contains_key(k));
        for (k, svc) in &want {
            if open.contains_key(k)
                || failed
                    .get(k)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
            {
                continue;
            }
            let (ip, port, udp) = *k;
            let stop = Arc::new(AtomicBool::new(false));
            let r = if udp {
                UdpSocket::bind((ip, port)).map(|u| {
                    let _ = u.set_read_timeout(Some(Duration::from_millis(200)));
                    let (st, stop) = (st.clone(), stop.clone());
                    thread::spawn(move || udp_loop(u, ip, port, st, stop));
                })
            } else {
                TcpListener::bind((ip, port)).map(|l| {
                    let _ = l.set_nonblocking(true);
                    let (st, stop) = (st.clone(), stop.clone());
                    thread::spawn(move || accept_loop(l, ip, port, st, stop));
                })
            };
            let label = format!("{ip}:{port}{}", if udp { "/UDP" } else { "" });
            match r {
                Ok(()) => {
                    eprintln!(
                        "[akd] loadBalancer {label} open for service {}/{}",
                        svc.0, svc.1
                    );
                    open.insert(*k, stop);
                    failed.remove(k);
                }
                Err(e) if failed.contains_key(k) => {
                    failed.insert(*k, std::time::Instant::now());
                    let _ = e;
                }
                Err(e) => {
                    let hint = if e.kind() == std::io::ErrorKind::AddrNotAvailable {
                        " (the address is not on this host: add it to an interface, e.g. ip addr add IP/32 dev lo)"
                    } else {
                        ""
                    };
                    eprintln!("[akd] loadBalancer {label}: {e}{hint}");
                    failed.insert(*k, std::time::Instant::now());
                    let mut s = st.lock().unwrap();
                    let obj = Some(crate::state::ObjRef::of(&s, "Service", &svc.0, &svc.1));
                    s.event_for(
                        obj,
                        "",
                        "loadbalancer-speaker",
                        "LoadBalancerBindFailed",
                        &format!("cannot listen on {label}: {e}{hint}"),
                    );
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn accept_loop(l: TcpListener, ip: Ipv4Addr, port: u16, st: Shared, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match l.accept() {
            Ok((c, from)) => {
                let st = st.clone();
                thread::spawn(move || {
                    let _ = handle(c, from, ip, port, &st);
                });
            }
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// 经端点所在节点的链路交给 Pod（`INVOKE`），等它的回答。`peer` 是客户端地址（Local 时），Pod 的
/// `REQUEST_PEER` 就是它。
fn invoke(
    st: &Shared,
    pod: u64,
    node: &str,
    req: &crate::netsvc::HttpReq,
    peer: &str,
    who: &str,
    conn: u32,
) -> Result<(u16, String), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut s = st.lock().unwrap();
        s.event(
            node,
            &format!("task:{pod}"),
            "service.lb",
            &format!("{who} {} ({} bytes)", req.method, req.body.len()),
        );
        let n = s.nodes.get(node).ok_or("endpoint node is gone")?;
        let path = req
            .url
            .split_once("://")
            .and_then(|(_, r)| r.find('/').map(|i| r[i..].to_string()))
            .unwrap_or_else(|| "/".into());
        let next = s.next_invoke + 1;
        let mut line = ak_proto::Line::new("INVOKE")
            .num("task", pod)
            .num("call", next)
            .kv("method", &req.method)
            .text("path", &path)
            .text("body", &req.body)
            .text("source", "");
        if !peer.is_empty() {
            line = line.kv("peer", peer);
        }
        if conn != 0 {
            line = line.num("conn", u64::from(conn));
        }
        if !n.send(line.finish()) {
            return Err("endpoint node is not connected".into());
        }
        s.next_invoke = next;
        s.invokes.insert(next, crate::state::Invoke::Waiter(tx));
    }
    rx.recv_timeout(Duration::from_secs(120))
        .map_err(|_| "service backend did not answer in 120s".to_string())
}

/// 有没有不是 HTTP 的端点。
fn raw_endpoint(s: &State, ns: &str, name: &str) -> bool {
    let Some(svc) = s.services.get(&(ns.to_string(), name.to_string())) else {
        return false;
    };
    crate::netsvc::endpoints(s, ns, svc)
        .iter()
        .any(|(pod, _, _, port)| {
            s.tasks
                .get(pod)
                .is_some_and(|t| t.spec.port_proto(*port) != "http")
        })
}

/// 按策略检查并选端点；返回 (Pod, 节点, 端口, 协议, 给 Pod 的对端地址)。
fn admit(
    st: &Shared,
    ns: &str,
    name: &str,
    local: bool,
    client: IpAddr,
    proto: &str,
) -> Result<Option<(u64, String, u16, &'static str, String)>, String> {
    let mut s = st.lock().unwrap();
    if local {
        let ip = match client {
            IpAddr::V4(v) => Some(u32::from_be_bytes(v.octets())),
            IpAddr::V6(_) => None,
        };
        crate::netpol::check_from_outside_p(&s, ns, name, ip, proto)?;
    } else {
        crate::netpol::check_proxy_p(&s, ns, name, proto)?;
    }
    let peer = if local {
        client.to_string()
    } else {
        String::new()
    };
    let picked = crate::svcaff::with_client(Some(client), false, || {
        pick(&mut s, ns, name, local, &node_is_local)
    });
    Ok(picked.map(|(p, n, port, proto)| (p, n, port, proto, peer)))
}

fn handle(
    mut c: TcpStream,
    from: SocketAddr,
    ip: Ipv4Addr,
    port: u16,
    st: &Shared,
) -> std::io::Result<()> {
    let _ = c.set_nonblocking(false);
    let (target, raw) = {
        let s = st.lock().unwrap();
        if !s.is_leader() {
            return c.write_all(b"this replica is not the leader\n");
        }
        let t = lookup(&s, ip, port, false);
        let raw = t
            .as_ref()
            .is_some_and(|(ns, name, _)| raw_endpoint(&s, ns, name));
        (t, raw)
    };
    let Some((ns, name, local)) = target else {
        return Ok(());
    };
    let who = format!("loadBalancer {ip}:{port} from {}", from.ip());
    let picked = admit(st, &ns, &name, local, from.ip(), "TCP");
    if raw {
        let (pod, node, ep_port, proto, peer) = match picked {
            Ok(Some(x)) => x,
            Ok(None) => {
                return c.write_all(
                    format!(
                        "service {ns}/{name} has no {}endpoints\n",
                        if local { "local " } else { "" }
                    )
                    .as_bytes(),
                )
            }
            Err(e) => return c.write_all(format!("{e}\n").as_bytes()),
        };
        let req = |m: &str, data: Vec<u8>| crate::netsvc::HttpReq {
            method: m.into(),
            url: format!("tcp://pod:{ep_port}"),
            body: String::from_utf8_lossy(&data).into_owned(),
        };
        if proto == "line" {
            c.set_read_timeout(Some(Duration::from_secs(300)))?;
            let mut r = std::io::BufReader::new(c.try_clone()?);
            let conn = crate::netsvc::new_conn();
            loop {
                let mut line = Vec::new();
                if std::io::BufRead::read_until(&mut r, b'\n', &mut line)? == 0 {
                    break;
                }
                let text: Vec<u8> = line
                    .strip_suffix(b"\n")
                    .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
                    .unwrap_or(&line)
                    .to_vec();
                let out = invoke(st, pod, &node, &req("LINE", text), &peer, &who, conn)
                    .map(|(_, b)| b)
                    .unwrap_or_else(|e| format!("{e}\n"));
                c.write_all(out.as_bytes())?;
            }
            let _ = c.shutdown(std::net::Shutdown::Both);
            return Ok(());
        }
        let data = crate::nodeport::read_raw(&mut c)?;
        let out = invoke(st, pod, &node, &req("TCP", data), &peer, &who, 0)
            .map(|(_, b)| b)
            .unwrap_or_else(|e| format!("{e}\n"));
        c.write_all(out.as_bytes())?;
        let _ = c.shutdown(std::net::Shutdown::Both);
        return Ok(());
    }
    c.set_read_timeout(Some(Duration::from_secs(30)))?;
    let Some(req) = crate::api::read_req(&mut c)? else {
        return Ok(());
    };
    let resp = match picked {
        Err(e) => crate::api::Resp {
            code: 403,
            ctype: "text/plain",
            body: format!("{e}\n"),
        },
        Ok(Some((pod, node, _, _, peer))) => {
            let hr = crate::netsvc::HttpReq {
                method: req.method.clone(),
                url: format!("http://{name}.{ns}.svc.cluster.local{}", req.target),
                body: req.body.clone(),
            };
            match invoke(st, pod, &node, &hr, &peer, &who, 0) {
                Ok((code, body)) => crate::api::Resp {
                    code,
                    ctype: "text/plain",
                    body,
                },
                Err(e) => crate::api::Resp {
                    code: 504,
                    ctype: "text/plain",
                    body: format!("{e}\n"),
                },
            }
        }
        // 没有服务型 Pod：Cluster 时和 services/proxy 一样按请求起 Pod；Local 时没有本地端点就拒绝
        Ok(None) if !local => crate::k8s_api::call_service(
            st,
            &ns,
            &name,
            Some(port),
            &req.method,
            &req.target,
            &req.body,
            &who,
        ),
        Ok(None) => crate::api::Resp {
            code: 503,
            ctype: "text/plain",
            body: format!(
                "service {ns}/{name} has no local endpoints (externalTrafficPolicy: Local)\n"
            ),
        },
    };
    crate::api::write_resp(&mut c, &resp)
}

fn udp_loop(u: UdpSocket, ip: Ipv4Addr, port: u16, st: Shared, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        let Ok((n, from)) = u.recv_from(&mut buf) else {
            continue;
        };
        let target = {
            let s = st.lock().unwrap();
            if !s.is_leader() {
                continue;
            }
            lookup(&s, ip, port, true)
        };
        let Some((ns, name, local)) = target else {
            continue;
        };
        let (data, reply, st) = (buf[..n].to_vec(), u.try_clone(), st.clone());
        let Ok(reply) = reply else { continue };
        thread::spawn(move || {
            let who = format!("loadBalancer {ip}:{port}/UDP from {}", from.ip());
            let Ok(Some((pod, node, ep_port, _, peer))) =
                admit(&st, &ns, &name, local, from.ip(), "UDP")
            else {
                return;
            };
            let req = crate::netsvc::HttpReq {
                method: "UDP".into(),
                url: format!("udp://pod:{ep_port}"),
                body: String::from_utf8_lossy(&data).into_owned(),
            };
            if let Ok((_, out)) = invoke(&st, pod, &node, &req, &peer, &who, 0) {
                let _ = reply.send_to(&out.as_bytes()[..out.len().min(1400)], from);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pools() {
        let p = parse_pool("127.13.0.10-127.13.0.12, 10.0.0.0/30\n# c\n192.0.2.7").unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(u32_ip(p[0].0), "127.13.0.10");
        assert_eq!(u32_ip(p[0].1), "127.13.0.12");
        // /30：去掉网络地址和广播地址
        assert_eq!(
            (u32_ip(p[1].0), u32_ip(p[1].1)),
            ("10.0.0.1".into(), "10.0.0.2".into())
        );
        assert_eq!(p[2].0, p[2].1);
        assert!(parse_pool("1.2.3.4-1.2.3.1").is_err());
        assert!(parse_pool("bogus").is_err());
        assert!(parse_pool("1.2.3.4/33").is_err());
        assert!(in_pool(&p, ip_u32("127.13.0.11").unwrap()));
        assert!(!in_pool(&p, ip_u32("127.13.0.13").unwrap()));
    }

    fn lb_svc(s: &mut State, name: &str, extra: &str) {
        let j = Json::parse(&format!(
            r#"{{"spec":{{"type":"LoadBalancer","selector":{{"app":"x"}},"ports":[{{"port":80}}]{extra}}}}}"#
        ))
        .unwrap();
        let lb = parse_spec(&j, None).unwrap();
        let meta = crate::state::Meta {
            name: name.into(),
            namespace: "default".into(),
            ..Default::default()
        };
        s.services.insert(
            ("default".into(), name.into()),
            crate::k8s::Service {
                meta,
                selector: vec![("app".into(), "x".into())],
                cluster_ip: None,
                external_name: None,
                ports: vec![],
                node_port: true,
                created: 0,
                seq: 0,
                calls_ok: 0,
                calls_failed: 0,
                net: Default::default(),
                lb,
                aff: Default::default(),
            },
        );
    }

    fn ingress(s: &State, name: &str) -> Vec<String> {
        s.services[&("default".to_string(), name.to_string())]
            .lb
            .as_ref()
            .unwrap()
            .ingress
            .clone()
    }

    #[test]
    fn allocation_release_and_exhaustion() {
        let mut s = State::default();
        set_flag_pool("127.13.9.1-127.13.9.2").unwrap();
        lb_svc(&mut s, "a", "");
        lb_svc(&mut s, "b", r#","loadBalancerIP":"127.13.9.2""#);
        lb_svc(&mut s, "c", "");
        lb_svc(&mut s, "other", r#","loadBalancerClass":"example.com/lb""#);
        reconcile(&mut s);
        assert_eq!(ingress(&s, "b"), ["127.13.9.2"]);
        assert_eq!(ingress(&s, "a"), ["127.13.9.1"]);
        // 池满了：c 等着，记事件
        assert!(ingress(&s, "c").is_empty());
        assert!(s.events.iter().any(|e| e.text.contains("no available IPs")));
        // 别的类不归我们管
        assert!(ingress(&s, "other").is_empty());
        assert!(s.services[&("default".to_string(), "other".to_string())]
            .lb
            .as_ref()
            .unwrap()
            .pending
            .is_empty());
        // 删掉 a：c 拿到它的地址
        s.services.remove(&("default".to_string(), "a".to_string()));
        reconcile(&mut s);
        assert_eq!(ingress(&s, "c"), ["127.13.9.1"]);
        // 要的地址不在池里
        lb_svc(&mut s, "d", r#","loadBalancerIP":"10.9.9.9""#);
        reconcile(&mut s);
        assert!(ingress(&s, "d").is_empty());
        assert!(s
            .events
            .iter()
            .any(|e| e.text.contains("not in the load balancer pool")));
        // 池缩小了：不在池里的地址被释放
        set_flag_pool("127.13.9.1").unwrap();
        reconcile(&mut s);
        assert!(ingress(&s, "b").is_empty());
        assert_eq!(ingress(&s, "c"), ["127.13.9.1"]);
        set_flag_pool("").unwrap();
    }

    #[test]
    fn spec_and_status() {
        let j = Json::parse(
            r#"{"spec":{"type":"LoadBalancer","externalTrafficPolicy":"Local","allocateLoadBalancerNodePorts":false}}"#,
        )
        .unwrap();
        let lb = parse_spec(&j, None).unwrap().unwrap();
        assert!(lb.local && !lb.node_ports && lb.ours());
        assert_eq!(status_json(&lb), "{}");
        let lb2 = Lb {
            ingress: vec!["127.13.0.10".into()],
            ..lb
        };
        assert!(status_json(&lb2).contains(r#""ip":"127.13.0.10","ipMode":"VIP""#));
        let bad = Json::parse(r#"{"spec":{"type":"LoadBalancer","externalTrafficPolicy":"Nope"}}"#)
            .unwrap();
        assert!(parse_spec(&bad, None).is_err());
        let not = Json::parse(r#"{"spec":{"type":"ClusterIP"}}"#).unwrap();
        assert!(parse_spec(&not, None).unwrap().is_none());
    }

    #[test]
    fn local_nodes() {
        note_node_peer("here", "127.0.0.1:5555");
        note_node_peer("there", "192.0.2.77:5555");
        assert!(node_is_local("here"));
        assert!(!node_is_local("there"));
        assert!(!node_is_local("unknown"));
    }
}
