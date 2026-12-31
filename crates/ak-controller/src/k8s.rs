//! Kubernetes 核心子集的 Rust 重写：资源模型、控制器循环、环境变量解析。
//! REST 路由、watch、PATCH 在 [`crate::k8s_api`]。
//!
//! 资源（字段名沿用 k8s，JSON 或 YAML 清单都可以）：
//! - `v1/Node`        —— 来自内核节点注册（只读）
//! - `v1/Pod`         —— 一次 AgentScript 运行；`spec.program` 是程序
//! - `v1/ConfigMap`、`v1/Secret` —— 通过 `env` / `envFrom` 注入 Pod，任务里用 `env@` 读取
//! - `batch/v1/Job`   —— `completions` / `parallelism` / `backoffLimit`
//! - `apps/v1/Deployment` —— 保持 `replicas` 个活跃的 Agent 循环，模板变化时滚动更新
//! - `apps/v1/DaemonSet`、`apps/v1/StatefulSet`、`batch/v1/CronJob` —— 见 [`crate::workloads`]
//! - `v1/Service`     —— 按标签选中 Deployment 作为后端；任务用 `call` 调用，控制面用后端模板起一个
//!   一次性 Pod 处理请求（请求在 `REQUEST` 环境变量里），Pod 的输出就是响应
//!
//! Pod 规格：
//! ```yaml
//! program: |
//!   "GREETING" env@ emit
//! caps: [kv, ask]
//! fuel: 100000
//! nodeName: kernel-1            # 可选
//! nodeSelector: {vmx: "on"}     # 可选
//! env:
//! - {name: GREETING, value: hi}
//! - name: TOKEN
//!   valueFrom: {secretKeyRef: {name: creds, key: token}}
//! envFrom:
//! - configMapRef: {name: settings}
//! ```
use crate::json::{self, esc, fnv, Json, Obj};
use crate::state::{unix_now, EnvVar, Meta, Node, Phase, State, Task, TaskSpec};

/// Deployment 为每个对象保留的已结束 Pod 数（更早的被回收，计入统计）。
pub const KEEP_FINISHED: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub struct PodTemplate {
    pub labels: Vec<(String, String)>,
    pub spec: TaskSpec,
    /// 模板的 `metadata.annotations`：控制器建的 Pod 带上（比如 Agent 的 `model.ak.dev/*` 配置）
    pub annotations: Vec<(String, String)>,
}

impl PodTemplate {
    /// 模板哈希，对应 k8s 的 `pod-template-hash` 标签。
    pub fn hash(&self) -> String {
        format!("{:010x}", fnv(&template_json(self)) & 0xff_ffff_ffff)
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub meta: Meta,
    pub template: PodTemplate,
    pub completions: u64,
    pub parallelism: u64,
    pub backoff_limit: u64,
    pub created: u64,
    pub seq: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub active: u64,
    /// Complete / Failed
    pub condition: Option<&'static str>,
    pub completion_time: Option<u64>,
    /// suspend、Indexed、podFailurePolicy、条件……（见 `jobx.rs`）
    pub ext: crate::jobx::JobExt,
}

#[derive(Debug, Clone)]
pub struct Deployment {
    pub meta: Meta,
    pub template: PodTemplate,
    pub replicas: u64,
    pub created: u64,
    pub seq: u64,
    /// 模板每变一次加一
    pub revision: u64,
    pub previous: Option<PodTemplate>,
    pub active: u64,
    pub running: u64,
    pub updated: u64,
    /// 已回收的 Pod 统计
    pub gc_succeeded: u64,
    pub gc_failed: u64,
    /// `spec.strategy`（只对 Deployment 有意义）
    pub strategy: Strategy,
    /// 可用的副本（Running 的服务型 Pod，或者 Running / 刚跑成功的循环型 Pod）
    pub available: u64,
    /// 控制器处理过的 revision（status.observedGeneration）；metadata.generation 是 revision
    pub observed: u64,
    /// `spec.paused`（kubectl rollout pause）：暂停期间改的模板先存在 `pending`，恢复时再滚动
    pub paused: bool,
    pub pending: Option<PodTemplate>,
    /// 上一次有进展时的 (revision, updated, available) 和时间（progressDeadlineSeconds 用）
    pub progress: (u64, u64, u64, u64),
    pub deadline_exceeded: bool,
}

/// Deployment 的更新策略：`RollingUpdate`（`maxSurge` / `maxUnavailable`，整数或百分比，默认都是 25%）
/// 或 `Recreate`（先删掉所有旧 Pod 再建新的）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strategy {
    pub recreate: bool,
    pub max_surge: String,
    pub max_unavailable: String,
    /// `spec.minReadySeconds`：服务型 Pod 跑了这么久才算可用
    pub min_ready: u64,
    /// `spec.progressDeadlineSeconds`（默认 600）：滚动更新这么久没有进展就把 Progressing 置为 False
    pub progress_deadline: u64,
}

impl Default for Strategy {
    fn default() -> Strategy {
        Strategy {
            recreate: false,
            max_surge: "25%".into(),
            max_unavailable: "25%".into(),
            min_ready: 0,
            progress_deadline: 600,
        }
    }
}

pub(crate) fn int_or_pct(v: &str, total: u64, round_up: bool) -> Result<u64, String> {
    if let Some(p) = v.strip_suffix('%') {
        let p: u64 = p.parse().map_err(|_| format!("invalid percentage {v:?}"))?;
        let x = total * p;
        Ok(if round_up { x.div_ceil(100) } else { x / 100 })
    } else {
        v.parse()
            .map_err(|_| format!("invalid value {v:?} (integer or percentage)"))
    }
}

impl Strategy {
    pub fn parse(spec: Option<&Json>) -> Result<Strategy, String> {
        let mut out = Strategy::parse_strategy(spec)?;
        let secs = |k: &str| -> Result<Option<u64>, String> {
            match spec.and_then(|s| s.get(k)) {
                None | Some(Json::Null) => Ok(None),
                Some(v) => v
                    .u64()
                    .map(Some)
                    .ok_or(format!("spec.{k} must be a non-negative integer")),
            }
        };
        if let Some(m) = secs("minReadySeconds")? {
            out.min_ready = m;
        }
        if let Some(p) = secs("progressDeadlineSeconds")? {
            out.progress_deadline = p;
        }
        if out.progress_deadline > 0 && out.progress_deadline <= out.min_ready {
            return Err(
                "spec.progressDeadlineSeconds: Invalid value: must be greater than minReadySeconds"
                    .into(),
            );
        }
        Ok(out)
    }

    fn parse_strategy(spec: Option<&Json>) -> Result<Strategy, String> {
        let Some(st) = spec.and_then(|s| s.get("strategy")) else {
            return Ok(Strategy::default());
        };
        let ty = st
            .get("type")
            .and_then(Json::str)
            .unwrap_or("RollingUpdate");
        let s = |k: &str| -> Option<String> {
            st.at(&["rollingUpdate", k]).and_then(|v| match v {
                Json::Str(s) => Some(s.clone()),
                Json::Num(_) => Some(v.to_string()),
                _ => None,
            })
        };
        let out = match ty {
            "Recreate" => Strategy {
                recreate: true,
                ..Strategy::default()
            },
            "RollingUpdate" => Strategy {
                recreate: false,
                max_surge: s("maxSurge").unwrap_or("25%".into()),
                max_unavailable: s("maxUnavailable").unwrap_or("25%".into()),
                ..Strategy::default()
            },
            other => {
                return Err(format!(
                    "spec.strategy.type: unsupported value {other:?} (RollingUpdate or Recreate)"
                ))
            }
        };
        let (a, b) = out.limits(4)?;
        if !out.recreate && a == 0 && b == 0 && out.limits(100)? == (0, 0) {
            return Err(
                "spec.strategy.rollingUpdate: maxSurge and maxUnavailable may not both be 0".into(),
            );
        }
        Ok(out)
    }

    /// (可以多出的 Pod, 可以不可用的 Pod)：maxSurge 向上取整、maxUnavailable 向下取整，
    /// 两个都是 0 时 maxUnavailable 当 1（和 Kubernetes 一样）。
    pub fn limits(&self, replicas: u64) -> Result<(u64, u64), String> {
        let surge = int_or_pct(&self.max_surge, replicas, true)?;
        let mut unavail = int_or_pct(&self.max_unavailable, replicas, false)?;
        if surge == 0 && unavail == 0 {
            unavail = 1;
        }
        Ok((surge, unavail))
    }

    pub fn json(&self) -> String {
        if self.recreate {
            return r#"{"type":"Recreate"}"#.into();
        }
        let v = |x: &str| {
            if x.ends_with('%') {
                json::esc(x)
            } else {
                x.to_string()
            }
        };
        format!(
            r#"{{"type":"RollingUpdate","rollingUpdate":{{"maxSurge":{},"maxUnavailable":{}}}}}"#,
            v(&self.max_surge),
            v(&self.max_unavailable)
        )
    }
}

#[derive(Debug, Clone)]
pub struct ConfigMap {
    pub meta: Meta,
    pub data: Vec<(String, String)>,
    pub created: u64,
}

#[derive(Debug, Clone)]
pub struct Secret {
    pub meta: Meta,
    pub kind: String,
    /// 已解码的明文（API 输出时 base64 编码）
    pub data: Vec<(String, String)>,
    pub created: u64,
}

