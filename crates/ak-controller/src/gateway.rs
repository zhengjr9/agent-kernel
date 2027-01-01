//! 节点网关：每个内核实例的 COM2 被 QEMU 接成一条 TCP 连接，连到这里。
use crate::state::{Node, Phase, State};
use crate::Shared;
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
        // 上一条上报改了什么，先记进 watch 的变更日志，再处理这一条
        crate::k8s_api::observe_watched(&s);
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
                // externalTrafficPolicy: Local 要知道哪些节点在 akd 这台宿主机上（lb.rs）
                crate::lb::note_node_peer(&n, &peer);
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
                // 任务里的一条线（`par`、并行的工具调用）发的请求：回答带上同一个 `lane=`（lanes.rs）
                let lane = crate::lanes::of(&m);
                let tx = crate::lanes::wrap(&tx, lane);
                crate::lanes::with(lane, || {
                    if m.verb == "API" {
                        api_request(&mut s, &st, &n, &m, &tx);
                        return;
                    }
                    if m.verb == "RESOLVE" && m.get("raw").is_some() {
                        dns_raw(&s, &st, &n, &m, &tx);
                        return;
                    }
                    // 多个 Agent 之间：消息总线、发现、委派（见 agentbus.rs）
                    if matches!(m.verb, "BUS" | "DELEGATE") {
                        crate::agentbus::on_request(&mut s, &st, &n, &m, &tx);
                        return;
                    }
                    // 模型：ask / chat / agent 和 Agent 循环里节点回来的工具结果（见 harness.rs）
                    if matches!(m.verb, "ASK" | "CHAT" | "AGENT" | "TOOLRESULT") {
                        crate::harness::on_request(&mut s, &st, &n, &m, &tx);
                        return;
                    }
                    // 节点自己的地址上的节点端口收到的请求（nodeports.rs）
                    if m.verb == "NPFWD" {
                        crate::nodeports::on_forward(&st, &n, &m, &tx);
                        return;
                    }
                    on_message(&mut s, &n, &m, &tx);
                });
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
            s.node_disconnected(&n);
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

