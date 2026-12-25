//! 节点网关：每个内核实例的 COM2 被 QEMU 接成一条 TCP 连接，连到这里。
use crate::state::{Node, State};
use crate::{llm, Shared};
use ak_proto::{split_list, Line, Msg};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

pub fn serve(listener: TcpListener, st: Shared) {
    for conn in listener.incoming() {
        match conn {
            Ok(s) => {
                let st = st.clone();
                thread::spawn(move || handle(s, st));
            }
            Err(e) => eprintln!("[gateway] accept: {e}"),
        }
    }
}

/// 高可用：不是主副本时拒绝节点，节点会换下一个控制面地址。
fn reject_not_leader(mut stream: &TcpStream) {
    let _ = stream.write_all(
        Line::new("REJECT")
            .kv("reason", "not-leader")
            .finish()
            .as_bytes(),
    );
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn handle(stream: TcpStream, st: Shared) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let _ = stream.set_nodelay(true);
    if !st.lock().unwrap().is_leader() {
        reject_not_leader(&stream);
        return;
    }
    let ctl = match stream.try_clone() {
        Ok(c) => c,
        Err(_) => return,
    };
    let (tx, rx) = mpsc::channel::<String>();
    let mut wr = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    thread::spawn(move || {
        for line in rx {
            if wr.write_all(line.as_bytes()).is_err() {
                break;
            }
        }
    });
    let conn = st.lock().unwrap().conn_id();
    // 新连接先让节点重新注册：控制面重启后，已经注册过的内核 agent 不会主动再发 HELLO
    let _ = tx.send(Line::new("RESYNC").finish());
    let mut name: Option<String> = None;
    let reader = BufReader::new(stream);
    for line in reader.split(b'\n') {
        let Ok(line) = line else { break };
        let line = String::from_utf8_lossy(&line).into_owned();
        let Some(m) = Msg::parse(&line) else { continue };
        let mut s = st.lock().unwrap();
        // 这个副本不再是主副本了：断开，让节点去找新的主副本
        if !s.is_leader() {
            drop(s);
            reject_not_leader(&ctl);
            break;
        }
        match m.verb {
            "HELLO" => {
                let Some(n) = m.get("node") else { continue };
                let n = n.to_string();
                // 引导令牌：控制面配置了 --node-token 时，节点必须带上匹配的 token 才能加入
                if let Some(want) = &s.auth.node_token {
                    if m.get("token") != Some(want.as_str()) {
                        eprintln!("[gateway] rejected node {n} from {peer}: bad bootstrap token");
                        s.event_for(
                            Some(crate::state::ObjRef::node(&n)),
                            &n,
                            "gateway",
                            "node.rejected",
                            "bad bootstrap token",
                        );
                        let _ = tx.send(Line::new("REJECT").kv("reason", "bad-token").finish());
                        break;
                    }
                }
                register(&mut s, &n, &m, conn, tx.clone());
                if name.as_deref() != Some(&n) {
                    eprintln!("[gateway] node {n} registered from {peer}");
                }
                name = Some(n);
            }
            _ => {
                let Some(n) = name.clone() else {
                    let _ = tx.send(Line::new("RESYNC").finish());
                    continue;
                };
                if let Some(node) = s.nodes.get_mut(&n) {
                    node.last_seen = Instant::now();
                }
                if m.verb == "API" {
                    api_request(&mut s, &st, &n, &m, &tx);
                    continue;
                }
                on_message(&mut s, &n, &m, &tx);
            }
        }
    }
    if let Some(n) = name {
        let mut s = st.lock().unwrap();
        let mine = s.nodes.get(&n).map(|x| x.conn == conn).unwrap_or(false);
        if mine {
            if let Some(node) = s.nodes.get_mut(&n) {
                node.connected = false;
                node.tx = None;
            }
            s.node_lost(&n, "disconnected");
            s.event_for(
                Some(crate::state::ObjRef::node(&n)),
                &n,
                "gateway",
                "node.down",
                "connection closed",
            );
            eprintln!("[gateway] node {n} disconnected");
        }
    }
}

const MAX_API_RESPONSE: usize = 96 * 1024;