#[derive(Debug, Clone)]
pub struct Service {
    pub meta: Meta,
    pub selector: Vec<(String, String)>,
    /// `spec.clusterIP`：从 10.96.0.0/16 分配；无头服务（`clusterIP: None`）是 None
    pub cluster_ip: Option<String>,
    /// `type: ExternalName` 的 `spec.externalName`：DNS 里是指向它的 CNAME，没有 ClusterIP 和后端
    pub external_name: Option<String>,
    pub ports: Vec<ServicePort>,
    /// `type: NodePort`：每个端口在 `--node-ports` 地址上开一个节点端口（见 `nodeport.rs`）
    pub node_port: bool,
    pub created: u64,
    pub seq: u64,
    pub calls_ok: u64,
    pub calls_failed: u64,
    /// 双栈：`ipFamilies` / `ipFamilyPolicy` 和第二个地址族的 ClusterIP（见 `dualstack.rs`）
    pub net: crate::dualstack::Families,
    /// `type: LoadBalancer`：设置和分到的外部地址（见 `lb.rs`）；别的类型是 None
    pub lb: Option<crate::lb::Lb>,
    /// `sessionAffinity`、NodePort 的 `externalTrafficPolicy`（见 `svcaff.rs`）
    pub aff: crate::svcaff::Ext,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServicePort {
    pub name: String,
    pub port: u64,
    pub target: u64,
    pub protocol: String,
    /// `nodePort`（30000–32767；0 表示没有）
    pub node_port: u64,
}

/// Service 的虚拟 IP 段。
pub const SERVICE_CIDR: &str = "10.96.0.0/16";

fn ip_u32(ip: &str) -> Option<u32> {
    let p: Vec<u32> = ip
        .split('.')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    if p.len() != 4 || p.iter().any(|x| *x > 255) {
        return None;
    }
    Some((p[0] << 24) | (p[1] << 16) | (p[2] << 8) | p[3])
}

fn u32_ip(v: u32) -> String {
    format!(
        "{}.{}.{}.{}",
        v >> 24,
        (v >> 16) & 255,
        (v >> 8) & 255,
        v & 255
    )
}

/// 给 Service 分配 ClusterIP。`want` 是清单里写的 `spec.clusterIP`（`None` / 空表示自动）。
/// 10.96.0.1 留给 API 服务器（和 k8s 一样），自动分配从 10.96.0.10 开始。
pub fn allocate_cluster_ip(s: &State, want: Option<&str>) -> Result<String, String> {
    let base = ip_u32("10.96.0.0").unwrap();
    // 双栈 Service 的第二个地址也算占着
    let used = |ip: &str| crate::dualstack::ip_in_use(s, ip);
    if let Some(w) = want.filter(|w| !w.is_empty()) {
        let v = ip_u32(w).ok_or_else(|| {
            format!("spec.clusterIP: Invalid value: {w:?}: must be a valid IP address")
        })?;
        if v >> 16 != base >> 16 || v & 0xffff == 0 || v & 0xffff == 0xffff || v == base + 1 {
            return Err(format!(
                "spec.clusterIP: Invalid value: {w:?}: provided IP is not in the valid range. The range of valid IPs is {SERVICE_CIDR}"
            ));
        }
        if used(w) {
            return Err(format!(
                "spec.clusterIP: Invalid value: {w:?}: provided IP is already allocated"
            ));
        }
        return Ok(w.to_string());
    }
    (10..0xffff)
        .map(|i| u32_ip(base + i))
        .find(|ip| !used(ip))
        .ok_or_else(|| format!("no free cluster IP in {SERVICE_CIDR}"))
}

/// `spec.ports`
pub fn parse_service_ports(j: &Json) -> Result<Vec<ServicePort>, String> {
    let mut out = Vec::new();
    for (i, p) in j
        .at(&["spec", "ports"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let port = p
            .get("port")
            .and_then(Json::u64)
            .filter(|x| (1..=65535).contains(x))
            .ok_or_else(|| format!("spec.ports[{i}].port must be between 1 and 65535"))?;
        let target = match p.get("targetPort") {
            Some(Json::Num(_)) => p.get("targetPort").and_then(Json::u64).unwrap_or(port),
            Some(Json::Str(s)) => s.parse().unwrap_or(port),
            // protobuf 的 IntOrString
            Some(o @ Json::Obj(_)) => o
                .get("intVal")
                .and_then(Json::u64)
                .or_else(|| {
                    o.get("strVal")
                        .and_then(Json::str)
                        .and_then(|s| s.parse().ok())
                })
                .unwrap_or(port),
            _ => port,
        };
        let node_port = p.get("nodePort").and_then(Json::u64).unwrap_or(0);
        if node_port != 0 && !crate::nodeport::RANGE.contains(&node_port) {
            return Err(format!(
                "spec.ports[{i}].nodePort: Invalid value: {node_port}: provided port is not in the valid range. The range of valid ports is 30000-32767"
            ));
        }
        out.push(ServicePort {
            name: p.get("name").and_then(Json::str).unwrap_or("").to_string(),
            port,
            target,
            node_port,
            protocol: match p.get("protocol").and_then(Json::str).unwrap_or("TCP") {
                x @ ("TCP" | "UDP") => x.to_string(),
                x => {
                    return Err(format!(
                        "spec.ports[{i}].protocol: Unsupported value: {x:?}: supported values: \"TCP\", \"UDP\""
                    ))
                }
            },
        });
    }
    Ok(out)
}

pub fn service_ports_json(ports: &[ServicePort]) -> String {
    json::arr(ports.iter().map(|p| {
        let mut o = Obj::new();
        if !p.name.is_empty() {
            o = o.s("name", &p.name);
        }
        o = o
            .s("protocol", &p.protocol)
            .n("port", p.port)
            .n("targetPort", p.target);
        if p.node_port != 0 {
            o = o.n("nodePort", p.node_port);
        }
        o.finish()
    }))
}

pub fn service_ports_text(ports: &[ServicePort]) -> String {
    if ports.is_empty() {
        return "<none>".into();
    }
    ports
        .iter()
        .map(|p| {
            if p.node_port != 0 {
                format!("{}:{}/{}", p.port, p.node_port, p.protocol)
            } else {
                format!("{}/{}", p.port, p.protocol)
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

// ------------------------------------------------------------------ 清单解析

pub fn labels_of(j: Option<&Json>) -> Vec<(String, String)> {
    j.and_then(Json::obj)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| {
                    let v = match v {
                        Json::Str(s) => s.clone(),
                        Json::Null => return None,
                        other => other.to_string(),
                    };
                    Some((k.clone(), v))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn labels_json(l: &[(String, String)]) -> String {
    let mut o = Obj::new();
    for (k, v) in l {
        o = o.s(k, v);
    }
    o.finish()
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 63
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && !n.starts_with('-')
}

fn ref_of(j: &Json, field: &str) -> Option<(String, bool)> {
    let r = j.get(field)?;
    Some((
        r.get("name")?.str()?.to_string(),
        r.get("optional").and_then(Json::bool).unwrap_or(false),
    ))
}

pub(crate) fn parse_env(spec: &Json) -> Result<Vec<EnvVar>, String> {
    let mut out: Vec<EnvVar> = Vec::new();
    // Pod 级别的 env 加上 agent 容器里的（`kubectl set env` 改的是容器的），同名的以后者为准
    let agent = spec
        .get("containers")
        .and_then(Json::arr)
        .and_then(|c| c.first());
    let pod_env = spec.get("env").and_then(Json::arr).unwrap_or(&[]);
    let ctr_env = agent
        .and_then(|c| c.get("env"))
        .and_then(Json::arr)
        .unwrap_or(&[]);
    let named = |e: &Json| e.get("name").and_then(Json::str).map(str::to_string);
    let env: Vec<&Json> = pod_env
        .iter()
        .filter(|e| {
            !ctr_env
                .iter()
                .any(|c| named(c).is_some() && named(c) == named(e))
        })
        .chain(ctr_env.iter())
        .collect();
    for e in env {
        let name = e
            .get("name")
            .and_then(Json::str)
            .ok_or("env[].name is required")?
            .to_string();
        if let Some(v) = e.get("value") {
            let value = match v {
                Json::Str(s) => s.clone(),
                other => other.to_string(),
            };
            out.push(EnvVar::Value { name, value });
        } else if let Some(vf) = e.get("valueFrom") {
            let (secret, r) = if let Some(r) = vf.get("configMapKeyRef") {
                (false, r)
            } else if let Some(r) = vf.get("secretKeyRef") {
                (true, r)
            } else {
                return Err(format!(
                    "env {name}: valueFrom needs configMapKeyRef or secretKeyRef"
                ));
            };
            out.push(EnvVar::KeyRef {
                name,
                secret,
                source: r
                    .get("name")
                    .and_then(Json::str)
                    .ok_or("keyRef.name is required")?
                    .into(),
                key: r
                    .get("key")
                    .and_then(Json::str)
                    .ok_or("keyRef.key is required")?
                    .into(),
                optional: r.get("optional").and_then(Json::bool).unwrap_or(false),
            });
        } else {
            out.push(EnvVar::Value {
                name,
                value: String::new(),
            });
        }
    }
    let ctr_from = agent
        .and_then(|c| c.get("envFrom"))
        .and_then(Json::arr)
        .unwrap_or(&[]);
    let pod_from = spec.get("envFrom").and_then(Json::arr).unwrap_or(&[]);
    let from: Vec<&Json> = pod_from
        .iter()
        .chain(ctr_from.iter().filter(|c| !pod_from.contains(c)))
        .collect();
    for e in from {
        let prefix = e
            .get("prefix")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string();
        let (secret, (source, optional)) = if let Some(r) = ref_of(e, "configMapRef") {
            (false, r)
        } else if let Some(r) = ref_of(e, "secretRef") {
            (true, r)
        } else {
            return Err("envFrom[] needs configMapRef or secretRef".into());
        };
        out.push(EnvVar::All {
            secret,
            source,
            prefix,
            optional,
        });
    }
    Ok(out)
}

/// `ports[].containerPort`（写在 spec 下或 containers[0] 下），和名字是 `tcp` / `tcp-…` 的那些（原始 TCP）。
type ContainerPorts = (Vec<u16>, Vec<(u16, String)>, Vec<u16>);
fn parse_container_ports(spec: &Json) -> Result<ContainerPorts, String> {
    let list = spec.get("ports").or_else(|| {
        spec.get("containers")
            .and_then(Json::arr)
            .and_then(|c| c.first())
            .and_then(|c| c.get("ports"))
    });
    let mut out = Vec::new();
    let mut raw = Vec::new();
    let mut udp = Vec::new();
    for (i, p) in list.and_then(Json::arr).unwrap_or(&[]).iter().enumerate() {
        let port = p
            .get("containerPort")
            .and_then(Json::u64)
            .filter(|x| (1..=65535).contains(x))
            .ok_or_else(|| format!("ports[{i}].containerPort must be between 1 and 65535"))?;
        match p.get("protocol").and_then(Json::str) {
            None | Some("TCP") => {}
            Some("UDP") => udp.push(port as u16),
            Some(proto) => {
                return Err(format!(
                    "ports[{i}].protocol {proto} is not supported (only TCP and UDP)"
                ))
            }
        }
        if out.contains(&(port as u16)) {
            return Err(format!(
                "ports[{i}].containerPort {port} is listed twice (one port can only be TCP or UDP here)"
            ));
        }
        if let Some(name) = p.get("name").and_then(Json::str) {
            if ["tcp", "line"]
                .iter()
                .any(|k| name == *k || name.starts_with(&format!("{k}-")))
            {
                raw.push((port as u16, name.to_string()));
            }
        }
        out.push(port as u16);
    }
    Ok((out, raw, udp))
}

/// `schedulingGates: [{name}]`：名字要写、不能重复。
pub fn parse_gates(spec: &Json) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for (i, g) in spec
        .get("schedulingGates")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let name = g
            .get("name")
            .and_then(Json::str)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| format!("spec.schedulingGates[{i}].name: Required value"))?;
        if out.iter().any(|x| x == name) {
            return Err(format!(
                "spec.schedulingGates[{i}].name: Duplicate value: {name:?}"
            ));
        }
        out.push(name.to_string());
    }
    Ok(out)
}

pub fn parse_pod_spec(spec: &Json) -> Result<TaskSpec, String> {
    // 用户态程序：`binary` 是 Pod 里的路径（在 hostPath / local 卷里，或者 base64 放在 ConfigMap 里），
    // `args` 是参数；有 binary 时 program 可以不写
    let binary = spec
        .get("binary")
        .and_then(Json::str)
        .filter(|b| !b.is_empty())
        .map(String::from);
    if let Some(b) = &binary {
        if !b.starts_with('/') {
            return Err(format!("spec.binary {b:?} must be an absolute path"));
        }
    }
    // OCI 镜像：没写 program / binary 时的 containers[0].image
    let image = crate::oci::parse_pod(spec)?;
    let args: Vec<String> = spec
        .get("args")
        .and_then(Json::arr)
        .map(|a| a.iter().filter_map(|x| x.str().map(String::from)).collect())
        .unwrap_or_default();
    if args.iter().any(|a| a.contains('\n')) {
        return Err("spec.args must not contain newlines".into());
    }
    let program = match spec.get("program").and_then(Json::str) {
        Some(p) => p,
        None if binary.is_some() || image.is_some() => "",
        None => return Err("spec.program is required".into()),
    };
    if program.trim().is_empty() && binary.is_none() && image.is_none() {
        return Err("spec.program is empty".into());
    }
    let caps = spec
        .get("caps")
        .and_then(Json::arr)
        .map(|a| a.iter().filter_map(|c| c.str().map(String::from)).collect())
        .unwrap_or_default();
    let fuel = spec
        .get("fuel")
        .and_then(Json::u64)
        // OCI 镜像的容器没写 fuel 时给上限（100 秒 CPU 一次运行；长期跑的服务大多在睡）
        .unwrap_or(if image.is_some() { 10_000_000 } else { 100_000 })
        .clamp(1, 10_000_000);
    let sel = spec.get("nodeSelector");
    let require_vmx = spec.get("requireVmx").and_then(Json::bool).unwrap_or(false)
        || sel.and_then(|s| s.get("vmx")).and_then(Json::str) == Some("on");
    let node = spec
        .get("nodeName")
        .and_then(Json::str)
        .or_else(|| {
            sel.and_then(|s| s.get("kubernetes.io/hostname"))
                .and_then(Json::str)
        })
        .filter(|n| !n.is_empty())
        .map(String::from);
    let mut selector = Vec::new();
    if let Some(Json::Obj(m)) = sel {
        for (k, v) in m {
            if k == "vmx" && v.str() == Some("on") || k == "kubernetes.io/hostname" {
                continue;
            }
            let v = match v {
                Json::Str(s) => s.clone(),
                Json::Bool(b) => b.to_string(),
                other => other.to_string(),
            };
            selector.push((k.clone(), v));
        }
    }
    // runtimeClassName：内置的 `l2`，或者 RuntimeClass 对象的名字（建 Pod 时准入，见 runtimeclass.rs）；
    // `runtimeHandler` 是准入后 akd 自己记下的 handler
    let rc_name = spec
        .get("runtimeClassName")
        .and_then(Json::str)
        .filter(|r| !r.is_empty())
        .map(String::from);
    let runtime_handler = spec
        .get("runtimeHandler")
        .and_then(Json::str)
        .map(String::from);
    if let Some(r) = &rc_name {
        if r.len() > 253
            || !r
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        {
            return Err(format!(
                "spec.runtimeClassName: Invalid value: {r:?}: must be a DNS subdomain"
            ));
        }
    }
    let (runtime, runtime_class) = match (&rc_name, &runtime_handler) {
        (Some(n), None) if n == "l2" => (Some("l2".to_string()), None),
        (Some(n), None) => (None, Some(n.clone())),
        (Some(n), Some(h)) => ((h == "l2").then(|| "l2".to_string()), Some(n.clone())),
        (None, _) => (None, None),
    };
    let runtime_handler = runtime_handler.filter(|_| rc_name.is_some());
    let overhead = crate::runtimeclass::parse_overhead(spec.get("overhead"), "spec.overhead")?;
    let service_account = spec
        .get("serviceAccountName")
        .and_then(Json::str)
        .filter(|n| !n.is_empty() && *n != crate::serviceaccount::DEFAULT)
        .map(String::from);
    let (volumes, mounts) = crate::storage::parse_pod_volumes(spec)?;
    let resources = crate::resources::parse(spec)?;
    let (ports, raw_ports, udp_ports) = parse_container_ports(spec)?;
    // `stdin` / `tty`：写在 containers[0] 下（Kubernetes 的位置）或 spec 下
    let flag = |k: &str| {
        spec.get(k)
            .or_else(|| {
                spec.get("containers")
                    .and_then(Json::arr)
                    .and_then(|c| c.first())
                    .and_then(|c| c.get(k))
            })
            .and_then(Json::bool)
            .unwrap_or(false)
    };
    let (stdin, tty) = (flag("stdin"), flag("tty"));
    // securityContext.runAsUser / runAsGroup：containers[0] 的优先，然后是 Pod 级的
    let sc = |k: &str| {
        spec.get("containers")
            .and_then(Json::arr)
            .and_then(|c| c.first())
            .and_then(|c| c.at(&["securityContext", k]))
            .or_else(|| spec.at(&["securityContext", k]))
            .and_then(Json::u64)
    };
    let run_as = match (sc("runAsUser"), sc("runAsGroup")) {
        (None, None) => None,
        (u, g) => {
            let u = u.unwrap_or(0);
            if u > u32::MAX as u64 || g.unwrap_or(0) > u32::MAX as u64 {
                return Err("securityContext.runAsUser / runAsGroup out of range".into());
            }
            Some((u as u32, g.unwrap_or(u) as u32))
        }
    };

    if !ports.is_empty() && runtime.is_some() {
        return Err("pods with ports (serving pods) cannot use runtimeClassName yet".into());
    }
    if !ports.is_empty() && binary.is_some() {
        return Err("pods with ports (serving pods) cannot run a binary yet".into());
    }
    // 镜像容器的端口：容器自己监听（内核的 Linux socket），不当 AgentScript 的服务型 Pod
    let (image, ports, raw_ports, udp_ports) = match image {
        Some(mut im) if !ports.is_empty() => {
            im.ports = ports.iter().map(|p| (*p, udp_ports.contains(p))).collect();
            (Some(im), Vec::new(), Vec::new(), Vec::new())
        }
        im => (im, ports, raw_ports, udp_ports),
    };
    if image.is_some() && runtime.is_some() {
        return Err("container images cannot use runtimeClassName yet".into());
    }
    let priority_class = spec
        .get("priorityClassName")
        .and_then(Json::str)
        .filter(|x| !x.is_empty())
        .map(String::from);
    let preempt_never = match spec.get("preemptionPolicy").and_then(Json::str) {
        None | Some("PreemptLowerPriority") => false,
        Some("Never") => true,
        Some(o) => {
            return Err(format!(
                "spec.preemptionPolicy: Unsupported value: {o:?}: supported values: \"Never\", \"PreemptLowerPriority\""
            ))
        }
    };
    let priority = match spec.get("priority") {
        Some(Json::Num(n)) => *n as i64,
        _ => 0,
    };
    let gates = parse_gates(spec)?;
    if !gates.is_empty()
        && spec
            .get("nodeName")
            .and_then(Json::str)
            .is_some_and(|n| !n.is_empty())
    {
        return Err(
            "spec.nodeName: Forbidden: cannot be set until all schedulingGates have been cleared"
                .into(),
        );
    }
    let tolerations = crate::placement::parse_tolerations(spec)?;
    let affinity = crate::placement::parse_affinity(spec)?;
    let spread = crate::topology::parse_spread(spec)?;
    Ok(TaskSpec {
        agent: crate::governance::parse_agent(spec)?,
        tolerations,
        affinity,
        spread,
        priority_class,
        priority,
        preempt_never,
        ports,
        raw_ports,
        udp_ports,
        stdin,
        tty,
        resources,
        volumes,
        mounts,
        src: program.into(),
        binary,
        args,
        run_as,
        fuel,
        caps,
        require_vmx,
        node,
        selector,
        runtime,
        service_account,
        automount: spec
            .get("automountServiceAccountToken")
            .and_then(Json::bool),
        env: parse_env(spec)?,
        image,
        life: crate::lifecycle::parse(spec)?,
        gates,
        overhead,
        runtime_class,
        runtime_handler,
    })
}

fn env_json(env: &[EnvVar]) -> (String, String) {
    let mut e = Vec::new();
    let mut ef = Vec::new();
    let kind = |secret: bool, a: &'static str, b: &'static str| if secret { b } else { a };
    for v in env {
        match v {
            EnvVar::Value { name, value } => {
                e.push(Obj::new().s("name", name).s("value", value).finish())
            }
            EnvVar::KeyRef {
                name,
                secret,
                source,
                key,
                optional,
            } => e.push(
                Obj::new()
                    .s("name", name)
                    .raw(
                        "valueFrom",
                        &Obj::new()
                            .raw(
                                kind(*secret, "configMapKeyRef", "secretKeyRef"),
                                &Obj::new()
                                    .s("name", source)
                                    .s("key", key)
                                    .b("optional", *optional)
                                    .finish(),
                            )
                            .finish(),
                    )
                    .finish(),
            ),
            EnvVar::All {
                secret,
                source,
                prefix,
                optional,
            } => ef.push(
                Obj::new()
                    .raw(
                        kind(*secret, "configMapRef", "secretRef"),
                        &Obj::new()
                            .s("name", source)
                            .b("optional", *optional)
                            .finish(),
                    )
                    .s("prefix", prefix)
                    .finish(),
            ),
        }
    }
    (json::arr(e), json::arr(ef))
}

pub fn spec_json(s: &TaskSpec) -> String {
    spec_json_on(s, None)
}

/// `bound`：Pod 已绑定的节点，写进 `spec.nodeName`（和 k8s 一样，调度器绑定后 spec.nodeName 就是节点）。
/// 持久化用 [`spec_json`]，不写绑定结果，重启后 Pod 照常重新调度。
pub fn spec_json_on(s: &TaskSpec, bound: Option<&str>) -> String {
    let (env, env_from) = env_json(&s.env);
    Obj::new()
        .s("program", &s.src)
        .opt_s("binary", s.binary.as_deref())
        .raw("args", &json::str_arr(&s.args))
        .raw("securityContext", &{
            let mut o = Obj::new();
            if let Some((u, g)) = s.run_as {
                o = o.n("runAsUser", u as u64).n("runAsGroup", g as u64);
            }
            o.finish()
        })
        .raw("caps", &json::str_arr(&s.caps))
        .n("fuel", s.fuel)
        .opt_s("nodeName", s.node.as_deref().or(bound))
        .opt_s("runtimeClassName", crate::runtimeclass::class_name(s))
        // RuntimeClass 准入后：handler 和开销（没有时不写，模板的哈希和以前一样）
        .opt_s("runtimeHandler", s.runtime_handler.as_deref())
        .raw_items(
            s.overhead
                .map(|o| ("overhead".to_string(), crate::runtimeclass::overhead_json(&o))),
        )
        .opt_s("priorityClassName", s.priority_class.as_deref())
        .n("priority", s.priority)
        .s(
            "preemptionPolicy",
            if s.preempt_never { "Never" } else { "PreemptLowerPriority" },
        )
        .s(
            "serviceAccountName",
            s.service_account
                .as_deref()
                .unwrap_or(crate::serviceaccount::DEFAULT),
        )
        .raw(
            "automountServiceAccountToken",
            match s.automount {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            },
        )
        .raw("nodeSelector", &{
            let mut o = Obj::new();
            if s.require_vmx {
                o = o.s("vmx", "on");
            }
            for (k, v) in &s.selector {
                o = o.s(k, v);
            }
            o.finish()
        })
        .raw("env", &env)
        .raw("envFrom", &env_from)
        .raw("agent", &crate::governance::agent_json(&s.agent))
        .s(
            "restartPolicy",
            s.image
                .as_ref()
                .map_or("Never", |p| p.restart_policy.as_str()),
        )
        .raw(
            "terminationGracePeriodSeconds",
            &s.life
                .grace
                .or(s.image.as_ref().map(|p| p.grace()))
                .unwrap_or(30)
                .to_string(),
        )
        .raw(
            "imagePullSecrets",
            &s.image
                .as_ref()
                .map(crate::oci::pull_secrets_json)
                .unwrap_or_else(|| "[]".into()),
        )
        .raw_items(
            // 镜像容器的 dnsPolicy / dnsConfig / hostAliases
            s.image
                .as_ref()
                .map(crate::oci::dns_items)
                .unwrap_or_default(),
        )
        .raw("volumes", &crate::storage::volumes_json(&s.volumes))
        // 多容器 Pod 的 init 容器（原样）
        .raw_items(
            s.image
                .as_ref()
                .filter(|p| !p.more.is_empty())
                .map(|p| {
                    vec![(
                        "initContainers".to_string(),
                        crate::oci::multi::spec_parts(&p.more).1,
                    )]
                })
                .unwrap_or_default(),
        )
        // 给 kubectl 看的：每个 Pod 只有一个“容器”，就是这段 AgentScript（kubectl logs 需要容器名）
        .raw(
            "containers",
            &format!(
                r#"[{{{}{}"stdin":{},"tty":{},"env":{},"envFrom":{},"volumeMounts":{},"resources":{},"ports":{}}}{}]"#,
                // OCI 镜像的容器：镜像、command、args、workingDir、imagePullPolicy；AgentScript 是一个叫 agent 的“容器”
                match &s.image {
                    Some(p) => format!("{},", crate::oci::container_fields(p)),
                    None => r#""name":"agent","image":"agentscript","#.to_string(),
                },
                // 探针和 lifecycle（见 lifecycle.rs）
                crate::lifecycle::container_fields(&s.life),
                s.stdin,
                s.tty,
                env,
                env_from,
                crate::storage::mounts_json(&s.mounts),
                crate::resources::json(&s.resources),
                json::arr(s.ports.iter().copied().chain(
                    s.image.iter().flat_map(|i| i.ports.iter().map(|p| p.0))
                ).map(|p| {
                    let udp = s.udp_ports.contains(&p)
                        || s.image.as_ref().is_some_and(|i| i.ports.contains(&(p, true)));
                    let proto = if udp { "UDP" } else { "TCP" };
                    let p = &p;
                    match s.raw_ports.iter().find(|(x, _)| x == p) {
                        Some((_, name)) => format!(
                            r#"{{"name":{},"containerPort":{p},"protocol":"{proto}"}}"#,
                            json::esc(name)
                        ),
                        None => format!(r#"{{"containerPort":{p},"protocol":"{proto}"}}"#),
                    }
                })),
                // 多容器 Pod 的其余容器（原样）
                s.image
                    .as_ref()
                    .map(|p| crate::oci::multi::spec_parts(&p.more).0)
                    .unwrap_or_default()
            ),
        )
        .raw("tolerations", &crate::placement::tolerations_json(&s.tolerations))
        // 调度门：没有时不写（模板的哈希和以前一样）
        .raw_items(if s.gates.is_empty() {
            vec![]
        } else {
            vec![(
                "schedulingGates".to_string(),
                json::arr(
                    s.gates
                        .iter()
                        .map(|g| Obj::new().s("name", g).finish()),
                ),
            )]
        })
        .raw(
            "affinity",
            &crate::placement::affinity_json(&s.affinity).unwrap_or("null".into()),
        )
        .raw(
            "topologySpreadConstraints",
            &if s.spread.is_empty() {
                "null".to_string()
            } else {
                crate::topology::spread_json(&s.spread)
            },
        )
        .finish()
}

pub fn template_of(j: &Json) -> Result<PodTemplate, String> {
    template_from(
        j.at(&["spec", "template"])
            .ok_or("spec.template is required")?,
    )
}

/// 从 `{metadata: {labels}, spec: {...}}` 解析 Pod 模板。
pub fn template_from(t: &Json) -> Result<PodTemplate, String> {
    let spec = parse_pod_spec(t.get("spec").ok_or("spec.template.spec is required")?)?;
    Ok(PodTemplate {
        labels: labels_of(t.at(&["metadata", "labels"])),
        spec,
        annotations: labels_of(t.at(&["metadata", "annotations"])),
    })
}

pub fn template_json(t: &PodTemplate) -> String {
    // 没有注解时和以前一样（模板哈希不变，升级后不会滚动更新）
    let mut md = Obj::new().raw("labels", &labels_json(&t.labels));
    if !t.annotations.is_empty() {
        md = md.raw("annotations", &labels_json(&t.annotations));
    }
    Obj::new()
        .raw("metadata", &md.finish())
        .raw("spec", &spec_json(&t.spec))
        .finish()
}

/// 控制器建的 Pod 带上模板的注解（模板没有注解时清掉同名的旧 Pod 可能留下的）
pub fn set_template_annotations(s: &mut State, ns: &str, pod: &str, t: &PodTemplate) {
    let key = ("Pod".to_string(), ns.to_string(), pod.to_string());
    if t.annotations.is_empty() {
        if s.annotations.contains_key(&key) {
            s.annotations.remove(&key);
        }
    } else {
        s.annotations.insert(key, t.annotations.clone());
    }
}

/// 校验清单的 kind / 名字 / 命名空间，返回元数据。
pub fn meta_of(j: &Json, kind: &str, ns_from_path: &str) -> Result<Meta, String> {
    if let Some(k) = j.get("kind").and_then(Json::str) {
        if k != kind {
            return Err(format!("kind {k} does not match endpoint ({kind})"));
        }
    }
    let m = j.get("metadata").ok_or("metadata is required")?;
    let name = m
        .get("name")
        .and_then(Json::str)
        .ok_or("metadata.name is required")?;
    if !valid_name(name) {
        return Err(format!(
            "invalid name {name:?}: use lowercase letters, digits, '-' and '.'"
        ));
    }
    if let Some(ns) = m.get("namespace").and_then(Json::str) {
        if ns != ns_from_path {
            return Err(format!(
                "namespace {ns} does not match the request path ({ns_from_path})"
            ));
        }
    }
    Ok(Meta {
        name: name.into(),
        namespace: ns_from_path.into(),
        labels: labels_of(m.get("labels")),
        owner: None,
        ..Default::default()
    })
}

/// 解析 ConfigMap 的 data / Secret 的 data（base64）+ stringData（明文）。
pub fn data_of(j: &Json, base64: bool) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut put = |k: &str, v: String| {
        if let Some(slot) = out.iter_mut().find(|(kk, _)| kk == k) {
            slot.1 = v;
        } else {
            out.push((k.to_string(), v));
        }
    };
    for (k, v) in j.get("data").and_then(Json::obj).unwrap_or(&[]) {
        let raw = match v {
            Json::Str(s) => s.clone(),
            Json::Null => continue,
            other => other.to_string(),
        };
        let val = if base64 {
            let bytes =
                json::b64_decode(&raw).ok_or_else(|| format!("data.{k}: invalid base64"))?;
            String::from_utf8(bytes)
                .map_err(|_| format!("data.{k}: only UTF-8 secrets are supported"))?
        } else {
            raw
        };
        put(k, val);
    }
    if base64 {
        for (k, v) in j.get("stringData").and_then(Json::obj).unwrap_or(&[]) {
            if let Some(s) = v.str() {
                put(k, s.to_string());
            }
        }
    }
    for (k, _) in &out {
        if k.is_empty()
            || !k
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            return Err(format!("invalid data key {k:?}"));
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ 资源 → JSON

/// 生成 metadata；`resourceVersion` 先占位，[`finish_rv`] 再填成内容哈希。uid 是 `m.uid`
/// （创建时分配的，见 `uid.rs`），ownerReferences 的 uid 是记下的属主 uid。
pub fn meta_json(m: &Meta, created: u64) -> String {
    let uid = if m.uid.is_empty() {
        // 正常不会走到这里（写入和每轮控制器之后都会分配）；给一个格式正确的值
        crate::uid::derived(&["unassigned", &m.namespace, &m.name])
    } else {
        m.uid.clone()
    };
    let mut o = Obj::new()
        .s("name", &m.name)
        .s("namespace", &m.namespace)
        .s("uid", &uid)
        .s("resourceVersion", "0")
        .raw("labels", &labels_json(&m.labels));
    if let Some((kind, name)) = &m.owner {
        o = o.raw(
            "ownerReferences",
            &format!(
                "[{}]",
                Obj::new()
                    .s("apiVersion", owner_api(kind))
                    .s("kind", kind)
                    .s("name", name)
                    .s("uid", &crate::uid::owner_of(m))
                    .b("controller", true)
                    .b("blockOwnerDeletion", true)
                    .finish()
            ),
        );
    }
    o.s("creationTimestamp", &rfc3339(created)).finish()
}

fn owner_api(kind: &str) -> &'static str {
    match kind {
        "Job" | "CronJob" => "batch/v1",
        "Deployment" | "ReplicaSet" | "DaemonSet" | "StatefulSet" => "apps/v1",
        _ => "v1",
    }
}

/// unix 秒 → `2026-12-25T06:00:00Z`
pub fn rfc3339(t: u64) -> String {
    let (y, mo, d, h, mi, _) = crate::workloads::civil(t);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{:02}Z", t % 60)
}

/// 用对象内容的哈希做 resourceVersion：内容不变版本就不变，PUT 时可做乐观并发检查。
pub fn finish_rv(json: String) -> (String, String) {
    let rv = (fnv(&json) % 1_000_000_000_000).to_string();
    (
        json.replacen(
            r#""resourceVersion":"0""#,
            &format!(r#""resourceVersion":"{rv}""#),
            1,
        ),
        rv,
    )
}

/// Deployment 的 Pod 在 k8s 里归它的 ReplicaSet（`<deployment>-<pod-template-hash>`）管。
fn pod_meta(t: &Task) -> std::borrow::Cow<'_, Meta> {
    match &t.meta.owner {
        Some((k, n)) if k == "Deployment" => {
            let Some(h) = label(t, "pod-template-hash") else {
                return std::borrow::Cow::Borrowed(&t.meta);
            };
            let mut m = (*t.meta).clone();
            let rs = format!("{n}-{h}");
            m.owner_uid = crate::replicaset::derived_uid(&t.meta.owner_uid, &rs);
            m.owner = Some(("ReplicaSet".into(), rs));
            std::borrow::Cow::Owned(m)
        }
        _ => std::borrow::Cow::Borrowed(&t.meta),
    }
}

pub fn pod_json(t: &Task) -> String {
    let status = Obj::new()
        .s("phase", t.phase.name())
        .opt_s("nodeName", t.node.as_deref())
        .n("attempts", t.attempts)
        .n("fuelUsed", t.fuel_used)
        .s("reason", &t.reason)
        .s("output", &t.output)
        .raw(
            "completionTime",
            &t.finished
                .map(|x| esc(&rfc3339(x)))
                .unwrap_or("null".into()),
        )
        .opt_s("startTime", t.started.map(rfc3339).as_deref())
        .opt_s("hostIP", t.host_ip.as_deref())
        .opt_s("nominatedNodeName", t.nominated.as_deref())
        .opt_s("podIP", t.pod_ip.as_deref().or(t.host_ip.as_deref()))
        // 双栈：内核节点上的 Pod 还有 IPv6 地址（fd00:10:244:k::h）
        .raw("podIPs", &crate::dualstack::pod_ips_json(t))
        .n("requestsServed", t.served)
        .n("requestsFailed", t.serve_errors)
        .n("requestsDenied", t.denied)
        .s("qosClass", crate::resources::qos(&t.spec.resources))
        .raw("conditions", &pod_conditions(t));
    // 多容器 Pod：每个容器的状态是节点报的（oci/multi.rs）
    let status = match crate::oci::multi::status_json(t) {
        Some((inits, mains)) => status
            .raw("initContainerStatuses", &inits)
            .raw("containerStatuses", &mains),
        None => status.raw("containerStatuses", &container_status(t)),
    }
    .finish();
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Pod")
        .raw("metadata", &{
            let m = meta_json(&pod_meta(t), t.created);
            match crate::lifecycle::deletion_fields(t) {
                // 优雅终止中：deletionTimestamp（= 开始删除的时间 + 宽限期）和 deletionGracePeriodSeconds
                Some((ts, g)) if m.ends_with('}') => format!(
                    r#"{},"deletionTimestamp":"{ts}","deletionGracePeriodSeconds":{g}}}"#,
                    &m[..m.len() - 1]
                ),
                _ => m,
            }
        })
        .raw("spec", &spec_json_on(&t.spec, t.node.as_deref()))
        .raw("status", &status)
        .finish()
}

/// `pod_json` 加上临时容器（`kubectl debug`，见 ephemeral.rs）：spec.ephemeralContainers 和
/// status.ephemeralContainerStatuses。
pub fn pod_json_in(s: &State, t: &Task) -> String {
    let j = pod_json(t);
    let Some((specs, statuses)) = crate::ephemeral::pod_fields(s, t) else {
        return j;
    };
    let Ok(mut v) = Json::parse(&j) else { return j };
    if let Ok(a) = Json::parse(&specs) {
        if let Some(sp) = v.get_mut("spec") {
            sp.set("ephemeralContainers", a);
        }
    }
    if let Ok(a) = Json::parse(&statuses) {
        if let Some(st) = v.get_mut("status") {
            st.set("ephemeralContainerStatuses", a);
        }
    }
    v.to_string()
}

fn pod_conditions(t: &Task) -> String {
    // Ready：在跑、readinessProbe / startupProbe 过了、没在终止（见 lifecycle.rs）
    let running = crate::lifecycle::ready(t);
    let cond = |ty: &str, ok: bool, reason: &str| {
        let mut o = Obj::new()
            .s("type", ty)
            .s("status", if ok { "True" } else { "False" });
        if !reason.is_empty() {
            o = o.s("reason", reason);
        }
        o.finish()
    };
    let done = if t.phase.finished() {
        "PodCompleted"
    } else {
        ""
    };
    // 多容器 Pod：init 容器都跑完才 Initialized，主容器和 sidecar 都在跑才 Ready
    // 多容器 Pod 的 Ready 也看每个容器的 readinessProbe（lifecycle::ready）
    let initialized = crate::oci::multi::conditions(t).is_none_or(|c| c.0);
    let ready = running;
    json::arr([
        cond("Initialized", initialized, ""),
        cond("Ready", ready, done),
        cond("ContainersReady", ready, done),
        cond(
            "PodScheduled",
            t.node.is_some() || t.phase.finished(),
            if t.node.is_none() && !t.phase.finished() {
                if t.spec.gates.is_empty() {
                    "Unschedulable"
                } else {
                    "SchedulingGated"
                }
            } else {
                ""
            },
        ),
    ])
}

/// Pod 里唯一的 "agent" 容器的状态：等待、运行中、已结束（退出码 0 / 1）。
fn container_status(t: &Task) -> String {
    let started = t.started.map(rfc3339);
    let state = match t.phase {
        Phase::Running => Obj::new()
            .raw(
                "running",
                &Obj::new().opt_s("startedAt", started.as_deref()).finish(),
            )
            .finish(),
        Phase::Succeeded | Phase::Failed => {
            let ok = t.phase == Phase::Succeeded;
            let oom = t.reason == "OOMKilled";
            Obj::new()
                .raw(
                    "terminated",
                    &Obj::new()
                        .n(
                            "exitCode",
                            match t.exit_code {
                                Some(c) => c as i64,
                                None if ok => 0,
                                None if oom => 137,
                                None => 1,
                            },
                        )
                        .s(
                            "reason",
                            if ok {
                                "Completed"
                            } else if oom {
                                "OOMKilled"
                            } else {
                                "Error"
                            },
                        )
                        .opt_s(
                            "message",
                            if t.spec.image.is_some() {
                                // 镜像容器：节点报的最后一条错误（退出码、段错误、超限……）
                                t.output
                                    .lines()
                                    .rev()
                                    .find_map(|l| l.strip_prefix("error: "))
                                    .filter(|_| !ok)
                            } else {
                                (!ok && !t.reason.is_empty()).then_some(t.reason.as_str())
                            },
                        )
                        .opt_s("startedAt", started.as_deref())
                        .opt_s("finishedAt", t.finished.map(rfc3339).as_deref())
                        .finish(),
                )
                .finish()
        }
        _ => {
            // 镜像容器的等待原因写成 `原因: 说明`（ErrImagePull、ImagePullBackOff、ContainerCreating……），
            // 和 kubelet 一样分成 reason 和 message
            let (reason, message) = match t.reason.split_once(": ") {
                Some((r, m))
                    if t.spec.image.is_some()
                        && matches!(
                            r,
                            "ErrImagePull"
                                | "ImagePullBackOff"
                                | "ErrImageNeverPull"
                                | "InvalidImageName"
                                | "ContainerCreating"
                                | "CreateContainerError"
                                | "CrashLoopBackOff"
                        ) =>
                {
                    (r, Some(m))
                }
                _ if t.reason.is_empty() => ("Pending", None),
                _ => (t.reason.as_str(), None),
            };
            Obj::new()
                .raw(
                    "waiting",
                    &Obj::new()
                        .s("reason", reason)
                        .opt_s("message", message)
                        .finish(),
                )
                .finish()
        }
    };
    let (cname, image, image_id, cid) = match &t.spec.image {
        Some(p) => {
            let (img, id) = crate::oci::status_of(t.id).unwrap_or((p.image.clone(), String::new()));
            let cid = if id.is_empty() {
                String::new()
            } else {
                format!("oci://task-{}", t.id)
            };
            (p.name.clone(), img, id, cid)
        }
        None => (
            "agent".to_string(),
            "agentscript".to_string(),
            String::new(),
            format!("agentscript://task-{}", t.id),
        ),
    };
    json::arr([Obj::new()
        .s("name", &cname)
        .s("image", &image)
        .s("imageID", &image_id)
        .s("containerID", &cid)
        .b("ready", crate::lifecycle::ready(t))
        .b("started", crate::lifecycle::started(t))
        .n("restartCount", t.attempts.saturating_sub(1) as u64)
        .raw("state", &state)
        .raw(
            "lastState",
            &crate::oci::last_state(t.id)
                .map(|(code, reason, a, b)| {
                    Obj::new()
                        .raw(
                            "terminated",
                            &Obj::new()
                                .n("exitCode", code as i64)
                                .s("reason", &reason)
                                .opt_s("startedAt", a.map(rfc3339).as_deref())
                                .opt_s("finishedAt", b.map(rfc3339).as_deref())
                                .finish(),
                        )
                        .finish()
                })
                .unwrap_or_else(|| "{}".into()),
        )
        .finish()])
}

/// 节点上报的标签（用户经 API 加的标签另外记在 `n.user.labels`）。
pub fn system_node_labels(n: &Node) -> Vec<(String, String)> {
    let mut v = vec![
        ("kubernetes.io/hostname".into(), n.name.clone()),
        ("kubernetes.io/arch".into(), "amd64".into()),
        ("kubernetes.io/os".into(), "agent-kernel".into()),
        ("vmx".into(), n.vmx.clone()),
        ("nested".into(), n.nested.to_string()),
        ("virt".into(), n.virt.clone()),
        ("l2".into(), n.l2.clone()),
    ];
    // Pod 网络的名字（`l2/default` 写成 `l2.default`，标签值里不能有 `/`）：同名的节点之间直连
    if let Some(p) = &n.podnet {
        v.push(("ak.agent/podnet".into(), p.replace('/', ".")));
    }
    // 开机时找到的设备和内核能力：`nodeSelector: {ak.agent/dev.virtio-rng: "true"}` 这样选节点
    for d in &n.devices {
        v.push((format!("ak.agent/dev.{d}"), "true".into()));
    }
    for f in &n.features {
        v.push((format!("ak.agent/feat.{f}"), "true".into()));
    }
    v
}

/// 节点的全部标签：上报的加上用户加的（同名时用户的为准，hostname 不能改）。
pub fn node_labels(n: &Node) -> Vec<(String, String)> {
    let mut v = system_node_labels(n);
    for (k, val) in &n.user.labels {
        if k == "kubernetes.io/hostname" {
            continue;
        }
        match v.iter_mut().find(|(x, _)| x == k) {
            Some(e) => e.1 = val.clone(),
            None => v.push((k.clone(), val.clone())),
        }
    }
    v
}

/// 节点的 metadata.uid：第一次注册时分配，记在 `NodeUser` 里（随状态持久化；节点不能经 API 删）
pub fn node_uid(n: &Node) -> String {
    if n.user.uid.is_empty() {
        crate::uid::derived(&["Node", &n.name])
    } else {
        n.user.uid.clone()
    }
}

pub fn node_json(n: &Node) -> String {
    let ready = n.ready();
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Node")
        .raw(
            "metadata",
            &Obj::new()
                .s("name", &n.name)
                // 节点事件的 involvedObject.uid 是节点名（和 kubelet 一样），kubectl describe node 两种都会查
                .s("uid", &node_uid(n))
                .s("creationTimestamp", &rfc3339(n.joined))
                .s("resourceVersion", "0")
                .raw("labels", &labels_json(&node_labels(n)))
                .finish(),
        )
        // Pod 网络：每个节点一个 /24，节点上的每个 Pod 从里面分一个自己的 IP
        .raw("spec", &{
            let mut o = Obj::new();
            if let Some(cidr) = n.pod_ip.as_deref().and_then(crate::netsvc::pod_cidr) {
                // 双栈：内核节点还有一个 IPv6 的 /64
                let cidrs: Vec<String> = std::iter::once(cidr.clone())
                    .chain(n.pod_ip.as_deref().and_then(crate::dualstack::node_cidr6))
                    .collect();
                o = o
                    .s("podCIDR", &cidr)
                    .raw("podCIDRs", &json::str_arr(&cidrs));
            }
            let taints = n.user.effective_taints();
            if !taints.is_empty() {
                o = o.raw("taints", &crate::placement::taints_json(&taints));
            }
            if n.user.unschedulable {
                o = o.b("unschedulable", true);
            }
            o.finish()
        })
        .raw(
            "status",
            &Obj::new()
                .raw(
                    "capacity",
                    &Obj::new()
                        .s("cpu", &n.cpus.to_string())
                        .s("memory", &format!("{}Mi", n.mem_mb))
                        // 任务槽数：能同时跑几个普通 Pod（服务型 Pod 不占槽）
                        .s("pods", &n.slots.max(1).to_string())
                        .s("ephemeral-storage", &format!("{}Mi", n.disk_mb))
                        .raw_items(
                            n.user
                                .extended
                                .iter()
                                .map(|(k, v)| (k.clone(), crate::json::esc(&v.to_string()))),
                        )
                        .finish(),
                )
                // 可分配：CPU 按核数，内存按节点当前上报的空闲内存（调度器用的就是它）
                .raw(
                    "allocatable",
                    &Obj::new()
                        .s("cpu", &n.cpus.to_string())
                        .s("memory", &format!("{}Mi", n.free_mb))
                        .s("pods", &n.slots.max(1).to_string())
                        .raw_items(
                            n.user
                                .extended
                                .iter()
                                .map(|(k, v)| (k.clone(), crate::json::esc(&v.to_string()))),
                        )
                        .finish(),
                )
                .raw(
                    "conditions",
                    &format!(
                        "[{},{}]",
                        Obj::new()
                            .s("type", "MemoryPressure")
                            .s("status", if n.mem_pressure { "True" } else { "False" })
                            .s(
                                "reason",
                                if n.mem_pressure {
                                    "NodeHasInsufficientMemory"
                                } else {
                                    "NodeHasSufficientMemory"
                                }
                            )
                            .finish(),
                        Obj::new()
                            .s("type", "Ready")
                            .s("status", if ready { "True" } else { "False" })
                            .s("reason", n.status())
                            .s(
                                "lastHeartbeatTime",
                                &rfc3339(
                                    unix_now().saturating_sub(n.last_seen.elapsed().as_secs())
                                ),
                            )
                            .s("lastTransitionTime", &rfc3339(n.joined))
                            .finish()
                    ),
                )
                .raw("addresses", &{
                    let mut a = vec![Obj::new()
                        .s("type", "Hostname")
                        .s("address", &n.name)
                        .finish()];
                    if let Some(ip) = &n.ip {
                        a.insert(
                            0,
                            Obj::new().s("type", "InternalIP").s("address", ip).finish(),
                        );
                    }
                    json::arr(a)
                })
                .raw(
                    "nodeInfo",
                    &Obj::new()
                        .s("kernelVersion", &format!("ak-kernel {}", n.version))
                        .s("vmx", &n.vmx)
                        .b("nested", n.nested)
                        .s("virt", &n.virt)
                        .s("l2", &n.l2)
                        .raw("agentCaps", &json::str_arr(&n.caps))
                        .n("hooks", n.hooks)
                        .finish(),
                )
                .raw(
                    "running",
                    &n.running
                        .first()
                        .map(|t| t.to_string())
                        .unwrap_or("null".into()),
                )
                .n("taskSlots", n.slots)
                .finish(),
        )
        .finish()
}

pub fn job_json(j: &Job) -> String {
    Obj::new()
        .s("apiVersion", "batch/v1")
        .s("kind", "Job")
        .raw("metadata", &meta_json(&j.meta, j.created))
        .raw(
            "spec",
            &j.ext
                .spec_fields(
                    Obj::new()
                        .n("completions", j.completions)
                        .n("parallelism", j.parallelism)
                        .n("backoffLimit", j.backoff_limit)
                        .raw("selector", &crate::jobx::selector_json(j)),
                )
                .raw("template", &template_json(&j.template))
                .finish(),
        )
        .raw(
            "status",
            &j.ext
                .status_fields(
                    Obj::new()
                        .n("active", j.active)
                        .n("succeeded", j.succeeded)
                        .n("failed", j.failed)
                        .opt_s("condition", j.condition),
                )
                .raw(
                    "completionTime",
                    &j.completion_time
                        .map(|x| esc(&rfc3339(x)))
                        .unwrap_or("null".into()),
                )
                .finish(),
        )
        .finish()
}

pub fn deployment_json(d: &Deployment, ok: u64, failed: u64) -> String {
    Obj::new()
        .s("apiVersion", "apps/v1")
        .s("kind", "Deployment")
        .raw(
            "metadata",
            &{
                let m = meta_json(&d.meta, d.created);
                format!("{{\"generation\":{},{}", d.revision, &m[1..])
            },
        )
        .raw(
            "spec",
            &Obj::new()
                .n("replicas", d.replicas)
                .raw(
                    "selector",
                    &Obj::new()
                        .raw("matchLabels", &labels_json(&d.template.labels))
                        .finish(),
                )
                .raw("strategy", &d.strategy.json())
                .n("minReadySeconds", d.strategy.min_ready)
                .n("progressDeadlineSeconds", d.strategy.progress_deadline)
                .b("paused", d.paused)
                .raw("template", &template_json(d.pending.as_ref().unwrap_or(&d.template)))
                .finish(),
        )
        .raw(
            "status",
            &Obj::new()
                .n("revision", d.revision)
                .s("templateHash", &d.template.hash())
                .n("replicas", d.active)
                .n("readyReplicas", d.running)
                .n("updatedReplicas", d.updated)
                .n("availableReplicas", d.available)
                .n("unavailableReplicas", d.replicas.saturating_sub(d.available))
                .n("observedGeneration", d.observed)
                .raw("conditions", &{
                    let done = rollout_complete(d);
                    format!(
                        r#"[{{"type":"Available","status":"{}","reason":"{}"}},{{"type":"Progressing","status":"{}","reason":"{}","message":"{}"}}]"#,
                        if d.available + 1 > d.replicas.saturating_sub(d.strategy.limits(d.replicas).map(|x| x.1).unwrap_or(0)) { "True" } else { "False" },
                        if d.available >= d.replicas { "MinimumReplicasAvailable" } else { "MinimumReplicasUnavailable" },
                        if d.deadline_exceeded && !done { "False" } else { "True" },
                        if d.paused { "DeploymentPaused" } else if done { "NewReplicaSetAvailable" } else if d.deadline_exceeded { "ProgressDeadlineExceeded" } else { "ReplicaSetUpdated" },
                        if d.deadline_exceeded && !done { format!("deployment has exceeded its progress deadline ({}s)", d.strategy.progress_deadline) } else { String::new() }
                    )
                })
                .n("completedRuns", ok)
                .n("failedRuns", failed)
                .b("rolloutComplete", rollout_complete(d))
                .finish(),
        )
        .finish()
}

/// 所有活跃副本都来自当前模板。
pub fn rollout_complete(d: &Deployment) -> bool {
    d.observed == d.revision
        && d.updated >= d.replicas
        && d.active == d.updated
        && d.available >= d.replicas
}

pub fn configmap_json(c: &ConfigMap) -> String {
    let mut data = Obj::new();
    for (k, v) in &c.data {
        data = data.s(k, v);
    }
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "ConfigMap")
        .raw("metadata", &meta_json(&c.meta, c.created))
        .raw("data", &data.finish())
        .finish()
}

pub fn secret_json(c: &Secret) -> String {
    let mut data = Obj::new();
    for (k, v) in &c.data {
        data = data.s(k, &json::b64_encode(v.as_bytes()));
    }
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Secret")
        .s("type", &c.kind)
        .raw("metadata", &meta_json(&c.meta, c.created))
        .raw("data", &data.finish())
        .finish()
}

pub fn selects(selector: &[(String, String)], labels: &[(String, String)]) -> bool {
    !selector.is_empty() && selector.iter().all(|kv| labels.contains(kv))
}

/// `spec.type` / `spec.externalName`：(ExternalName 的目标, 选择器是否必填)。
/// 只支持 ClusterIP（含无头）和 ExternalName；NodePort / LoadBalancer 明确拒绝。
pub fn service_type(j: &Json) -> Result<Option<String>, String> {
    let ty = j
        .at(&["spec", "type"])
        .and_then(Json::str)
        .unwrap_or("ClusterIP");
    match ty {
        // LoadBalancer 的地址由 akd 自带的负载均衡控制器分配（lb.rs）
        "ClusterIP" | "NodePort" | "LoadBalancer" => Ok(None),
        "ExternalName" => {
            let n = j
                .at(&["spec", "externalName"])
                .and_then(Json::str)
                .unwrap_or("")
                .trim_end_matches('.')
                .to_ascii_lowercase();
            let label_ok = |l: &str| {
                !l.is_empty()
                    && l.len() <= 63
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && !l.starts_with('-')
                    && !l.ends_with('-')
            };
            if n.is_empty() || n.len() > 253 || !n.split('.').all(label_ok) {
                return Err(format!(
                    "spec.externalName: Invalid value: {n:?}: must be a valid DNS name (RFC 1123)"
                ));
            }
            Ok(Some(n))
        }
        other => Err(format!(
            "spec.type: Unsupported value: {other:?}: supported values: \"ClusterIP\", \"ExternalName\", \"LoadBalancer\", \"NodePort\""
        )),
    }
}

/// `spec.type: NodePort`（LoadBalancer 也分节点端口，除非 `allocateLoadBalancerNodePorts: false`）。
pub fn is_node_port(j: &Json) -> bool {
    match j.at(&["spec", "type"]).and_then(Json::str) {
        Some("NodePort") => true,
        Some("LoadBalancer") => j
            .at(&["spec", "allocateLoadBalancerNodePorts"])
            .and_then(Json::bool)
            .unwrap_or(true),
        _ => false,
    }
}

/// 给 NodePort Service 的端口分配节点端口：清单里写了的检查范围和有没有被别的 Service 占着，
/// 没写的沿用旧对象同一个端口的（kubectl apply 的清单里通常不写），再没有就从 30000 起分一个空的。
/// 不是 NodePort 时清单里不能写 nodePort。
pub fn assign_node_ports(
    s: &State,
    key: &(String, String),
    node: bool,
    ports: &mut [ServicePort],
    old: Option<&[ServicePort]>,
) -> Result<(), String> {
    if !node {
        if let Some(i) = ports.iter().position(|p| p.node_port != 0) {
            return Err(format!(
                "spec.ports[{i}].nodePort: Forbidden: may not be used when `type` is 'ClusterIP'"
            ));
        }
        return Ok(());
    }
    // 同一个节点端口可以 TCP 和 UDP 各用一次（比如 DNS 的 53）
    let taken = |np: u64, proto: &str, me: &[ServicePort]| {
        s.services.iter().any(|(k, v)| {
            k != key
                && v.ports
                    .iter()
                    .any(|p| p.node_port == np && p.protocol == proto)
        }) || me
            .iter()
            .filter(|p| p.node_port == np && p.protocol == proto)
            .count()
            > 1
    };
    for i in 0..ports.len() {
        if ports[i].node_port == 0 {
            if let Some(o) = old.and_then(|o| o.iter().find(|o| o.port == ports[i].port)) {
                ports[i].node_port = o.node_port;
            }
        }
        if ports[i].node_port != 0 && taken(ports[i].node_port, &ports[i].protocol, ports) {
            return Err(format!(
                "spec.ports[{i}].nodePort: Invalid value: {}: provided port is already allocated",
                ports[i].node_port
            ));
        }
    }
    for i in 0..ports.len() {
        if ports[i].node_port == 0 {
            let proto = ports[i].protocol.clone();
            let free = crate::nodeport::RANGE
                .clone()
                .find(|np| {
                    !taken(*np, &proto, ports)
                        && !ports
                            .iter()
                            .any(|p| p.node_port == *np && p.protocol == proto)
                })
                .ok_or("no free node port in 30000-32767")?;
            ports[i].node_port = free;
        }
    }
    Ok(())
}

/// Service 的后端：模板标签匹配选择器的 Deployment（按名字排序）。
pub fn service_backends(s: &State, svc: &Service) -> Vec<String> {
    if svc.external_name.is_some() || svc.selector.is_empty() {
        return Vec::new();
    }
    s.deployments
        .values()
        .filter(|d| {
            d.meta.namespace == svc.meta.namespace && selects(&svc.selector, &d.template.labels)
        })
        .map(|d| d.meta.name.clone())
        .collect()
}

pub fn service_json(s: &State, svc: &Service) -> String {
    let mut sel = Obj::new();
    for (k, v) in &svc.selector {
        sel = sel.s(k, v);
    }
    let backends = service_backends(s, svc);
    let inflight = s.calls.keys().filter(|id| {
        s.tasks
            .get(id)
            .map(|t| t.meta.owner.as_ref() == Some(&("Service".to_string(), svc.meta.name.clone())))
            .unwrap_or(false)
    });
    let spec = Obj::new()
        .raw("selector", &sel.finish())
        .s(
            "type",
            if svc.external_name.is_some() {
                "ExternalName"
            } else if svc.lb.is_some() {
                "LoadBalancer"
            } else if svc.node_port {
                "NodePort"
            } else {
                "ClusterIP"
            },
        )
        .raw(
            "clusterIP",
            &if svc.external_name.is_some() {
                "null".to_string()
            } else {
                json::esc(svc.cluster_ip.as_deref().unwrap_or("None"))
            },
        )
        .raw(
            "externalName",
            &svc.external_name
                .as_deref()
                .map(json::esc)
                .unwrap_or("null".into()),
        )
        .raw(
            "clusterIPs",
            &json::str_arr(&crate::dualstack::cluster_ips(svc)),
        )
        .raw("ports", &service_ports_json(&svc.ports));
    let spec = crate::svcaff::spec_fields(spec, &svc.aff);
    let spec = crate::svcaff::node_port_fields(spec, &svc.aff, svc.node_port, svc.lb.is_some());
    let spec = crate::dualstack::spec_fields(spec, svc);
    let spec = match &svc.lb {
        Some(l) => crate::lb::spec_fields(spec, l),
        None => spec,
    };
    let status = match &svc.lb {
        Some(l) => Obj::new().raw("loadBalancer", &crate::lb::status_json(l)),
        None => Obj::new(),
    };
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Service")
        .raw("metadata", &meta_json(&svc.meta, svc.created))
        .raw("spec", &spec.finish())
        .raw(
            "status",
            &status
                .raw("backends", &json::str_arr(&backends))
                .n("inflight", inflight.count())
                .n("callsSucceeded", svc.calls_ok)
                .n("callsFailed", svc.calls_failed)
                .finish(),
        )
        .finish()
}

/// 处理任务发起的 `call`：用后端 Deployment 的模板起一个一次性 Pod，请求放在 REQUEST 环境变量里。
pub fn start_call(
    s: &mut State,
    ns: &str,
    svc_name: &str,
    request: &str,
    caller_node: &str,
    caller_task: u64,
) -> Result<u64, String> {
    start_call_with(s, ns, svc_name, request, caller_node, caller_task, &[])
}

/// 同上，再给处理请求的 Pod 加几个环境变量（`http` 工具的 `REQUEST_METHOD`、`REQUEST_PATH`）。
pub fn start_call_with(
    s: &mut State,
    ns: &str,
    svc_name: &str,
    request: &str,
    caller_node: &str,
    caller_task: u64,
    extra: &[(String, String)],
) -> Result<u64, String> {
    let key = (ns.to_string(), svc_name.to_string());
    let svc = s
        .services
        .get(&key)
        .ok_or_else(|| format!("service \"{svc_name}\" not found in namespace {ns}"))?
        .clone();
    let backend = service_backends(s, &svc)
        .into_iter()
        .next()
        .ok_or_else(|| format!("service \"{svc_name}\" has no backends"))?;
    let tmpl = s.deployments[&(ns.to_string(), backend.clone())]
        .template
        .clone();
    let seq = {
        let sv = s.services.get_mut(&key).unwrap();
        sv.seq += 1;
        sv.seq
    };
    let mut spec = tmpl.spec.clone();
    // 按请求起的一次性 Pod 不是服务型 Pod：处理完这个请求就结束，不占端口
    spec.ports.clear();
    spec.env.push(EnvVar::Value {
        name: "REQUEST".into(),
        value: request.into(),
    });
    spec.env.push(EnvVar::Value {
        name: "CALLER".into(),
        value: format!("{caller_node}/task-{caller_task}"),
    });
    for (k, v) in extra {
        spec.env.push(EnvVar::Value {
            name: k.clone(),
            value: v.clone(),
        });
    }
    let mut labels = tmpl.labels.clone();
    labels.push(("service-name".into(), svc_name.into()));
    let meta = Meta {
        name: format!("{svc_name}-call-{seq}"),
        namespace: ns.into(),
        labels,
        owner: Some(("Service".into(), svc_name.into())),
        ..Default::default()
    };
    let id = s
        .create_pod(meta, spec)
        .map_err(|e| e.trim_start_matches("FORBIDDEN:").to_string())?;
    // 调用方是任务里的一条线（`par`、并行的工具调用）：回答时带上 `lane=`
    crate::lanes::remember(format!("call:{id}"));
    s.calls.insert(
        id,
        crate::state::Call {
            node: caller_node.into(),
            task: caller_task,
            http: false,
            waiter: None,
        },
    );
    s.event(
        caller_node,
        &format!("task:{caller_task}"),
        "service.call",
        &format!("{ns}/{svc_name} -> {backend} (pod task {id})"),
    );
    Ok(id)
}

pub fn list_json(kind: &str, api: &str, items: Vec<String>) -> String {
    format!(
        r#"{{"apiVersion":{},"kind":{},"items":{}}}"#,
        esc(api),
        esc(kind),
        json::arr(items)
    )
}

// ------------------------------------------------------------------ 环境变量

fn lookup<'a>(s: &'a State, ns: &str, secret: bool, name: &str) -> Option<&'a [(String, String)]> {
    let key = (ns.to_string(), name.to_string());
    if secret {
        s.secrets.get(&key).map(|x| x.data.as_slice())
    } else {
        s.configmaps.get(&key).map(|x| x.data.as_slice())
    }
}

/// 把 Pod 的 env / envFrom 解析成键值对。引用的 ConfigMap/Secret 不存在且未标 optional 时返回错误，
/// Pod 会停在 Pending（对应 k8s 的 CreateContainerConfigError）。
pub fn resolve_env(s: &State, ns: &str, env: &[EnvVar]) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    fn put(out: &mut Vec<(String, String)>, k: String, v: String) {
        if let Some(slot) = out.iter_mut().find(|(kk, _)| *kk == k) {
            slot.1 = v;
        } else {
            out.push((k, v));
        }
    }
    let what = |secret: bool| if secret { "secret" } else { "configmap" };
    // envFrom 先展开，env 覆盖同名变量（与 k8s 一致）
    for e in env {
        if let EnvVar::All {
            secret,
            source,
            prefix,
            optional,
        } = e
        {
            match lookup(s, ns, *secret, source) {
                Some(data) => {
                    for (k, v) in data {
                        put(&mut out, format!("{prefix}{k}"), v.clone());
                    }
                }
                None if *optional => {}
                None => return Err(format!("{} \"{source}\" not found", what(*secret))),
            }
        }
    }
    for e in env {
        match e {
            EnvVar::Value { name, value } => put(&mut out, name.clone(), value.clone()),
            EnvVar::KeyRef {
                name,
                secret,
                source,
                key,
                optional,
            } => {
                match lookup(s, ns, *secret, source).and_then(|d| d.iter().find(|(k, _)| k == key))
                {
                    Some((_, v)) => put(&mut out, name.clone(), v.clone()),
                    None if *optional => {}
                    None => {
                        return Err(format!(
                            "{} \"{source}\" has no key \"{key}\"",
                            what(*secret)
                        ))
                    }
                }
            }
            EnvVar::All { .. } => {}
        }
    }
    Ok(out)
}

/// RUN 消息里 env 字段的明文（之后整体十六进制编码）。
pub fn env_wire(env: &[(String, String)]) -> String {
    env.iter()
        .map(|(k, v)| format!("{k}={}\n", v.replace('\n', "\\n")))
        .collect()
}

// ------------------------------------------------------------------ 控制器

pub fn owned<'a>(
    s: &'a State,
    ns: &'a str,
    kind: &'a str,
    name: &'a str,
) -> impl Iterator<Item = &'a Task> + 'a {
    // 按属主的 uid 认：删掉重建的同名属主不认领旧属主的 Pod（属主已经不在了时只按名字）
    let owner_uid = crate::uid::of(s, kind, ns, name);
    s.tasks.values().filter(move |t| {
        t.meta.namespace == ns
            && t.meta
                .owner
                .as_ref()
                .map(|(k, n)| k == kind && n == name)
                .unwrap_or(false)
            && (t.meta.owner_uid.is_empty()
                || owner_uid.as_deref().is_none_or(|u| u == t.meta.owner_uid))
    })
}

fn label<'a>(t: &'a Task, k: &str) -> Option<&'a str> {
    t.meta
        .labels
        .iter()
        .find(|(kk, _)| kk == k)
        .map(|(_, v)| v.as_str())
}

