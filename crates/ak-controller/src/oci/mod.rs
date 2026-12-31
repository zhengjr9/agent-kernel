//! OCI 容器镜像：Pod 的 `containers[0].image`（没写 `program` / `binary` 时）在内核节点上作为 Linux 程序运行。
//!
//! 拉取在控制面做（kubelet 的那一半）：内核里没有 TLS，akd 本来就有 HTTPS 出站。流程：
//! 1. 解析镜像名（`busybox` → `docker.io/library/busybox:latest`，`127.0.0.1:5000/a/b@sha256:…`）；
//! 2. 按 Docker Registry v2 / OCI distribution 取清单：多架构的索引（OCI image index、Docker manifest list）
//!    里挑 `linux/amd64`，再取镜像清单、配置（Entrypoint、Cmd、Env、WorkingDir、User）和各层；
//!    认证走 `registry.rs`（Bearer 令牌、Basic），凭据来自 Pod 的 `imagePullSecrets`（`kubernetes.io/dockerconfigjson`）；
//! 3. 每个 blob（清单、配置、层）都按摘要校验 SHA-256，对不上就失败；校验过的 blob 按摘要缓存在磁盘上
//!    （`--image-cache`，默认 `--data-dir` 下的 `images/`，都没有时在临时目录）；
//! 4. 各层（gzip 的 tar 或者不压缩的 tar）按顺序叠好（处理 whiteout），写成根文件系统归档（`AKROOT01`，
//!    见 `ak_linux::archive`），也按内容的摘要存在缓存里；
//! 5. 调度器选好节点后，Pod 才绑定、发 RUN：`bin=` 是命令（Pod 的 command / args 盖过镜像的 Entrypoint / Cmd，
//!    规则和 Kubernetes 一样），`img=` 带着归档的摘要；节点用 `IMAGE` 分块要归档（`chunk`），自己再校验一遍摘要。
//!
//! 拉取在后台线程里跑，不拿集群状态的锁；这段时间 Pod 是 Pending，容器状态 `waiting: ContainerCreating`；
//! 失败时 `ErrImagePull`，之后按 5 秒起、翻倍、最多 2 分钟的间隔重试，等待期间 `ImagePullBackOff`。
//! `imagePullPolicy`：`Always`（tag 是 latest 或者没写 tag 时的默认）每次启动 Pod 都重新解析清单（blob 有缓存，
//! 不会重新下载），`IfNotPresent`（其余的默认）拉过一次就用，`Never` 只用已经拉过的。
pub mod layer;
pub mod multi;
pub mod registry;

use crate::json::{self, Json, Obj};
use crate::state::State;
use registry::{Client, Creds};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
/// 节点要归档时一块多大（base64 再十六进制以后不到 1.1 MiB，链路一行的上限是 2 MiB）
pub const CHUNK: usize = 384 * 1024;

// ------------------------------------------------------------------ 配置

static CACHE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static INSECURE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// `--image-cache` / `--insecure-registry`
pub fn configure(cache: Option<PathBuf>, insecure: Vec<String>) {
    if let Some(c) = cache {
        *CACHE_DIR.lock().unwrap() = Some(c);
    }
    INSECURE.lock().unwrap().extend(insecure);
}

pub fn cache_dir() -> PathBuf {
    let mut g = CACHE_DIR.lock().unwrap();
    if g.is_none() {
        *g = Some(std::env::temp_dir().join(format!("akd-images-{}", std::process::id())));
    }
    g.clone().unwrap()
}

/// 仓库走明文 HTTP 吗：localhost / 127.* / ::1，或者 `--insecure-registry` 列出来的
pub fn insecure(registry: &str) -> bool {
    let host = registry
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(registry);
    host == "localhost"
        || host.starts_with("127.")
        || host == "[::1]"
        || INSECURE
            .lock()
            .unwrap()
            .iter()
            .any(|r| r == registry || r == host)
}

// ------------------------------------------------------------------ 镜像名

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    /// `docker.io`、`ghcr.io`、`127.0.0.1:5000`……
    pub registry: String,
    pub repo: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl ImageRef {
    /// 和 Docker 一样补全：第一段有 `.` 或 `:`、或者是 localhost 才是仓库地址，否则是 docker.io；
    /// docker.io 上只有一段的名字在 `library/` 下面
    pub fn parse(s: &str) -> Result<ImageRef, String> {
        let s = s.trim();
        if s.is_empty() || s.contains(char::is_whitespace) {
            return Err(format!("invalid image reference {s:?}"));
        }
        let (rest, digest) = match s.split_once('@') {
            Some((r, d)) => {
                let hex = d.strip_prefix("sha256:").ok_or_else(|| {
                    format!("invalid image reference {s:?}: only sha256 digests are supported")
                })?;
                if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(format!("invalid image reference {s:?}: bad digest"));
                }
                (r, Some(d.to_ascii_lowercase()))
            }
            None => (s, None),
        };
        let (name, tag) = match rest.rsplit_once(':') {
            Some((n, t)) if !t.contains('/') => (n, Some(t.to_string())),
            _ => (rest, None),
        };
        let (registry, repo) = match name.split_once('/') {
            Some((first, r))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (first.to_string(), r.to_string())
            }
            _ => ("docker.io".to_string(), name.to_string()),
        };
        let repo = if registry == "docker.io" && !repo.contains('/') {
            format!("library/{repo}")
        } else {
            repo
        };
        if repo.is_empty()
            || !repo
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-/".contains(&b))
        {
            return Err(format!(
                "invalid image reference {s:?}: repository names are lowercase letters, digits, '.', '_', '-' and '/'"
            ));
        }
        if let Some(t) = &tag {
            if t.is_empty()
                || t.len() > 128
                || !t
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err(format!("invalid image reference {s:?}: bad tag"));
            }
        }
        Ok(ImageRef {
            registry,
            repo,
            tag,
            digest,
        })
    }

    /// 清单按什么取：摘要优先，然后 tag，默认 latest
    pub fn reference(&self) -> String {
        self.digest
            .clone()
            .or_else(|| self.tag.clone())
            .unwrap_or_else(|| "latest".into())
    }

    /// `docker.io/library/busybox`（imageID 的前半段）
    pub fn name(&self) -> String {
        format!("{}/{}", self.registry, self.repo)
    }

    /// 真正连的主机
    pub fn host(&self) -> String {
        if self.registry == "docker.io" {
            "registry-1.docker.io".into()
        } else {
            self.registry.clone()
        }
    }

    /// 没写 imagePullPolicy 时的默认：tag 是 latest 或者没写 tag（也没写摘要）时 Always，否则 IfNotPresent
    pub fn default_policy(&self) -> &'static str {
        if self.digest.is_none() && self.tag.as_deref().is_none_or(|t| t == "latest") {
            "Always"
        } else {
            "IfNotPresent"
        }
    }
}

// ------------------------------------------------------------------ Pod 里的写法

/// Pod 的镜像容器（`containers[0]`，TaskSpec 的 `image`）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PodImage {
    pub name: String,
    pub image: String,
    pub command: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    pub working_dir: Option<String>,
    pub pull_policy: String,
    /// `spec.imagePullSecrets[].name`
    pub pull_secrets: Vec<String>,
    /// `spec.restartPolicy`（Always、OnFailure、Never；没写时和 Kubernetes 一样是 Always）
    pub restart_policy: String,
    /// `spec.terminationGracePeriodSeconds`：删除 Pod 时节点先给容器的 1 号进程发 SIGTERM，
    /// 过了这么久还没结束再强制结束（没写时和 Kubernetes 一样是 30）
    pub grace_secs: Option<u64>,
    /// `ports[].containerPort`：(端口, 是不是 UDP)。镜像容器自己在 Pod 网络上监听（内核的 Linux socket），
    /// 不是 AgentScript 那种按请求跑程序的服务型 Pod：Pod 照常跑（RUN），Service 的端点里有它
    pub ports: Vec<(u16, bool)>,
    /// `spec.dnsPolicy`：ClusterFirst（默认）、ClusterFirstWithHostNet（没有 hostNetwork，同 ClusterFirst）、
    /// Default、None
    pub dns_policy: String,
    /// `spec.dnsConfig`
    pub dns_config: Option<DnsConfig>,
    /// `spec.hostAliases`：(IP, 主机名)，写进容器的 `/etc/hosts`
    pub host_aliases: Vec<(String, Vec<String>)>,
    /// 多容器 Pod 的其余容器（`initContainers`、`containers[1..]`，见 `multi.rs`）
    pub more: Vec<multi::Ctr>,
}

/// `spec.dnsConfig`：和 Kubernetes 一样合进生成的 `/etc/resolv.conf`
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DnsConfig {
    pub nameservers: Vec<String>,
    pub searches: Vec<String>,
    /// (名字, 值)：`ndots:2` 是 ("ndots", Some("2"))，`edns0` 是 ("edns0", None)
    pub options: Vec<(String, Option<String>)>,
}

fn is_ip(s: &str) -> bool {
    s.parse::<std::net::IpAddr>().is_ok()
}

