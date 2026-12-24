//! akctl：命令行客户端（对应 kubectl）。
use ak_controller::json::Json;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

const USAGE: &str = "akctl [--server 127.0.0.1:8080] <命令>

  Kubernetes 风格（-n 命名空间，默认 default）：
  apply -f <清单.json>                创建 Pod / Job / Deployment（支持 List 和数组；spec 里可用 programFile）
  get <pods|nodes|jobs|deployments> [名字] [-n ns] [-o json]
  logs <pod> [-n ns]                  Pod 的输出
  delete <pod|job|deployment> <名字> [-n ns]
  scale deployment <名字> --replicas N

  原生命令：

  nodes                               列出节点
  tasks                               列出任务
  get <任务ID>                        查看任务详情和输出
  run <文件|-> [--fuel N] [--caps a,b] [--require vmx] [--node 名] [--wait]
                                      提交 AgentScript 任务
  hook add <点> <文件|-> [--owner 名] [--caps kv,notify]
                                      注册 AI Agent Hook（点：boot task.start tool.call task.exit heartbeat）
  hook ls                             列出 Hook
  hook rm <ID>                        卸载 Hook
  events [--since N] [--follow]       查看事件流";

fn http(server: &str, method: &str, path: &str, body: &str) -> Result<(u16, String), String> {
    let mut s = TcpStream::connect(server).map_err(|e| format!("connect {server}: {e}"))?;
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {server}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

fn kind_path(kind: &str, ns: &str) -> Option<(&'static str, String)> {
    Some(match kind {
        "pod" | "pods" | "po" | "Pod" => ("Pod", format!("/api/v1/namespaces/{ns}/pods")),
        "job" | "jobs" | "Job" => ("Job", format!("/apis/batch/v1/namespaces/{ns}/jobs")),
        "deployment" | "deployments" | "deploy" | "Deployment" => (
            "Deployment",
            format!("/apis/apps/v1/namespaces/{ns}/deployments"),
        ),
        _ => return None,
    })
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

fn apply(server: &str, file: &str, ns_flag: Option<&str>) {
    let raw = read_src(file);
    let doc = Json::parse(&raw).unwrap_or_else(|e| die(&format!("{file}: {e}")));
    let items: Vec<Json> = match &doc {
        Json::Arr(a) => a.clone(),
        j if j.get("kind").and_then(Json::str) == Some("List") => j
            .get("items")
            .and_then(Json::arr)
            .map(|a| a.to_vec())
            .unwrap_or_default(),
        j => vec![j.clone()],
    };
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
        let Some((k, path)) = kind_path(&kind, &ns) else {
            die(&format!("unsupported kind {kind:?}"))
        };
        if k == "Pod" {
            inline_program(item.get_mut("spec"), &dir);
        } else if let Some(t) = item.get_mut("spec").and_then(|s| s.get_mut("template")) {
            inline_program(t.get_mut("spec"), &dir);
        }
        match http(server, "POST", &path, &item.to_string()) {
            Ok((201, _)) => println!("{}/{name} created", k.to_lowercase()),
            Ok((409, _)) => println!("{}/{name} unchanged (already exists)", k.to_lowercase()),
            Ok((c, b)) => die(&format!("{}/{name}: HTTP {c}: {b}", k.to_lowercase())),
            Err(e) => die(&e),
        }
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut server = std::env::var("AK_SERVER").unwrap_or("127.0.0.1:8080".into());
    if let Some(i) = args.iter().position(|a| a == "--server") {
        server = args
            .get(i + 1)
            .cloned()
            .unwrap_or_else(|| die("--server needs ADDR"));
        args.drain(i..i + 2);
    }
    let get = |path: &str| -> String {
        match http(&server, "GET", path, "") {
            Ok((200, b)) => b,
            Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
            Err(e) => die(&e),
        }
    };
    let mut ns: Option<String> = None;
    if let Some(i) = args.iter().position(|a| a == "-n" || a == "--namespace") {
        ns = Some(
            args.get(i + 1)
                .cloned()
                .unwrap_or_else(|| die("-n needs a namespace")),
        );
        args.drain(i..i + 2);
    }
    let mut output_json = false;
    if let Some(i) = args.iter().position(|a| a == "-o") {
        output_json = args.get(i + 1).map(|o| o == "json").unwrap_or(false);
        args.drain(i..(i + 2).min(args.len()));
    }
    let nsv = ns.clone().unwrap_or("default".into());
    let cmd: Vec<&str> = args.iter().map(String::as_str).collect();
    let fmt = if output_json { "" } else { "?format=text" };
    match cmd.as_slice() {
        ["get", id] if id.parse::<u64>().is_ok() => {
            print!("{}", get(&format!("/tasks/{id}?format=text")))
        }
        ["apply", "-f", file] => apply(&server, file, ns.as_deref()),
        ["get", "nodes" | "node" | "no"] => {
            if output_json {
                println!("{}", get("/api/v1/nodes"))
            } else {
                print!("{}", get("/nodes?format=text"))
            }
        }
        ["get", "nodes" | "node" | "no", name] => {
            println!("{}", get(&format!("/api/v1/nodes/{name}")))
        }
        ["get", "pods" | "pod" | "po"] if ns.is_none() => {
            print!("{}", get(&format!("/api/v1/pods{fmt}")))
        }
        ["get", kind] => {
            let (_, path) =
                kind_path(kind, &nsv).unwrap_or_else(|| die(&format!("unknown resource {kind}")));
            print!("{}", get(&format!("{path}{fmt}")));
            if output_json {
                println!()
            }
        }
        ["get", kind, name] => {
            let (_, path) =
                kind_path(kind, &nsv).unwrap_or_else(|| die(&format!("unknown resource {kind}")));
            println!("{}", get(&format!("{path}/{name}")));
        }
        ["logs", pod] => print!(
            "{}",
            get(&format!("/api/v1/namespaces/{nsv}/pods/{pod}/log"))
        ),
        ["delete", kind, name] => {
            let (k, path) =
                kind_path(kind, &nsv).unwrap_or_else(|| die(&format!("unknown resource {kind}")));
            match http(&server, "DELETE", &format!("{path}/{name}"), "") {
                Ok((200, _)) => println!("{}/{name} deleted", k.to_lowercase()),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["scale", "deployment" | "deploy", name, "--replicas", n] => {
            let n: u64 = n
                .parse()
                .unwrap_or_else(|_| die("--replicas needs a number"));
            let path = format!("/apis/apps/v1/namespaces/{nsv}/deployments/{name}/scale");
            match http(
                &server,
                "PATCH",
                &path,
                &format!(r#"{{"spec":{{"replicas":{n}}}}}"#),
            ) {
                Ok((200, _)) => println!("deployment/{name} scaled to {n}"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["nodes", ..] => print!("{}", get("/nodes?format=text")),
        ["tasks", ..] => print!("{}", get("/tasks?format=text")),
        ["run", file, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let mut q = Vec::new();
            for k in ["fuel", "caps", "require", "node"] {
                if let Some(v) = opt(&rest, &format!("--{k}")) {
                    q.push(format!("{k}={}", enc(&v)));
                }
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
        ["hook", "add", point, file, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let mut path = format!("/hooks?point={}", enc(point));
            for k in ["owner", "caps"] {
                if let Some(v) = opt(&rest, &format!("--{k}")) {
                    path.push_str(&format!("&{k}={}", enc(&v)));
                }
            }
            let (code, body) =
                http(&server, "POST", &path, &read_src(file)).unwrap_or_else(|e| die(&e));
            if code != 201 {
                die(&format!("HTTP {code}: {body}"));
            }
            println!("hook {} registered at {point}", id_of(&body));
        }
        ["hook", "ls", ..] => print!("{}", get("/hooks?format=text")),
        ["hook", "rm", id] => match http(&server, "DELETE", &format!("/hooks/{id}"), "") {
            Ok((200, _)) => println!("hook {id} removed"),
            Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
            Err(e) => die(&e),
        },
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