fn spawn_pod(
    s: &mut State,
    owner_kind: &str,
    ns: &str,
    owner: &str,
    seq: u64,
    t: &PodTemplate,
    extra: &[(String, String)],
) {
    let mut labels = t.labels.clone();
    labels.push((format!("{}-name", owner_kind.to_lowercase()), owner.into()));
    labels.extend_from_slice(extra);
    let meta = Meta {
        name: format!("{owner}-{seq}"),
        namespace: ns.into(),
        labels,
        owner: Some((owner_kind.into(), owner.into())),
        ..Default::default()
    };
    let name = meta.name.clone();
    if s.create_pod(meta, t.spec.clone()).is_ok() {
        set_template_annotations(s, ns, &name, t);
    }
}

/// 一轮调和（reconcile）：让 Job / Deployment 的实际状态向期望状态收敛。
pub fn reconcile(s: &mut State) {
    // 先绑定卷，Pod 才能调度
    crate::storage::reconcile(s);
    // 探针、优雅终止
    crate::lifecycle::tick(s);
    // CronJob 先建 Job，再由 Job 控制器在同一轮里起 Pod
    crate::workloads::reconcile(s);
    reconcile_jobs(s);
    reconcile_deployments(s);
    reconcile_services(s);
    // LoadBalancer Service 的外部地址
    crate::lb::reconcile(s);
    crate::netpol::refresh(s);
    // 这一轮控制器建的对象：分配 uid、记下属主的 uid
    crate::uid::ensure(s);
}

