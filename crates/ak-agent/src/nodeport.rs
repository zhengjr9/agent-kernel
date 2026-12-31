//! 节点自己的地址上的 NodePort（控制面的 nodeports.rs）：控制面发来节点端口的表
//! （`NODEPORTS ports=<十六进制>`，一行一个 `端口 协议`），节点在自己的地址上开这些端口
//! （[`Platform::node_port_open`]：内核节点是上联网卡的地址和 Pod 网络上节点的地址，模拟节点是 `--node-ip`）。
//! 表里没有的端口关掉；同一个端口的协议变了（端点从 HTTP 换成了按行的）重新开。
//!
//! 同一条消息的 `eps=` 是端点表（每个节点端口：Service、`externalTrafficPolicy`、`sessionAffinity` 的超时、
//! NetworkPolicy 对集群外客户端的结论，和端点的 Pod、节点、地址、端口；见控制面的 `endpoint_table`）。
//! 有了它节点自己转发，akd 不在数据通路上（相当于每个节点上的 kube-proxy）：
//!
//! - NetworkPolicy：`Local` 按客户端地址查 `ipBlock`，`Cluster`（客户端地址看不到了）只有“集群外都放行”时通过；
//! - 选端点：`Local` 只用本节点的端点，`Cluster` 用所有端点；`sessionAffinity: ClientIP` 按客户端地址记住
//!   选过的端点（超时之内一直用它，每次用到重新计时），第一次按客户端地址的哈希选，所以从不同节点进来的
//!   同一个客户端选到的也一样；否则轮流；按行的连接整条用同一个端点；
//! - 转发：端点在本节点上就地跑；在同一个 Pod 网络上的别的节点上就直接连 Pod 的地址（HTTP、原始 TCP、
//!   按行的、UDP，来源写成 `nodeport:<本节点>`，Pod 看不到客户端地址，相当于 SNAT）；在别的 Pod 网络上
//!   （模拟节点和内核节点之间）时才交给 akd 转（`NPFWD … ep=<Pod>`），HTTP 端口没有服务型 Pod 时也交给 akd
//!   （按请求起 Pod）。
//! - akd 不在（3 秒没收到 akd 的任何消息，akd 每秒发一次 `NPKEEP`）或者换主副本时：只用不经过 akd 就能到的端点，
//!   节点端口照样通；表留在节点上，新的 akd 发来新表才换。
//!
//! 没有 `eps=` 的老控制面：收到的请求都交给控制面选端点（`NPFWD`），控制面的回答（`NPDONE`）写回给客户端。
use super::*;

/// 控制面多久没回答就给客户端回 504（毫秒）
const NP_TIMEOUT_MS: u64 = 130_000;
/// 这么久（毫秒）没收到 akd 的消息就当它不在
const CP_ALIVE_MS: u64 = 3_000;
/// 按行的连接用哪个端点，记这么久（毫秒）
const LINE_KEEP_MS: u64 = 300_000;

/// 端点表里的一个 Service 端口
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct NpSvc {
    pub port: u16,
    pub udp: bool,
    pub local: bool,
    /// `sessionAffinity: ClientIP` 的超时（秒），0 是不按客户端
    pub aff: u64,
    /// NetworkPolicy：None 是集群外的客户端都放行，Some 是只放行这些 `net:` 网段（空的是都不放行）
    pub pol: Option<Vec<String>>,
    pub ns: String,
    pub name: String,
    /// HTTP 端口没有服务型 Pod 时交给 akd 按请求起 Pod
    pub on_demand: bool,
    pub eps: Vec<NpEp>,
}

/// 一个端点
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct NpEp {
    pub pod: u64,
    pub node: String,
    pub ip: String,
    pub port: u16,
}

/// 直接转给别的节点上的 Pod、等回答的请求
struct Fwd {
    conn: u32,
    deadline: u64,
    raw: bool,
}

