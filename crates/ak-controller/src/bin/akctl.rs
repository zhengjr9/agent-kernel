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
  node poweroff|reboot <节点>         让内核节点经 ACPI 关机 / 重启
  node crash <节点>                   节点内核上次崩溃的记录（寄存器、调用栈）
  tasks                               列出任务
  get <任务ID>                        查看任务详情和输出
  run <文件|-> [--fuel N] [--caps a,b] [--require vmx] [--node 名] [--wait]
      [--checkpoint] [--kv-scope 名] [--kv-shared a,b] [--budget ask=3,http=5]
      [--approve http,api] [--approve-timeout 秒] [--max-string 字节]
                                      提交 AgentScript 任务（后面几项对应 spec.agent）
  hook add <点> <文件|-> [--owner 名] [--caps kv,notify] [-n 命名空间]
      [--sign 密钥名:十六进制 HMAC 密钥 | --sign-ed25519 密钥名:PKCS8 文件] [--sign-identity 用户]
                                      注册 AI Agent Hook（节点上的点：boot task.start tool.call tool.result
                                      model.before model.after task.exit heartbeat memory.pressure；
                                      控制面上的点：admission schedule）
  hook ls                             列出 Hook（注册者、命名空间、签名）
  hook rm <ID>                        卸载 Hook
  hook keygen                         生成 Ed25519 密钥：打印 PKCS#8 私钥（十六进制）和 --hook-keys 里的一行
  hook ca create <目录> [--cn 名] [--days N]
                                      建一个签 Hook 签名证书的 CA（Ed25519）：目录/ca.pem、ca.key
  hook cert issue <目录> <CN> [--days N | --secs N] [--out 前缀]
                                      用目录里的 CA 签一张签名证书（前缀.pem、前缀.key），打印序列号
  hook crl <目录> [--revoke 序列号]... [--days N]
                                      把序列号记进目录/revoked，签一份 CRL（目录/crl.pem）
  hook trust [--keys 文件] [--ca 文件] [--crl 文件]
                                      不带参数：看信任配置；带参数：换上（复制给每个副本）
  hook kv [节点 | '*']                Hook 的 kv 在控制面上的那份（持久化；`*` 是 cluster/ 开头、节点之间共享的）
  hook add … --sign-cert 证书.pem:私钥.pem
                                      用签名证书签（证书文件里可以跟着中间 CA）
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

  多集群联邦（--server 指向 akd --federation）：
  fed join <名> --cluster-server URL [--cluster-token T] [--cluster-ca FILE] [--gateway 地址]
               [--labels k=v,...] [--region R] [--zone Z]
                                      注册成员集群（令牌存进 Secret fed-system/<名>-credentials），等它 Ready
  fed unjoin <名> [--no-wait]          退出：联邦先删掉它在成员里建的东西，再删 Cluster
  fed join <名> --pull [--ca-out F] [--gateway A] [--labels …]  拉模式：成员从里面往外连联邦（打印成员 akd 的参数）
  fed revoke <名>                      吊销这个集群的网关证书（别的成员的网关不再收它，成员换新私钥重新请求）
  fed clusters                        成员集群的健康和容量
  fed bindings [-n 命名空间|-A]        每个被分发的资源放在哪些集群、各几个副本、几个 Ready
  资源还包括：clusters propagationpolicies clusterpropagationpolicies overridepolicies clusteroverridepolicies resourcebindings clusterresourcebindings
              serviceexports serviceimports

  模型 / Agent：
  transcript <pod> [-f] [-o json]     Pod 调模型的执行记录（每一步的模型调用、工具调用、token、耗时）
  transcripts                         有执行记录的 Pod
  transcript rm <pod>                 删掉一个 Pod 的执行记录
  usage                               各命名空间、Pod 和模型的用量（累计，加上当天、当月）
  budgets [pod]                       生效的模型预算：用了多少、还剩多少、什么时候重置
  agents [--skill S]                  按能力发现：在跑、声明了技能（注解 agent.ak.dev/skills）的 Agent Pod（-A 全部命名空间）
  bus [topic] | bus publish T MSG     命名空间的消息总线：主题、一个主题里的消息、从集群外发一条
  toolquotas [pod]                    跨 Pod、按时间窗的工具配额（ak-tools ConfigMap）：用了多少、还剩多少
  replay <pod> [--config CM] [--system S] [--trace T] [--loop N] [--steps K]
                                      决策回放：按执行记录里的决策再问一次模型（不执行工具），和记录下来的比
  sessions                            chat 会话（随控制面状态持久化、随高可用复制）
  session <pod> [会话]                一个 Pod 的会话，或一段会话的全部消息
  session rm <pod> [会话]             删掉一个 Pod 的会话（或其中一段）
  agentruns                           进行中的 ask / chat / agent 请求（Agent 循环到了第几步）
  agentrun <pod>                      一个 Pod 的请求（-o json 带循环的消息和工具调用）
  metrics                             akd 的 Prometheus 指标
  eval <评测文件> [--json] [--min-score 0.8] [--keep]
                                      跑一组 Agent 任务并打分（见 examples/evals/）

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

/// 私钥文件只给自己读写（0600）
fn write_private(path: &std::path::Path, text: &str) {
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    o.mode(0o600);
    let mut f = o
        .open(path)
        .unwrap_or_else(|e| die(&format!("{}: {e}", path.display())));
    f.write_all(text.as_bytes())
        .unwrap_or_else(|e| die(&format!("{}: {e}", path.display())));
}