/// 解析 `dnsPolicy` / `dnsConfig` / `hostAliases`（校验和 Kubernetes 的一样）
fn parse_dns(
    spec: &Json,
) -> Result<(String, Option<DnsConfig>, Vec<(String, Vec<String>)>), String> {
    let policy = match spec.get("dnsPolicy").and_then(Json::str) {
        None | Some("") => "ClusterFirst".to_string(),
        Some(p @ ("ClusterFirst" | "ClusterFirstWithHostNet" | "Default" | "None")) => p.to_string(),
        Some(p) => {
            return Err(format!(
                "spec.dnsPolicy: Unsupported value: {p:?}: supported values: \"ClusterFirstWithHostNet\", \"ClusterFirst\", \"Default\", \"None\""
            ))
        }
    };
    let cfg = match spec.get("dnsConfig") {
        None | Some(Json::Null) => None,
        Some(c) => {
            let list = |k: &str| -> Result<Vec<String>, String> {
                Ok(str_list(c.get(k), &format!("spec.dnsConfig.{k}"))?.unwrap_or_default())
            };
            let nameservers = list("nameservers")?;
            if nameservers.len() > 3 {
                return Err("spec.dnsConfig.nameservers: Invalid value: must not have more than 3 nameservers".into());
            }
            if let Some(bad) = nameservers.iter().find(|n| !is_ip(n)) {
                return Err(format!(
                    "spec.dnsConfig.nameservers: Invalid value: {bad:?}: must be a valid IP address"
                ));
            }
            let searches = list("searches")?;
            if searches.len() > 32 {
                return Err("spec.dnsConfig.searches: Invalid value: must not have more than 32 search paths".into());
            }
            if let Some(bad) = searches
                .iter()
                .find(|x| x.is_empty() || x.contains(char::is_whitespace))
            {
                return Err(format!("spec.dnsConfig.searches: Invalid value: {bad:?}"));
            }
            let mut options = Vec::new();
            for o in c.get("options").and_then(Json::arr).unwrap_or(&[]) {
                let name = o.get("name").and_then(Json::str).unwrap_or("");
                if name.is_empty() || name.contains(char::is_whitespace) {
                    return Err("spec.dnsConfig.options[].name: Required value".into());
                }
                let value = o.get("value").and_then(Json::str).map(String::from);
                if value
                    .as_deref()
                    .is_some_and(|v| v.contains(char::is_whitespace))
                {
                    return Err(format!(
                        "spec.dnsConfig.options[{name}].value: Invalid value"
                    ));
                }
                options.push((name.to_string(), value));
            }
            Some(DnsConfig {
                nameservers,
                searches,
                options,
            })
        }
    };
    if policy == "None" && cfg.as_ref().is_none_or(|c| c.nameservers.is_empty()) {
        return Err("spec.dnsConfig: Required value: must provide at least one DNS nameserver when DNS policy is None".into());
    }
    let mut aliases = Vec::new();
    for (i, a) in spec
        .get("hostAliases")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let ip = a.get("ip").and_then(Json::str).unwrap_or("");
        if !is_ip(ip) {
            return Err(format!(
                "spec.hostAliases[{i}].ip: Invalid value: {ip:?}: must be a valid IP address"
            ));
        }
        let names = str_list(
            a.get("hostnames"),
            &format!("spec.hostAliases[{i}].hostnames"),
        )?
        .unwrap_or_default();
        if let Some(bad) = names
            .iter()
            .find(|n| n.is_empty() || n.contains(char::is_whitespace))
        {
            return Err(format!(
                "spec.hostAliases[{i}].hostnames: Invalid value: {bad:?}"
            ));
        }
        aliases.push((ip.to_string(), names));
    }
    Ok((policy, cfg, aliases))
}

/// 容器的 `/etc/resolv.conf`（kubelet 的规则）：ClusterFirst 是节点本地的名字服务器（[`ak_proto::dns::NODE_DNS`]）、
/// `<ns>.svc.cluster.local svc.cluster.local cluster.local` 和 `ndots:5`；Default 是“节点的解析器”
/// （[`ak_proto::dns::NODE_UPSTREAM_DNS`]，直接问上游）；None 只有 dnsConfig。dnsConfig 的名字服务器和 search
/// 接在后面（去重，名字服务器最多 3 个，search 最多 32 个），options 按名字盖过去。
pub fn resolv_conf(p: &PodImage, ns: &str) -> String {
    let ip = |o: [u8; 4]| format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]);
    let (mut servers, mut search, mut opts): (
        Vec<String>,
        Vec<String>,
        Vec<(String, Option<String>)>,
    ) = match p.dns_policy.as_str() {
        "None" => (Vec::new(), Vec::new(), Vec::new()),
        "Default" => (
            vec![ip(ak_proto::dns::NODE_UPSTREAM_DNS)],
            Vec::new(),
            Vec::new(),
        ),
        _ => (
            vec![ip(ak_proto::dns::NODE_DNS)],
            vec![
                format!("{ns}.svc.{}", ak_proto::dns::CLUSTER_DOMAIN),
                format!("svc.{}", ak_proto::dns::CLUSTER_DOMAIN),
                ak_proto::dns::CLUSTER_DOMAIN.to_string(),
            ],
            vec![("ndots".to_string(), Some("5".to_string()))],
        ),
    };
    if let Some(c) = &p.dns_config {
        for n in &c.nameservers {
            if !servers.contains(n) && servers.len() < 3 {
                servers.push(n.clone());
            }
        }
        for x in &c.searches {
            if !search.contains(x) && search.len() < 32 {
                search.push(x.clone());
            }
        }
        for (k, v) in &c.options {
            match opts.iter_mut().find(|o| &o.0 == k) {
                Some(o) => o.1 = v.clone(),
                None => opts.push((k.clone(), v.clone())),
            }
        }
    }
    let mut out = String::new();
    for n in &servers {
        out.push_str(&format!("nameserver {n}\n"));
    }
    if !search.is_empty() {
        out.push_str(&format!("search {}\n", search.join(" ")));
    }
    if !opts.is_empty() {
        let o: Vec<String> = opts
            .iter()
            .map(|(k, v)| match v {
                Some(v) => format!("{k}:{v}"),
                None => k.clone(),
            })
            .collect();
        out.push_str(&format!("options {}\n", o.join(" ")));
    }
    out
}

/// `dnsPolicy`、`dnsConfig`、`hostAliases` 写回 Pod 规格的 JSON（`spec_json` 用）
pub fn dns_items(p: &PodImage) -> Vec<(String, String)> {
    let mut v = vec![("dnsPolicy".to_string(), json::esc(&p.dns_policy))];
    if let Some(c) = &p.dns_config {
        let opts = json::arr(c.options.iter().map(|(k, v)| match v {
            Some(v) => Obj::new().s("name", k).s("value", v).finish(),
            None => Obj::new().s("name", k).finish(),
        }));
        v.push((
            "dnsConfig".to_string(),
            Obj::new()
                .raw("nameservers", &json::str_arr(&c.nameservers))
                .raw("searches", &json::str_arr(&c.searches))
                .raw("options", &opts)
                .finish(),
        ));
    }
    if !p.host_aliases.is_empty() {
        v.push((
            "hostAliases".to_string(),
            json::arr(p.host_aliases.iter().map(|(ip, names)| {
                Obj::new()
                    .s("ip", ip)
                    .raw("hostnames", &json::str_arr(names))
                    .finish()
            })),
        ));
    }
    v
}

/// 没写 `terminationGracePeriodSeconds` 时的宽限期（秒）
pub const DEFAULT_GRACE_SECS: u64 = 30;

impl PodImage {
    /// 镜像容器自己监听的 TCP / UDP 端口里有没有 `port`
    pub fn serves(&self, port: u16) -> bool {
        self.ports.iter().any(|p| p.0 == port)
            || self
                .more
                .iter()
                .any(|c| c.kind != "init" && c.ports.iter().any(|p| p.0 == port))
    }
    pub fn grace(&self) -> u64 {
        self.grace_secs.unwrap_or(DEFAULT_GRACE_SECS)
    }
}