/// 节点端口的状态（在 [`Agent`] 里）
#[derive(Default)]
pub(crate) struct NodePorts {
    /// 开着的：(端口, 协议)
    pub open: Vec<(u16, Proto)>,
    /// 开在了哪些地址上（收到的请求按它认出是节点端口）
    pub addrs: Vec<String>,
    /// 交给控制面、等回答的连接：连接号 → 截止时间（毫秒）
    pub wait: BTreeMap<u32, u64>,
    /// 上次开不了的原因（同一个原因只打一次日志）
    pub last_err: String,
    /// 端点表（没有时是老的控制面：都交给控制面）
    pub svcs: Option<Vec<NpSvc>>,
    /// `sessionAffinity: ClientIP`：(节点端口, UDP, 客户端地址) → (Pod, 最近用的时间)
    aff: BTreeMap<(u16, bool, String), (u64, u64)>,
    /// 按行的连接：连接号 → (Pod, 最近用的时间)
    lines: BTreeMap<u32, (u64, u64)>,
    /// 直接转给别的节点的请求：平台的请求编号 → 等着的连接
    fwd: BTreeMap<u32, Fwd>,
    /// 轮流选端点的计数
    rr: u64,
    /// 最近一次收到控制面的消息（毫秒）
    pub last_rx: u64,
    /// 下一次 `run_request` 不再查 NetworkPolicy（节点端口在本节点上就地交给端点时，已经查过了）
    pub trust_next: bool,
}