/// `hook ca create` 建的 CA：(证书, 私钥)
fn load_ca(
    dir: &str,
) -> (
    ak_controller::hookpki::Cert,
    ak_controller::hookpki::SignKey,
) {
    use ak_controller::hookpki as pki;
    let d = std::path::Path::new(dir);
    let cert = pki::pem_all(
        &read_src(&d.join("ca.pem").to_string_lossy()),
        "CERTIFICATE",
    );
    let cert = cert
        .first()
        .map(|c| pki::parse_cert(c).unwrap_or_else(|e| die(&e)))
        .unwrap_or_else(|| die(&format!("{dir}/ca.pem: no CERTIFICATE")));
    let key = pki::SignKey::from_pem(&read_src(&d.join("ca.key").to_string_lossy()))
        .unwrap_or_else(|e| die(&format!("{dir}/ca.key: {e}")));
    (cert, key)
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
        // 多集群联邦（akd --federation）和多集群服务
        "cluster" | "clusters" | "mc" | "Cluster" => r("Cluster", "clusters", FED_API, false),
        "propagationpolicy" | "propagationpolicies" | "pp" | "PropagationPolicy" => {
            r("PropagationPolicy", "propagationpolicies", FED_API, true)
        }
        "clusterpropagationpolicy"
        | "clusterpropagationpolicies"
        | "cpp"
        | "ClusterPropagationPolicy" => r(
            "ClusterPropagationPolicy",
            "clusterpropagationpolicies",
            FED_API,
            false,
        ),
        "overridepolicy" | "overridepolicies" | "op" | "OverridePolicy" => {
            r("OverridePolicy", "overridepolicies", FED_API, true)
        }
        "resourcebinding" | "resourcebindings" | "rb" | "ResourceBinding" => {
            r("ResourceBinding", "resourcebindings", FED_API, true)
        }
        "clusteroverridepolicy" | "clusteroverridepolicies" | "cop" | "ClusterOverridePolicy" => r(
            "ClusterOverridePolicy",
            "clusteroverridepolicies",
            FED_API,
            false,
        ),
        "clusterresourcebinding" | "clusterresourcebindings" | "crb" | "ClusterResourceBinding" => {
            r(
                "ClusterResourceBinding",
                "clusterresourcebindings",
                FED_API,
                false,
            )
        }
        "serviceexport" | "serviceexports" | "svcex" | "ServiceExport" => {
            r("ServiceExport", "serviceexports", MCS_API, true)
        }
        "serviceimport" | "serviceimports" | "svcim" | "ServiceImport" => {
            r("ServiceImport", "serviceimports", MCS_API, true)
        }
        _ => return None,
    })
}

const FED_API: &str = "fed.ak.agent/v1alpha1";
const MCS_API: &str = "multicluster.x-k8s.io/v1alpha1";