fn str_list(j: Option<&Json>, what: &str) -> Result<Option<Vec<String>>, String> {
    match j {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Arr(a)) => a
            .iter()
            .map(|x| {
                x.str()
                    .map(String::from)
                    .ok_or_else(|| format!("{what} must be a list of strings"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(format!("{what} must be a list of strings")),
    }
}

/// 从 Pod 规格里读镜像容器：只有没写 `program`（或者是空的）、也没写 `binary`，而 `containers[0].image`
/// 不是 akd 自己输出的 `agentscript` 时才算（以前的清单里写着 `image: busybox` 加 `program` 的照旧是 AgentScript）。
pub fn parse_pod(spec: &Json) -> Result<Option<PodImage>, String> {
    let program = spec.get("program").and_then(Json::str).unwrap_or("");
    let binary = spec.get("binary").and_then(Json::str).unwrap_or("");
    if !program.trim().is_empty() || !binary.is_empty() {
        return Ok(None);
    }
    let Some(c) = spec
        .get("containers")
        .and_then(Json::arr)
        .and_then(|c| c.first())
    else {
        return Ok(None);
    };
    let image = c.get("image").and_then(Json::str).unwrap_or("");
    if image.is_empty() || image == "agentscript" {
        return Ok(None);
    }
    let r = ImageRef::parse(image).map_err(|e| format!("spec.containers[0].image: {e}"))?;
    let pull_policy = match c.get("imagePullPolicy").and_then(Json::str) {
        None | Some("") => r.default_policy().to_string(),
        Some(p @ ("Always" | "IfNotPresent" | "Never")) => p.to_string(),
        Some(p) => {
            return Err(format!(
                "spec.containers[0].imagePullPolicy: Unsupported value: {p:?}: supported values: \"Always\", \"IfNotPresent\", \"Never\""
            ))
        }
    };
    let working_dir = c
        .get("workingDir")
        .and_then(Json::str)
        .filter(|w| !w.is_empty())
        .map(String::from);
    if let Some(w) = &working_dir {
        if !w.starts_with('/') {
            return Err(format!(
                "spec.containers[0].workingDir {w:?} must be an absolute path"
            ));
        }
    }
    let command = str_list(c.get("command"), "spec.containers[0].command")?;
    let args = str_list(c.get("args"), "spec.containers[0].args")?;
    for a in command.iter().chain(args.iter()).flatten() {
        if a.contains('\n') {
            return Err("spec.containers[0].command / args must not contain newlines".into());
        }
    }
    let restart_policy = match spec.get("restartPolicy").and_then(Json::str) {
        None | Some("") => "Always".to_string(),
        Some(p @ ("Always" | "OnFailure" | "Never")) => p.to_string(),
        Some(p) => {
            return Err(format!(
                "spec.restartPolicy: Unsupported value: {p:?}: supported values: \"Always\", \"OnFailure\", \"Never\""
            ))
        }
    };
    let grace_secs = match spec.get("terminationGracePeriodSeconds") {
        None | Some(Json::Null) => None,
        Some(v) => match v.u64() {
            Some(n) if n <= 86_400 * 365 => Some(n),
            _ => {
                return Err(
                    "spec.terminationGracePeriodSeconds must be a non-negative integer".into(),
                )
            }
        },
    };
    let pull_secrets = spec
        .get("imagePullSecrets")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|s| s.get("name").and_then(Json::str).map(String::from))
        .collect();
    let (dns_policy, dns_config, host_aliases) = parse_dns(spec)?;
    let name = c
        .get("name")
        .and_then(Json::str)
        .filter(|n| !n.is_empty())
        .unwrap_or("app")
        .to_string();
    let more = multi::parse(spec, &name)?;
    Ok(Some(PodImage {
        name,
        more,
        image: image.to_string(),
        command,
        args,
        working_dir,
        pull_policy,
        pull_secrets,
        restart_policy,
        grace_secs,
        ports: Vec::new(),
        dns_policy,
        dns_config,
        host_aliases,
    }))
}

/// `containers[0]` 里镜像相关的字段（`spec_json` 拼进去）
pub fn container_fields(p: &PodImage) -> String {
    let mut o = Obj::new()
        .s("name", &p.name)
        .s("image", &p.image)
        .s("imagePullPolicy", &p.pull_policy);
    if let Some(c) = &p.command {
        o = o.raw("command", &json::str_arr(c));
    }
    if let Some(a) = &p.args {
        o = o.raw("args", &json::str_arr(a));
    }
    if let Some(w) = &p.working_dir {
        o = o.s("workingDir", w);
    }
    let s = o.finish();
    // 去掉外面的 `{` `}`，好和别的字段拼在一起
    s[1..s.len() - 1].to_string()
}

pub fn pull_secrets_json(p: &PodImage) -> String {
    json::arr(
        p.pull_secrets
            .iter()
            .map(|n| Obj::new().s("name", n).finish()),
    )
}

// ------------------------------------------------------------------ 拉取

/// 拉好的镜像
#[derive(Debug, Clone, PartialEq)]
pub struct Pulled {
    pub reference: String,
    pub name: String,
    pub manifest_digest: String,
    pub config_digest: String,
    /// 根文件系统归档的摘要和大小
    pub rootfs: String,
    pub size: u64,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<(String, String)>,
    pub workdir: String,
    /// 配置里的 User 解析成的 uid / gid（名字按镜像里的 /etc/passwd、/etc/group 找）
    pub user: Option<(u32, u32)>,
    pub layers: usize,
    pub secs: f64,
}

impl Pulled {
    /// `containerStatuses[].imageID`
    pub fn image_id(&self) -> String {
        format!("{}@{}", self.name, self.manifest_digest)
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_of(digest: &str) -> Result<&str, String> {
    let h = digest
        .strip_prefix("sha256:")
        .ok_or_else(|| format!("unsupported digest algorithm in {digest}"))?;
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("malformed digest {digest}"));
    }
    Ok(h)
}

fn verify(digest: &str, data: &[u8], what: &str) -> Result<(), String> {
    let want = hex_of(digest)?;
    let got = sha256_hex(data);
    if got != want.to_ascii_lowercase() {
        return Err(format!(
            "{what} digest mismatch: expected {digest}, got sha256:{got} (corrupted or tampered content)"
        ));
    }
    Ok(())
}

fn blob_path(digest: &str) -> Result<PathBuf, String> {
    Ok(cache_dir()
        .join("blobs")
        .join("sha256")
        .join(hex_of(digest)?))
}

/// 把内容按摘要写进缓存（先写临时文件再改名，写到一半的文件不会被当成好的）
fn store(path: &PathBuf, data: &[u8]) -> Result<(), String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("create {}: {e}", d.display()))?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, data).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

/// 取一个 blob：缓存里有（再校验一遍）就用，没有就下载、校验、存起来
fn blob(c: &mut Client, digest: &str, what: &str) -> Result<Vec<u8>, String> {
    let path = blob_path(digest)?;
    if let Ok(d) = std::fs::read(&path) {
        if verify(digest, &d, what).is_ok() {
            return Ok(d);
        }
    }
    let r = c.get(&format!("blobs/{digest}"), &[], registry::MAX_BLOB)?;
    if r.status != 200 {
        return Err(format!(
            "{what} {digest}: registry answered HTTP {}{}",
            r.status,
            err_detail(&r.body)
        ));
    }
    verify(digest, &r.body, what)?;
    store(&path, &r.body)?;
    Ok(r.body)
}

/// 仓库的错误体（`{"errors":[{"code":"MANIFEST_UNKNOWN","message":"…"}]}`）
fn err_detail(body: &[u8]) -> String {
    let Ok(j) = Json::parse(&String::from_utf8_lossy(body)) else {
        return String::new();
    };
    let e = j.get("errors").and_then(Json::arr).and_then(|a| a.first());
    match e {
        Some(e) => format!(
            ": {} {}",
            e.get("code").and_then(Json::str).unwrap_or(""),
            e.get("message").and_then(Json::str).unwrap_or("")
        ),
        None => String::new(),
    }
}

fn manifest(c: &mut Client, reference: &str) -> Result<(String, Vec<u8>, String), String> {
    let r = c.get(
        &format!("manifests/{reference}"),
        &[OCI_INDEX, DOCKER_LIST, OCI_MANIFEST, DOCKER_MANIFEST],
        8 << 20,
    )?;
    match r.status {
        200 => {}
        401 | 403 => {
            return Err(format!(
                "unauthorized: authentication required (HTTP {}){}",
                r.status,
                err_detail(&r.body)
            ))
        }
        404 => {
            return Err(format!(
                "{}:{reference}: not found{}",
                c.repo,
                err_detail(&r.body)
            ))
        }
        s => return Err(format!("manifest {reference}: registry answered HTTP {s}")),
    }
    let digest = format!("sha256:{}", sha256_hex(&r.body));
    // 按摘要取的清单：内容必须对得上；按 tag 取的：仓库说的摘要（有的话）也要对得上
    if reference.starts_with("sha256:") {
        verify(reference, &r.body, "manifest")?;
    } else if let Some(d) = r.header("docker-content-digest") {
        if d != digest {
            return Err(format!(
                "manifest digest mismatch: registry says {d}, content is {digest}"
            ));
        }
    }
    let mt = r
        .header("content-type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Ok((digest, r.body, mt))
}

/// 用户名：数字直接用，名字在镜像的 /etc/passwd 里找
fn resolve_user(user: &str, fs: &layer::Rootfs) -> Result<Option<(u32, u32)>, String> {
    if user.is_empty() {
        return Ok(None);
    }
    let (u, g) = match user.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (user, None),
    };
    let lookup = |file: &str, name: &str| -> Option<(u32, u32)> {
        let text = String::from_utf8_lossy(fs.file(file)?).into_owned();
        text.lines().find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() >= 4 && f[0] == name)
                .then(|| Some((f[2].parse().ok()?, f[3].parse().ok()?)))
                .flatten()
        })
    };
    let (uid, mut gid) = match u.parse::<u32>() {
        Ok(n) => (n, lookup_uid_gid(fs, n).unwrap_or(n)),
        Err(_) => lookup("etc/passwd", u).ok_or_else(|| {
            format!("unable to find user {u}: no matching entries in passwd file")
        })?,
    };
    if let Some(g) = g {
        gid = match g.parse::<u32>() {
            Ok(n) => n,
            Err(_) => lookup("etc/group", g)
                .map(|(gid, _)| gid)
                .ok_or_else(|| format!("unable to find group {g}"))?,
        };
    }
    Ok(Some((uid, gid)))
}

fn lookup_uid_gid(fs: &layer::Rootfs, uid: u32) -> Option<u32> {
    let text = String::from_utf8_lossy(fs.file("etc/passwd")?).into_owned();
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 4 && f[2].parse::<u32>().ok() == Some(uid))
            .then(|| f[3].parse().ok())
            .flatten()
    })
}