/// 回收 Service 调用留下的已结束 Pod（每个 Service 保留最近几个），并累计调用统计。
fn reconcile_services(s: &mut State) {
    let keys: Vec<_> = s.services.keys().cloned().collect();
    for key in keys {
        let finished: Vec<(u64, Phase)> = owned(s, &key.0, "Service", &key.1)
            .filter(|t| t.phase.finished())
            .map(|t| (t.id, t.phase))
            .collect();
        if finished.len() > KEEP_FINISHED {
            for (id, phase) in finished.iter().take(finished.len() - KEEP_FINISHED) {
                s.tasks.remove(id);
                let sv = s.services.get_mut(&key).unwrap();
                if *phase == Phase::Succeeded {
                    sv.calls_ok += 1;
                } else {
                    sv.calls_failed += 1;
                }
            }
        }
    }
}

fn reconcile_jobs(s: &mut State) {
    crate::jobx::reconcile(s);
}

fn reconcile_deployments(s: &mut State) {
    reconcile_sets(s, "Deployment");
    reconcile_sets(s, "ReplicaSet");
}

/// Deployment 和单独创建的 ReplicaSet 的 Pod 存在各自的表里。
pub fn sets<'a>(
    s: &'a State,
    kind: &str,
) -> &'a std::collections::BTreeMap<(String, String), Deployment> {
    if kind == "ReplicaSet" {
        &s.replicasets
    } else {
        &s.deployments
    }
}