/// `NODEPORTS` 的 `eps=` → 端点表
pub(crate) fn parse_eps(t: &str) -> Vec<NpSvc> {
    let mut out: Vec<NpSvc> = Vec::new();
    for l in t.lines() {
        let w: Vec<&str> = l.split(' ').collect();
        match w.as_slice() {
            ["svc", port, udp, local, aff, pol, ns, name, rest @ ..] => {
                let (Ok(port), Ok(aff)) = (port.parse(), aff.parse()) else {
                    continue;
                };
                out.push(NpSvc {
                    port,
                    udp: *udp == "1",
                    local: *local == "1",
                    aff,
                    pol: match *pol {
                        "*" => None,
                        "-" => Some(Vec::new()),
                        p => Some(p.split(',').map(String::from).collect()),
                    },
                    ns: ns.to_string(),
                    name: name.to_string(),
                    on_demand: rest.first() == Some(&"1"),
                    eps: Vec::new(),
                });
            }
            ["ep", port, udp, pod, node, ip, eport] => {
                let (Ok(port), Ok(pod), Ok(eport)) =
                    (port.parse::<u16>(), pod.parse(), eport.parse())
                else {
                    continue;
                };
                let udp = *udp == "1";
                if let Some(s) = out
                    .iter_mut()
                    .rev()
                    .find(|s| s.port == port && s.udp == udp)
                {
                    s.eps.push(NpEp {
                        pod,
                        node: node.to_string(),
                        ip: ip.to_string(),
                        port: eport,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// NetworkPolicy 放不放行这个客户端（`Local` 时有客户端地址，`Cluster` 时没有）
pub(crate) fn policy_allows(pol: &Option<Vec<String>>, client: Option<[u8; 4]>) -> bool {
    match (pol, client) {
        (None, _) => true,
        (Some(nets), Some(ip)) => nets.iter().any(|e| {
            e.strip_prefix("net:").is_some_and(|b| {
                ak_proto::policy::entry_allows(&format!("{b}:*"), u32::from_be_bytes(ip), 0)
            })
        }),
        (Some(_), None) => false,
    }
}

/// 字符串的 FNV-1a 哈希（按客户端地址第一次选端点用：每个节点算出来一样）
fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// `NODEPORTS` 的表 → (端口, 协议)
pub fn parse_table(t: &str) -> Vec<(u16, Proto)> {
    t.lines()
        .filter_map(|l| {
            let (p, k) = l.trim().split_once(' ')?;
            Some((p.parse().ok()?, Proto::parse(k.trim())))
        })
        .collect()
}

impl Agent {
    /// 控制面发来节点端口的表
    pub(crate) fn on_nodeports(&mut self, m: &Msg, plat: &mut dyn Platform) {
        let want = parse_table(&m.get_text("ports").unwrap_or_default());
        let np = &mut self.nodeports;
        np.svcs = m.get_text("eps").map(|t| parse_eps(&t));
        // 关掉表里没有的（或者协议变了的）
        let mut keep = Vec::new();
        for (port, proto) in core::mem::take(&mut np.open) {
            if want.contains(&(port, proto)) {
                keep.push((port, proto));
            } else {
                plat.node_port_close(port, proto == Proto::Udp);
                plat.console(&format!("[agent] nodePort {port}: closed\n"));
            }
        }
        np.open = keep;
        for (port, proto) in want {
            if np.open.contains(&(port, proto)) {
                continue;
            }
            match plat.node_port_open(port, proto) {
                Ok(addrs) => {
                    plat.console(&format!(
                        "[agent] nodePort {port}/{} open on {}\n",
                        proto.name(),
                        addrs.join(", ")
                    ));
                    for a in addrs {
                        if !np.addrs.contains(&a) {
                            np.addrs.push(a);
                        }
                    }
                    np.open.push((port, proto));
                }
                Err(e) => {
                    if e != np.last_err {
                        plat.console(&format!("[agent] nodePort {port}: {e}\n"));
                        np.last_err = e;
                    }
                }
            }
        }
    }

    /// 服务型 Pod 的入站请求里有节点端口上的：自己转发，或者交给控制面（返回 true 表示处理了）
    pub(crate) fn node_port_request(
        &mut self,
        req: &Incoming,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> bool {
        let np = &mut self.nodeports;
        let Some(&(_, proto)) = np.open.iter().find(|(p, _)| *p == req.port) else {
            return false;
        };
        if !np.addrs.iter().any(|a| *a == req.ip) {
            return false;
        }
        let udp = proto == Proto::Udp;
        let svc = np
            .svcs
            .as_ref()
            .and_then(|v| v.iter().find(|s| s.port == req.port && s.udp == udp))
            .cloned();
        match svc {
            Some(svc) => self.node_port_direct(&svc, proto, req, link, plat),
            None if np.svcs.is_some() => {
                // 端点表里没有这个端口（Service 刚删掉）：和 akd 一样回 404
                plat.respond(
                    req.conn,
                    404,
                    &format!("no service on nodePort {}\n", req.port),
                );
            }
            None => self.node_port_to_cp(req, proto, None, link, plat),
        }
        true
    }

    /// 交给控制面（`NPFWD`）；`ep` 是节点已经选好的端点
    fn node_port_to_cp(
        &mut self,
        req: &Incoming,
        proto: Proto,
        ep: Option<u64>,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        let mut l = Line::new("NPFWD")
            .num("conn", u64::from(req.conn))
            .num("port", u64::from(req.port))
            .num("udp", (proto == Proto::Udp) as u64)
            .kv("peer", &req.peer)
            .kv("method", &req.method)
            .text("path", &req.path)
            .text("body", &req.body);
        if proto == Proto::Line {
            l = l.num("lconn", u64::from(req.conn));
        }
        if let Some(e) = ep {
            l = l.num("ep", e);
        }
        link.write_str(&l.finish());
        self.nodeports
            .wait
            .insert(req.conn, plat.millis().saturating_add(NP_TIMEOUT_MS));
    }

    /// 控制面还在吗（最近 3 秒收到过它的消息）
    fn cp_alive(&self, now: u64) -> bool {
        self.registered && now.saturating_sub(self.nodeports.last_rx) < CP_ALIVE_MS
    }

    /// 这个端点不经过 akd 能不能到：在本节点上，或者和本节点在同一个 Pod 网络上（地址的前两段一样）
    fn np_reachable(&self, ep: &NpEp, async_ok: bool) -> bool {
        if ep.node == self.info.name {
            return true;
        }
        let same_net =
            |a: &str, b: &str| match (ak_proto::dns::parse_ipv4(a), ak_proto::dns::parse_ipv4(b)) {
                (Some(x), Some(y)) => x[..2] == y[..2],
                _ => false,
            };
        async_ok
            && self
                .pod_ip
                .as_deref()
                .is_some_and(|me| same_net(me, &ep.ip))
    }

    /// 端点表在手：自己查 NetworkPolicy、选端点、转发
    fn node_port_direct(
        &mut self,
        svc: &NpSvc,
        proto: Proto,
        req: &Incoming,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        let now = plat.millis();
        let client = ak_proto::dns::parse_ipv4(&req.peer);
        let pol_client = if svc.local { client } else { None };
        if !policy_allows(&svc.pol, pol_client) {
            plat.respond(
                req.conn,
                403,
                &format!(
                    "service {}/{}: ingress on port {} denied by NetworkPolicy\n",
                    svc.ns, svc.name, req.port
                ),
            );
            return;
        }
        let alive = self.cp_alive(now);
        let async_ok = plat.http_async();
        // 候选：Local 只要本节点的；akd 不在时只要不经过 akd 就能到的
        let me = self.info.name.clone();
        let cands: Vec<&NpEp> = svc
            .eps
            .iter()
            .filter(|e| !svc.local || e.node == me)
            .filter(|e| alive || self.np_reachable(e, async_ok))
            .collect();
        let raw = matches!(req.method.as_str(), "TCP" | "LINE" | "UDP");
        if cands.is_empty() {
            let msg = if svc.local {
                format!(
                    "service {}/{} has no endpoints on node {me} (externalTrafficPolicy: Local)\n",
                    svc.ns, svc.name
                )
            } else if svc.eps.is_empty() && svc.on_demand && !raw && alive {
                // HTTP、没有服务型 Pod：akd 按请求起 Pod（和 services/proxy 一样）
                self.node_port_to_cp(req, proto, None, link, plat);
                return;
            } else if svc.eps.is_empty() {
                format!("service {}/{} has no endpoints\n", svc.ns, svc.name)
            } else {
                format!(
                    "service {}/{}: no endpoint reachable without the control plane\n",
                    svc.ns, svc.name
                )
            };
            plat.respond(req.conn, 503, &msg);
            return;
        }
        // 按行的连接、sessionAffinity 记着的端点
        let np = &mut self.nodeports;
        np.lines
            .retain(|_, v| now.saturating_sub(v.1) < LINE_KEEP_MS);
        let aff_ms = svc.aff.saturating_mul(1000);
        np.aff
            .retain(|_, v| now.saturating_sub(v.1) < aff_ms.max(1));
        let akey = (svc.port, svc.udp, req.peer.clone());
        let sticky = if req.method == "LINE" {
            np.lines.get(&req.conn).map(|v| v.0)
        } else {
            None
        }
        .or_else(|| {
            (svc.aff > 0)
                .then(|| np.aff.get(&akey).map(|v| v.0))
                .flatten()
        });
        let pick = match sticky.and_then(|p| cands.iter().position(|e| e.pod == p)) {
            Some(i) => i,
            None if svc.aff > 0 => {
                // 第一次：按客户端地址的哈希在按 Pod 编号排好的候选里选（每个节点选到的一样）
                let mut order: Vec<usize> = (0..cands.len()).collect();
                order.sort_by_key(|&i| cands[i].pod);
                order[(fnv(&req.peer) % cands.len() as u64) as usize]
            }
            None => {
                np.rr = np.rr.wrapping_add(1);
                (np.rr % cands.len() as u64) as usize
            }
        };
        let ep = cands[pick].clone();
        if req.method == "LINE" {
            np.lines.insert(req.conn, (ep.pod, now));
        }
        if svc.aff > 0 {
            np.aff.insert(akey, (ep.pod, now));
        }
        let source = format!("nodeport:{me}");
        if ep.node == me {
            // 本节点上的端点：就地跑。Local 时 Pod 看到客户端地址（NetworkPolicy 也按它查）
            let Some(i) = find_server(&self.servers, &ep.ip, ep.port) else {
                plat.respond(
                    req.conn,
                    503,
                    "the endpoint pod is not serving on this node\n",
                );
                return;
            };
            let one = Incoming {
                conn: req.conn,
                ip: ep.ip.clone(),
                port: ep.port,
                method: req.method.clone(),
                path: req.path.clone(),
                body: req.body.clone(),
                source: if svc.local { String::new() } else { source },
                // Local：Pod 看到客户端地址；Cluster：看不到（相当于 SNAT）
                peer: if svc.local {
                    req.peer.clone()
                } else {
                    String::new()
                },
            };
            // 并发模式下交给 svcpar（按 Pod 限并发、排队、超时），单线程模式下当场跑
            let reply = crate::svcpar::Reply::Conn {
                conn: req.conn,
                raw,
            };
            self.dispatch_request(i, one, reply, true, link, plat);
            return;
        }
        if !self.np_reachable(&ep, async_ok) {
            // 别的 Pod 网络上的端点：经 akd 转
            self.node_port_to_cp(req, proto, Some(ep.pod), link, plat);
            return;
        }
        // 同一个 Pod 网络上的别的节点：直接连 Pod 的地址
        let Some(ip) = ak_proto::dns::parse_ipv4(&ep.ip) else {
            plat.respond(req.conn, 502, "bad endpoint address\n");
            return;
        };
        let (url, body) = match req.method.as_str() {
            "UDP" => (
                format!("udp://{}:{}", ep.ip, ep.port),
                format!("{RAW_SOURCE}{source}\n{}", req.body),
            ),
            "TCP" | "LINE" => (
                format!("tcp://{}:{}", ep.ip, ep.port),
                format!(
                    "{RAW_SOURCE}{source}\n{}{}",
                    req.body,
                    if req.method == "LINE" { "\n" } else { "" }
                ),
            ),
            _ => (
                format!("http://{}:{}{}", ep.ip, ep.port, req.path),
                req.body.clone(),
            ),
        };
        match plat.http_begin(&req.method, &url, &body, Some(ip), &source) {
            Ok(id) => {
                self.nodeports.fwd.insert(
                    id,
                    Fwd {
                        conn: req.conn,
                        deadline: now.saturating_add(NP_TIMEOUT_MS),
                        raw,
                    },
                );
            }
            Err(e) => plat.respond(req.conn, 502, &format!("{e}\n")),
        }
    }

    /// 直接转出去的请求有回答了：写回给客户端（返回这一轮有没有完成的）
    pub(crate) fn node_port_poll(&mut self, plat: &mut dyn Platform) -> bool {
        if self.nodeports.fwd.is_empty() {
            return false;
        }
        let now = plat.millis();
        let ids: Vec<u32> = self.nodeports.fwd.keys().copied().collect();
        let mut any = false;
        for id in ids {
            let done = match plat.http_poll(id) {
                Some(r) => Some(r),
                None if self
                    .nodeports
                    .fwd
                    .get(&id)
                    .is_some_and(|f| f.deadline <= now) =>
                {
                    plat.http_abort(id);
                    Some(Err("the endpoint did not answer".into()))
                }
                None => None,
            };
            let Some(r) = done else { continue };
            let Some(f) = self.nodeports.fwd.remove(&id) else {
                continue;
            };
            any = true;
            match r {
                Ok((code, body)) => {
                    plat.respond(f.conn, if f.raw && code < 400 { 200 } else { code }, &body)
                }
                Err(e) => plat.respond(f.conn, 502, &format!("{e}\n")),
            }
        }
        any
    }

    /// 这个请求是节点端口转来的（`nodeport:<节点>`），而且端点表说这个 Pod 是一个集群外都放行的
    /// `Cluster` 节点端口的端点：NetworkPolicy 已经在收到请求的节点上查过了
    pub(crate) fn node_port_trusted(&self, pod: u64, source: &str) -> bool {
        source.starts_with("nodeport:")
            && self.nodeports.svcs.as_ref().is_some_and(|v| {
                v.iter()
                    .any(|s| !s.local && s.pol.is_none() && s.eps.iter().any(|e| e.pod == pod))
            })
    }

    /// 控制面的回答（`NPDONE conn= code= body=`）
    pub(crate) fn on_npdone(&mut self, m: &Msg, plat: &mut dyn Platform) {
        let Some(conn) = m.get_u64("conn").map(|c| c as u32) else {
            return;
        };
        if self.nodeports.wait.remove(&conn).is_none() {
            return;
        }
        let code = m.get_u64("code").unwrap_or(200) as u16;
        plat.respond(conn, code, &m.get_text("body").unwrap_or_default());
    }

    /// 等太久的连接回 504
    pub(crate) fn node_port_expire(&mut self, plat: &mut dyn Platform) {
        if self.nodeports.wait.is_empty() {
            return;
        }
        let now = plat.millis();
        let late: Vec<u32> = self
            .nodeports
            .wait
            .iter()
            .filter(|(_, d)| **d <= now)
            .map(|(c, _)| *c)
            .collect();
        for c in late {
            self.nodeports.wait.remove(&c);
            plat.respond(c, 504, "the control plane did not answer\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_parsing() {
        assert_eq!(
            parse_table("30080 http\n30081 line\n30053 udp\nbad\n"),
            vec![
                (30080, Proto::Http),
                (30081, Proto::Line),
                (30053, Proto::Udp)
            ]
        );
        assert!(parse_table("").is_empty());
    }

    #[test]
    fn endpoint_table_and_policy() {
        let v = parse_eps(
            "svc 30080 0 1 10800 net:10.0.0.0/8!10.1.0.0/16 default web 1\nep 30080 0 7 sim-a 127.10.1.5 8080\nep 30080 0 9 sim-b 127.10.2.5 8080\nsvc 30053 1 0 0 * default dns 0\nep 30053 1 4 sim-b 127.10.2.9 53\nsvc 30081 0 0 0 - default closed 0\nbad line\n",
        );
        assert_eq!(v.len(), 3);
        assert!(v[0].local && v[0].aff == 10800 && v[0].on_demand && v[0].eps.len() == 2);
        assert_eq!(v[0].eps[1].ip, "127.10.2.5");
        assert!(v[1].udp && v[1].pol.is_none() && v[1].eps[0].port == 53);
        assert!(policy_allows(&v[0].pol, Some([10, 2, 3, 4])));
        assert!(!policy_allows(&v[0].pol, Some([10, 1, 3, 4])));
        assert!(!policy_allows(&v[0].pol, Some([192, 168, 0, 1])));
        assert!(!policy_allows(&v[0].pol, None));
        assert!(policy_allows(&v[1].pol, None));
        assert!(!policy_allows(&v[2].pol, Some([10, 2, 3, 4])));
        assert_eq!(fnv("127.0.0.1"), fnv("127.0.0.1"));
        assert_ne!(fnv("127.0.0.1"), fnv("127.0.0.2"));
    }
}