/// 镜像容器的 DNS 查询（`RESOLVE raw=十六进制 [tcp=1] [upstream=1]`）：在后台线程里回答（转发上游时要等，
/// 不能拿着集群状态的锁），回答也是十六进制。
fn dns_raw(s: &State, st: &Shared, node: &str, m: &Msg, tx: &mpsc::Sender<String>) {
    let Some(id) = m.get_u64("task") else { return };
    let l = Line::new("ANSWER").num("task", id);
    let running_here = s.tasks.get(&id).is_some_and(|t| {
        t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running
    });
    if !running_here {
        let _ = tx.send(l.text("error", "task is not running on this node").finish());
        return;
    }
    let Some(q) = ak_proto::dns::from_hex(m.get("raw").unwrap_or("")) else {
        let _ = tx.send(l.text("error", "bad DNS query").finish());
        return;
    };
    let (tcp, up) = (m.get("tcp") == Some("1"), m.get("upstream") == Some("1"));
    let (st, tx) = (st.clone(), tx.clone());
    thread::spawn(move || {
        let _ = tx.send(match crate::netsvc::raw_answer(&st, &q, tcp, up) {
            Some(r) => l.text("text", &ak_proto::dns::to_hex(&r)).finish(),
            None => l.text("error", "malformed DNS query").finish(),
        });
    });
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
    // 新的 agent 在 HELLO 里报告手上的任务（busy= 正在跑的、serving= 服务型 Pod），控制面据此接着用；
    // 老的 agent 不报告，同名节点重新注册（比如内核重启）时它之前跑的任务要重排
    let reports = m.get("serving").is_some();
    if fresh && !reports {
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
        running: Vec::new(),
        slots: m.get_u64("slots").unwrap_or(1).clamp(1, 1024) as u32,
        tx: Some(tx),
        assigned: s.nodes.get(name).map(|n| n.assigned).unwrap_or(0),
        joined: s
            .nodes
            .get(name)
            .map(|n| n.joined)
            .unwrap_or_else(crate::state::unix_now),
        podnet: m
            .get("podnet")
            .filter(|p| {
                let (kind, name) = p.split_once('/').unwrap_or((p, "l2"));
                matches!(kind, "l2" | "host") && ak_proto::valid_net_name(name)
            })
            .map(String::from),
        pod_ip: None,
        disk_mb: m.get_u64("disk").unwrap_or(0),
        mem_pressure: false,
        devices: m
            .get("dev")
            .map(|d| ak_proto::split_list(d).map(String::from).collect())
            .unwrap_or_default(),
        features: m
            .get("feat")
            .map(|d| ak_proto::split_list(d).map(String::from).collect())
            .unwrap_or_default(),
        user: s.node_users.get(name).cloned().unwrap_or_default(),
    };
    let mut node = node;
    // 第一次注册的节点：分配 uid，记进 NodeUser（随状态持久化和复制，节点重连、akd 重启都不变）
    if node.user.uid.is_empty() && s.is_leader() {
        node.user.uid = crate::uid::new();
        s.node_users.insert(name.to_string(), node.user.clone());
    }
    // Pod 网络：每个节点一个编号（持久化），地址是 10.244.<编号>.1（内核的二层网段）或 127.10.<编号>.1（模拟节点）
    if let Some(kind) = node.podnet.clone() {
        let base = crate::netsvc::POD_INDEX_BASE.load(std::sync::atomic::Ordering::Relaxed);
        let next = (s.pod_index.values().max().copied().unwrap_or(0) + 1).max(base);
        let k = *s.pod_index.entry(name.to_string()).or_insert(next);
        node.pod_ip = Some(crate::netsvc::pod_ip(&kind, k));
    }
    let mut welcome = Line::new("WELCOME").kv("node", name);
    if let Some(p) = s.dns_port {
        welcome = welcome.num("dns", u64::from(p));
    }
    if let Some(ip) = &node.pod_ip {
        welcome = welcome.kv("podip", ip);
    }
    let welcome = welcome.finish();
    node.send(welcome);
    // 集群里登记过的 AI Agent Hook 全部下发给新节点（类似 DaemonSet）
    for h in s.hooks.values().filter(|h| h.on_nodes()) {
        node.send(h.line());
    }
    // Hook 的 kv：这个节点存着的那份和共享的那份（节点手里没有表时用，见 hookkv.rs）
    crate::hookkv::on_register(s, name, &node);
    s.nodes.insert(name.into(), node);
    // 删掉的 local 卷：节点不在线时没清掉的磁盘文件现在清
    let gc: Vec<String> = s
        .disk_gc
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, p)| p.clone())
        .collect();
    s.disk_gc.retain(|(n, _)| n != name);
    for p in gc {
        crate::storage::disk_cleanup(s, name, &p);
    }
    if fresh && reports {
        // busy= 是逗号分开的任务号（多任务槽的节点同时跑好几个；老节点只报一个）
        let busy: Vec<u64> = m
            .get("busy")
            .map(|v| split_list(v).filter_map(|x| x.parse().ok()).collect())
            .unwrap_or_default();
        let serving: Vec<u64> = m
            .get("serving")
            .map(|v| split_list(v).filter_map(|x| x.parse().ok()).collect())
            .unwrap_or_default();
        let finished: Vec<u64> = m
            .get("finished")
            .map(|v| split_list(v).filter_map(|x| x.parse().ok()).collect())
            .unwrap_or_default();
        for id in s.adopt_on_register(name, &busy, &serving, &finished) {
            if let Some(n) = s.nodes.get(name) {
                n.send(Line::new("UNSERVE").num("task", id).finish());
            }
        }
        // 节点还在跑控制面已经不要的任务（删掉了，或者已经在别的节点上重跑）：让它停下
        for b in busy {
            let wanted = s
                .tasks
                .get(&b)
                .is_some_and(|t| t.phase == Phase::Running && t.node.as_deref() == Some(name));
            if !wanted {
                if let Some(n) = s.nodes.get(name) {
                    n.send(Line::new("CANCEL").num("task", b).finish());
                }
            }
        }
    }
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
        "CRASH" => {
            // 节点内核上次开机崩溃了（panic 或内核态 CPU 异常），这次开机从磁盘的崩溃记录里读出来报告
            let text = m.get_text("text").unwrap_or_default();
            let text = text.trim();
            eprintln!(
                "[gateway] node {node} reported a kernel crash on its previous boot:\n{text}"
            );
            let first = text
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("kernel crash")
                .trim()
                .trim_start_matches("!!! ");
            s.event_for(
                Some(crate::state::ObjRef::node(node)),
                node,
                "kernel",
                "node.crash",
                &format!("previous boot crashed: {first}"),
            );
            s.crash_reports.insert(node.to_string(), text.to_string());
        }
        "POWERED" => {
            let action = m.get("action").unwrap_or("off");
            let ok = m.get("status") == Some("ok");
            let msg = m.get_text("msg").unwrap_or_default();
            s.event_for(
                Some(crate::state::ObjRef::node(node)),
                node,
                "kernel",
                "node.power",
                &if ok {
                    format!("powering {action} (ACPI)")
                } else {
                    format!("power {action} failed: {msg}")
                },
            );
        }
        "HB" => {
            if let Some(n) = s.nodes.get_mut(node) {
                n.free_mb = m.get_u64("free_mb").unwrap_or(n.free_mb);
                n.mem_pressure = m.get_u64("pressure") == Some(1);
                n.done = m.get_u64("done").unwrap_or(n.done);
                n.hooks = m.get_u64("hooks").unwrap_or(n.hooks);
            }
            // 每个在跑的 Pod 的内存（PodMetrics 用）
            if let Some(pm) = m.get("podmem") {
                crate::metrics::record_pod_mem(pm);
            }
        }
        "RESULT" => {
            let Some(id) = m.get_u64("task") else { return };
            let ok = m.get("status") == Some("ok");
            let out = m.get_text("out").unwrap_or_default();
            let fuel = m.get_u64("fuel").unwrap_or(0);
            // 结果属于哪一次运行（RUN 的 run=）：重排过的 Pod 收到旧一次运行的结果时不算
            if let (Some(run), Some(t)) = (m.get_u64("run"), s.tasks.get(&id)) {
                if u64::from(t.attempts) != run {
                    eprintln!("[gateway] task {id} on {node}: ignoring result of run {run} (now on run {})", t.attempts);
                    return;
                }
            }
            eprintln!(
                "[gateway] task {id} on {node}: {}",
                if ok { "ok" } else { "err" }
            );
            s.finish_task(node, id, ok, out, fuel);
            if let Some(code) = m.get_u64("code") {
                if let Some(t) = s.tasks.get_mut(&id) {
                    t.exit_code = Some(code as i32);
                }
            }
            // OCI 镜像的容器：按 restartPolicy 重启（CrashLoopBackOff）
            crate::oci::after_exit(s, id);
            // 实时输出不要了（完整输出在 Pod 里），是否实时发留着（Pod 重跑时接着发）
            if let Some(x) = s.stdio.get_mut(&id) {
                x.live = String::new();
                // 没读走的输入留给 shell（当作下一条命令），Pod 重跑时从空的开始
                x.left = std::mem::take(&mut x.input);
                x.waiting = false;
            }
        }
        "OUT" => {
            // 正在跑的任务实时送上来的一段输出（exec、attach、logs -f 在看）
            let Some(id) = m.get_u64("task") else { return };
            let on_node = s
                .tasks
                .get(&id)
                .is_some_and(|t| t.node.as_deref() == Some(node));
            if on_node {
                crate::stdio::on_out(s, id, &m.get_text("text").unwrap_or_default());
            }
        }
        "TTY" => {
            // 程序的 tty! / tty@：终端在控制面这一侧（exec / attach 的连接上）
            let Some(id) = m.get_u64("task") else { return };
            let on_node = s
                .tasks
                .get(&id)
                .is_some_and(|t| t.node.as_deref() == Some(node));
            let l = Line::new("ANSWER").num("task", id);
            let answer = if !on_node {
                l.text("error", "task is not running on this node")
            } else if m.get("op") == Some("set") {
                match crate::stdio::set_mode(s, id, &m.get_text("mode").unwrap_or_default()) {
                    Ok(()) => l.text("text", "ok"),
                    Err(e) => l.text("error", &e),
                }
            } else {
                let t = crate::stdio::tty(s, id);
                l.text("text", &format!("{}x{}", t.cols, t.rows))
            };
            let _ = tx.send(answer.finish());
        }
        "READ" => {
            // 程序调了 stdin@：有输入就回一行，没有就等
            let Some(id) = m.get_u64("task") else { return };
            let on_node = s
                .tasks
                .get(&id)
                .is_some_and(|t| t.node.as_deref() == Some(node));
            if on_node {
                crate::stdio::on_read(s, id, m.get("mode") == Some("key"));
            } else {
                let _ = tx.send(
                    Line::new("ANSWER")
                        .num("task", id)
                        .text("error", "task is not running on this node")
                        .finish(),
                );
            }
        }
        "CALL" => {
            let (Some(id), Some(svc)) = (m.get_u64("task"), m.get("svc")) else {
                return;
            };
            let req = m.get_text("req").unwrap_or_default();
            // 多集群服务：`<svc>.<ns>.svc.clusterset.local`（见 mcs.rs）
            if crate::mcs::parse_name(svc).is_some() {
                // 名字里可以指定集群和 Pod：`[<Pod>.]<集群>.<svc>.<ns>.svc.clusterset.local`
                let r = crate::mcs::route_name(
                    s,
                    node,
                    id,
                    svc,
                    crate::mcs::Mode::Call(req),
                    tx.clone(),
                );
                if let Err(e) = r {
                    let _ = tx.send(
                        Line::new("ANSWER")
                            .num("task", id)
                            .text("error", &e)
                            .finish(),
                    );
                }
                return;
            }
            // 调用方任务所在的命名空间决定能看到哪些 Service
            let ns = s
                .tasks
                .get(&id)
                .map(|t| t.meta.namespace.clone())
                .unwrap_or_else(|| "default".into());
            let r = crate::netpol::check_service(s, id, &ns, svc)
                .and_then(|_| crate::k8s::start_call(s, &ns, svc, &req, node, id));
            if let Err(e) = r {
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
                    // 双栈：IPv6 的 ClusterIP 写成规范形式再找
                    let ip_norm = crate::dualstack::normalize(m.get("ip").unwrap_or(""));
                    let ip = ip_norm.as_str();
                    // clusterset 虚拟 IP（ServiceImport，见 mcs.rs）
                    if !s
                        .services
                        .values()
                        .any(|v| v.cluster_ip.as_deref() == Some(ip))
                    {
                        if let Some((ns, svc)) = crate::mcs::import_by_ip(s, ip) {
                            s.event(
                                node,
                                &format!("task:{id}"),
                                "service.http",
                                &format!("{} {} -> {ns}/{svc} (clusterset)", req.method, req.url),
                            );
                            let r = crate::mcs::route(
                                s,
                                node,
                                id,
                                &ns,
                                &svc,
                                crate::mcs::Mode::Http(req),
                                tx.clone(),
                            );
                            if let Err(e) = r {
                                reply(tx, Err(e));
                            }
                            return;
                        }
                    }
                    let port = crate::netsvc::port_of(&req.url);
                    let source = crate::netsvc::pod_ref(s, id);
                    let r = crate::netsvc::service_by_ip(s, ip, port).and_then(|(ns, svc)| {
                        s.event(
                            node,
                            &format!("task:{id}"),
                            "service.http",
                            &format!("{} {} -> {ns}/{svc}", req.method, req.url),
                        );
                        // 发往 UDP Service 的数据报按 UDP 检查 NetworkPolicy
                        let proto = if req.method == "UDP" { "UDP" } else { "TCP" };
                        crate::netpol::check_service_p(s, id, &ns, &svc, proto)?;
                        // 后端有服务型 Pod：选一个端点（kube-proxy）。调用方和端点在同一个 Pod 网络上就让
                        // 节点直连，否则经控制面转过去；没有服务型 Pod 时按请求起一个后端 Pod（和 call 一样）。
                        // sessionAffinity: ClientIP 按发起方 Pod 的地址
                        let client = s
                            .tasks
                            .get(&id)
                            .and_then(|t| t.pod_ip.as_deref())
                            .and_then(|ip| ip.parse().ok());
                        let picked = crate::svcaff::with_client(client, false, || {
                            crate::netsvc::pick_endpoint(s, &ns, &svc)
                        });
                        if let Some((pod, ep_node, ep_ip, ep_port)) = picked {
                            crate::netpol::check_endpoint_p(s, id, pod, ep_port, proto)
                                .map_err(|e| format!("service {ns}/{svc}: {e}"))?;
                            let net = |n: &str| s.nodes.get(n).and_then(|x| x.podnet.clone());
                            let same = net(node).is_some() && net(node) == net(&ep_node);
                            // 发往 IPv6 ClusterIP 的请求直连端点的 IPv6 地址（`[地址]:端口`）；
                            // 端点没有 IPv6 地址时（模拟节点）经控制面转过去
                            let direct_to = crate::dualstack::endpoint_text(ip, &ep_ip, ep_port)
                                .filter(|_| same);
                            let direct = direct_to.is_some();
                            s.event(
                                node,
                                &format!("task:{id}"),
                                "service.route",
                                &format!(
                                    "{ns}/{svc} -> {ep_ip}:{ep_port} on {ep_node} ({})",
                                    if direct {
                                        "direct over the pod network"
                                    } else {
                                        "via the control plane"
                                    }
                                ),
                            );
                            if let Some(to) = direct_to {
                                reply(tx, Ok((0, to)));
                                return Ok(());
                            }
                            let to = crate::state::Invoke::Task {
                                node: node.to_string(),
                                task: id,
                            };
                            let req = crate::netsvc::HttpReq {
                                url: crate::netsvc::with_port(&req.url, ep_port),
                                ..req.clone()
                            };
                            return crate::netsvc::invoke(s, pod, &ep_node, &req, &source, to);
                        }
                        crate::netsvc::start_service_http(s, &ns, &svc, &req, node, id).map(|_| ())
                    });
                    if let Err(e) = r {
                        reply(tx, Err(e));
                    }
                }
                Some("pod") => {
                    // 按 Pod IP 访问别的 Pod 网络上的服务型 Pod：控制面检查 NetworkPolicy 后转过去
                    let ip = m.get("ip").unwrap_or("").to_string();
                    let port = crate::netsvc::port_of(&req.url);
                    let source = crate::netsvc::pod_ref(s, id);
                    let r = match crate::netsvc::pod_by_ip(s, &ip, port) {
                        None => Err(format!(
                            "connection to {ip}:{port} refused: no pod is serving there"
                        )),
                        Some((pod, ep_node)) => {
                            let ends = s.tasks.get(&id).zip(s.tasks.get(&pod)).map(|(a, b)| {
                                (
                                    crate::netpol::End::of_task(a),
                                    crate::netpol::End::of_task(b),
                                )
                            });
                            let ok = match &ends {
                                Some((a, b)) => crate::netpol::check_p(
                                    s,
                                    a,
                                    b,
                                    port,
                                    if req.method == "UDP" { "UDP" } else { "TCP" },
                                ),
                                None => Ok(()),
                            };
                            s.event(
                                node,
                                &format!("task:{id}"),
                                "pod.http",
                                &format!(
                                    "{} {} -> {ip}:{port} on {ep_node} (via the control plane)",
                                    req.method, req.url
                                ),
                            );
                            ok.and_then(|_| {
                                let to = crate::state::Invoke::Task {
                                    node: node.to_string(),
                                    task: id,
                                };
                                crate::netsvc::invoke(s, pod, &ep_node, &req, &source, to)
                            })
                        }
                    };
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
                    // NetworkPolicy 的出站规则：控制面代发 https:// 时同样检查（按解析出的地址和端口）
                    let allow = s
                        .tasks
                        .get(&id)
                        .and_then(|t| crate::netpol::egress_list(s, t))
                        .map(|l| l.join(","));
                    let tx = tx.clone();
                    thread::spawn(move || {
                        reply(
                            &tx,
                            crate::netsvc::https(
                                &req.method,
                                &req.url,
                                &req.body,
                                allow.as_deref(),
                            ),
                        );
                    });
                }
                _ => reply(tx, Err("unknown http mode".into())),
            }
        }
        "SERVING" => {
            // 服务型 Pod 开始（或没能开始）在 Pod 网络上监听
            let Some(id) = m.get_u64("task") else { return };
            let ok = m.get("status") == Some("ok");
            let port = m.get_u64("port").unwrap_or(0);
            let Some(t) = s.tasks.get_mut(&id) else {
                return;
            };
            if t.node.as_deref() != Some(node) || t.phase != crate::state::Phase::Running {
                return;
            }
            if ok {
                t.reason.clear();
                let ip = t.pod_ip.clone().unwrap_or_default();
                let obj = Some(crate::state::ObjRef::pod(t));
                s.event_for(
                    obj,
                    node,
                    "kubelet",
                    "pod.serving",
                    &format!("serving on {ip}:{port}"),
                );
            } else {
                let why = format!("ServeError: {}", m.get_text("msg").unwrap_or_default());
                s.requeue(id, &why);
            }
        }
        "SERVED" => {
            let Some(id) = m.get_u64("task") else { return };
            let Some(t) = s.tasks.get_mut(&id) else {
                return;
            };
            match m.get("status") {
                Some("ok") => t.served += 1,
                Some("denied") => {
                    t.denied += 1;
                    let src = m.get_text("source").unwrap_or_default();
                    let obj = Some(crate::state::ObjRef::pod(t));
                    s.event_for(
                        obj,
                        node,
                        "kubelet",
                        "networkpolicy.deny",
                        &format!("request from {src:?} denied by NetworkPolicy"),
                    );
                    return;
                }
                _ => t.serve_errors += 1,
            }
            if let Some(f) = m.get_u64("fuel") {
                t.fuel_used += f;
            }
        }
        "INVOKED" => {
            // 控制面转给服务型 Pod 的请求的结果
            let Some(n) = m.get_u64("call") else { return };
            let code = m.get_u64("code").unwrap_or(502) as u16;
            let body = m.get_text("body").unwrap_or_default();
            crate::netsvc::finish_invoke(s, n, code, &body);
        }
        "RESOLVE" => {
            let Some(id) = m.get_u64("task") else { return };
            let name = m.get_text("name").unwrap_or_default();
            let ns = m.get_text("ns").unwrap_or_else(|| "default".into());
            let l = Line::new("ANSWER").num("task", id);
            if m.get("type") == Some("AAAA") {
                // 双栈：IPv6 地址（只有 Pod 网卡的节点）
                let _ = tx.send(match crate::dualstack::resolve6_for_node(s, &name, &ns) {
                    Ok(a) => l.text("text", &a).finish(),
                    Err(e) => l.text("error", &e).finish(),
                });
                return;
            }
            let _ = tx.send(match crate::netsvc::resolve_for_node(s, &name, &ns) {
                Ok(a) => l
                    .text("text", &format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]))
                    .finish(),
                Err(e) => l.text("error", &e).finish(),
            });
        }
        "FILE" => {
            // Agent 的 file@ / file! / file- / files：按 Pod 的挂载表读写卷（卷的数据在控制面）
            let Some(id) = m.get_u64("task") else { return };
            let running_here = s.tasks.get(&id).is_some_and(|t| {
                t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running
            });
            let r = if running_here {
                let path = m.get_text("path").unwrap_or_default();
                let data = m.get_text("data").unwrap_or_default();
                match m.get("op").unwrap_or("read") {
                    // file64@ / file64!：按字节，base64 进出
                    "read64" => crate::storage::file_op_bytes(s, id, "read", &path, b"")
                        .map(|b| ak_proto::b64::encode(&b)),
                    "write64" => match ak_proto::b64::decode(&data) {
                        Some(b) => crate::storage::file_op_bytes(s, id, "write", &path, &b)
                            .map(|_| String::new()),
                        None => Err("file64!: content is not base64".into()),
                    },
                    op => crate::storage::file_op(s, id, op, &path, &data),
                }
            } else {
                Err("task is not running on this node".into())
            };
            let l = Line::new("ANSWER").num("task", id);
            let _ = tx.send(match r {
                Ok(t) => l.text("text", &t).finish(),
                Err(e) => l.text("error", &e).finish(),
            });
        }
        "IMAGE" => {
            // 镜像容器的根文件系统归档：节点按摘要分块要（见 oci.rs）
            let Some(id) = m.get_u64("task") else { return };
            let r = crate::oci::chunk(
                s,
                node,
                id,
                m.get("digest").unwrap_or(""),
                m.get_u64("off").unwrap_or(0),
            );
            let l = Line::new("ANSWER").num("task", id);
            let _ = tx.send(match r {
                Ok(t) => l.text("text", &t).finish(),
                Err(e) => l.text("error", &e).finish(),
            });
        }
        // 多容器 Pod 的一个容器的状态和输出（节点按容器重启，见 oci/multi.rs）
        "CTR" => crate::oci::multi::on_ctr(s, node, m),
        // 没有上联网卡的节点上的集群外 TCP 连接（egress.rs）
        "EGRESS" => crate::egress::on_egress(s, node, m, tx),
        "EVENT" => {
            let text = m.get_text("text").unwrap_or_default();
            let source = m.get("source").unwrap_or("?").to_string();
            let point = m.get("point").unwrap_or("?").to_string();
            s.event(node, &source, &point, &text);
        }
        "KV" => {
            // 任务的记忆：按 Pod 的作用域读写控制面里的存储；写入提交以后才回答
            let Some(id) = m.get_u64("task") else { return };
            let l = Line::new("ANSWER").num("task", id);
            let who = s
                .tasks
                .get(&id)
                .filter(|t| t.node.as_deref() == Some(node) && t.phase == Phase::Running)
                .map(crate::memory::Who::of);
            let Some(who) = who else {
                let _ = tx.send(l.text("error", "task is not running on this node").finish());
                return;
            };
            let op = m.get("op").unwrap_or("get").to_string();
            let r = crate::memory::handle(
                s,
                &who,
                &op,
                &m.get_text("key").unwrap_or_default(),
                &m.get_text("val")
                    .unwrap_or_else(|| m.get_text("n").unwrap_or_default()),
                &m.get_text("role").unwrap_or_default(),
            );
            let line = match r {
                Ok(t) => l.text("text", &t).finish(),
                Err(e) => l.text("error", &e).finish(),
            };
            if matches!(op.as_str(), "set" | "del" | "hist-add") {
                s.send_after_commit(node, line);
            } else {
                let _ = tx.send(line);
            }
        }
        "HKV" => crate::hookkv::on_hkv(s, node, m),
        "CKPT" => crate::checkpoint::on_ckpt(s, node, m),
        "BEGIN" => crate::checkpoint::on_begin(s, node, m),
        "QUOTA" => crate::toolquota::on_request(s, node, m),
        "DONE" => crate::checkpoint::on_done(s, node, m),
        "APPROVE" => crate::governance::on_request(s, node, m),
        "AUDIT" => crate::governance::on_audit(s, node, m),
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