/// 从仓库拉一个镜像（在后台线程里调，不拿状态的锁）
pub fn pull(r: &ImageRef, creds: Option<Creds>) -> Result<Pulled, String> {
    let t0 = Instant::now();
    let mut c = Client::new(&r.host(), insecure(&r.registry), &r.repo, creds);
    let (digest, mut body, mut mt) = manifest(&mut c, &r.reference())?;
    let parse = |b: &[u8]| {
        Json::parse(&String::from_utf8_lossy(b)).map_err(|e| format!("manifest is not JSON: {e}"))
    };
    let mut j = parse(&body)?;
    let is_index = |mt: &str, j: &Json| {
        mt == OCI_INDEX
            || mt == DOCKER_LIST
            || j.get("mediaType").and_then(Json::str) == Some(OCI_INDEX)
            || j.get("mediaType").and_then(Json::str) == Some(DOCKER_LIST)
            || (j.get("manifests").is_some() && j.get("layers").is_none())
    };
    if is_index(&mt, &j) {
        // 多架构镜像：挑 linux/amd64
        let pick = j
            .get("manifests")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .find(|m| {
                let p = m.get("platform");
                p.and_then(|p| p.get("os")).and_then(Json::str) == Some("linux")
                    && p.and_then(|p| p.get("architecture")).and_then(Json::str) == Some("amd64")
            })
            .and_then(|m| m.get("digest").and_then(Json::str))
            .map(String::from)
            .ok_or_else(|| {
                let have: Vec<String> = j
                    .get("manifests")
                    .and_then(Json::arr)
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|m| {
                        let p = m.get("platform")?;
                        Some(format!(
                            "{}/{}",
                            p.get("os").and_then(Json::str).unwrap_or("?"),
                            p.get("architecture").and_then(Json::str).unwrap_or("?")
                        ))
                    })
                    .collect();
                format!(
                    "no matching manifest for linux/amd64 in the manifest list (it has: {})",
                    have.join(", ")
                )
            })?;
        // 镜像的摘要（imageID）是索引的摘要，和 kubelet 报的一样
        let (_, b2, mt2) = manifest(&mut c, &pick)?;
        body = b2;
        mt = mt2;
        j = parse(&body)?;
        if is_index(&mt, &j) {
            return Err("nested manifest lists are not supported".into());
        }
    }
    let config = j
        .get("config")
        .and_then(|c| c.get("digest"))
        .and_then(Json::str)
        .ok_or("image manifest has no config")?
        .to_string();
    let cfg_bytes = blob(&mut c, &config, "config")?;
    let cfg = Json::parse(&String::from_utf8_lossy(&cfg_bytes))
        .map_err(|e| format!("image config is not JSON: {e}"))?;
    if let Some(os) = cfg.get("os").and_then(Json::str) {
        if os != "linux" {
            return Err(format!("image is for {os}, not linux"));
        }
    }
    if let Some(a) = cfg.get("architecture").and_then(Json::str) {
        if a != "amd64" {
            return Err(format!(
                "image is for architecture {a}; the nodes run amd64 (x86_64)"
            ));
        }
    }
    let layers: Vec<(String, String)> = j
        .get("layers")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|l| {
            Some((
                l.get("digest")?.str()?.to_string(),
                l.get("mediaType")
                    .and_then(Json::str)
                    .unwrap_or("")
                    .to_string(),
            ))
        })
        .collect();
    // 叠好的根文件系统按“这些层”记一次：同样的层不用再解压
    let chain = sha256_hex(
        layers
            .iter()
            .map(|(d, _)| d.as_str())
            .collect::<Vec<_>>()
            .join(",")
            .as_bytes(),
    );
    let chain_path = cache_dir().join("chains").join(&chain);
    let cfg_get = |k: &str| cfg.get("config").and_then(|c| c.get(k));
    let list = |k: &str| -> Vec<String> {
        cfg_get(k)
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|x| x.str().map(String::from))
            .collect()
    };
    let user_s = cfg_get("User")
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    let (rootfs, size, user) = match std::fs::read_to_string(&chain_path)
        .ok()
        .and_then(|s| {
            let mut it = s.lines();
            let d = it.next()?.to_string();
            let size = it.next()?.parse::<u64>().ok()?;
            let user = it.next().map(String::from).unwrap_or_default();
            Some((d, size, user))
        })
        .filter(|(d, _, _)| blob_path(d).is_ok_and(|p| p.exists()))
    {
        Some((d, size, u)) => {
            let user = match u.split_once(':') {
                Some((a, b)) => a.parse().ok().zip(b.parse().ok()),
                None => None,
            };
            (d, size, user)
        }
        None => {
            let mut fs = layer::Rootfs::new();
            for (d, mtype) in &layers {
                let data = blob(&mut c, d, "layer")?;
                let tar = if mtype.contains("zstd") {
                    return Err(format!(
                        "layer {d}: zstd-compressed layers are not supported"
                    ));
                } else if mtype.ends_with("gzip") || data.starts_with(&[0x1f, 0x8b]) {
                    layer::gunzip(&data).map_err(|e| format!("layer {d}: {e}"))?
                } else {
                    data
                };
                let entries = layer::untar(&tar).map_err(|e| format!("layer {d}: {e}"))?;
                fs.apply(&entries).map_err(|e| format!("layer {d}: {e}"))?;
            }
            let user = resolve_user(&user_s, &fs)?;
            let ar = fs.archive();
            let d = format!("sha256:{}", sha256_hex(&ar));
            store(&blob_path(&d)?, &ar)?;
            let u = user.map(|(a, b)| format!("{a}:{b}")).unwrap_or_default();
            store(&chain_path, format!("{d}\n{}\n{u}\n", ar.len()).as_bytes())?;
            (d, ar.len() as u64, user)
        }
    };
    let env = list("Env")
        .into_iter()
        .filter_map(|e| {
            e.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    Ok(Pulled {
        reference: r.reference(),
        name: r.name(),
        manifest_digest: digest,
        config_digest: config,
        rootfs,
        size,
        entrypoint: list("Entrypoint"),
        cmd: list("Cmd"),
        env,
        workdir: cfg_get("WorkingDir")
            .and_then(Json::str)
            .filter(|w| w.starts_with('/'))
            .unwrap_or("/")
            .to_string(),
        user,
        layers: layers.len(),
        secs: t0.elapsed().as_secs_f64(),
    })
}

// ------------------------------------------------------------------ 拉取状态（调度器用）

#[derive(Debug, Clone)]
enum PullState {
    Pulling {
        last_err: Option<String>,
    },
    Ready(Arc<Pulled>),
    Failed {
        err: String,
        at: Instant,
        attempts: u32,
    },
}

static PULLS: Mutex<BTreeMap<String, PullState>> = Mutex::new(BTreeMap::new());
/// 正在跑的镜像 Pod：任务号 → (镜像名, imageID, 归档摘要)
static RUNNING: Mutex<BTreeMap<u64, (String, String, String)>> = Mutex::new(BTreeMap::new());
/// 每个任务已经报过的拉取事件（避免每轮调度都记一条）：任务号 → (状态, 第几次)
static REPORTED: Mutex<BTreeMap<(u64, u32), (u8, u32)>> = Mutex::new(BTreeMap::new());

const BACKOFF_START: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(120);

fn backoff(attempts: u32) -> Duration {
    let d = BACKOFF_START.saturating_mul(1 << attempts.saturating_sub(1).min(10));
    d.min(BACKOFF_MAX)
}

/// `.dockerconfigjson` 里这个仓库的用户名和密码
pub fn creds_from_dockerconfig(text: &str, registry: &str) -> Option<Creds> {
    let j = Json::parse(text).ok()?;
    let auths = j.get("auths").unwrap_or(&j);
    let Json::Obj(m) = auths else { return None };
    let host = |k: &str| -> String {
        let k = k
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        let k = k.split('/').next().unwrap_or("");
        match k {
            "index.docker.io" | "registry-1.docker.io" => "docker.io".into(),
            k => k.to_string(),
        }
    };
    let (_, v) = m.iter().find(|(k, _)| host(k) == registry)?;
    if let (Some(u), Some(p)) = (
        v.get("username").and_then(Json::str),
        v.get("password").and_then(Json::str),
    ) {
        return Some(Creds {
            user: u.into(),
            pass: p.into(),
        });
    }
    let raw = json::b64_decode(v.get("auth")?.str()?)?;
    let s = String::from_utf8(raw).ok()?;
    let (u, p) = s.split_once(':')?;
    Some(Creds {
        user: u.into(),
        pass: p.into(),
    })
}

fn creds_for(s: &State, ns: &str, secrets: &[String], registry: &str) -> Option<Creds> {
    for name in secrets {
        let Some(sec) = s.secrets.get(&(ns.to_string(), name.clone())) else {
            continue;
        };
        for (k, v) in &sec.data {
            if k == ".dockerconfigjson" || k == ".dockercfg" {
                if let Some(c) = creds_from_dockerconfig(v, registry) {
                    return Some(c);
                }
            }
        }
    }
    None
}

fn start_pull(
    key: String,
    r: ImageRef,
    creds: Option<Creds>,
    last_err: Option<String>,
    attempts: u32,
) {
    PULLS
        .lock()
        .unwrap()
        .insert(key.clone(), PullState::Pulling { last_err });
    std::thread::spawn(move || {
        let res = pull(&r, creds);
        let st = match res {
            Ok(p) => {
                eprintln!(
                    "[akd] pulled image {} ({}, {} layer(s), root filesystem {} KiB) in {:.2}s",
                    p.name,
                    p.manifest_digest,
                    p.layers,
                    p.size >> 10,
                    p.secs
                );
                PullState::Ready(Arc::new(p))
            }
            Err(e) => {
                eprintln!("[akd] failed to pull image {}: {e}", r.name());
                PullState::Failed {
                    err: e,
                    at: Instant::now(),
                    attempts: attempts + 1,
                }
            }
        };
        PULLS.lock().unwrap().insert(key, st);
    });
}

/// 绑定前要的镜像参数
#[derive(Debug, Clone)]
pub struct RunImage {
    /// argv（argv[0] 是命令）
    pub argv: Vec<String>,
    /// 镜像配置里的环境变量（Pod 的 env 盖过它们）
    pub env: Vec<(String, String)>,
    /// RUN 的 `img=`
    pub wire: String,
    pub image_id: String,
    pub run_as: Option<(u32, u32)>,
    /// 多容器 Pod：RUN 的 `ctrs=`（其余容器，一行一个）
    pub ctrs: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn report(s: &mut State, id: u64, ctr: u32, state: u8, attempt: u32, point: &str, msg: &str) {
    {
        let mut r = REPORTED.lock().unwrap();
        if r.get(&(id, ctr)) == Some(&(state, attempt)) {
            return;
        }
        r.insert((id, ctr), (state, attempt));
    }
    let obj = s.tasks.get(&id).map(crate::state::ObjRef::pod);
    s.event_for(obj, "control-plane", "kubelet", point, msg);
}

/// 一个镜像拉好了没有（拉取的状态机）：拉好了 Ok，还没好时 Err(Pod 的等待原因)。
/// `ctr` 是容器的序号（0 是 `containers[0]`，事件按它去重）
#[allow(clippy::too_many_arguments)]
fn pulled(
    s: &mut State,
    id: u64,
    ctr: u32,
    attempt: u32,
    ns: &str,
    image: &str,
    policy: &str,
    secrets: &[String],
) -> Result<Arc<Pulled>, String> {
    let r = ImageRef::parse(image).map_err(|e| format!("InvalidImageName: {e}"))?;
    let creds = creds_for(s, ns, secrets, &r.registry);
    let who = creds
        .as_ref()
        .map(|c| sha256_hex(format!("{}:{}", c.user, c.pass).as_bytes())[..12].to_string())
        .unwrap_or_else(|| "anonymous".into());
    let base = format!("{}@{}|{who}", r.name(), r.reference());
    let key = if policy == "Always" {
        // 每次启动都重新解析清单
        format!("{base}|{id}.{attempt}")
    } else {
        base.clone()
    };
    let state = {
        let g = PULLS.lock().unwrap();
        if policy == "Never" {
            let hit = g
                .iter()
                .find(|(k, v)| {
                    k.starts_with(&format!("{}@{}|", r.name(), r.reference()))
                        && matches!(v, PullState::Ready(_))
                })
                .map(|(_, v)| v.clone());
            match hit {
                Some(h) => Some(h),
                None => {
                    drop(g);
                    let msg = format!(
                        "Container image \"{image}\" is not present with pull policy of Never"
                    );
                    report(s, id, ctr, 9, attempt, "image.failed", &msg);
                    return Err(format!("ErrImageNeverPull: {msg}"));
                }
            }
        } else {
            g.get(&key).cloned()
        }
    };
    match state {
        None => {
            report(
                s,
                id,
                ctr,
                1,
                attempt,
                "Pulling",
                &format!("Pulling image \"{image}\""),
            );
            start_pull(key, r, creds, None, 0);
            Err(format!("ContainerCreating: pulling image \"{image}\""))
        }
        Some(PullState::Pulling { last_err: None }) => {
            Err(format!("ContainerCreating: pulling image \"{image}\""))
        }
        Some(PullState::Pulling { last_err: Some(e) }) => Err(format!(
            "ImagePullBackOff: Back-off pulling image \"{image}\": {e}"
        )),
        Some(PullState::Failed { err, at, attempts }) => {
            report(
                s,
                id,
                ctr,
                2,
                attempts,
                "image.failed",
                &format!("Failed to pull image \"{image}\": {err}"),
            );
            if at.elapsed() >= backoff(attempts) {
                report(
                    s,
                    id,
                    ctr,
                    1,
                    attempts + 1000,
                    "Pulling",
                    &format!("Pulling image \"{image}\""),
                );
                start_pull(key, r, creds, Some(err.clone()), attempts);
                return Err(format!(
                    "ImagePullBackOff: Back-off pulling image \"{image}\": {err}"
                ));
            }
            if at.elapsed() < Duration::from_secs(3) {
                Err(format!("ErrImagePull: {err}"))
            } else {
                report(
                    s,
                    id,
                    ctr,
                    3,
                    attempts,
                    "image.backoff",
                    &format!("Back-off pulling image \"{image}\""),
                );
                Err(format!(
                    "ImagePullBackOff: Back-off pulling image \"{image}\": {err}"
                ))
            }
        }
        Some(PullState::Ready(p)) => {
            report(
                s,
                id,
                ctr,
                4,
                attempt,
                "Pulled",
                &format!(
                    "Successfully pulled image \"{image}\" ({}) in {:.2}s, root filesystem {} KiB",
                    p.image_id(),
                    p.secs,
                    p.size >> 10
                ),
            );
            Ok(p)
        }
    }
}

/// Kubernetes 的规则：写了 command 时只用 Pod 的 command + args；只写 args 时用镜像的 Entrypoint + args；
/// 都没写时 Entrypoint + Cmd
fn argv_of(command: &Option<Vec<String>>, args: &Option<Vec<String>>, p: &Pulled) -> Vec<String> {
    match (command, args) {
        (Some(c), a) => c.iter().chain(a.iter().flatten()).cloned().collect(),
        (None, Some(a)) => p.entrypoint.iter().chain(a.iter()).cloned().collect(),
        (None, None) => p.entrypoint.iter().chain(p.cmd.iter()).cloned().collect(),
    }
}

/// RUN 的 `img=`（或者 `ctrs=` 里一个容器的 `img=`）：归档、工作目录、控制面的卷的挂载点、resolv.conf、hostAliases
fn image_wire(
    s: &State,
    t: &crate::state::Task,
    pi: &PodImage,
    p: &Pulled,
    cwd: &str,
    mounts: &[crate::storage::Mount],
) -> String {
    let local: Vec<String> = crate::storage::local_mounts_for(s, t, mounts)
        .into_iter()
        .filter_map(|l| l.split('\t').next().map(String::from))
        .collect();
    let mut wire = format!(
        "rootfs {}\nsize {}\nimage {}\ncwd {cwd}\n",
        p.rootfs,
        p.size,
        p.image_id()
    );
    for m in mounts {
        if local.contains(&m.path) {
            continue;
        }
        let ro = m.read_only
            || t.spec.volumes.iter().any(|v| {
                v.name == m.volume
                    && matches!(
                        v.source,
                        crate::storage::VolSource::ConfigMap { .. }
                            | crate::storage::VolSource::Secret { .. }
                    )
            });
        wire.push_str(&format!(
            "remote {} {}\n",
            m.path,
            if ro { "ro" } else { "rw" }
        ));
    }
    if !mounts.iter().any(|m| m.path == crate::storage::SA_DIR) {
        // 自动挂载的 ServiceAccount 令牌（控制面按 Pod 的设置决定有没有）
        wire.push_str(&format!("remote {} ro\n", crate::storage::SA_DIR));
    }
    // /etc/resolv.conf 和 hostAliases（节点的运行时写进容器的 /etc，和 kubelet 一样）
    for l in resolv_conf(pi, &t.meta.namespace).lines() {
        wire.push_str(&format!("resolv {l}\n"));
    }
    for (ip, names) in &pi.host_aliases {
        if !names.is_empty() {
            wire.push_str(&format!("hosts {ip} {}\n", names.join(" ")));
        }
    }
    wire
}

/// 调度器在选好节点、绑定之前调：不是镜像 Pod 时 Ok(None)；镜像拉好了 Ok(Some(..))；
/// 还没好时 Err(Pod 的等待原因，`原因: 说明` 的写法，比如 `ErrImagePull: …`)。
/// 多容器的 Pod 每个容器的镜像都要拉好。
pub fn prepare(s: &mut State, id: u64) -> Result<Option<RunImage>, String> {
    let Some(t) = s.tasks.get(&id) else {
        return Ok(None);
    };
    let Some(pi) = t.spec.image.clone() else {
        return Ok(None);
    };
    if let Some(left) = restart_wait(id) {
        return Err(format!(
            "CrashLoopBackOff: back-off {}s restarting failed container={} pod={}",
            left.as_secs().max(1),
            pi.name,
            t.meta.name
        ));
    }
    let attempt = t.attempts;
    let ns = t.meta.namespace.clone();
    let p = pulled(
        s,
        id,
        0,
        attempt,
        &ns,
        &pi.image,
        &pi.pull_policy,
        &pi.pull_secrets,
    )?;
    let mut more_p = Vec::new();
    for (k, c) in pi.more.iter().enumerate() {
        more_p.push(pulled(
            s,
            id,
            k as u32 + 1,
            attempt,
            &ns,
            &c.image,
            &c.pull_policy,
            &pi.pull_secrets,
        )?);
    }
    let t = &s.tasks[&id];
    let argv = argv_of(&pi.command, &pi.args, &p);
    if argv.is_empty() {
        return Err(format!(
            "CreateContainerError: no command specified (image \"{}\" has no Entrypoint or Cmd)",
            pi.image
        ));
    }
    let cwd = pi.working_dir.clone().unwrap_or_else(|| p.workdir.clone());
    let mut wire = image_wire(s, t, &pi, &p, &cwd, &t.spec.mounts);
    let mut ctrs = None;
    if !pi.more.is_empty() {
        // 多容器：容器名、Pod 的 restartPolicy 和宽限期（节点按它们重启、停 sidecar）
        wire.push_str(&format!(
            "name {}\nrestart {}\ngrace {}\n",
            pi.name,
            pi.restart_policy,
            pi.grace()
        ));
        let mut lines = String::new();
        let mut states = Vec::new();
        let mut digests = vec![p.rootfs.clone()];
        for (c, cp) in pi.more.iter().zip(&more_p) {
            let argv = argv_of(&c.command, &c.args, cp);
            if argv.is_empty() {
                return Err(format!(
                    "CreateContainerError: container {}: no command specified (image \"{}\" has no Entrypoint or Cmd)",
                    c.name, c.image
                ));
            }
            let cwd = c.working_dir.clone().unwrap_or_else(|| cp.workdir.clone());
            let mut w = image_wire(s, t, &pi, cp, &cwd, &c.mounts);
            w.push_str(&format!("name {}\n", c.name));
            let mut env = crate::k8s::resolve_env(s, &ns, &c.env)
                .map_err(|e| format!("CreateContainerConfigError: container {}: {e}", c.name))?;
            for (k, v) in [
                ("POD_NAMESPACE", &t.meta.namespace),
                ("POD_NAME", &t.meta.name),
            ] {
                if !env.iter().any(|(x, _)| x == k) {
                    env.insert(0, (k.to_string(), v.clone()));
                }
            }
            let mut pre: Vec<(String, String)> = Vec::new();
            for (k, v) in cp.env.iter().chain(std::iter::once(&(
                "HOSTNAME".to_string(),
                t.meta.name.clone(),
            ))) {
                if !env.iter().any(|(x, _)| x == k) && !pre.iter().any(|(x, _)| x == k) {
                    pre.push((k.clone(), v.clone()));
                }
            }
            pre.append(&mut env);
            let local = crate::storage::local_mounts_for(s, t, &c.mounts);
            lines.push_str(&multi::wire_line(
                c,
                &argv,
                &pre,
                &local,
                c.run_as.or(cp.user),
                &w,
            ));
            digests.push(cp.rootfs.clone());
        }
        // 状态表：init 容器（含 sidecar）、第一个容器、其余的主容器
        let st = |kind: &str, name: &str, image: &str, q: &Pulled| multi::CState {
            kind: kind.into(),
            name: name.into(),
            image: image.into(),
            image_id: q.image_id(),
            state: "waiting".into(),
            ..multi::CState::default()
        };
        for (c, cp) in pi.more.iter().zip(&more_p) {
            if c.kind != "main" {
                states.push(st(&c.kind, &c.name, &c.image, cp));
            }
        }
        states.push(st("main", &pi.name, &pi.image, &p));
        for (c, cp) in pi.more.iter().zip(&more_p) {
            if c.kind == "main" {
                states.push(st(&c.kind, &c.name, &c.image, cp));
            }
        }
        multi::begin(id, attempt + 1, states, digests);
        ctrs = Some(lines);
    }
    RUNNING
        .lock()
        .unwrap()
        .insert(id, (pi.image.clone(), p.image_id(), p.rootfs.clone()));
    Ok(Some(RunImage {
        argv,
        env: p.env.clone(),
        wire,
        image_id: p.image_id(),
        run_as: p.user,
        ctrs,
    }))
}

/// 容器状态里的 (image, imageID)：镜像 Pod 绑定以后才有 imageID
pub fn status_of(id: u64) -> Option<(String, String)> {
    RUNNING
        .lock()
        .unwrap()
        .get(&id)
        .map(|(i, d, _)| (i.clone(), d.clone()))
}

/// Pod 删掉以后忘掉它（调度器每轮调一次）
pub fn forget_gone(s: &State) {
    RUNNING
        .lock()
        .unwrap()
        .retain(|id, _| s.tasks.contains_key(id));
    REPORTED
        .lock()
        .unwrap()
        .retain(|(id, _), _| s.tasks.contains_key(id));
    PREVIOUS
        .lock()
        .unwrap()
        .retain(|id, _| s.tasks.contains_key(id));
    multi::forget_gone(s);
    RESTARTS
        .lock()
        .unwrap()
        .retain(|id, _| s.tasks.contains_key(id));
    // Always 的拉取状态每个 Pod 一条：Pod 没了就不要了
    PULLS.lock().unwrap().retain(|k, _| {
        let parts: Vec<&str> = k.split('|').collect();
        match parts
            .get(2)
            .and_then(|x| x.split('.').next())
            .and_then(|x| x.parse::<u64>().ok())
        {
            Some(id) => s.tasks.contains_key(&id),
            None => true,
        }
    });
}

/// 节点要归档的一块（`IMAGE task= digest= off=`）：只给这个节点上正在跑、用这个归档的任务。
/// 回答 `总长\nbase64`
pub fn chunk(s: &State, node: &str, id: u64, digest: &str, off: u64) -> Result<String, String> {
    let ok = s.tasks.get(&id).is_some_and(|t| {
        t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running
    });
    if !ok {
        return Err("task is not running on this node".into());
    }
    let mine = RUNNING
        .lock()
        .unwrap()
        .get(&id)
        .is_some_and(|(_, _, d)| d == digest)
        || multi::uses_digest(id, digest);
    if !mine {
        return Err("this task does not use that image".into());
    }
    use std::io::{Read, Seek, SeekFrom};
    let path = blob_path(digest)?;
    let mut f = std::fs::File::open(&path).map_err(|e| format!("image cache: {e}"))?;
    let total = f.metadata().map_err(|e| e.to_string())?.len();
    f.seek(SeekFrom::Start(off.min(total)))
        .map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; CHUNK.min((total - off.min(total)) as usize)];
    f.read_exact(&mut buf).map_err(|e| e.to_string())?;
    Ok(format!("{total}\n{}", json::b64_encode(&buf)))
}

// ------------------------------------------------------------------ 重启（restartPolicy）

/// 容器重启的记录：任务号 → (重启了几次, 什么时候之前不重启, 上一次的退出：退出码、原因、开始、结束)
struct Restart {
    count: u32,
    until: Instant,
    last: (i32, String, Option<u64>, Option<u64>),
}

static RESTARTS: Mutex<BTreeMap<u64, Restart>> = Mutex::new(BTreeMap::new());
/// 重启前那一次运行的输出（`kubectl logs --previous`）
static PREVIOUS: Mutex<BTreeMap<u64, String>> = Mutex::new(BTreeMap::new());

/// `kubectl logs --previous`：上一次运行（重启以前）的输出
pub fn previous_log(id: u64) -> Option<String> {
    PREVIOUS.lock().unwrap().get(&id).cloned()
}

/// CrashLoopBackOff 的等待：10 秒起、翻倍、最多 5 分钟（和 kubelet 一样）；跑满 10 分钟才退出的从头算
const RESTART_START: Duration = Duration::from_secs(10);
const RESTART_MAX: Duration = Duration::from_secs(300);

fn restart_wait(id: u64) -> Option<Duration> {
    let g = RESTARTS.lock().unwrap();
    let r = g.get(&id)?;
    let now = Instant::now();
    (r.until > now).then(|| r.until - now)
}

/// 容器重启了几次（`restartCount`；节点掉线的重排不算）
pub fn restarts(id: u64) -> u32 {
    RESTARTS.lock().unwrap().get(&id).map_or(0, |r| r.count)
}

/// 上一次运行的退出（`containerStatuses[].lastState.terminated`）
pub fn last_state(id: u64) -> Option<(i32, String, Option<u64>, Option<u64>)> {
    RESTARTS.lock().unwrap().get(&id).map(|r| r.last.clone())
}

/// 节点报了结果（RESULT）以后调：镜像容器按 restartPolicy 要重启时，Pod 回到 Pending
/// （容器状态 `waiting: CrashLoopBackOff`），等退避时间过了调度器再发 RUN；返回是否重启。
pub fn after_exit(s: &mut State, id: u64) -> bool {
    use crate::state::Phase;
    let Some(t) = s.tasks.get_mut(&id) else {
        return false;
    };
    let Some(pi) = &t.spec.image else {
        return false;
    };
    // 正在优雅终止的 Pod 退出了就是结束了，不重启（见 lifecycle.rs）；
    // 多容器的 Pod 由节点按容器重启（linuxpod.rs），到这里时已经不再重启了
    if t.life.deleting.is_some() || !pi.more.is_empty() {
        return false;
    }
    let restart = match pi.restart_policy.as_str() {
        "Always" => t.phase.finished(),
        "OnFailure" => t.phase == Phase::Failed,
        _ => false,
    };
    if !restart {
        return false;
    }
    let name = pi.name.clone();
    let code = t
        .exit_code
        .unwrap_or(if t.phase == Phase::Succeeded { 0 } else { 1 });
    let reason = if t.phase == Phase::Succeeded {
        "Completed"
    } else if t.reason == "OOMKilled" {
        "OOMKilled"
    } else {
        "Error"
    };
    let ran = match (t.started, t.finished) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => 0,
    };
    let (count, wait) = {
        let mut g = RESTARTS.lock().unwrap();
        let r = g.entry(id).or_insert(Restart {
            count: 0,
            until: Instant::now(),
            last: (0, String::new(), None, None),
        });
        // 跑了 10 分钟以上才退出的：退避从头算
        let streak = if ran >= 600 { 0 } else { r.count };
        let wait = RESTART_START
            .saturating_mul(1 << streak.min(10))
            .min(RESTART_MAX);
        r.count += 1;
        r.until = Instant::now() + wait;
        r.last = (code, reason.to_string(), t.started, t.finished);
        (r.count, wait)
    };
    // 这一次的输出留给 `kubectl logs --previous`
    PREVIOUS.lock().unwrap().insert(id, (*t.output).clone());
    t.phase = Phase::Pending;
    t.node = None;
    t.finished = None;
    t.exit_code = None;
    t.reason = format!(
        "CrashLoopBackOff: back-off {}s restarting failed container={name} pod={}",
        wait.as_secs(),
        t.meta.name
    );
    let msg = format!(
        "Back-off restarting failed container {name} (exit code {code}, restart {count}, next in {}s)",
        wait.as_secs()
    );
    let obj = Some(crate::state::ObjRef::pod(t));
    s.event_for(obj, "control-plane", "kubelet", "image.backoff", &msg);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references() {
        let r = ImageRef::parse("busybox").unwrap();
        assert_eq!(
            (
                r.registry.as_str(),
                r.repo.as_str(),
                r.reference(),
                r.host()
            ),
            (
                "docker.io",
                "library/busybox",
                "latest".to_string(),
                "registry-1.docker.io".to_string()
            )
        );
        assert_eq!(r.default_policy(), "Always");
        let r = ImageRef::parse("127.0.0.1:13050/tools/hello:v1").unwrap();
        assert_eq!(
            (r.registry.as_str(), r.repo.as_str()),
            ("127.0.0.1:13050", "tools/hello")
        );
        assert_eq!(r.tag.as_deref(), Some("v1"));
        assert_eq!(r.default_policy(), "IfNotPresent");
        assert!(insecure(&r.registry));
        assert!(!insecure("ghcr.io"));
        let d = format!("sha256:{}", "a".repeat(64));
        let r = ImageRef::parse(&format!("ghcr.io/x/y@{d}")).unwrap();
        assert_eq!(r.reference(), d);
        assert_eq!(r.name(), "ghcr.io/x/y");
        let r = ImageRef::parse("localhost/a:1").unwrap();
        assert_eq!(r.registry, "localhost");
        assert_eq!(ImageRef::parse("user/app:2").unwrap().repo, "user/app");
        assert!(ImageRef::parse("Upper/Case").is_err());
        assert!(ImageRef::parse("a@sha256:12").is_err());
        assert!(ImageRef::parse("").is_err());
    }

    #[test]
    fn pod_fields() {
        let j = Json::parse(r#"{"containers":[{"name":"c","image":"127.0.0.1:5000/a:1","command":["/bin/sh","-c"],"args":["echo hi"],"workingDir":"/w"}],"imagePullSecrets":[{"name":"reg"}]}"#).unwrap();
        let p = parse_pod(&j).unwrap().unwrap();
        assert_eq!(
            p.command.as_deref(),
            Some(&["/bin/sh".to_string(), "-c".into()][..])
        );
        assert_eq!(p.pull_policy, "IfNotPresent");
        assert_eq!(p.pull_secrets, vec!["reg".to_string()]);
        // 往返：spec_json 的写法再读回来一样
        let back = format!(
            r#"{{"program":"","imagePullSecrets":{},"containers":[{{{}}}]}}"#,
            pull_secrets_json(&p),
            container_fields(&p)
        );
        assert_eq!(parse_pod(&Json::parse(&back).unwrap()).unwrap(), Some(p));
        // 有 program 的照旧是 AgentScript；akd 自己写的 agentscript 不算镜像
        let j = Json::parse(r#"{"program":"1","containers":[{"image":"busybox"}]}"#).unwrap();
        assert_eq!(parse_pod(&j).unwrap(), None);
        let j = Json::parse(r#"{"containers":[{"image":"agentscript"}]}"#).unwrap();
        assert_eq!(parse_pod(&j).unwrap(), None);
        let j =
            Json::parse(r#"{"containers":[{"image":"x","imagePullPolicy":"Sometimes"}]}"#).unwrap();
        assert!(parse_pod(&j).is_err());
    }

    #[test]
    fn dns_policy_and_resolv_conf() {
        let pod = |extra: &str| {
            Json::parse(&format!(
                r#"{{"containers":[{{"image":"127.0.0.1:5000/a:1"}}]{extra}}}"#
            ))
            .unwrap()
        };
        // 默认 ClusterFirst：节点本地的名字服务器、命名空间的 search、ndots:5（和 kubelet 一样）
        let p = parse_pod(&pod("")).unwrap().unwrap();
        assert_eq!(p.dns_policy, "ClusterFirst");
        assert_eq!(
            resolv_conf(&p, "team"),
            "nameserver 169.254.20.10\nsearch team.svc.cluster.local svc.cluster.local cluster.local\noptions ndots:5\n"
        );
        // dnsConfig 接在后面，options 按名字盖过去
        let p = parse_pod(&pod(
            r#","dnsConfig":{"nameservers":["10.96.0.53"],"searches":["corp.example","svc.cluster.local"],"options":[{"name":"ndots","value":"2"},{"name":"edns0"}]}"#,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            resolv_conf(&p, "default"),
            "nameserver 169.254.20.10\nnameserver 10.96.0.53\nsearch default.svc.cluster.local svc.cluster.local cluster.local corp.example\noptions ndots:2 edns0\n"
        );
        // Default：节点的解析器，没有集群的 search
        let p = parse_pod(&pod(r#","dnsPolicy":"Default""#))
            .unwrap()
            .unwrap();
        assert_eq!(resolv_conf(&p, "default"), "nameserver 169.254.20.11\n");
        // None：只有 dnsConfig；没有名字服务器是错
        let p = parse_pod(&pod(
            r#","dnsPolicy":"None","dnsConfig":{"nameservers":["10.244.1.9"],"searches":["x.example"]}"#,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            resolv_conf(&p, "default"),
            "nameserver 10.244.1.9\nsearch x.example\n"
        );
        assert!(parse_pod(&pod(r#","dnsPolicy":"None""#))
            .unwrap_err()
            .contains("at least one DNS nameserver"));
        assert!(parse_pod(&pod(r#","dnsPolicy":"Sometimes""#)).is_err());
        assert!(parse_pod(&pod(r#","dnsConfig":{"nameservers":["not-an-ip"]}"#)).is_err());
        assert!(parse_pod(&pod(
            r#","dnsConfig":{"nameservers":["1.1.1.1","1.0.0.1","8.8.8.8","8.8.4.4"]}"#
        ))
        .is_err());
        // hostAliases
        let p = parse_pod(&pod(
            r#","hostAliases":[{"ip":"10.1.2.3","hostnames":["foo.local","bar"]},{"ip":"fd00::1","hostnames":["six"]}]"#,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            p.host_aliases,
            vec![
                (
                    "10.1.2.3".to_string(),
                    vec!["foo.local".to_string(), "bar".into()]
                ),
                ("fd00::1".to_string(), vec!["six".to_string()])
            ]
        );
        assert!(parse_pod(&pod(r#","hostAliases":[{"ip":"x","hostnames":["a"]}]"#)).is_err());
        // 往返：spec_json 写出来的再读回来一样
        let p = parse_pod(&pod(
            r#","dnsPolicy":"None","dnsConfig":{"nameservers":["10.244.1.9"],"options":[{"name":"edns0"},{"name":"ndots","value":"1"}]},"hostAliases":[{"ip":"10.1.2.3","hostnames":["foo"]}]"#,
        ))
        .unwrap()
        .unwrap();
        let mut o = Obj::new();
        for (k, v) in dns_items(&p) {
            o = o.raw(&k, &v);
        }
        let mut back = Json::parse(&o.finish()).unwrap();
        back.set(
            "containers",
            Json::parse(&format!("[{{{}}}]", container_fields(&p))).unwrap(),
        );
        assert_eq!(parse_pod(&back).unwrap(), Some(p));
    }

    #[test]
    fn docker_config() {
        let auth = json::b64_encode(b"alice:s3cret");
        let cfg = format!(
            r#"{{"auths":{{"127.0.0.1:13051":{{"auth":"{auth}"}},"https://index.docker.io/v1/":{{"username":"u","password":"p"}}}}}}"#
        );
        assert_eq!(
            creds_from_dockerconfig(&cfg, "127.0.0.1:13051"),
            Some(Creds {
                user: "alice".into(),
                pass: "s3cret".into()
            })
        );
        assert_eq!(
            creds_from_dockerconfig(&cfg, "docker.io").unwrap().user,
            "u"
        );
        assert_eq!(creds_from_dockerconfig(&cfg, "ghcr.io"), None);
    }

    /// 进程内的小仓库：Bearer 令牌（/token 要 Basic alice:pw）、清单按 tag 和摘要、blob 按摘要；
    /// `bad` 里的摘要给出改坏了的内容
    fn registry(
        blobs: Vec<(String, Vec<u8>)>,
        manifests: Vec<(String, String, Vec<u8>)>,
        bad: Vec<String>,
    ) -> String {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let a2 = addr.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut req = Vec::new();
                let mut b = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&b[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&req).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let auth = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Authorization: "))
                    .unwrap_or("")
                    .to_string();
                let (code, ctype, body, extra): (u16, String, Vec<u8>, String) = if path
                    .starts_with("/token")
                {
                    if auth == format!("Basic {}", json::b64_encode(b"alice:pw")) {
                        (
                            200,
                            "application/json".into(),
                            br#"{"token":"t0k"}"#.to_vec(),
                            String::new(),
                        )
                    } else {
                        (
                            401,
                            "application/json".into(),
                            b"{}".to_vec(),
                            String::new(),
                        )
                    }
                } else if auth != "Bearer t0k" {
                    (
                        401,
                        "application/json".into(),
                        br#"{"errors":[{"code":"UNAUTHORIZED","message":"authentication required"}]}"#.to_vec(),
                        format!("WWW-Authenticate: Bearer realm=\"http://{a2}/token\",service=\"t\"\r\n"),
                    )
                } else if let Some(r) = path.strip_prefix("/v2/app/manifests/") {
                    match manifests.iter().find(|(k, _, _)| k == r) {
                        Some((_, mt, b)) => (200, mt.clone(), b.clone(), String::new()),
                        None => (
                            404,
                            "application/json".into(),
                            br#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"no"}]}"#.to_vec(),
                            String::new(),
                        ),
                    }
                } else if let Some(d) = path.strip_prefix("/v2/app/blobs/") {
                    match blobs.iter().find(|(k, _)| k == d) {
                        Some((_, b)) if bad.iter().any(|x| x == d) => {
                            let mut b = b.clone();
                            b.push(0);
                            (200, "application/octet-stream".into(), b, String::new())
                        }
                        Some((_, b)) => (
                            200,
                            "application/octet-stream".into(),
                            b.clone(),
                            String::new(),
                        ),
                        None => (
                            404,
                            "application/json".into(),
                            b"{}".to_vec(),
                            String::new(),
                        ),
                    }
                } else {
                    (404, "text/plain".into(), Vec::new(), String::new())
                };
                let _ = write!(
                    c,
                    "HTTP/1.1 {code} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = c.write_all(&body);
            }
        });
        addr
    }

    fn dg(b: &[u8]) -> String {
        format!("sha256:{}", sha256_hex(b))
    }

    #[test]
    fn pull_index_layers_auth_and_integrity() {
        use layer::tests::{gzip_stored, tar};
        configure(
            Some(std::env::temp_dir().join(format!("akd-oci-unit-{}", std::process::id()))),
            Vec::new(),
        );
        // 两层：gzip 的 tar（bin/app、etc/old、var/x/a），不压缩的 tar（删 etc/old、var/x 不透明、新 var/x/b）
        let l1 = gzip_stored(&tar(&[
            ("bin/app", b'0', "", b"\x7fELF..."),
            ("etc/old", b'0', "", b"old"),
            ("var/x/a", b'0', "", b"a"),
        ]));
        let l2 = tar(&[
            ("etc/.wh.old", b'0', "", b""),
            ("var/x/.wh..wh..opq", b'0', "", b""),
            ("var/x/b", b'0', "", b"b"),
        ]);
        let cfg = br#"{"architecture":"amd64","os":"linux","config":{"Entrypoint":["/bin/app"],"Cmd":["x"],"Env":["A=1"],"WorkingDir":"/w","User":"7:8"}}"#.to_vec();
        let man = format!(
            r#"{{"schemaVersion":2,"mediaType":"{OCI_MANIFEST}","config":{{"digest":"{}"}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}"}},{{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"{}"}}]}}"#,
            dg(&cfg),
            dg(&l1),
            dg(&l2)
        )
        .into_bytes();
        let arm = br#"{"schemaVersion":2,"config":{"digest":"sha256:0000000000000000000000000000000000000000000000000000000000000000"},"layers":[]}"#.to_vec();
        let idx = format!(
            r#"{{"schemaVersion":2,"mediaType":"{OCI_INDEX}","manifests":[{{"digest":"{}","platform":{{"os":"linux","architecture":"arm64"}}}},{{"digest":"{}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#,
            dg(&arm),
            dg(&man)
        )
        .into_bytes();
        let addr = registry(
            vec![
                (dg(&cfg), cfg.clone()),
                (dg(&l1), l1.clone()),
                (dg(&l2), l2.clone()),
            ],
            vec![
                ("1".into(), OCI_INDEX.into(), idx.clone()),
                (dg(&idx), OCI_INDEX.into(), idx.clone()),
                (dg(&man), OCI_MANIFEST.into(), man.clone()),
                (dg(&arm), OCI_MANIFEST.into(), arm.clone()),
            ],
            Vec::new(),
        );
        let r = ImageRef::parse(&format!("{addr}/app:1")).unwrap();
        let creds = || {
            Some(Creds {
                user: "alice".into(),
                pass: "pw".into(),
            })
        };
        let p = pull(&r, creds()).unwrap();
        assert_eq!(p.manifest_digest, dg(&idx), "imageID is the index digest");
        assert_eq!(p.entrypoint, vec!["/bin/app".to_string()]);
        assert_eq!(p.cmd, vec!["x".to_string()]);
        assert_eq!(p.env, vec![("A".to_string(), "1".to_string())]);
        assert_eq!(
            (p.workdir.as_str(), p.user, p.layers),
            ("/w", Some((7, 8)), 2)
        );
        let ar = std::fs::read(blob_path(&p.rootfs).unwrap()).unwrap();
        assert_eq!(dg(&ar), p.rootfs);
        let paths: Vec<String> = ak_linux::archive::entries(&ar)
            .unwrap()
            .iter()
            .map(|e| e.path.to_string())
            .collect();
        assert!(paths.contains(&"bin/app".to_string()), "{paths:?}");
        assert!(paths.contains(&"var/x/b".to_string()), "{paths:?}");
        assert!(
            !paths.iter().any(|p| p == "etc/old" || p == "var/x/a"),
            "{paths:?}"
        );
        // 没有凭据、密码不对：认证失败
        assert!(pull(&r, None)
            .unwrap_err()
            .contains("refused anonymous access"));
        let e = pull(
            &r,
            Some(Creds {
                user: "alice".into(),
                pass: "no".into(),
            }),
        )
        .unwrap_err();
        assert!(e.contains("refused the credentials"), "{e}");
        // tag 不存在
        let r2 = ImageRef::parse(&format!("{addr}/app:2")).unwrap();
        assert!(pull(&r2, creds()).unwrap_err().contains("not found"));
        // 内容和摘要对不上（另一个仓库、另一份缓存里没有的层）
        let l3 = gzip_stored(&tar(&[("only", b'0', "", b"z")]));
        let man3 = format!(
            r#"{{"schemaVersion":2,"config":{{"digest":"{}"}},"layers":[{{"digest":"{}"}}]}}"#,
            dg(&cfg),
            dg(&l3)
        )
        .into_bytes();
        let addr3 = registry(
            vec![(dg(&cfg), cfg.clone()), (dg(&l3), l3.clone())],
            vec![("1".into(), OCI_MANIFEST.into(), man3)],
            vec![dg(&l3)],
        );
        let r3 = ImageRef::parse(&format!("{addr3}/app:1")).unwrap();
        let e = pull(&r3, creds()).unwrap_err();
        assert!(e.contains("layer digest mismatch"), "{e}");
    }

    #[test]
    fn restart_policy() {
        let j = Json::parse(r#"{"containers":[{"image":"127.0.0.1:5000/a:1"}]}"#).unwrap();
        assert_eq!(parse_pod(&j).unwrap().unwrap().restart_policy, "Always");
        let j =
            Json::parse(r#"{"restartPolicy":"Sometimes","containers":[{"image":"a"}]}"#).unwrap();
        assert!(parse_pod(&j).unwrap_err().contains("restartPolicy"));
        let mut s = State::default();
        // 重启记录是进程里的全局表：用别的测试碰不到的任务号
        s.next_task = 7_000_000;
        let spec = crate::k8s::parse_pod_spec(
            &Json::parse(r#"{"restartPolicy":"OnFailure","containers":[{"name":"c","image":"127.0.0.1:5000/a:1"}]}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(spec.fuel, 10_000_000, "image pods default to the fuel cap");
        let id = s.submit(spec.clone());
        // 成功退出：OnFailure 不重启
        s.tasks.get_mut(&id).unwrap().phase = crate::state::Phase::Succeeded;
        assert!(!after_exit(&mut s, id));
        // 失败：回到 Pending，CrashLoopBackOff，记下上一次的退出码
        let t = s.tasks.get_mut(&id).unwrap();
        t.phase = crate::state::Phase::Failed;
        t.exit_code = Some(3);
        assert!(after_exit(&mut s, id));
        let t = &s.tasks[&id];
        assert_eq!(t.phase, crate::state::Phase::Pending);
        assert!(
            t.reason.starts_with("CrashLoopBackOff: back-off 10s"),
            "{}",
            t.reason
        );
        assert_eq!(restarts(id), 1);
        assert_eq!(
            last_state(id).map(|l| (l.0, l.1)),
            Some((3, "Error".to_string()))
        );
        let e = prepare(&mut s, id).unwrap_err();
        assert!(e.starts_with("CrashLoopBackOff"), "{e}");
        // 第二次：退避翻倍
        s.tasks.get_mut(&id).unwrap().phase = crate::state::Phase::Failed;
        assert!(after_exit(&mut s, id));
        assert!(s.tasks[&id].reason.contains("back-off 20s"));
        // Never：不重启
        let mut never = spec;
        never.image.as_mut().unwrap().restart_policy = "Never".into();
        let id2 = s.submit(never);
        s.tasks.get_mut(&id2).unwrap().phase = crate::state::Phase::Failed;
        assert!(!after_exit(&mut s, id2));
    }

    #[test]
    fn backoff_grows() {
        assert_eq!(backoff(1), Duration::from_secs(5));
        assert_eq!(backoff(2), Duration::from_secs(10));
        assert_eq!(backoff(9), BACKOFF_MAX);
    }
}
