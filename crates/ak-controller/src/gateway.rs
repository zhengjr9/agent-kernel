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

fn handle(stream: TcpStream, st: Shared) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let _ = stream.set_nodelay(true);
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
        match m.verb {
            "HELLO" => {
                let Some(n) = m.get("node") else { continue };
                let n = n.to_string();
                // 引导令牌：控制面配置了 --node-token 时，节点必须带上匹配的 token 才能加入
                if let Some(want) = &s.auth.node_token {
                    if m.get("token") != Some(want.as_str()) {
                        eprintln!("[gateway] rejected node {n} from {peer}: bad bootstrap token");
                        s.event(&n, "gateway", "node.rejected", "bad bootstrap token");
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
            s.event(&n, "gateway", "node.down", "connection closed");
            eprintln!("[gateway] node {n} disconnected");
        }
    }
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
    };
    let welcome = Line::new("WELCOME").kv("node", name).finish();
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
        s.event(name, "gateway", "node.up", &msg);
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
