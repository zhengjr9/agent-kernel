//! akctl：命令行客户端（对应 kubectl）。
use ak_controller::json::{self, Json};
use ak_controller::yaml;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

const USAGE: &str = "akctl [--server 127.0.0.1:8080] <命令>

  Kubernetes 风格（-n 命名空间，默认 default）：
  apply -f <清单.yaml|.json>          创建或更新（支持多文档 YAML、List、数组；spec 里可用 programFile）
  get <资源> [名字] [-l 选择器] [-o json|yaml] [-w]
                                      资源：pods nodes namespaces jobs cronjobs deployments daemonsets statefulsets configmaps secrets
  describe <资源> <名字>              对象详情和相关事件
  logs <pod>                          Pod 的输出
  delete <资源> <名字>
  patch <资源> <名字> -p '<JSON merge patch>'
  scale deployment|statefulset|replicaset <名字> --replicas N
  rollout status|undo deployment <名字>
  create configmap|secret <名字> --from-literal k=v [--from-literal ...]
  create serviceaccount <名字>
  create token <ServiceAccount> [--duration 秒]
                                      给 ServiceAccount 签发令牌
  auth can-i <verb> <资源[/子资源]>     检查当前令牌有没有权限
  资源还包括：services endpoints serviceaccounts events pvc pv storageclasses replicasets leases networkpolicies roles clusterroles rolebindings clusterrolebindings
  全局选项：--server 地址、--token 令牌（或环境变量 AK_SERVER、AK_TOKEN）

  原生命令：

  nodes                               列出节点
  tasks                               列出任务
  get <任务ID>                        查看任务详情和输出
  run <文件|-> [--fuel N] [--caps a,b] [--require vmx] [--node 名] [--wait]
      [--checkpoint] [--kv-scope 名] [--kv-shared a,b] [--budget ask=3,http=5]
      [--approve http,api] [--approve-timeout 秒] [--max-string 字节]
                                      提交 AgentScript 任务（后面几项对应 spec.agent）
  hook add <点> <文件|-> [--owner 名] [--caps kv,notify] [-n 命名空间]
      [--sign 密钥名:十六进制 HMAC 密钥 | --sign-ed25519 密钥名:PKCS8 文件]
                                      注册 AI Agent Hook（节点上的点：boot task.start tool.call tool.result
                                      model.before model.after task.exit heartbeat memory.pressure；
                                      控制面上的点：admission schedule）
  hook ls                             列出 Hook（注册者、命名空间、签名）
  hook rm <ID>                        卸载 Hook
  hook keygen                         生成 Ed25519 密钥：打印 PKCS#8 私钥（十六进制）和 --hook-keys 里的一行
  approval ls [--all]                 等人工批准的工具调用（--all 包括决定过的）
  approval approve|deny <ID> [--note 理由]
  audit [--since N]                   审计记录：Hook 的拒绝和要批准、批准的决定、预算、Hook 的注册
  memory ls                           Agent 记忆的作用域
  memory get <作用域> [键]            一个作用域的内容（作用域是 pod/<ns>/<名> 或 ns/<ns>/<名>）
  memory history <作用域> <对话> [--last N]
  memory put <作用域> <键> <值>
  memory rm <作用域> [键]
  checkpoints                         开了检查点的 Pod 的最新检查点
  events [--since N] [--follow]       查看事件流

  高可用（管理员）：
  ha status                           第一个连得上的副本的 Raft 和复制状态
  ha members                          控制面的成员（投票成员和 learner）
  ha add <编号> <API地址> [Raft地址]   加一个副本（先是 learner）；打印新副本的启动参数
  ha remove <编号>                    删掉一个副本（可以是主副本：它退位，剩下的副本选新的主副本）";

static TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

fn auth_header() -> String {
    match TOKEN.get().and_then(|t| t.as_deref()) {
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    }
}

/// `--server` 可以是逗号分隔的多个地址（高可用的多个副本），连不上就换下一个；
/// 副本还在选主时（503）稍等再试。
fn http(server: &str, method: &str, path: &str, body: &str) -> Result<(u16, String), String> {
    let list: Vec<&str> = server
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let mut last = String::from("no server");
    for round in 0..20 {
        for srv in &list {
            match http1(srv, method, path, body) {
                Ok((503, b)) if b.contains("no leader") || b.contains("not reachable") => {
                    last = b;
                }
                Ok(r) => return Ok(r),
                Err(e) => last = e,
            }
        }
        if list.len() == 1 && round == 0 && !last.contains("no leader") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    Err(last)
}

fn http1(server: &str, method: &str, path: &str, body: &str) -> Result<(u16, String), String> {
    let mut s = TcpStream::connect(server).map_err(|e| format!("connect {server}: {e}"))?;
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {server}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        auth_header(),
        body.len()
    )
    .map_err(|e| e.to_string())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let (head, body) = raw.split_once("\r\n\r\n").ok_or("bad response")?;
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    Ok((code, body.to_string()))
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b',' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn read_src(path: &str) -> String {
    if path == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).expect("read stdin");
        s
    } else {
        std::fs::read_to_string(path).unwrap_or_else(|e| die(&format!("read {path}: {e}")))
    }
}

