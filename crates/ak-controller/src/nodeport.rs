//! NodePort Service（相当于 kube-proxy 的 NodePort 规则）：`akd --node-ports ADDR` 时，控制面在 ADDR 上
//! 给每个 `type: NodePort` 的 Service 端口开一个监听（`nodePort`，30000–32767），连上来的流量转给 Service：
//!
//! - 端点是原始 TCP 的服务型 Pod（端口名 `tcp` / `tcp-…`）：读到对方关掉写方向或停顿 300 毫秒，整段字节经端点
//!   所在节点的链路交给 Pod（`INVOKE method=TCP`），输出原样写回后关闭；
//! - 否则按 HTTP/1.1 处理，和 `services/proxy`、Ingress 一样转给 Service（服务型 Pod，或按请求起 Pod）。
//!
//! 节点是宿主机上的虚拟机和模拟进程，宿主机就是集群对外的“节点地址”，所以节点端口开在控制面所在的机器上，
//! 不在每个节点自己的网卡上。只有主副本转发（节点只连主副本）。
//!
//! `protocol: UDP` 的 Service 端口开 UDP 的节点端口：每个数据报交给一个端点（`INVOKE method=UDP`），
//! 输出作为一个数据报回给发送方。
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
    // (节点端口, 是不是 UDP) → 停下的开关
    let mut open: HashMap<(u16, bool), Arc<AtomicBool>> = HashMap::new();
    loop {
        let want: HashSet<(u16, bool)> = {
            let s = st.lock().unwrap();
            s.services
                .values()
                .filter(|v| v.node_port)
                .flat_map(|v| v.ports.iter())
                .filter(|p| p.node_port != 0)
                .map(|p| (p.node_port as u16, p.protocol == "UDP"))
                .collect()
        };
        open.retain(|p, stop| {
            let keep = want.contains(p);
            if !keep {
                stop.store(true, Ordering::Relaxed);
            }
            keep
        });
        for (p, udp) in want {
            if open.contains_key(&(p, udp)) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            if udp {
                match std::net::UdpSocket::bind((addr, p)) {
                    Ok(u) => {
                        let _ = u.set_read_timeout(Some(Duration::from_millis(200)));
                        eprintln!("[akd] nodePort {p}/UDP open on {addr}");
                        let (st, stop) = (st.clone(), stop.clone());
                        thread::spawn(move || udp_loop(u, p, st, stop));
                    }
                    Err(e) => eprintln!("[akd] nodePort {p}/UDP on {addr}: {e}"),
                }
                open.insert((p, true), stop);
                continue;
            }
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
            open.insert((p, false), stop);
        }
        // 每 50 毫秒看一次：Service 建好后节点端口很快就能连（Pod 可能不到 300 毫秒就 Ready，
        // `kubectl apply` 再 `kubectl wait` 之后马上连节点端口不该被拒绝）
        thread::sleep(Duration::from_millis(50));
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

/// UDP 的节点端口：每个数据报交给一个端点，回答作为一个数据报发回去。
fn udp_loop(u: std::net::UdpSocket, port: u16, st: Shared, stop: Arc<AtomicBool>) {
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
            lookup(&s, port, true)
        };
        let Some((ns, name, _)) = target else {
            continue;
        };
        let (data, reply, st) = (buf[..n].to_vec(), u.try_clone(), st.clone());
        let Ok(reply) = reply else { continue };
        thread::spawn(move || {
            let who = format!("nodePort {port}/UDP");
            let picked = crate::svcaff::with_client(Some(from.ip()), true, || {
                pick_p(&st, &ns, &name, "UDP")
            });
            let out = picked.and_then(|(pod, node, ep_port, _)| {
                invoke_pod(&st, pod, &node, ep_port, "UDP", &data, &who, 0)
            });
            if let Ok(out) = out {
                let _ = reply.send_to(&out[..out.len().min(1400)], from);
            }
        });
    }
}

