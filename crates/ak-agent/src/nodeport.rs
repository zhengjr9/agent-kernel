//! 节点自己的地址上的 NodePort（控制面的 nodeports.rs）：控制面发来节点端口的表
//! （`NODEPORTS ports=<十六进制>`，一行一个 `端口 协议`），节点在自己的地址上开这些端口
//! （[`Platform::node_port_open`]：内核节点是上联网卡的地址和 Pod 网络上节点的地址，模拟节点是 `--node-ip`），
//! 收到的请求交给控制面选端点（`NPFWD`），控制面的回答（`NPDONE`）写回给客户端。
//! 表里没有的端口关掉；同一个端口的协议变了（端点从 HTTP 换成了按行的）重新开。
use super::*;

/// 控制面多久没回答就给客户端回 504（毫秒）
const NP_TIMEOUT_MS: u64 = 130_000;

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

    /// 服务型 Pod 的入站请求里有节点端口上的：交给控制面（返回 true 表示处理了）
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
        link.write_str(&l.finish());
        np.wait
            .insert(req.conn, plat.millis().saturating_add(NP_TIMEOUT_MS));
        true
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
}