fn die(msg: &str) -> ! {
    eprintln!("akctl: {msg}");
    std::process::exit(1)
}

/// 从 `{"id":N}` 里取 id（不引入 JSON 库）。
fn id_of(body: &str) -> String {
    body.split(|c: char| !c.is_ascii_digit())
        .find(|s| !s.is_empty())
        .unwrap_or("?")
        .to_string()
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

struct Res {
    kind: &'static str,
    plural: &'static str,
    group: &'static str,
    namespaced: bool,
}

fn res(word: &str) -> Option<Res> {
    let r = |kind, plural, group, namespaced| Res {
        kind,
        plural,
        group,
        namespaced,
    };
    Some(match word {
        "pod" | "pods" | "po" | "Pod" => r("Pod", "pods", "", true),
        "node" | "nodes" | "no" | "Node" => r("Node", "nodes", "", false),
        "namespace" | "namespaces" | "ns" | "Namespace" => r("Namespace", "namespaces", "", false),
        "job" | "jobs" | "Job" => r("Job", "jobs", "batch", true),
        "deployment" | "deployments" | "deploy" | "Deployment" => {
            r("Deployment", "deployments", "apps", true)
        }
        "daemonset" | "daemonsets" | "ds" | "DaemonSet" => {
            r("DaemonSet", "daemonsets", "apps", true)
        }
        "statefulset" | "statefulsets" | "sts" | "StatefulSet" => {
            r("StatefulSet", "statefulsets", "apps", true)
        }
        "replicaset" | "replicasets" | "rs" | "ReplicaSet" => {
            r("ReplicaSet", "replicasets", "apps", true)
        }
        "lease" | "leases" | "Lease" => r("Lease", "leases", "coordination.k8s.io", true),
        "networkpolicy" | "networkpolicies" | "netpol" | "NetworkPolicy" => r(
            "NetworkPolicy",
            "networkpolicies",
            "networking.k8s.io",
            true,
        ),
        "endpoints" | "ep" | "Endpoints" => r("Endpoints", "endpoints", "", true),
        "cronjob" | "cronjobs" | "cj" | "CronJob" => r("CronJob", "cronjobs", "batch", true),
        "configmap" | "configmaps" | "cm" | "ConfigMap" => r("ConfigMap", "configmaps", "", true),
        "secret" | "secrets" | "Secret" => r("Secret", "secrets", "", true),
        "service" | "services" | "svc" | "Service" => r("Service", "services", "", true),
        "event" | "events" | "ev" | "Event" => r("Event", "events", "", true),
        "persistentvolumeclaim" | "persistentvolumeclaims" | "pvc" | "PersistentVolumeClaim" => {
            r("PersistentVolumeClaim", "persistentvolumeclaims", "", true)
        }
        "persistentvolume" | "persistentvolumes" | "pv" | "PersistentVolume" => {
            r("PersistentVolume", "persistentvolumes", "", false)
        }
        "storageclass" | "storageclasses" | "sc" | "StorageClass" => {
            r("StorageClass", "storageclasses", "storage.k8s.io", false)
        }
        "serviceaccount" | "serviceaccounts" | "sa" | "ServiceAccount" => {
            r("ServiceAccount", "serviceaccounts", "", true)
        }
        "role" | "roles" | "Role" => r("Role", "roles", "rbac.authorization.k8s.io", true),
        "clusterrole" | "clusterroles" | "ClusterRole" => r(
            "ClusterRole",
            "clusterroles",
            "rbac.authorization.k8s.io",
            false,
        ),
        "rolebinding" | "rolebindings" | "RoleBinding" => r(
            "RoleBinding",
            "rolebindings",
            "rbac.authorization.k8s.io",
            true,
        ),
        "clusterrolebinding" | "clusterrolebindings" | "ClusterRoleBinding" => r(
            "ClusterRoleBinding",
            "clusterrolebindings",
            "rbac.authorization.k8s.io",
            false,
        ),
        _ => return None,
    })
}

impl Res {
    /// 集合路径；`ns` 为 None 时（命名空间资源）跨命名空间列出。
    fn path(&self, ns: Option<&str>) -> String {
        let base = if self.group.is_empty() {
            "/api/v1".to_string()
        } else {
            format!("/apis/{}/v1", self.group)
        };
        match (self.namespaced, ns) {
            (true, Some(ns)) => format!("{base}/namespaces/{ns}/{}", self.plural),
            _ => format!("{base}/{}", self.plural),
        }
    }
}

fn res_or_die(word: &str) -> Res {
    res(word).unwrap_or_else(|| die(&format!("unknown resource {word:?}")))
}

/// 把 spec.programFile 换成文件内容（相对清单所在目录）。
fn inline_program(spec: Option<&mut Json>, dir: &Path) {
    let Some(spec) = spec else { return };
    if let Some(Json::Str(f)) = spec.remove("programFile") {
        let p = dir.join(&f);
        let src = std::fs::read_to_string(&p)
            .unwrap_or_else(|e| die(&format!("read {}: {e}", p.display())));
        spec.set("program", Json::Str(src));
    }
}

fn rv_of(body: &str) -> String {
    Json::parse(body)
        .ok()
        .and_then(|j| {
            j.at(&["metadata", "resourceVersion"])
                .and_then(Json::str)
                .map(String::from)
        })
        .unwrap_or_default()
}

/// apply：不存在就创建，存在就用清单做 merge patch（规格变化会触发滚动更新）。
fn apply(server: &str, file: &str, ns_flag: Option<&str>) {
    let raw = read_src(file);
    let t = raw.trim_start();
    let docs = if t.starts_with('{') || t.starts_with('[') {
        vec![Json::parse(&raw).unwrap_or_else(|e| die(&format!("{file}: {e}")))]
    } else {
        yaml::parse_documents(&raw).unwrap_or_else(|e| die(&format!("{file}: {e}")))
    };
    let mut items = Vec::new();
    for d in docs {
        match d {
            Json::Arr(a) => items.extend(a),
            j if j.get("kind").and_then(Json::str) == Some("List") => items.extend(
                j.get("items")
                    .and_then(Json::arr)
                    .map(|a| a.to_vec())
                    .unwrap_or_default(),
            ),
            j => items.push(j),
        }
    }
    let dir = Path::new(file)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    for mut item in items {
        let kind = item
            .get("kind")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string();
        let name = item
            .at(&["metadata", "name"])
            .and_then(Json::str)
            .unwrap_or("?")
            .to_string();
        let ns = item
            .at(&["metadata", "namespace"])
            .and_then(Json::str)
            .map(String::from)
            .or(ns_flag.map(String::from))
            .unwrap_or("default".into());
        let r = res(&kind).unwrap_or_else(|| die(&format!("unsupported kind {kind:?}")));
        if r.kind == "Pod" {
            inline_program(item.get_mut("spec"), &dir);
        } else if let Some(t) = item.get_mut("spec").and_then(|s| s.get_mut("template")) {
            inline_program(t.get_mut("spec"), &dir);
        }
        let label = format!("{}/{name}", r.kind.to_lowercase());
        let coll = r.path(Some(&ns));
        match http(server, "POST", &coll, &item.to_string()) {
            Ok((201, _)) => println!("{label} created"),
            Ok((409, _)) => {
                let one = format!("{coll}/{name}");
                let before = http(server, "GET", &one, "")
                    .map(|(_, b)| rv_of(&b))
                    .unwrap_or_default();
                item.remove("status");
                match http(server, "PATCH", &one, &item.to_string()) {
                    Ok((200, b)) if rv_of(&b) == before => println!("{label} unchanged"),
                    Ok((200, _)) => println!("{label} configured"),
                    Ok((c, b)) => die(&format!("{label}: HTTP {c}: {b}")),
                    Err(e) => die(&e),
                }
            }
            Ok((c, b)) => die(&format!("{label}: HTTP {c}: {b}")),
            Err(e) => die(&e),
        }
    }
}

/// 把 JSON 打印成 YAML（给 `-o yaml` 用）。
fn to_yaml(j: &Json, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match j {
        Json::Obj(o) if !o.is_empty() => {
            for (k, v) in o {
                match v {
                    Json::Obj(x) if !x.is_empty() => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        to_yaml(v, indent + 2, out);
                    }
                    Json::Arr(x) if !x.is_empty() => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        to_yaml(v, indent, out);
                    }
                    Json::Str(s) if s.contains('\n') => {
                        out.push_str(&format!("{pad}{k}: |\n"));
                        for l in s.trim_end_matches('\n').lines() {
                            out.push_str(&format!("{pad}  {l}\n"));
                        }
                    }
                    _ => out.push_str(&format!("{pad}{k}: {}\n", scalar_yaml(v))),
                }
            }
        }
        Json::Arr(a) if !a.is_empty() => {
            for v in a {
                match v {
                    Json::Obj(_) | Json::Arr(_) => {
                        let mut inner = String::new();
                        to_yaml(v, indent + 2, &mut inner);
                        let inner = inner.replacen(&format!("{pad}  "), &format!("{pad}- "), 1);
                        out.push_str(&inner);
                    }
                    _ => out.push_str(&format!("{pad}- {}\n", scalar_yaml(v))),
                }
            }
        }
        other => out.push_str(&format!("{pad}{}\n", scalar_yaml(other))),
    }
}