/// 节点端口 → (命名空间, Service 名, Service 端口)。
fn lookup(s: &crate::state::State, port: u16, udp: bool) -> Option<(String, String, u16)> {
    s.services.iter().find_map(|((ns, name), v)| {
        let p = v.ports.iter().find(|p| {
            v.node_port && p.node_port == u64::from(port) && (p.protocol == "UDP") == udp
        })?;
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

/// 给这条连接选一个端点：(Pod, 节点, 端口, 协议 `http` / `tcp` / `line`)。按行的连接整条用同一个端点。
pub fn pick(st: &Shared, ns: &str, name: &str) -> Result<(u64, String, u16, &'static str), String> {
    pick_p(st, ns, name, "TCP")
}

/// 同上，NetworkPolicy 按 `proto`（UDP 的节点端口是 UDP）检查。
fn pick_p(
    st: &Shared,
    ns: &str,
    name: &str,
    proto: &str,
) -> Result<(u64, String, u16, &'static str), String> {
    let mut s = st.lock().unwrap();
    crate::netpol::check_proxy_p(&s, ns, name, proto)?;
    let (pod, node, _, port) = crate::netsvc::pick_endpoint(&mut s, ns, name)
        .ok_or_else(|| format!("service {ns}/{name} has no endpoints"))?;
    let proto = s
        .tasks
        .get(&pod)
        .map(|t| t.spec.port_proto(port))
        .unwrap_or("http");
    Ok((pod, node, port, proto))
}

/// 经端点所在节点的链路把一段字节交给 Pod（`INVOKE method=TCP` 或 `LINE`），等它的输出。
pub fn invoke_pod(
    st: &Shared,
    pod: u64,
    node: &str,
    port: u16,
    method: &str,
    data: &[u8],
    who: &str,
    conn: u32,
) -> Result<Vec<u8>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut s = st.lock().unwrap();
        s.event(
            node,
            &format!("task:{pod}"),
            "service.tcp",
            &format!("{who} {method} ({} bytes)", data.len()),
        );
        let req = crate::netsvc::HttpReq {
            method: method.into(),
            url: format!("tcp://pod:{port}"),
            body: String::from_utf8_lossy(data).into_owned(),
        };
        crate::netsvc::invoke_conn(
            &mut s,
            pod,
            node,
            &req,
            "",
            crate::state::Invoke::Waiter(tx),
            conn,
        )?;
    }
    match rx.recv_timeout(Duration::from_secs(120)) {
        Ok((_, body)) => Ok(body.into_bytes()),
        Err(_) => Err("service backend did not answer in 120s".into()),
    }
}

/// 有没有不是 HTTP 的端点（先看一眼决定按什么读）。
fn raw_endpoint(s: &crate::state::State, ns: &str, name: &str) -> bool {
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

fn handle(mut c: TcpStream, port: u16, st: &Shared) -> std::io::Result<()> {
    let _ = c.set_nonblocking(false);
    let (target, raw) = {
        let s = st.lock().unwrap();
        if !s.is_leader() {
            return c.write_all(b"this replica is not the leader\n");
        }
        let t = lookup(&s, port, false);
        let raw = t
            .as_ref()
            .is_some_and(|(ns, name, _)| raw_endpoint(&s, ns, name));
        (t, raw)
    };
    let Some((ns, name, svc_port)) = target else {
        return Ok(());
    };
    let who = format!("nodePort {port}");
    // sessionAffinity 按连接的对端地址；externalTrafficPolicy: Local 只用本地节点上的端点（svcaff.rs）
    let peer = c.peer_addr().ok().map(|a| a.ip());
    if crate::svcaff::local_unavailable(&st.lock().unwrap(), &ns, &name) {
        let msg =
            format!("service {ns}/{name} has no local endpoints (externalTrafficPolicy: Local)\n");
        if raw {
            return c.write_all(msg.as_bytes());
        }
        // 先读完请求再回答：不读就关连接，接收缓冲里没读的请求会让内核回 RST，对方可能收不到回答
        let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = read_req(&mut c);
        return write_resp(
            &mut c,
            &crate::api::Resp {
                code: 503,
                ctype: "text/plain",
                body: msg,
            },
        );
    }
    if raw {
        let (pod, node, ep_port, proto) =
            match crate::svcaff::with_client(peer, true, || pick(st, &ns, &name)) {
                Ok(x) => x,
                Err(e) => return c.write_all(format!("{e}\n").as_bytes()),
            };
        if proto == "line" {
            // 按行：连接一直开着，每收到一行交给同一个 Pod，回答写回去，直到对方关掉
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
                let out = invoke_pod(st, pod, &node, ep_port, "LINE", &text, &who, conn)
                    .unwrap_or_else(|e| format!("{e}\n").into_bytes());
                c.write_all(&out)?;
            }
            let _ = c.shutdown(std::net::Shutdown::Both);
            return Ok(());
        }
        let data = read_raw(&mut c)?;
        let out = invoke_pod(st, pod, &node, ep_port, "TCP", &data, &who, 0)
            .unwrap_or_else(|e| format!("{e}\n").into_bytes());
        c.write_all(&out)?;
        let _ = c.shutdown(std::net::Shutdown::Both);
        return Ok(());
    }
    c.set_read_timeout(Some(Duration::from_secs(30)))?;
    let Some(req) = read_req(&mut c)? else {
        return Ok(());
    };
    let resp = crate::svcaff::with_client(peer, true, || {
        crate::k8s_api::call_service(
            st,
            &ns,
            &name,
            Some(svc_port),
            &req.method,
            &req.target,
            &req.body,
            &who,
        )
    });
    write_resp(&mut c, &resp)
}