/// Agent 的 `api` 工具：以任务所在 Pod 的 ServiceAccount 身份执行一次 API 请求，结果用 ANSWER 返回。
fn api_request(s: &mut State, st: &Shared, node: &str, m: &Msg, tx: &mpsc::Sender<String>) {
    let Some(id) = m.get_u64("task") else { return };
    let answer = move |text: Result<String, String>| {
        let l = Line::new("ANSWER").num("task", id);
        match text {
            Ok(t) => l.text("text", &t).finish(),
            Err(e) => l.text("error", &e).finish(),
        }
    };
    // 只认真正跑在这个节点上的任务，节点不能冒充别的 Pod 的身份
    let Some(t) = s
        .tasks
        .get(&id)
        .filter(|t| t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running)
    else {
        let _ = tx.send(answer(Err("task is not running on this node".into())));
        return;
    };
    let ns = t.meta.namespace.clone();
    let sa = t
        .spec
        .service_account
        .clone()
        .unwrap_or_else(|| crate::serviceaccount::DEFAULT.into());
    if crate::serviceaccount::lookup(s, &ns, &sa).is_none() {
        let _ = tx.send(answer(Err(format!(
            "serviceaccount \"{sa}\" not found in {ns}"
        ))));
        return;
    }
    let method = m.get("method").unwrap_or("GET").to_uppercase();
    let (path, query) = crate::api::split_target(&m.get_text("path").unwrap_or_default());
    let body = m.get_text("body").unwrap_or_default();
    s.event(
        node,
        &format!("task:{id}"),
        "api",
        &format!("{method} {path} as {ns}/{sa}"),
    );
    let user = crate::serviceaccount::user_of(&ns, &sa);
    let req = crate::api::Req {
        method,
        path,
        query,
        raw: body.clone().into_bytes(),
        body,
        ctype: "application/merge-patch+json".into(),
        ..Default::default()
    };
    // 在独立线程里执行：路由要自己拿状态锁
    let (st, tx) = (st.clone(), tx.clone());
    thread::spawn(move || {
        let (code, body) = crate::api::call_as(&st, user, req);
        // 节点一行最多 256 KiB（十六进制编码后），太大的响应不往回送
        let r = if code < 300 && body.len() > MAX_API_RESPONSE {
            Err(format!(
                "response is {} bytes, more than {MAX_API_RESPONSE}; narrow it with a label or field selector",
                body.len()
            ))
        } else if code < 300 {
            Ok(body)
        } else {
            let msg = crate::json::Json::parse(&body)
                .ok()
                .and_then(|j| {
                    j.get("message")
                        .and_then(crate::json::Json::str)
                        .map(String::from)
                })
                .unwrap_or(body);
            Err(format!("HTTP {code}: {msg}"))
        };
        let _ = tx.send(answer(r));
    });
}

fn register(s: &mut State, name: &str, m: &Msg, conn: u64, tx: mpsc::Sender<String>) {
    let caps: Vec<String> = m
        .get("caps")
        .map(|c| split_list(c).map(String::from).collect())
        .unwrap_or_default();
    let fresh = !s
        .nodes
        .get(name)
        .map(|n| n.connected && n.conn == conn)
        .unwrap_or(false);
    if fresh {
        // 同名节点重新注册（比如内核重启）：它之前跑的任务要重排
        s.node_lost(name, "re-registered");
    }
    let node = Node {
        name: name.into(),
        cpus: m.get_u64("cpus").unwrap_or(1) as u32,
        mem_mb: m.get_u64("mem_mb").unwrap_or(0),
        vmx: m.get("vmx").unwrap_or("unknown").into(),
        nested: m.get_u64("nested") == Some(1),
        virt: m.get("virt").unwrap_or("none").into(),
        l2: m.get("l2").unwrap_or("skip").into(),
        ip: m.get("ip").filter(|i| !i.is_empty()).map(String::from),
        caps,
        version: m.get("ver").unwrap_or("?").into(),
        free_mb: m.get_u64("mem_mb").unwrap_or(0),
        done: 0,
        hooks: 0,
        conn,
        connected: true,
        last_seen: Instant::now(),
        running: None,
        tx: Some(tx),
        assigned: s.nodes.get(name).map(|n| n.assigned).unwrap_or(0),
        joined: s
            .nodes
            .get(name)
            .map(|n| n.joined)
            .unwrap_or_else(crate::state::unix_now),
    };
    let mut welcome = Line::new("WELCOME").kv("node", name);
    if let Some(p) = s.dns_port {
        welcome = welcome.num("dns", u64::from(p));
    }
    let welcome = welcome.finish();
    node.send(welcome);
    // 集群里登记过的 AI Agent Hook 全部下发给新节点（类似 DaemonSet）
    for h in s.hooks.values() {
        node.send(h.line());
    }
    s.nodes.insert(name.into(), node);
    if fresh {
        let msg = format!(
            "node joined (vmx={} virt={} l2={})",
            m.get("vmx").unwrap_or("?"),
            m.get("virt").unwrap_or("none"),
            m.get("l2").unwrap_or("skip")
        );
        s.event_for(
            Some(crate::state::ObjRef::node(name)),
            name,
            "gateway",
            "node.up",
            &msg,
        );
    }
}