fn scalar_yaml(v: &Json) -> String {
    match v {
        Json::Str(s) => {
            let plain = !s.is_empty()
                && !s.contains([':', '#', '{', '}', '[', ']', ',', '"', '\'', '\n'])
                && !s.starts_with([' ', '-', '!', '&', '*', '|', '>', '@', '`'])
                && !matches!(s.as_str(), "true" | "false" | "null" | "~")
                && s.parse::<f64>().is_err();
            if plain {
                s.clone()
            } else {
                json::esc(s)
            }
        }
        Json::Obj(_) => "{}".into(),
        Json::Arr(_) => "[]".into(),
        other => other.to_string(),
    }
}

fn print_obj(body: &str, yaml_out: bool) {
    if yaml_out {
        let mut o = String::new();
        if let Ok(j) = Json::parse(body) {
            to_yaml(&j, 0, &mut o);
        }
        print!("{o}");
    } else {
        println!("{body}");
    }
}

/// watch：读分块响应，把每个事件打印成一行。
fn watch(server: &str, path: &str) {
    let mut s = server
        .split(',')
        .map(str::trim)
        .find_map(|a| TcpStream::connect(a).ok())
        .unwrap_or_else(|| die(&format!("connect {server}: no server reachable")));
    let _ = write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {server}\r\n{}Connection: close\r\n\r\n",
        auth_header()
    );
    let mut r = std::io::BufReader::new(s);
    use std::io::BufRead;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let l = line.trim();
        if !l.starts_with('{') {
            continue;
        }
        let Ok(ev) = Json::parse(l) else { continue };
        let ty = ev.get("type").and_then(Json::str).unwrap_or("?");
        if ty == "BOOKMARK" {
            continue;
        }
        let o = ev.get("object").cloned().unwrap_or(Json::Null);
        let name = o
            .at(&["metadata", "name"])
            .and_then(Json::str)
            .unwrap_or("");
        let ns = o
            .at(&["metadata", "namespace"])
            .and_then(Json::str)
            .unwrap_or("");
        let phase = o
            .at(&["status", "phase"])
            .and_then(Json::str)
            .map(String::from)
            .or_else(|| {
                o.at(&["status", "replicas"])
                    .map(|r| format!("replicas={r}"))
            })
            .unwrap_or_default();
        println!("{ty:<9} {ns:<10} {name:<26} {phase}");
        let _ = std::io::stdout().flush();
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut server = std::env::var("AK_SERVER").unwrap_or("127.0.0.1:8080".into());
    let take = |args: &mut Vec<String>, names: &[&str]| -> Option<String> {
        let i = args.iter().position(|a| names.contains(&a.as_str()))?;
        let v = args
            .get(i + 1)
            .cloned()
            .unwrap_or_else(|| die(&format!("{} needs a value", args[i])));
        args.drain(i..i + 2);
        Some(v)
    };
    if let Some(s) = take(&mut args, &["--server"]) {
        server = s;
    }
    let token = take(&mut args, &["--token"])
        .or_else(|| std::env::var("AK_TOKEN").ok().filter(|t| !t.is_empty()));
    let _ = TOKEN.set(token);
    let ns = take(&mut args, &["-n", "--namespace"]);
    let selector = take(&mut args, &["-l", "--selector"]);
    let output = take(&mut args, &["-o", "--output"]);
    let flag = |args: &mut Vec<String>, names: &[&str]| -> bool {
        match args.iter().position(|a| names.contains(&a.as_str())) {
            Some(i) => {
                args.remove(i);
                true
            }
            None => false,
        }
    };
    let watch_mode = flag(&mut args, &["-w", "--watch"]);
    let all_ns = flag(&mut args, &["-A", "--all-namespaces"]);
    let get = |path: &str| -> String {
        match http(&server, "GET", path, "") {
            Ok((200, b)) => b,
            Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
            Err(e) => die(&e),
        }
    };
    let nsv = ns.clone().unwrap_or("default".into());
    let cmd: Vec<&str> = args.iter().map(String::as_str).collect();
    match cmd.as_slice() {
        ["nodes", ..] => print!("{}", get("/nodes?format=text")),
        ["tasks", ..] => print!("{}", get("/tasks?format=text")),
        ["get", id] if id.parse::<u64>().is_ok() => {
            print!("{}", get(&format!("/tasks/{id}?format=text")))
        }
        ["apply", "-f", file] => apply(&server, file, ns.as_deref()),
        ["get", kind, rest @ ..] if res(kind).is_some() => {
            let r = res_or_die(kind);
            let nsq = if !r.namespaced || all_ns {
                None
            } else {
                Some(nsv.as_str())
            };
            let mut q: Vec<String> = Vec::new();
            if let Some(l) = &selector {
                q.push(format!("labelSelector={}", enc(l)));
            }
            match rest {
                [] if watch_mode => {
                    q.push("watch=true".into());
                    watch(&server, &format!("{}?{}", r.path(nsq), q.join("&")));
                }
                [] => {
                    if output.is_none() {
                        q.push("format=text".into());
                    }
                    let body = get(&format!("{}?{}", r.path(nsq), q.join("&")));
                    if output.is_some() {
                        print_obj(&body, output.as_deref() == Some("yaml"));
                    } else {
                        print!("{body}");
                    }
                }
                [name] => {
                    let path = if r.namespaced {
                        format!("{}/{name}", r.path(Some(&nsv)))
                    } else {
                        format!("{}/{name}", r.path(None))
                    };
                    print_obj(&get(&path), output.as_deref() == Some("yaml"));
                }
                _ => die("usage: get <resource> [name]"),
            }
        }
        ["describe", kind, name] if res(kind).is_some() => {
            // 对象本身（YAML）+ 和它有关的事件，相当于 kubectl describe 的简化版
            let r = res_or_die(kind);
            let path = if r.namespaced {
                format!("{}/{name}", r.path(Some(&nsv)))
            } else {
                format!("{}/{name}", r.path(None))
            };
            print_obj(&get(&path), true);
            let ev_ns = if r.namespaced {
                nsv.as_str()
            } else {
                "default"
            };
            let fs = enc(&format!(
                "involvedObject.kind={},involvedObject.name={name}",
                r.kind
            ));
            let evs = get(&format!(
                "/api/v1/namespaces/{ev_ns}/events?fieldSelector={fs}"
            ));
            let j = Json::parse(&evs).unwrap_or(Json::Null);
            let items = j.get("items").and_then(Json::arr).unwrap_or(&[]);
            println!("Events:");
            if items.is_empty() {
                println!("  <none>");
            }
            for e in items {
                let g = |k: &str| e.get(k).and_then(Json::str).unwrap_or("");
                println!(
                    "  {:<8} {:<18} {:<20} {}",
                    g("type"),
                    g("reason"),
                    g("lastTimestamp"),
                    g("message")
                );
            }
        }
        ["auth", "can-i", verb, what] => {
            // what = 资源[/子资源]，可带 API 组：deployments.apps
            let (res_part, group) = match what.split_once('.') {
                Some((r, g)) => (r.to_string(), g.to_string()),
                None => (
                    what.to_string(),
                    res(what.split('/').next().unwrap_or(what))
                        .map(|r| r.group.to_string())
                        .unwrap_or_default(),
                ),
            };
            let (resource, sub) = res_part
                .split_once('/')
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .unwrap_or((res_part.clone(), String::new()));
            let resource = res(&resource)
                .map(|r| r.plural.to_string())
                .unwrap_or(resource);
            let attrs = json::Obj::new()
                .s("verb", verb)
                .s("group", &group)
                .s("resource", &resource)
                .s("subresource", &sub)
                .s("namespace", &nsv)
                .finish();
            let body = json::Obj::new()
                .s("kind", "SelfSubjectAccessReview")
                .raw(
                    "spec",
                    &json::Obj::new().raw("resourceAttributes", &attrs).finish(),
                )
                .finish();
            match http(
                &server,
                "POST",
                "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews",
                &body,
            ) {
                Ok((201, b)) => {
                    let yes = Json::parse(&b)
                        .ok()
                        .and_then(|j| j.at(&["status", "allowed"]).cloned())
                        == Some(Json::Bool(true));
                    println!("{}", if yes { "yes" } else { "no" });
                    if !yes {
                        std::process::exit(1);
                    }
                }
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["logs", pod] => print!(
            "{}",
            get(&format!("/api/v1/namespaces/{nsv}/pods/{pod}/log"))
        ),
        ["delete", kind, name] => {
            let r = res_or_die(kind);
            match http(
                &server,
                "DELETE",
                &format!("{}/{name}", r.path(Some(&nsv))),
                "",
            ) {
                Ok((200, _)) => println!("{}/{name} deleted", r.kind.to_lowercase()),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["patch", kind, name, "-p", patch] => {
            let r = res_or_die(kind);
            match http(
                &server,
                "PATCH",
                &format!("{}/{name}", r.path(Some(&nsv))),
                patch,
            ) {
                Ok((200, _)) => println!("{}/{name} patched", r.kind.to_lowercase()),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["scale", kind @ ("deployment" | "deploy" | "statefulset" | "sts" | "replicaset" | "rs"), name, "--replicas", n] =>
        {
            let n: u64 = n
                .parse()
                .unwrap_or_else(|_| die("--replicas needs a number"));
            let (plural, label) = if kind.starts_with('d') {
                ("deployments", "deployment")
            } else if kind.starts_with('r') {
                ("replicasets", "replicaset")
            } else {
                ("statefulsets", "statefulset")
            };
            let path = format!("/apis/apps/v1/namespaces/{nsv}/{plural}/{name}/scale");
            match http(
                &server,
                "PATCH",
                &path,
                &format!(r#"{{"spec":{{"replicas":{n}}}}}"#),
            ) {
                Ok((200, _)) => println!("{label}/{name} scaled to {n}"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["rollout", "status", "deployment" | "deploy", name] => {
            let path = format!("/apis/apps/v1/namespaces/{nsv}/deployments/{name}");
            for _ in 0..600 {
                let d = Json::parse(&get(&path)).unwrap_or(Json::Null);
                let st = |k: &str| d.at(&["status", k]).and_then(Json::u64).unwrap_or(0);
                if d.at(&["status", "rolloutComplete"]) == Some(&Json::Bool(true)) {
                    println!(
                        "deployment \"{name}\" successfully rolled out (revision {})",
                        st("revision")
                    );
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
                let _ = (st("updatedReplicas"), st("replicas"));
            }
            die("timed out waiting for rollout");
        }
        ["rollout", "undo", "deployment" | "deploy", name] => {
            match http(
                &server,
                "POST",
                &format!("/apis/apps/v1/namespaces/{nsv}/deployments/{name}/rollback"),
                "",
            ) {
                Ok((200, _)) => println!("deployment/{name} rolled back"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["create", "serviceaccount" | "sa", name] => {
            let obj = json::Obj::new()
                .s("apiVersion", "v1")
                .s("kind", "ServiceAccount")
                .raw("metadata", &json::Obj::new().s("name", name).finish())
                .finish();
            match http(
                &server,
                "POST",
                &format!("/api/v1/namespaces/{nsv}/serviceaccounts"),
                &obj,
            ) {
                Ok((201, _)) => println!("serviceaccount/{name} created"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["create", "token", name, rest @ ..] => {
            let secs = match rest {
                [] => 3600,
                ["--duration", d] => d
                    .trim_end_matches('s')
                    .parse()
                    .unwrap_or_else(|_| die("--duration needs seconds")),
                _ => die("usage: create token <serviceaccount> [--duration 秒]"),
            };
            let body = format!(
                r#"{{"apiVersion":"authentication.k8s.io/v1","kind":"TokenRequest","spec":{{"expirationSeconds":{secs}}}}}"#
            );
            match http(
                &server,
                "POST",
                &format!("/api/v1/namespaces/{nsv}/serviceaccounts/{name}/token"),
                &body,
            ) {
                Ok((201, b)) => {
                    let j = Json::parse(&b).unwrap_or(Json::Null);
                    println!(
                        "{}",
                        j.at(&["status", "token"]).and_then(Json::str).unwrap_or("")
                    );
                }
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["create", kind @ ("configmap" | "cm" | "secret"), rest @ ..] => {
            let rest: Vec<&str> = rest.iter().copied().filter(|a| *a != "generic").collect();
            let Some(name) = rest.first() else {
                die("create needs a name")
            };
            let mut data = json::Obj::new();
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--from-literal" {
                    let kv = rest
                        .get(i + 1)
                        .unwrap_or_else(|| die("--from-literal needs k=v"));
                    let (k, v) = kv
                        .split_once('=')
                        .unwrap_or_else(|| die("--from-literal needs k=v"));
                    data = data.s(k, v);
                    i += 2;
                } else {
                    die(&format!("unknown flag {}", rest[i]));
                }
            }
            let secret = *kind == "secret";
            let r = res_or_die(kind);
            let obj = json::Obj::new()
                .s("kind", r.kind)
                .raw("metadata", &json::Obj::new().s("name", name).finish())
                .raw(if secret { "stringData" } else { "data" }, &data.finish())
                .finish();
            match http(&server, "POST", &r.path(Some(&nsv)), &obj) {
                Ok((201, _)) => println!("{}/{name} created", r.kind.to_lowercase()),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["run", file, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let mut q = Vec::new();
            for k in ["fuel", "caps", "require", "node"] {
                if let Some(v) = opt(&rest, &format!("--{k}")) {
                    q.push(format!("{k}={}", enc(&v)));
                }
            }
            // spec.agent
            for (flag, k) in [
                ("--kv-scope", "kvscope"),
                ("--kv-shared", "kvshared"),
                ("--budget", "budget"),
                ("--approve", "approve"),
                ("--approve-timeout", "approve_timeout"),
                ("--max-string", "maxstr"),
            ] {
                if let Some(v) = opt(&rest, flag) {
                    q.push(format!("{k}={}", enc(&v)));
                }
            }
            if rest.iter().any(|a| a == "--checkpoint") {
                q.push("checkpoint=1".into());
            }
            let path = format!("/tasks?{}", q.join("&"));
            let (code, body) =
                http(&server, "POST", &path, &read_src(file)).unwrap_or_else(|e| die(&e));
            if code != 201 {
                die(&format!("HTTP {code}: {body}"));
            }
            let id = id_of(&body);
            if rest.iter().any(|a| a == "--wait") {
                print!("{}", get(&format!("/tasks/{id}?format=text&wait=300")));
            } else {
                println!("task {id} submitted");
            }
        }
        ["hook", "keygen"] => {
            use ring::signature::KeyPair;
            let rng = ring::rand::SystemRandom::new();
            let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
                .unwrap_or_else(|_| die("key generation failed"));
            let kp = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
                .unwrap_or_else(|_| die("key generation failed"));
            println!("# private key (PKCS#8, hex): keep it secret; akctl hook add --sign-ed25519 NAME:FILE");
            println!("{}", ak_proto::hex_encode(pkcs8.as_ref()));
            println!("# line for akd --hook-keys (replace NAME):");
            println!(
                "NAME ed25519 {}",
                ak_proto::hex_encode(kp.public_key().as_ref())
            );
        }
        ["hook", "add", point, file, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let mut path = format!("/hooks?point={}", enc(point));
            for k in ["owner", "caps"] {
                if let Some(v) = opt(&rest, &format!("--{k}")) {
                    path.push_str(&format!("&{k}={}", enc(&v)));
                }
            }
            if let Some(n) = &ns {
                path.push_str(&format!("&ns={}", enc(n)));
            }
            let src = read_src(file);
            let caps: Vec<String> = opt(&rest, "--caps")
                .map(|c| {
                    c.split(',')
                        .filter(|x| !x.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let owner = opt(&rest, "--owner").unwrap_or_else(|| "anonymous".into());
            let msg = ak_controller::governance::signed_message(
                point,
                ns.as_deref().unwrap_or(""),
                &owner,
                &caps,
                &src,
            );
            if let Some(k) = opt(&rest, "--sign") {
                let (name, secret) = k
                    .split_once(':')
                    .unwrap_or_else(|| die("--sign needs NAME:HEX-SECRET"));
                let secret = ak_proto::hex_decode(secret)
                    .unwrap_or_else(|| die("--sign: the secret is not hex"));
                let sig = ak_controller::governance::hmac_sign(&secret, &msg);
                path.push_str(&format!("&sig={}", enc(&format!("{name}:{sig}"))));
            }
            if let Some(k) = opt(&rest, "--sign-ed25519") {
                let (name, f) = k
                    .split_once(':')
                    .unwrap_or_else(|| die("--sign-ed25519 needs NAME:PKCS8-FILE"));
                let hex = std::fs::read_to_string(f).unwrap_or_else(|e| die(&format!("{f}: {e}")));
                let der = hex
                    .lines()
                    .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
                    .and_then(|l| ak_proto::hex_decode(l.trim()))
                    .unwrap_or_else(|| die(&format!("{f}: no hex PKCS#8 key")));
                let kp = ring::signature::Ed25519KeyPair::from_pkcs8(&der)
                    .unwrap_or_else(|_| die(&format!("{f}: not an Ed25519 PKCS#8 key")));
                let sig = ak_proto::hex_encode(kp.sign(msg.as_bytes()).as_ref());
                path.push_str(&format!("&sig={}", enc(&format!("{name}:{sig}"))));
            }
            let (code, body) = http(&server, "POST", &path, &src).unwrap_or_else(|e| die(&e));
            if code != 201 {
                die(&format!("HTTP {code}: {body}"));
            }
            println!("hook {} registered at {point}", id_of(&body));
        }
        ["hook", "ls", ..] => print!("{}", get("/hooks?format=text")),
        ["approval" | "approvals", "ls", rest @ ..] => {
            let all = rest.contains(&"--all");
            print!(
                "{}",
                get(&format!(
                    "/approvals?format=text{}",
                    if all { "" } else { "&status=pending" }
                ))
            )
        }
        ["approval" | "approvals", "get", id] => print_obj(&get(&format!("/approvals/{id}")), true),
        ["approval" | "approvals", verb @ ("approve" | "deny"), id, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let note = opt(&rest, "--note").unwrap_or_default();
            match http(&server, "POST", &format!("/approvals/{id}/{verb}"), &note) {
                Ok((200, _)) => println!(
                    "approval {id} {}",
                    if *verb == "approve" {
                        "approved"
                    } else {
                        "denied"
                    }
                ),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["audit", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let since = opt(&rest, "--since").unwrap_or_else(|| "0".into());
            print!(
                "{}",
                get(&format!("/audit?format=text&since={}", enc(&since)))
            )
        }
        ["memory", "ls"] => print!("{}", get("/memory?format=text")),
        ["memory", "get", scope] => print!(
            "{}",
            get(&format!("/memory?format=text&scope={}", enc(scope)))
        ),
        ["memory", "get", scope, key] => print!(
            "{}",
            get(&format!(
                "/memory?format=text&scope={}&key={}",
                enc(scope),
                enc(key)
            ))
        ),
        ["memory", "history", scope, conv, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let n = opt(&rest, "--last").unwrap_or_else(|| "0".into());
            print!(
                "{}",
                get(&format!(
                    "/memory?format=text&scope={}&conversation={}&n={}",
                    enc(scope),
                    enc(conv),
                    enc(&n)
                ))
            )
        }
        ["memory", "put", scope, key, val] => {
            match http(
                &server,
                "PUT",
                &format!("/memory?scope={}&key={}", enc(scope), enc(key)),
                val,
            ) {
                Ok((200, _)) => println!("{scope} {key} set"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["memory", "rm", scope, rest @ ..] => {
            let mut path = format!("/memory?scope={}", enc(scope));
            if let [key] = rest {
                path.push_str(&format!("&key={}", enc(key)));
            }
            match http(&server, "DELETE", &path, "") {
                Ok((200, _)) => println!("removed"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["checkpoints"] => {
            let j = Json::parse(&get("/checkpoints")).unwrap_or(Json::Null);
            println!(
                "{:<6} {:<4} {:<6} {:<14} {:>8} UNFINISHED",
                "TASK", "RUN", "SEQ", "NODE", "BYTES"
            );
            for c in j.arr().unwrap_or(&[]) {
                let n = |k: &str| c.get(k).and_then(Json::u64).unwrap_or(0);
                println!(
                    "{:<6} {:<4} {:<6} {:<14} {:>8} {}",
                    n("task"),
                    n("run"),
                    n("seq"),
                    c.get("node").and_then(Json::str).unwrap_or(""),
                    n("bytes"),
                    n("unfinishedCalls")
                );
            }
        }
        ["hook", "rm", id] => match http(&server, "DELETE", &format!("/hooks/{id}"), "") {
            Ok((200, _)) => println!("hook {id} removed"),
            Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
            Err(e) => die(&e),
        },
        ["ha", "status"] => match http(&server, "GET", "/ha/status", "") {
            Ok((200, b)) => print_obj(&b, true),
            Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
            Err(e) => die(&e),
        },
        ["ha", "members"] => {
            let j = Json::parse(&get("/ha/members")).unwrap_or(Json::Null);
            let leader = j.get("leader").and_then(Json::u64).unwrap_or(0);
            println!(
                "{:<4} {:<22} {:<22} {:<8} MATCHED",
                "ID", "API", "RAFT", "ROLE"
            );
            for m in j.get("members").and_then(Json::arr).unwrap_or(&[]) {
                let id = m.get("id").and_then(Json::u64).unwrap_or(0);
                let role = if id == leader {
                    "leader"
                } else if m.get("learner").and_then(Json::bool) == Some(true) {
                    "learner"
                } else {
                    "voter"
                };
                println!(
                    "{:<4} {:<22} {:<22} {:<8} {}",
                    id,
                    m.get("api").and_then(Json::str).unwrap_or(""),
                    m.get("raft").and_then(Json::str).unwrap_or(""),
                    role,
                    m.get("matched")
                        .and_then(Json::u64)
                        .map(|x| x.to_string())
                        .unwrap_or("-".into())
                );
            }
        }
        ["ha", "add", id, api, rest @ ..] => {
            let id: u64 = id
                .parse()
                .unwrap_or_else(|_| die("ha add: the id must be a number"));
            let mut o = json::Obj::new().n("id", id).s("api", api);
            if let [raft] = rest {
                o = o.s("raft", raft);
            }
            match http(&server, "POST", "/ha/members", &o.finish()) {
                Ok((201, b)) => {
                    let j = Json::parse(&b).unwrap_or(Json::Null);
                    let peers = j.get("peers").and_then(Json::str).unwrap_or("");
                    let raft = j.at(&["member", "raft"]).and_then(Json::str).unwrap_or("");
                    println!("replica {id} added as a learner (raft {raft})");
                    println!("start it with:");
                    println!(
                        "  akd --id {id} --join --peers {peers} --api {api} --ha-token … [--data-dir …] [--nodes …]"
                    );
                    println!("the leader promotes it to a voting member once it has caught up");
                }
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["ha", "remove", id] => {
            let id: u64 = id
                .parse()
                .unwrap_or_else(|_| die("ha remove: the id must be a number"));
            match http(&server, "DELETE", &format!("/ha/members/{id}"), "") {
                Ok((200, b)) => {
                    let j = Json::parse(&b).unwrap_or(Json::Null);
                    if j.get("wasLeader").and_then(Json::bool) == Some(true) {
                        println!("replica {id} removed (it was the leader and steps down)");
                    } else {
                        println!("replica {id} removed");
                    }
                }
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["events", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let mut since: u64 = opt(&rest, "--since")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let follow = rest.iter().any(|a| a == "--follow" || a == "-f");
            loop {
                let wait = if follow { 30 } else { 0 };
                let out = get(&format!("/events?format=text&since={since}&wait={wait}"));
                for line in out.lines() {
                    println!("{line}");
                    if let Some(n) = line
                        .strip_prefix('#')
                        .and_then(|r| r.split_whitespace().next())
                        .and_then(|n| n.parse().ok())
                    {
                        since = since.max(n);
                    }
                }
                let _ = std::io::stdout().flush();
                if !follow {
                    break;
                }
            }
        }
        _ => {
            println!("{USAGE}");
            if !cmd.is_empty() && cmd[0] != "help" && cmd[0] != "-h" && cmd[0] != "--help" {
                std::process::exit(2);
            }
        }
    }
}
