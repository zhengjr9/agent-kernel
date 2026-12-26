//! NodePort Service（相当于 kube-proxy 的 NodePort 规则）：`akd --node-ports ADDR` 时，控制面在 ADDR 上
//! 给每个 `type: NodePort` 的 Service 端口开一个监听（`nodePort`，30000–32767），连上来的流量转给 Service：
//!
//! - 端点是原始 TCP 的服务型 Pod（端口名 `tcp` / `tcp-…`）：读到对方关掉写方向或停顿 300 毫秒，整段字节经端点
//!   所在节点的链路交给 Pod（`INVOKE method=TCP`），输出原样写回后关闭；
//! - 否则按 HTTP/1.1 处理，和 `services/proxy`、Ingress 一样转给 Service（服务型 Pod，或按请求起 Pod）。
//!
//! 节点是宿主机上的虚拟机和模拟进程，宿主机就是集群对外的“节点地址”，所以节点端口开在控制面所在的机器上，
//! 不在每个节点自己的网卡上。只有主副本转发（节点只连主副本）。
use crate::api::{read_req, write_resp};
use crate::Shared;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// 节点端口的范围（和 kube-apiserver 默认的 `--service-node-port-range` 一样）。
pub const RANGE: std::ops::RangeInclusive<u64> = 30000..=32767;

/// 按 Service 的节点端口开关监听，一直跑。
pub fn serve(addr: IpAddr, st: Shared) {
    let mut open: HashMap<u16, Arc<AtomicBool>> = HashMap::new();
    loop {
        let want: HashSet<u16> = {
            let s = st.lock().unwrap();
            s.services
                .values()
                .filter(|v| v.node_port)
                .flat_map(|v| v.ports.iter())
                .filter(|p| p.node_port != 0)
                .map(|p| p.node_port as u16)
                .collect()
        };
        open.retain(|p, stop| {
            let keep = want.contains(p);
            if !keep {
                stop.store(true, Ordering::Relaxed);
            }
            keep
        });
        for p in want {
            if open.contains_key(&p) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            match TcpListener::bind((addr, p)) {
                Ok(l) => {
                    let _ = l.set_nonblocking(true);
                    eprintln!("[akd] nodePort {p} open on {addr}");
                    let (st, stop) = (st.clone(), stop.clone());
                    thread::spawn(move || accept_loop(l, p, st, stop));
                }
                // 端口被别的程序占着：记下来不再重试，Service 去掉这个端口再加回来时重试
                Err(e) => eprintln!("[akd] nodePort {p} on {addr}: {e}"),
            }
            open.insert(p, stop);
        }
        thread::sleep(Duration::from_millis(300));
    }
}

fn accept_loop(l: TcpListener, port: u16, st: Shared, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match l.accept() {
            Ok((c, _)) => {
                let st = st.clone();
                thread::spawn(move || {
                    let _ = handle(c, port, &st);
                });
            }
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// 节点端口 → (命名空间, Service 名, Service 端口)。
fn lookup(s: &crate::state::State, port: u16) -> Option<(String, String, u16)> {
    s.services.iter().find_map(|((ns, name), v)| {
        let p = v
            .ports
            .iter()
            .find(|p| v.node_port && p.node_port == u64::from(port))?;
        Some((ns.clone(), name.clone(), p.port as u16))
    })
}

/// 原始 TCP 的请求：读到对方关掉写方向，或者收到一些字节后停顿 300 毫秒（最多 5 秒、64 KiB）。
pub fn read_raw(c: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let start = Instant::now();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let wait = if buf.is_empty() {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(300)
        };
        c.set_read_timeout(Some(wait))?;
        match c.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            Err(e) => return Err(e),
        }
        if buf.len() > 64 * 1024 || start.elapsed() > Duration::from_secs(5) {
            break;
        }
    }
    Ok(buf)
}

/// 把一段原始字节交给 Service 的一个原始 TCP 端点，等它的输出。
/// Ok(None)：Service 的端点不是原始 TCP 的（调用方按 HTTP 处理）。
pub fn raw_to_service(
    st: &Shared,
    ns: &str,
    name: &str,
    data: &[u8],
    who: &str,
) -> Result<Option<Vec<u8>>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut s = st.lock().unwrap();
        crate::netpol::check_proxy(&s, ns, name)?;
        let Some((pod, node, _, port)) = crate::netsvc::pick_endpoint(&mut s, ns, name) else {
            return Err(format!("service {ns}/{name} has no endpoints"));
        };
        let raw = s
            .tasks
            .get(&pod)
            .is_some_and(|t| t.spec.raw_ports.iter().any(|(p, _)| *p == port));
        if !raw {
            return Ok(None);
        }
        s.event(
            &node,
            &format!("task:{pod}"),
            "service.tcp",
            &format!("{who} -> {ns}/{name} ({} bytes)", data.len()),
        );
        let req = crate::netsvc::HttpReq {
            method: "TCP".into(),
            url: format!("tcp://{name}.{ns}:{port}"),
            body: String::from_utf8_lossy(data).into_owned(),
        };
        crate::netsvc::invoke(
            &mut s,
            pod,
            &node,
            &req,
            "",
            crate::state::Invoke::Waiter(tx),
        )?;
    }
    match rx.recv_timeout(Duration::from_secs(120)) {
        Ok((_, body)) => Ok(Some(body.into_bytes())),
        Err(_) => Err("service backend did not answer in 120s".into()),
    }
}

/// 有没有原始 TCP 的端点（先看一眼决定按什么读）。
fn raw_endpoint(s: &crate::state::State, ns: &str, name: &str) -> bool {
    let Some(svc) = s.services.get(&(ns.to_string(), name.to_string())) else {
        return false;
    };
    crate::netsvc::endpoints(s, ns, svc)
        .iter()
        .any(|(pod, _, _, port)| {
            s.tasks
                .get(pod)
                .is_some_and(|t| t.spec.raw_ports.iter().any(|(p, _)| p == port))
        })
}

fn handle(mut c: TcpStream, port: u16, st: &Shared) -> std::io::Result<()> {
    let _ = c.set_nonblocking(false);
    let (target, raw) = {
        let s = st.lock().unwrap();
        if !s.is_leader() {
            return c.write_all(b"this replica is not the leader\n");
        }
        let t = lookup(&s, port);
        let raw = t
            .as_ref()
            .is_some_and(|(ns, name, _)| raw_endpoint(&s, ns, name));
        (t, raw)
    };
    let Some((ns, name, svc_port)) = target else {
        return Ok(());
    };
    let who = format!("nodePort {port}");
    if raw {
        let data = read_raw(&mut c)?;
        let out = match raw_to_service(st, &ns, &name, &data, &who) {
            Ok(Some(out)) => out,
            Ok(None) => b"service endpoint is not a raw TCP port\n".to_vec(),
            Err(e) => format!("{e}\n").into_bytes(),
        };
        c.write_all(&out)?;
        let _ = c.shutdown(std::net::Shutdown::Both);
        return Ok(());
    }
    c.set_read_timeout(Some(Duration::from_secs(30)))?;
    let Some(req) = read_req(&mut c)? else {
        return Ok(());
    };
    let resp = crate::k8s_api::call_service(
        st,
        &ns,
        &name,
        Some(svc_port),
        &req.method,
        &req.target,
        &req.body,
        &who,
    );
    write_resp(&mut c, &resp)
}