impl Res {
    /// 集合路径；`ns` 为 None 时（命名空间资源）跨命名空间列出。
    fn path(&self, ns: Option<&str>) -> String {
        let base = if self.group.is_empty() {
            "/api/v1".to_string()
        } else if self.group.contains('/') {
            // 组里带了版本（CRD 的 v1alpha1）
            format!("/apis/{}", self.group)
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
        ["node", act @ ("poweroff" | "reboot"), name] => {
            let action = if *act == "poweroff" { "off" } else { "reboot" };
            match http(
                &server,
                "POST",
                &format!("/nodes/{name}/power?action={action}"),
                "",
            ) {
                Ok((202, _)) => println!("node {name}: {act} requested"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["node", "crash", name] => print!("{}", get(&format!("/nodes/{name}/crash"))),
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
        ["hook", "ca", "create", dir, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let cn = opt(&rest, "--cn").unwrap_or_else(|| "ak hook signing CA".into());
            let days: u64 = opt(&rest, "--days")
                .and_then(|d| d.parse().ok())
                .unwrap_or(3650);
            let dir = std::path::Path::new(dir);
            if dir.join("ca.key").exists() {
                die(&format!("{} already exists", dir.join("ca.key").display()));
            }
            std::fs::create_dir_all(dir).unwrap_or_else(|e| die(&e.to_string()));
            use ak_controller::hookpki as pki;
            let (pk, key) = pki::SignKey::generate().unwrap_or_else(|e| die(&e));
            let subject = pki::name_der(&cn);
            let now = ak_controller::state::unix_now();
            let cert = pki::issue_cert(
                &key,
                &subject,
                &subject,
                &key.spki(),
                true,
                now.saturating_sub(300),
                now + days * 86_400,
            )
            .unwrap_or_else(|e| die(&e));
            write_private(&dir.join("ca.key"), &pki::key_pem(&pk));
            std::fs::write(dir.join("ca.pem"), pki::cert_pem(&cert))
                .unwrap_or_else(|e| die(&e.to_string()));
            println!(
                "CA {cn:?} in {}/ca.pem (key ca.key); give it to akd with: akctl hook trust set --ca {}/ca.pem",
                dir.display(),
                dir.display()
            );
        }
        ["hook", "cert", "issue", dir, cn, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            use ak_controller::hookpki as pki;
            let days: u64 = opt(&rest, "--days")
                .and_then(|d| d.parse().ok())
                .unwrap_or(365);
            // --secs N：只有 N 秒的有效期（测到期用）
            let life = opt(&rest, "--secs")
                .and_then(|d| d.parse().ok())
                .unwrap_or(days * 86_400);
            let out = opt(&rest, "--out").unwrap_or_else(|| cn.replace([' ', '/'], "_"));
            let (ca, ca_key) = load_ca(dir);
            let (pk, key) = pki::SignKey::generate().unwrap_or_else(|e| die(&e));
            let now = ak_controller::state::unix_now();
            let cert = pki::issue_cert(
                &ca_key,
                &ca.subject,
                &pki::name_der(cn),
                &key.spki(),
                false,
                now.saturating_sub(300),
                (now + life).min(ca.not_after),
            )
            .unwrap_or_else(|e| die(&e));
            let serial =
                pki::serial_hex(&pki::parse_cert(&cert).unwrap_or_else(|e| die(&e)).serial);
            write_private(
                std::path::Path::new(&format!("{out}.key")),
                &pki::key_pem(&pk),
            );
            std::fs::write(format!("{out}.pem"), pki::cert_pem(&cert))
                .unwrap_or_else(|e| die(&e.to_string()));
            println!("signer certificate {cn:?} serial {serial}: {out}.pem (key {out}.key)");
        }
        ["hook", "crl", dir, rest @ ..] => {
            use ak_controller::hookpki as pki;
            let days: u64 = rest
                .iter()
                .position(|a| *a == "--days")
                .and_then(|i| rest.get(i + 1))
                .and_then(|d| d.parse().ok())
                .unwrap_or(7);
            let (ca, ca_key) = load_ca(dir);
            let list = std::path::Path::new(dir).join("revoked");
            let mut serials: Vec<String> = std::fs::read_to_string(&list)
                .unwrap_or_default()
                .lines()
                .map(|l| l.trim().to_lowercase())
                .filter(|l| !l.is_empty())
                .collect();
            for (i, a) in rest.iter().enumerate() {
                if *a == "--revoke" {
                    let s = rest
                        .get(i + 1)
                        .unwrap_or_else(|| die("--revoke needs a serial"))
                        .to_lowercase();
                    if !serials.contains(&s) {
                        serials.push(s);
                    }
                }
            }
            let now = ak_controller::state::unix_now();
            let crl = pki::issue_crl(
                &ca_key,
                &ca.subject,
                &serials,
                now.saturating_sub(60),
                now + days * 86_400,
            )
            .unwrap_or_else(|e| die(&e));
            std::fs::write(&list, serials.join("\n") + "\n")
                .unwrap_or_else(|e| die(&e.to_string()));
            let path = std::path::Path::new(dir).join("crl.pem");
            std::fs::write(&path, pki::crl_pem(&crl)).unwrap_or_else(|e| die(&e.to_string()));
            println!(
                "CRL with {} revoked serial(s): {} (give it to akd with: akctl hook trust set --crl {})",
                serials.len(),
                path.display(),
                path.display()
            );
        }
        ["hook", "trust", rest @ ..] => {
            let rest: Vec<String> = rest
                .iter()
                .filter(|a| **a != "set")
                .map(|s| s.to_string())
                .collect();
            let mut o = ak_controller::json::Obj::new();
            let mut any = false;
            for (flag, field) in [("--keys", "keys"), ("--ca", "ca"), ("--crl", "crl")] {
                if let Some(f) = opt(&rest, flag) {
                    o = o.s(field, &read_src(&f));
                    any = true;
                }
            }
            if !any {
                print_obj(&get("/hooktrust"), true);
                return;
            }
            let (code, body) =
                http(&server, "PUT", "/hooktrust", &o.finish()).unwrap_or_else(|e| die(&e));
            if code != 200 {
                die(&format!("HTTP {code}: {body}"));
            }
            println!("hook trust updated: {body}");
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
            // --sign-identity 用户：签名也覆盖注册者（认证出来的用户名），别的用户拿去注册不收
            let msg = match opt(&rest, "--sign-identity") {
                Some(user) => ak_controller::governance::signed_message_v2(
                    point,
                    ns.as_deref().unwrap_or(""),
                    &owner,
                    &user,
                    &caps,
                    &src,
                ),
                None => ak_controller::governance::signed_message(
                    point,
                    ns.as_deref().unwrap_or(""),
                    &owner,
                    &caps,
                    &src,
                ),
            };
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
            // --sign-cert 证书.pem:私钥.pem：证书签名（链跟着请求走，akd 按信任列表里的 CA 和 CRL 校验）
            if let Some(k) = opt(&rest, "--sign-cert") {
                use ak_controller::hookpki as pki;
                let (cf, kf) = k
                    .split_once(':')
                    .unwrap_or_else(|| die("--sign-cert needs CERT.pem:KEY.pem"));
                let chain = pki::pem_all(&read_src(cf), "CERTIFICATE");
                if chain.is_empty() {
                    die(&format!("{cf}: no CERTIFICATE"));
                }
                let key = pki::SignKey::from_pem(&read_src(kf))
                    .unwrap_or_else(|e| die(&format!("{kf}: {e}")));
                let sig =
                    ak_proto::hex_encode(&key.sign(msg.as_bytes()).unwrap_or_else(|e| die(&e)));
                let chain: Vec<String> = chain
                    .iter()
                    .map(|d| ak_controller::json::b64_encode(d))
                    .collect();
                path.push_str(&format!(
                    "&sig={}&chain={}",
                    enc(&format!("x509:{sig}")),
                    enc(&chain.join(","))
                ));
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
        ["hook", "kv"] => print!("{}", get("/hookkv?format=text")),
        ["hook", "kv", node] => print!(
            "{}",
            get(&format!("/hookkv?format=text&node={}", enc(node)))
        ),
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
        ["fed", rest @ ..] => fed(&server, rest, ns.as_deref(), all_ns),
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
        ["transcript", "rm", pod] => {
            match http(&server, "DELETE", &format!("/transcripts/{nsv}/{pod}"), "") {
                Ok((200, b)) => {
                    let n = Json::parse(&b)
                        .ok()
                        .and_then(|j| j.get("deleted").and_then(Json::u64))
                        .unwrap_or(0);
                    println!("transcript of {nsv}/{pod} deleted ({n} step(s))");
                }
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["sessions"] => {
            let q = if all_ns {
                String::new()
            } else {
                format!("&namespace={nsv}")
            };
            if output.as_deref() == Some("json") {
                print!(
                    "{}",
                    get(&format!("/sessions?{}", q.trim_start_matches('&')))
                );
            } else {
                print!("{}", get(&format!("/sessions?format=text{q}")));
            }
        }
        ["session", "rm", pod, rest @ ..] => {
            let q = rest
                .first()
                .map(|c| format!("?conversation={}", enc(c)))
                .unwrap_or_default();
            match http(&server, "DELETE", &format!("/sessions/{nsv}/{pod}{q}"), "") {
                Ok((200, b)) => {
                    let n = Json::parse(&b)
                        .ok()
                        .and_then(|j| j.get("deleted").and_then(Json::u64))
                        .unwrap_or(0);
                    println!("{n} conversation(s) of {nsv}/{pod} deleted");
                }
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["session", pod, rest @ ..] => {
            let mut q = Vec::new();
            if let Some(c) = rest.first() {
                q.push(format!("conversation={}", enc(c)));
            }
            if output.as_deref() != Some("json") {
                q.push("format=text".into());
            }
            print!("{}", get(&format!("/sessions/{nsv}/{pod}?{}", q.join("&"))));
        }
        ["agentruns"] => {
            let q = if all_ns {
                String::new()
            } else {
                format!("namespace={nsv}")
            };
            if output.as_deref() == Some("json") {
                print!("{}", get(&format!("/agentruns?{q}")));
            } else {
                print!("{}", get(&format!("/agentruns?format=text&{q}")));
            }
        }
        ["agentrun", pod] => {
            if output.as_deref() == Some("json") {
                print!("{}", get(&format!("/agentruns/{nsv}/{pod}")));
            } else {
                print!("{}", get(&format!("/agentruns/{nsv}/{pod}?format=text")));
            }
        }
        ["agents", rest @ ..] => {
            // 按能力发现：声明了技能（注解 agent.ak.dev/skills）的在跑的 Pod
            let mut q = Vec::new();
            if !all_ns {
                q.push(format!("namespace={}", enc(&nsv)));
            }
            if let Some(sk) = opt(
                &rest.iter().map(|x| x.to_string()).collect::<Vec<_>>(),
                "--skill",
            ) {
                q.push(format!("skill={}", enc(&sk)));
            }
            if output.as_deref() != Some("json") {
                q.push("format=text".into());
            }
            print!("{}", get(&format!("/agents?{}", q.join("&"))));
        }
        ["bus"] => println!("{}", get(&format!("/bus/{nsv}"))),
        ["bus", topic] => println!("{}", get(&format!("/bus/{nsv}/{topic}"))),
        ["bus", "publish", topic, msg] => {
            match http(&server, "POST", &format!("/bus/{nsv}/{topic}"), msg) {
                Ok((201, b)) => println!("{b}"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["toolquotas", rest @ ..] if rest.len() <= 1 => {
            let path = match rest.first() {
                Some(p) => format!("/toolquotas/{nsv}/{p}"),
                None => format!("/toolquotas/{nsv}"),
            };
            if output.as_deref() == Some("json") {
                print!("{}", get(&path));
            } else {
                print!("{}", get(&format!("{path}?format=text")));
            }
        }
        ["budgets", rest @ ..] if rest.len() <= 1 => {
            let path = match rest.first() {
                Some(p) => format!("/budgets/{nsv}/{p}"),
                None => format!("/budgets/{nsv}"),
            };
            if output.as_deref() == Some("json") {
                print!("{}", get(&path));
            } else {
                print!("{}", get(&format!("{path}?format=text")));
            }
        }
        ["transcript", pod, rest @ ..] => {
            if output.as_deref() == Some("json") {
                print!("{}", get(&format!("/transcripts/{nsv}/{pod}")));
                return;
            }
            let follow = rest.iter().any(|a| *a == "-f" || *a == "--follow");
            let mut since = 0u64;
            loop {
                let out = match http(
                    &server,
                    "GET",
                    &format!("/transcripts/{nsv}/{pod}?format=text&since={since}"),
                    "",
                ) {
                    Ok((200, b)) => b,
                    Ok((404, _)) if follow => String::new(),
                    Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                    Err(e) => die(&e),
                };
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
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
        ["transcripts"] => {
            let q = if all_ns {
                String::new()
            } else {
                format!("&namespace={nsv}")
            };
            print!("{}", get(&format!("/transcripts?format=text{q}")))
        }
        ["usage"] if output.as_deref() == Some("json") => print!("{}", get("/usage")),
        ["usage"] => print!("{}", get("/usage?format=text")),
        ["metrics"] => print!("{}", get("/metrics")),
        ["replay", pod, rest @ ..] => {
            // 决策回放：按执行记录里的决策再问一次模型（不执行工具），和记录下来的比
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            let mut q = Vec::new();
            for (flag, key) in [
                ("--trace", "trace"),
                ("--loop", "loop"),
                ("--config", "config"),
                ("--steps", "steps"),
            ] {
                if let Some(v) = opt(&rest, flag) {
                    q.push(format!("{key}={}", enc(&v)));
                }
            }
            if output.as_deref() != Some("json") {
                q.push("format=text".into());
            }
            let body = match opt(&rest, "--system") {
                Some(sys) => format!("{{\"system\":{}}}", json::esc(&sys)),
                None => String::new(),
            };
            let path = format!("/replay/{nsv}/{pod}?{}", q.join("&"));
            match http(&server, "POST", &path, &body) {
                Ok((200, b)) => print!("{b}"),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["eval", file, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            eval_cmd(&server, file, &nsv, &rest)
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

// ------------------------------------------------------------------ 多集群联邦

fn fed_get(server: &str, path: &str) -> Json {
    match http(server, "GET", path, "") {
        Ok((200, b)) => Json::parse(&b).unwrap_or_else(|e| die(&format!("{path}: {e}"))),
        Ok((404, _)) => die("not a federation control plane (start it with akd --federation NAME)"),
        Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
        Err(e) => die(&e),
    }
}

fn s_at<'a>(j: &'a Json, p: &[&str]) -> &'a str {
    j.at(p).and_then(Json::str).unwrap_or("")
}

fn table(rows: Vec<Vec<String>>) {
    let w: Vec<usize> = (0..rows[0].len())
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    for r in rows {
        let line: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<width$}", width = w[i]))
            .collect();
        println!("{}", line.join("   ").trim_end());
    }
}

fn fed(server: &str, args: &[&str], ns: Option<&str>, all_ns: bool) {
    let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let o = |k: &str| opt(&owned, k);
    match args {
        ["join", name, ..] if owned.iter().any(|a| a == "--pull") => {
            // 拉模式：生成加入令牌，存进 fed-system/<名>-pull；成员自己连进来
            let mut raw = [0u8; 24];
            std::fs::File::open("/dev/urandom")
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut raw))
                .unwrap_or_else(|e| die(&format!("random: {e}")));
            let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
            let secret = format!("{name}-pull");
            let sbody = format!(
                r#"{{"apiVersion":"v1","kind":"Secret","metadata":{{"name":"{secret}","namespace":"fed-system"}},"type":"Opaque","data":{{"token":{}}}}}"#,
                json::esc(&json::b64_encode(token.as_bytes()))
            );
            match http(
                server,
                "POST",
                "/api/v1/namespaces/fed-system/secrets",
                &sbody,
            ) {
                Ok((201, _)) => {}
                Ok((409, _)) => {
                    let _ = http(
                        server,
                        "PUT",
                        &format!("/api/v1/namespaces/fed-system/secrets/{secret}"),
                        &sbody,
                    );
                }
                Ok((c, b)) => die(&format!("store the join token: HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
            let mut labels: Vec<String> = Vec::new();
            for kv in o("--labels")
                .unwrap_or_default()
                .split(',')
                .filter(|x| !x.is_empty())
            {
                let (k, v) = kv
                    .split_once('=')
                    .unwrap_or_else(|| die(&format!("--labels: {kv:?} is not k=v")));
                labels.push(format!("{}:{}", json::esc(k), json::esc(v)));
            }
            let mut spec = vec![r#""syncMode":"Pull""#.to_string()];
            for (flag, key) in [
                ("--gateway", "gatewayEndpoint"),
                ("--region", "region"),
                ("--zone", "zone"),
            ] {
                if let Some(v) = o(flag) {
                    spec.push(format!("\"{key}\":{}", json::esc(&v)));
                }
            }
            let body = format!(
                r#"{{"apiVersion":"{FED_API}","kind":"Cluster","metadata":{{"name":"{name}","labels":{{{}}}}},"spec":{{{}}}}}"#,
                labels.join(","),
                spec.join(",")
            );
            match http(server, "POST", &format!("/apis/{FED_API}/clusters"), &body) {
                Ok((201, _)) => {}
                Ok((409, _)) => die(&format!(
                    "cluster {name} is already a member (fed unjoin it first)"
                )),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
            // 成员要用联邦 CA 校验隧道：只把 CA 证书写出来（私钥不出联邦）
            let ca = fed_get(server, "/api/v1/namespaces/fed-system/secrets/fed-ca");
            let crt = json::b64_decode(s_at(&ca, &["data", "tls.crt"]))
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            if crt.is_empty() {
                die("the federation has no CA yet (is it running?)");
            }
            let out = o("--ca-out").unwrap_or_else(|| "fed-ca.crt".into());
            std::fs::write(&out, &crt).unwrap_or_else(|e| die(&format!("{out}: {e}")));
            let tun = match http(
                server,
                "GET",
                "/api/v1/namespaces/fed-system/configmaps/fed-tunnel",
                "",
            ) {
                Ok((200, b)) => Json::parse(&b).unwrap_or(Json::Null),
                _ => Json::Null,
            };
            let addr = match s_at(&tun, &["data", "address"]) {
                "" => "<the federation's --fed-tunnel address>".to_string(),
                a => a.to_string(),
            };
            println!("cluster {name} joined in pull mode; start its akd with:");
            println!(
                "  --fed-pull {addr} --fed-cluster {name} --fed-pull-token {token} --fed-ca {out}"
            );
        }
        ["join", name, ..] => {
            let url = o("--cluster-server")
                .unwrap_or_else(|| die("fed join needs --cluster-server http(s)://HOST:PORT"));
            let token = o("--cluster-token")
                .or_else(|| o("--cluster-token-file").map(|f| read_src(&f).trim().to_string()));
            let mut data = Vec::new();
            if let Some(t) = &token {
                data.push(format!(
                    "\"token\":{}",
                    json::esc(&json::b64_encode(t.as_bytes()))
                ));
            }
            if let Some(f) = o("--cluster-ca") {
                data.push(format!(
                    "\"ca.crt\":{}",
                    json::esc(&json::b64_encode(read_src(&f).as_bytes()))
                ));
            }
            let secret = format!("{name}-credentials");
            let sbody = format!(
                r#"{{"apiVersion":"v1","kind":"Secret","metadata":{{"name":"{secret}","namespace":"fed-system"}},"type":"Opaque","data":{{{}}}}}"#,
                data.join(",")
            );
            match http(
                server,
                "POST",
                "/api/v1/namespaces/fed-system/secrets",
                &sbody,
            ) {
                Ok((201, _)) => {}
                Ok((409, _)) => {
                    let _ = http(
                        server,
                        "PUT",
                        &format!("/api/v1/namespaces/fed-system/secrets/{secret}"),
                        &sbody,
                    );
                }
                Ok((c, b)) => die(&format!("store credentials: HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
            let mut labels: Vec<String> = Vec::new();
            for kv in o("--labels")
                .unwrap_or_default()
                .split(',')
                .filter(|x| !x.is_empty())
            {
                let (k, v) = kv
                    .split_once('=')
                    .unwrap_or_else(|| die(&format!("--labels: {kv:?} is not k=v")));
                labels.push(format!("{}:{}", json::esc(k), json::esc(v)));
            }
            let mut spec = vec![
                format!("\"apiEndpoint\":{}", json::esc(&url)),
                format!(r#""secretRef":{{"namespace":"fed-system","name":"{secret}"}}"#),
            ];
            for (flag, key) in [
                ("--gateway", "gatewayEndpoint"),
                ("--region", "region"),
                ("--zone", "zone"),
            ] {
                if let Some(v) = o(flag) {
                    spec.push(format!("\"{key}\":{}", json::esc(&v)));
                }
            }
            let body = format!(
                r#"{{"apiVersion":"{FED_API}","kind":"Cluster","metadata":{{"name":"{name}","labels":{{{}}}}},"spec":{{{}}}}}"#,
                labels.join(","),
                spec.join(",")
            );
            match http(server, "POST", &format!("/apis/{FED_API}/clusters"), &body) {
                Ok((201, _)) => println!("cluster {name} joined"),
                Ok((409, _)) => die(&format!(
                    "cluster {name} is already a member (fed unjoin it first)"
                )),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
            if owned.iter().any(|a| a == "--no-wait") {
                return;
            }
            for _ in 0..60 {
                let j = fed_get(server, &format!("/apis/{FED_API}/clusters/{name}"));
                if s_at(&j, &["status", "ready"]) == "True" {
                    println!(
                        "cluster {name} is Ready ({} node(s))",
                        s_at(&j, &["status", "nodes"])
                    );
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            let j = fed_get(server, &format!("/apis/{FED_API}/clusters/{name}"));
            let msg = j
                .at(&["status", "conditions"])
                .and_then(Json::arr)
                .and_then(|c| c.first())
                .map(|c| s_at(c, &["message"]).to_string())
                .unwrap_or_default();
            println!("cluster {name} is not Ready yet: {msg}");
        }
        ["unjoin", name, ..] => {
            let patch = r#"{"metadata":{"labels":{"fed.ak.agent/unjoin":"true"}}}"#;
            match http(
                server,
                "PATCH",
                &format!("/apis/{FED_API}/clusters/{name}"),
                patch,
            ) {
                Ok((200, _)) => println!("cluster {name} is leaving the federation"),
                Ok((404, _)) => die(&format!("cluster {name} is not a member")),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
            if owned.iter().any(|a| a == "--no-wait") {
                return;
            }
            for _ in 0..120 {
                if let Ok((404, _)) = http(
                    server,
                    "GET",
                    &format!("/apis/{FED_API}/clusters/{name}"),
                    "",
                ) {
                    println!("cluster {name} left; the federation removed what it had put there");
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            die(&format!(
                "cluster {name} is still leaving (see the federation's log)"
            ));
        }
        ["revoke", name, ..] => {
            // 注解的值变了就吊销：用当前时间
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let patch = format!(
                r#"{{"metadata":{{"annotations":{{"fed.ak.agent/revoke-certificates":"{t}"}}}}}}"#
            );
            match http(
                server,
                "PATCH",
                &format!("/apis/{FED_API}/clusters/{name}"),
                &patch,
            ) {
                Ok((200, _)) => println!(
                    "the gateway certificates of cluster {name} are revoked; it will request a new one with a new key"
                ),
                Ok((404, _)) => die(&format!("cluster {name} is not a member")),
                Ok((c, b)) => die(&format!("HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        ["clusters", ..] => {
            let j = fed_get(server, &format!("/apis/{FED_API}/clusters"));
            let mut rows = vec![[
                "NAME", "READY", "NODES", "REGION", "ZONE", "CPU", "MEMORY", "PODS", "ENDPOINT",
                "GATEWAY", "MESSAGE",
            ]
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()];
            for c in j.get("items").and_then(Json::arr).unwrap_or(&[]) {
                let lab = |k: &str| s_at(c, &["metadata", "labels", k]).to_string();
                let or = |a: &str, b: String| if a.is_empty() { b } else { a.to_string() };
                let cond = c
                    .at(&["status", "conditions"])
                    .and_then(Json::arr)
                    .and_then(|x| x.first())
                    .map(|x| s_at(x, &["message"]).to_string())
                    .unwrap_or_default();
                let mut ready = or(s_at(c, &["status", "ready"]), "Unknown".into());
                if lab("fed.ak.agent/unjoin") == "true" {
                    ready = "Leaving".into();
                }
                rows.push(vec![
                    s_at(c, &["metadata", "name"]).to_string(),
                    ready,
                    or(s_at(c, &["status", "nodes"]), "-".into()),
                    or(s_at(c, &["spec", "region"]), or(&lab("region"), "-".into())),
                    or(s_at(c, &["spec", "zone"]), or(&lab("zone"), "-".into())),
                    format!(
                        "{}/{}",
                        or(
                            s_at(c, &["status", "resourceSummary", "allocated", "cpu"]),
                            "0".into()
                        ),
                        or(
                            s_at(c, &["status", "resourceSummary", "allocatable", "cpu"]),
                            "0".into()
                        )
                    ),
                    format!(
                        "{}/{}",
                        or(
                            s_at(c, &["status", "resourceSummary", "allocated", "memory"]),
                            "0".into()
                        ),
                        or(
                            s_at(c, &["status", "resourceSummary", "allocatable", "memory"]),
                            "0".into()
                        )
                    ),
                    c.at(&["status", "resourceSummary", "allocated", "pods"])
                        .map(|x| x.to_string())
                        .unwrap_or("-".into()),
                    s_at(c, &["spec", "apiEndpoint"]).to_string(),
                    or(s_at(c, &["spec", "gatewayEndpoint"]), "-".into()),
                    cond,
                ]);
            }
            table(rows);
        }
        ["bindings", ..] => {
            let path = match (all_ns, ns) {
                (true, _) => format!("/apis/{FED_API}/resourcebindings"),
                (false, n) => format!(
                    "/apis/{FED_API}/namespaces/{}/resourcebindings",
                    n.unwrap_or("default")
                ),
            };
            let mut j = fed_get(server, &path);
            // 集群范围资源和 Hook 的绑定是 ClusterResourceBinding（-A 或者 -n fed-system 时也列出来，
            // 以前它们是 fed-system 里的 ResourceBinding）
            if all_ns || ns == Some("fed-system") {
                let c = fed_get(server, &format!("/apis/{FED_API}/clusterresourcebindings"));
                let mut items: Vec<Json> = j
                    .get("items")
                    .and_then(Json::arr)
                    .map(|a| a.to_vec())
                    .unwrap_or_default();
                items.extend(
                    c.get("items")
                        .and_then(Json::arr)
                        .unwrap_or(&[])
                        .iter()
                        .cloned(),
                );
                j = Json::Obj(vec![("items".to_string(), Json::Arr(items))]);
            }
            let mut rows = vec![[
                "NAMESPACE",
                "NAME",
                "KIND",
                "RESOURCE",
                "POLICY",
                "PLACEMENT",
                "READY",
                "APPLIED",
                "MESSAGE",
            ]
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()];
            for b in j.get("items").and_then(Json::arr).unwrap_or(&[]) {
                let conds = b
                    .at(&["status", "conditions"])
                    .and_then(Json::arr)
                    .unwrap_or(&[]);
                let cond = |t: &str| conds.iter().find(|c| s_at(c, &["type"]) == t);
                let mut msg = cond("Scheduled")
                    .map(|c| s_at(c, &["message"]).to_string())
                    .unwrap_or_default();
                for a in b
                    .at(&["status", "aggregatedStatus"])
                    .and_then(Json::arr)
                    .unwrap_or(&[])
                {
                    let m = s_at(a, &["appliedMessage"]);
                    if !m.is_empty() && msg.is_empty() {
                        msg = format!("{}: {m}", s_at(a, &["clusterName"]));
                    }
                }
                let evict = b
                    .at(&["status", "gracefulEvictionTasks"])
                    .and_then(Json::arr)
                    .unwrap_or(&[]);
                if !evict.is_empty() && msg.is_empty() {
                    msg = format!(
                        "evicting from {}",
                        evict
                            .iter()
                            .map(|e| s_at(e, &["fromCluster"]).to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    );
                }
                rows.push(vec![
                    match s_at(b, &["metadata", "namespace"]) {
                        "" => "-".to_string(),
                        x => x.to_string(),
                    },
                    s_at(b, &["metadata", "name"]).to_string(),
                    s_at(b, &["spec", "resource", "kind"]).to_string(),
                    s_at(b, &["spec", "resource", "name"]).to_string(),
                    s_at(b, &["spec", "policy", "name"]).to_string(),
                    s_at(b, &["status", "placement"]).to_string(),
                    s_at(b, &["status", "ready"]).to_string(),
                    cond("FullyApplied")
                        .map(|c| s_at(c, &["status"]).to_string())
                        .unwrap_or_default(),
                    msg,
                ]);
            }
            table(rows);
        }
        _ => die("usage: akctl fed join|unjoin|clusters|bindings (see akctl --help)"),
    }
}

/// `akctl eval`：每个任务建一个 Pod，等它跑完，按输出和执行记录打分。
fn eval_cmd(server: &str, file: &str, ns: &str, rest: &[String]) {
    use ak_controller::eval;
    let tasks = eval::parse(&read_src(file)).unwrap_or_else(|e| die(&format!("{file}: {e}")));
    let as_json = rest.iter().any(|a| a == "--json");
    let keep = rest.iter().any(|a| a == "--keep");
    let min: Option<f64> = opt(rest, "--min-score").map(|v| {
        v.parse()
            .unwrap_or_else(|_| die("--min-score wants a number between 0 and 1"))
    });
    let suffix = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as u64 & 0xffffff)
            .unwrap_or(0)
    );
    let mut rows = Vec::new();
    let (mut passed, mut checks_ok, mut checks_all) = (0usize, 0usize, 0usize);
    let (mut tokens, mut cost) = (0u64, 0f64);
    if !as_json {
        println!(
            "{:<24} {:<6} {:>6} {:>8} {:>10} {:>8}  NOTES",
            "TASK", "RESULT", "STEPS", "TOKENS", "COST(USD)", "SECONDS"
        );
    }
    let coll = format!("/api/v1/namespaces/{ns}/pods");
    for t in &tasks {
        // samples 次：Pod 一起建，一起等
        let start = std::time::Instant::now();
        let n = t.samples.max(1) as usize;
        let pods: Vec<String> = (0..n)
            .map(|i| {
                if n == 1 {
                    eval::pod_name(&t.name, &suffix)
                } else {
                    eval::pod_name(&t.name, &format!("{suffix}-{i}"))
                }
            })
            .collect();
        for pod in &pods {
            match http(server, "POST", &coll, &eval::manifest(t, pod)) {
                Ok((201, _)) => {}
                Ok((c, b)) => die(&format!("create pod {pod}: HTTP {c}: {b}")),
                Err(e) => die(&e),
            }
        }
        let deadline = start + std::time::Duration::from_secs(t.timeout);
        let mut outs: Vec<eval::Outcome> = vec![eval::Outcome::default(); n];
        loop {
            let mut waiting = false;
            for (i, pod) in pods.iter().enumerate() {
                if !outs[i].phase.is_empty() {
                    continue;
                }
                let phase = http(server, "GET", &format!("{coll}/{pod}"), "")
                    .ok()
                    .and_then(|(_, b)| Json::parse(&b).ok())
                    .and_then(|j| {
                        j.at(&["status", "phase"])
                            .and_then(Json::str)
                            .map(String::from)
                    })
                    .unwrap_or_default();
                if phase == "Succeeded" || phase == "Failed" {
                    outs[i].phase = phase;
                    outs[i].secs = start.elapsed().as_secs_f64();
                } else if std::time::Instant::now() > deadline {
                    outs[i].phase = format!("Timeout({phase})");
                    outs[i].secs = start.elapsed().as_secs_f64();
                } else {
                    waiting = true;
                }
            }
            if !waiting {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let mut samples = Vec::new();
        let mut first_failed: Vec<String> = Vec::new();
        let (mut steps, mut ttok, mut tcost) = (0u64, 0u64, 0f64);
        for (i, pod) in pods.iter().enumerate() {
            let o = &mut outs[i];
            o.log = http(server, "GET", &format!("{coll}/{pod}/log"), "")
                .map(|(_, b)| b)
                .unwrap_or_default();
            if let Ok((200, b)) = http(server, "GET", &format!("/transcripts/{ns}/{pod}"), "") {
                o.add_transcript(&b);
            }
            if !keep {
                let _ = http(server, "DELETE", &format!("{coll}/{pod}"), "");
            }
            // 模型打分
            if let Some(rubric) = &t.judge {
                let body = json::Obj::new()
                    .s("task", &t.program)
                    .s("rubric", rubric)
                    .s("output", &o.log)
                    .finish();
                match http(server, "POST", &format!("/judge/{ns}"), &body) {
                    Ok((200, b)) => {
                        if let Ok(j) = Json::parse(&b) {
                            if let Some(Json::Num(x)) = j.get("score") {
                                o.judge = Some(*x);
                            }
                            o.judge_reason = j
                                .get("reason")
                                .and_then(Json::str)
                                .unwrap_or("")
                                .to_string();
                            o.tokens += j.get("inputTokens").and_then(Json::u64).unwrap_or(0)
                                + j.get("outputTokens").and_then(Json::u64).unwrap_or(0);
                        }
                    }
                    Ok((c, b)) => o.judge_reason = format!("judge failed: HTTP {c}: {b}"),
                    Err(e) => o.judge_reason = format!("judge failed: {e}"),
                }
            }
            let c = eval::checks(t, o);
            let ok = c.iter().all(|x| x.1);
            checks_ok += c.iter().filter(|x| x.1).count();
            checks_all += c.len();
            if !ok && first_failed.is_empty() {
                first_failed = c.iter().filter(|x| !x.1).map(|x| x.0.clone()).collect();
                if !o.judge_reason.is_empty() {
                    first_failed.push(format!("judge: {}", o.judge_reason));
                }
            }
            samples.push((ok, o.judge));
            steps += o.steps;
            ttok += o.tokens;
            tcost += o.cost;
        }
        let stats = eval::summarize(&samples);
        let ok = stats.rate >= t.pass_rate;
        passed += ok as usize;
        tokens += ttok;
        cost += tcost;
        let secs = start.elapsed().as_secs_f64();
        let o0 = &outs[0];
        if as_json {
            let mut row = json::Obj::new()
                .s("task", &t.name)
                .s("pod", &pods[0])
                .b("passed", ok)
                .s("phase", &o0.phase)
                .n("steps", steps)
                .n("tokens", ttok)
                .raw("costUSD", &Json::Num(tcost).to_string())
                .raw(
                    "seconds",
                    &Json::Num((secs * 1000.0).round() / 1000.0).to_string(),
                )
                .raw(
                    "failedChecks",
                    &json::arr(first_failed.iter().map(|f| json::esc(f))),
                )
                .s("output", o0.log.trim_end())
                .n("samples", stats.n)
                .n("samplesPassed", stats.passed)
                .raw("passRate", &Json::Num(stats.rate).to_string())
                .raw(
                    "passRateCI95",
                    &format!(
                        "[{},{}]",
                        Json::Num((stats.ci_low * 1000.0).round() / 1000.0),
                        Json::Num((stats.ci_high * 1000.0).round() / 1000.0)
                    ),
                );
            if let (Some(m), Some(sd)) = (stats.judge_mean, stats.judge_std) {
                row = row
                    .raw(
                        "judgeMean",
                        &Json::Num((m * 1000.0).round() / 1000.0).to_string(),
                    )
                    .raw(
                        "judgeStd",
                        &Json::Num((sd * 1000.0).round() / 1000.0).to_string(),
                    )
                    .s("judgeReason", &o0.judge_reason);
            }
            rows.push(row.finish());
        } else {
            let mut notes = Vec::new();
            if n > 1 {
                notes.push(format!(
                    "{}/{} samples passed ({:.0}%, 95% CI {:.0}–{:.0}%)",
                    stats.passed,
                    stats.n,
                    stats.rate * 100.0,
                    stats.ci_low * 100.0,
                    stats.ci_high * 100.0
                ));
            }
            if let (Some(m), Some(sd)) = (stats.judge_mean, stats.judge_std) {
                notes.push(if n > 1 {
                    format!("judge {m:.2}±{sd:.2}")
                } else {
                    format!("judge {m:.2}")
                });
            }
            if !first_failed.is_empty() {
                notes.push(format!(
                    "failed: {}; output: {:?}",
                    first_failed.join(", "),
                    o0.log.trim_end().chars().take(160).collect::<String>()
                ));
            }
            println!(
                "{:<24} {:<6} {:>6} {:>8} {:>10.6} {:>8.2}  {}",
                t.name,
                if ok { "PASS" } else { "FAIL" },
                steps,
                ttok,
                tcost,
                secs,
                notes.join("; ")
            );
        }
    }
    let score = if tasks.is_empty() {
        0.0
    } else {
        passed as f64 / tasks.len() as f64
    };
    if as_json {
        println!(
            "{}",
            json::Obj::new()
                .raw("tasks", &json::arr(rows))
                .n("passed", passed)
                .n("total", tasks.len())
                .raw(
                    "score",
                    &Json::Num((score * 1000.0).round() / 1000.0).to_string()
                )
                .n("checksPassed", checks_ok)
                .n("checks", checks_all)
                .n("tokens", tokens)
                .raw("costUSD", &Json::Num(cost).to_string())
                .finish()
        );
    } else {
        println!(
            "score: {passed}/{} tasks passed ({:.0}%), {checks_ok}/{checks_all} checks, {tokens} tokens, ${cost:.6}",
            tasks.len(),
            score * 100.0
        );
    }
    if min.is_some_and(|m| score < m) {
        std::process::exit(1);
    }
}