pub fn sets_mut<'a>(
    s: &'a mut State,
    kind: &str,
) -> &'a mut crate::track::Tracked<(String, String), Deployment> {
    if kind == "ReplicaSet" {
        &mut s.replicasets
    } else {
        &mut s.deployments
    }
}

/// 服务型 Pod 跑起来（SERVING）并且已经跑了 `min_ready` 秒（minReadySeconds）。
fn ready_for(s: &State, id: u64, min_ready: u64) -> bool {
    s.tasks.get(&id).is_some_and(|t| {
        t.reason.is_empty()
            && crate::lifecycle::ready(t)
            && t.started
                .is_some_and(|st| unix_now().saturating_sub(st) >= min_ready)
    })
}

/// Deployment：模板一变就滚动更新。ReplicaSet：和 k8s 一样只保证副本数，改模板不影响已有的 Pod。
fn reconcile_sets(s: &mut State, kind: &str) {
    let rolling = kind == "Deployment";
    let dep_keys: Vec<_> = sets(s, kind).keys().cloned().collect();
    for key in dep_keys {
        let (ns, name) = &key;
        let (hash, replicas, tmpl, revision, strategy) = {
            let d = &sets(s, kind)[&key];
            (
                d.template.hash(),
                d.replicas as usize,
                d.template.clone(),
                d.revision,
                d.strategy.clone(),
            )
        };
        let mut current: Vec<(u64, Phase)> = Vec::new(); // 当前模板、未结束
        let mut old: Vec<(u64, Phase)> = Vec::new(); // 旧模板、未结束
        let mut finished: Vec<(u64, Phase)> = Vec::new();
        for t in owned(s, ns, kind, name) {
            if t.phase.finished() {
                finished.push((t.id, t.phase));
            } else if !rolling || label(t, "pod-template-hash") == Some(hash.as_str()) {
                current.push((t.id, t.phase));
            } else {
                old.push((t.id, t.phase));
            }
        }
        // 滚动更新：旧模板中还没开始跑的 Pod 直接替换；正在跑的循环型 Pod 让它跑完（Agent 循环天然是短命的）。
        // 服务型 Pod 一直 Running，按 maxSurge / maxUnavailable 一批批换掉（Recreate：先全部删掉）。
        for (id, p) in old.clone() {
            if p == Phase::Pending {
                s.delete_pod(id);
                old.retain(|(x, _)| *x != id);
            }
        }
        let serving =
            |s: &State, id: u64| s.tasks.get(&id).is_some_and(|t| !t.spec.ports.is_empty());
        let (surge, max_unavail) = strategy.limits(replicas as u64).unwrap_or((1, 0));
        if rolling && strategy.recreate {
            for (id, _) in old.clone() {
                if serving(s, id) {
                    s.delete_pod(id);
                    old.retain(|(x, _)| *x != id);
                }
            }
        } else if rolling && !old.is_empty() {
            // 可用的 = Running 且没出错；保证至少 replicas - maxUnavailable 个可用
            let avail = |s: &State, v: &[(u64, Phase)]| {
                v.iter()
                    .filter(|(id, p)| *p == Phase::Running && ready_for(s, *id, strategy.min_ready))
                    .count()
            };
            let min_avail = replicas.saturating_sub(max_unavail as usize);
            let total_avail = avail(s, &current) + avail(s, &old);
            let mut can_remove = total_avail.saturating_sub(min_avail);
            for (id, p) in old.clone() {
                if can_remove == 0 {
                    break;
                }
                if serving(s, id) && p == Phase::Running {
                    s.delete_pod(id);
                    old.retain(|(x, _)| *x != id);
                    can_remove -= 1;
                }
            }
        }
        // 缩容：先删还没开始跑的新 Pod
        if current.len() > replicas {
            let mut excess = current.len() - replicas;
            let pending: Vec<u64> = current
                .iter()
                .rev()
                .filter(|(_, p)| *p == Phase::Pending)
                .map(|(id, _)| *id)
                .collect();
            for id in pending {
                if excess == 0 {
                    break;
                }
                s.delete_pod(id);
                current.retain(|(a, _)| *a != id);
                excess -= 1;
            }
            // 服务型 Pod 一直 Running、不会自己结束：还多的话删掉正在服务的（新建的先删）
            let surplus: Vec<u64> = current
                .iter()
                .rev()
                .filter(|(id, p)| *p == Phase::Running && serving(s, *id))
                .map(|(id, _)| *id)
                .collect();
            for id in surplus {
                if excess == 0 {
                    break;
                }
                s.delete_pod(id);
                current.retain(|(a, _)| *a != id);
                excess -= 1;
            }
        }
        // 回收旧的已结束 Pod
        if finished.len() > KEEP_FINISHED {
            let drop_n = finished.len() - KEEP_FINISHED;
            for (id, phase) in finished.iter().take(drop_n) {
                s.tasks.remove(id);
                let d = sets_mut(s, kind).get_mut(&key).unwrap();
                if *phase == Phase::Succeeded {
                    d.gc_succeeded += 1;
                } else {
                    d.gc_failed += 1;
                }
            }
        }
        let mut spawn = replicas.saturating_sub(current.len());
        if rolling && old.iter().any(|(id, _)| serving(s, *id)) {
            // 新旧加起来不超过 replicas + maxSurge（Recreate：旧的没删完不建新的）
            let cap = if strategy.recreate {
                replicas
            } else {
                replicas + surge as usize
            };
            spawn = spawn.min(cap.saturating_sub(current.len() + old.len()));
        }
        let any_serving = !tmpl.spec.ports.is_empty()
            || current
                .iter()
                .chain(old.iter())
                .any(|(id, _)| serving(s, *id));
        let available = if any_serving {
            current
                .iter()
                .chain(old.iter())
                .filter(|(id, p)| *p == Phase::Running && ready_for(s, *id, strategy.min_ready))
                .count()
        } else {
            // 循环型 Pod：一轮跑完就结束、马上补一个，活跃的副本都算可用
            current.len() + spawn + old.len()
        };
        let d = sets_mut(s, kind).get_mut(&key).unwrap();
        d.available = available as u64;
        d.observed = revision;
        d.updated = (current.len() + spawn) as u64;
        d.active = (current.len() + spawn + old.len()) as u64;
        // progressDeadlineSeconds：revision、新 Pod 数或可用数有变化就算有进展
        let now = unix_now();
        let mark = (revision, d.updated, d.available);
        if (d.progress.0, d.progress.1, d.progress.2) != mark || d.progress.3 == 0 || d.paused {
            d.progress = (mark.0, mark.1, mark.2, now);
            d.deadline_exceeded = false;
        } else if !rollout_complete(d)
            && strategy.progress_deadline > 0
            && now.saturating_sub(d.progress.3) > strategy.progress_deadline
        {
            d.deadline_exceeded = true;
        }
        d.running = current
            .iter()
            .chain(old.iter())
            .filter(|(_, p)| *p == Phase::Running)
            .count() as u64;
        let mut extra = vec![("pod-template-hash".to_string(), hash.clone())];
        if rolling {
            extra.push((
                "deployment.kubernetes.io/revision".to_string(),
                revision.to_string(),
            ));
        }
        for _ in 0..spawn {
            let d = sets_mut(s, kind).get_mut(&key).unwrap();
            d.seq += 1;
            let seq = d.seq;
            spawn_pod(s, kind, ns, name, seq, &tmpl, &extra);
        }
    }
}

pub fn deployment_counts(s: &State, d: &Deployment) -> (u64, u64) {
    set_counts(s, "Deployment", d)
}

pub fn set_counts(s: &State, kind: &str, d: &Deployment) -> (u64, u64) {
    let mut ok = d.gc_succeeded;
    let mut failed = d.gc_failed;
    for t in owned(s, &d.meta.namespace, kind, &d.meta.name) {
        match t.phase {
            Phase::Succeeded => ok += 1,
            Phase::Failed => failed += 1,
            _ => {}
        }
    }
    (ok, failed)
}

pub fn cascade_delete(s: &mut State, ns: &str, kind: &str, name: &str) {
    let ids: Vec<u64> = owned(s, ns, kind, name).map(|t| t.id).collect();
    for id in ids {
        s.delete_pod(id);
    }
}