fn on_message(s: &mut State, node: &str, m: &Msg, tx: &mpsc::Sender<String>) {
    match m.verb {
        "HB" => {
            if let Some(n) = s.nodes.get_mut(node) {
                n.free_mb = m.get_u64("free_mb").unwrap_or(n.free_mb);
                n.done = m.get_u64("done").unwrap_or(n.done);
                n.hooks = m.get_u64("hooks").unwrap_or(n.hooks);
            }
        }
        "RESULT" => {
            let Some(id) = m.get_u64("task") else { return };
            let ok = m.get("status") == Some("ok");
            let out = m.get_text("out").unwrap_or_default();
            let fuel = m.get_u64("fuel").unwrap_or(0);
            eprintln!(
                "[gateway] task {id} on {node}: {}",
                if ok { "ok" } else { "err" }
            );
            s.finish_task(node, id, ok, out, fuel);
        }
        "CALL" => {
            let (Some(id), Some(svc)) = (m.get_u64("task"), m.get("svc")) else {
                return;
            };
            let req = m.get_text("req").unwrap_or_default();
            // 调用方任务所在的命名空间决定能看到哪些 Service
            let ns = s
                .tasks
                .get(&id)
                .map(|t| t.meta.namespace.clone())
                .unwrap_or_else(|| "default".into());
            if let Err(e) = crate::k8s::start_call(s, &ns, svc, &req, node, id) {
                let _ = tx.send(
                    Line::new("ANSWER")
                        .num("task", id)
                        .text("error", &e)
                        .finish(),
                );
            }
        }
        "HTTP" => {
            // Agent 的 http 工具：发往 ClusterIP 的请求（转给 Service 的后端）和 https:// 出站
            let Some(id) = m.get_u64("task") else { return };
            let req = crate::netsvc::HttpReq {
                method: m.get("method").unwrap_or("GET").to_string(),
                url: m.get_text("url").unwrap_or_default(),
                body: m.get_text("body").unwrap_or_default(),
            };
            let reply = move |tx: &std::sync::mpsc::Sender<String>,
                              r: Result<(u16, String), String>| {
                let l = Line::new("ANSWER").num("task", id);
                let _ = tx.send(match r {
                    Ok((code, body)) => l.text("text", &format!("{code}\n{body}")).finish(),
                    Err(e) => l.text("error", &e).finish(),
                });
            };
            let running_here = s.tasks.get(&id).is_some_and(|t| {
                t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running
            });
            if !running_here {
                return reply(tx, Err("task is not running on this node".into()));
            }
            match m.get("mode") {
                Some("service") => {
                    let ip = m.get("ip").unwrap_or("");
                    let port = crate::netsvc::port_of(&req.url);
                    let r = crate::netsvc::service_by_ip(s, ip, port).and_then(|(ns, svc)| {
                        s.event(
                            node,
                            &format!("task:{id}"),
                            "service.http",
                            &format!("{} {} -> {ns}/{svc}", req.method, req.url),
                        );
                        crate::netsvc::start_service_http(s, &ns, &svc, &req, node, id)
                    });
                    if let Err(e) = r {
                        reply(tx, Err(e));
                    }
                }
                Some("egress") => {
                    s.event(
                        node,
                        &format!("task:{id}"),
                        "egress",
                        &format!("{} {}", req.method, req.url),
                    );
                    let tx = tx.clone();
                    thread::spawn(move || {
                        reply(&tx, crate::netsvc::https(&req.method, &req.url, &req.body));
                    });
                }
                _ => reply(tx, Err("unknown http mode".into())),
            }
        }
        "ASK" => {
            let (Some(id), Some(prompt)) = (m.get_u64("task"), m.get_text("prompt")) else {
                return;
            };
            s.event(node, &format!("task:{id}"), "ask", &prompt);
            let (tx, node) = (tx.clone(), node.to_string());
            // 在独立线程里回答，不阻塞网关
            thread::spawn(move || {
                let a = llm::answer(&node, id, &prompt);
                let _ = tx.send(
                    Line::new("ANSWER")
                        .num("task", id)
                        .text("text", &a)
                        .finish(),
                );
            });
        }
        "FILE" => {
            // Agent 的 file@ / file! / file- / files：按 Pod 的挂载表读写卷（卷的数据在控制面）
            let Some(id) = m.get_u64("task") else { return };
            let running_here = s.tasks.get(&id).is_some_and(|t| {
                t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running
            });
            let r = if running_here {
                crate::storage::file_op(
                    s,
                    id,
                    m.get("op").unwrap_or("read"),
                    &m.get_text("path").unwrap_or_default(),
                    &m.get_text("data").unwrap_or_default(),
                )
            } else {
                Err("task is not running on this node".into())
            };
            let l = Line::new("ANSWER").num("task", id);
            let _ = tx.send(match r {
                Ok(t) => l.text("text", &t).finish(),
                Err(e) => l.text("error", &e).finish(),
            });
        }
        "EVENT" => {
            let text = m.get_text("text").unwrap_or_default();
            let source = m.get("source").unwrap_or("?").to_string();
            let point = m.get("point").unwrap_or("?").to_string();
            s.event(node, &source, &point, &text);
        }
        "HOOKED" => {
            let Some(id) = m.get_u64("id") else { return };
            let status = if m.get("status") == Some("ok") {
                "ok".to_string()
            } else {
                m.get_text("msg").unwrap_or_else(|| "error".into())
            };
            if let Some(h) = s.hooks.get_mut(&id) {
                h.installed.insert(node.into(), status);
            }
        }
        _ => {}
    }
}
