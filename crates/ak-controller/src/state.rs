//! 集群状态：节点、任务、Hook、事件。
use crate::json::{self, Obj};
use crate::track::Tracked;
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NODE_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_ATTEMPTS: u32 = 3;
/// 控制面重启或切换主副本后，等节点重新注册、报告手上 Pod 的宽限期
pub const ADOPT_GRACE: std::time::Duration = std::time::Duration::from_secs(20);
/// 节点连接断了以后等它重连的宽限期（重连时报告了的 Pod 不重跑）
pub const RECONNECT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_EVENTS: usize = 10_000;

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug)]
pub struct Node {
    pub name: String,
    pub cpus: u32,
    pub mem_mb: u64,
    pub vmx: String,
    pub nested: bool,
    /// vmx / svm / none
    pub virt: String,
    /// 节点启动时 L2 guest 自检：pass / fail / skip
    pub l2: String,
    /// 节点上报的 IPv4 地址（有网卡的内核节点）
    pub ip: Option<String>,
    pub caps: Vec<String>,
    pub version: String,
    pub free_mb: u64,
    pub done: u64,
    pub hooks: u64,
    pub conn: u64,
    pub connected: bool,
    pub last_seen: Instant,
    /// 正在跑的普通 Pod（各占一个任务槽；服务型 Pod 不占槽）
    pub running: Vec<u64>,
    /// 任务槽数（HELLO 的 `slots=`，老节点不报时是 1）：节点能同时跑几个普通 Pod
    pub slots: u32,
    pub tx: Option<Sender<String>>,
    pub assigned: u64,
    /// 节点注册的时间（unix 秒）
    pub joined: u64,
    /// Pod 网络：`l2`（内核接在 akd 的二层网段上）或 `host`（模拟节点）
    /// 节点本地磁盘（MiB，0 表示没有）：hostPath 和 local 卷只能用在有磁盘的节点上
    pub disk_mb: u64,
    /// 节点开机时找到的设备（HELLO 的 `dev=`）：标签 `ak.agent/dev.<名字>=true`
    pub devices: Vec<String>,
    /// 节点在心跳里报告内存紧张（`pressure=1`）：MemoryPressure 条件为真，调度器不再往这里放 Pod
    pub mem_pressure: bool,
    /// 节点内核的能力（HELLO 的 `feat=`，比如 `usermode`）：标签 `ak.agent/feat.<名字>=true`
    pub features: Vec<String>,
    pub podnet: Option<String>,
    /// 控制面分配的 Pod 网络地址
    pub pod_ip: Option<String>,
    /// 经 API 改的部分：用户加的标签、污点、cordon（见 `placement.rs`）
    pub user: crate::placement::NodeUser,
}

impl Node {
    /// 不连节点的拷贝（dryRun 的副本用：往这里发的消息都丢掉）
    pub fn detached(&self) -> Node {
        Node {
            name: self.name.clone(),
            cpus: self.cpus,
            mem_mb: self.mem_mb,
            vmx: self.vmx.clone(),
            nested: self.nested,
            virt: self.virt.clone(),
            l2: self.l2.clone(),
            ip: self.ip.clone(),
            caps: self.caps.clone(),
            version: self.version.clone(),
            free_mb: self.free_mb,
            done: self.done,
            hooks: self.hooks,
            conn: self.conn,
            connected: self.connected,
            last_seen: self.last_seen,
            running: self.running.clone(),
            slots: self.slots,
            tx: None,
            assigned: self.assigned,
            joined: self.joined,
            disk_mb: self.disk_mb,
            devices: self.devices.clone(),
            mem_pressure: self.mem_pressure,
            features: self.features.clone(),
            podnet: self.podnet.clone(),
            pod_ip: self.pod_ip.clone(),
            user: self.user.clone(),
        }
    }
    pub fn ready(&self) -> bool {
        self.connected && self.last_seen.elapsed() < NODE_TIMEOUT
    }
    pub fn send(&self, line: String) -> bool {
        // 正在处理一个任务的某条线（`lane=`）的请求时，当场发出的回答带上同一个 `lane=`（lanes.rs）
        let line = crate::lanes::tag_current(line);
        self.tx
            .as_ref()
            .map(|t| t.send(line).is_ok())
            .unwrap_or(false)
    }
    pub fn status(&self) -> &'static str {
        if !self.connected {
            "Disconnected"
        } else if !self.ready() {
            "NotReady"
        } else if self.running.len() >= self.slots.max(1) as usize {
            "Busy"
        } else {
            "Ready"
        }
    }
    pub fn to_json(&self) -> String {
        Obj::new()
            .s("name", &self.name)
            .s("status", self.status())
            .n("cpus", self.cpus)
            .n("mem_mb", self.mem_mb)
            .n("free_mb", self.free_mb)
            .s("vmx", &self.vmx)
            .b("nested", self.nested)
            .s("virt", &self.virt)
            .s("l2", &self.l2)
            .raw("caps", &json::str_arr(&self.caps))
            .n("tasks_done", self.done)
            .n("hooks", self.hooks)
            .raw(
                "running",
                &self
                    .running
                    .first()
                    .map(|t| t.to_string())
                    .unwrap_or("null".into()),
            )
            .raw(
                "running_tasks",
                &format!(
                    "[{}]",
                    self.running
                        .iter()
                        .map(|t| t.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            )
            .n("slots", self.slots)
            .n("last_seen_secs", self.last_seen.elapsed().as_secs())
            .s("version", &self.version)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Pending,
    Running,
    Succeeded,
    Failed,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Pending => "Pending",
            Phase::Running => "Running",
            Phase::Succeeded => "Succeeded",
            Phase::Failed => "Failed",
        }
    }
    pub fn finished(self) -> bool {
        matches!(self, Phase::Succeeded | Phase::Failed)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NamespaceObj {
    pub labels: Vec<(String, String)>,
    pub created: u64,
    /// metadata.uid（显式建的命名空间创建时分配；隐含的命名空间见 `uid::namespace`）
    pub uid: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskSpec {
    pub src: String,
    /// `binary`：Pod 里一个 ELF 程序的路径（在某个卷里）；有它时跑用户态程序，不跑 `program`
    pub binary: Option<String>,
    /// `args`：用户态程序的参数（argv[1..]）
    pub args: Vec<String>,
    /// `securityContext.runAsUser` / `runAsGroup`（Pod 级或 containers[0] 的）：节点磁盘上的文件按它检查权限
    pub run_as: Option<(u32, u32)>,
    pub fuel: u64,
    pub caps: Vec<String>,
    pub require_vmx: bool,
    pub node: Option<String>,
    /// `nodeSelector` 里除 `vmx`、`kubernetes.io/hostname` 以外的键值，按节点标签精确匹配
    pub selector: Vec<(String, String)>,
    /// `runtimeClassName`：`l2` 表示任务要放进节点内核的 L2 guest 里执行
    pub runtime: Option<String>,
    /// `serviceAccountName`（None 即 `default`）
    pub service_account: Option<String>,
    /// `automountServiceAccountToken`（Pod 上写的；None 时看 ServiceAccount 的，都没写就挂）
    pub automount: Option<bool>,
    /// Pod 的环境变量来源，绑定到节点时解析（见 `k8s::resolve_env`）
    pub env: Vec<EnvVar>,
    /// `volumes`
    pub volumes: Vec<crate::storage::Volume>,
    /// `volumeMounts`（写在 spec 下或 containers[0] 下）
    pub mounts: Vec<crate::storage::Mount>,
    /// `resources.requests` / `resources.limits`
    pub resources: crate::resources::Resources,
    /// `ports[].containerPort`：写了就是服务型 Pod（一直 Running，在 Pod 网络上接请求）
    pub ports: Vec<u16>,
    /// 不按 HTTP 收请求的端口和它们的名字（Istio 那样按端口名约定协议）：`tcp` / `tcp-…` 是原始 TCP
    /// （读到对方关闭写方向或停顿，整段字节是请求，输出原样写回），`line` / `line-…` 是按行的交互式 TCP
    pub raw_ports: Vec<(u16, String)>,
    /// `protocol: UDP` 的端口：每个数据报跑一次程序，输出作为一个数据报回给发送方
    pub udp_ports: Vec<u16>,
    /// `stdin: true`：程序的 `stdin@` 等 `kubectl attach -i` / `exec -i` 送来的输入（不写时读到结束）
    pub stdin: bool,
    /// `tty: true`：attach 时按终端处理（回显、行编辑、`\r\n`）
    pub tty: bool,
    /// `priorityClassName` 和准入时填上的 `priority`（见 `priority.rs`）
    pub priority_class: Option<String>,
    pub priority: i64,
    /// `preemptionPolicy: Never`：只排队、不抢占别的 Pod
    pub preempt_never: bool,
    pub tolerations: Vec<crate::placement::Toleration>,
    /// `affinity.nodeAffinity`
    pub affinity: crate::placement::Affinity,
    /// topologySpreadConstraints（见 `topology.rs`）
    pub spread: Vec<crate::topology::Spread>,
    /// `spec.agent`：预算、要人工批准的工具、检查点、记忆作用域、字符串上限（见 `governance.rs`）
    pub agent: crate::governance::AgentOpts,
    /// OCI 镜像的容器（没写 program / binary 时的 `containers[0].image`，见 `oci.rs`）
    pub image: Option<crate::oci::PodImage>,
    /// 探针、preStop / postStart、terminationGracePeriodSeconds（见 `lifecycle.rs`）
    pub life: crate::lifecycle::Spec,
    /// `schedulingGates[].name`：还有调度门时调度器不碰这个 Pod（门只能去掉，不能加）
    pub gates: Vec<String>,
    /// `spec.overhead`（RuntimeClass 准入时填上，见 `runtimeclass.rs`）
    pub overhead: Option<crate::runtimeclass::Overhead>,
    /// `runtimeClassName`（内置的 `l2` 不经 RuntimeClass 对象时是 None，名字在 `runtime` 里）
    pub runtime_class: Option<String>,
    /// 准入时从 RuntimeClass 查到的 handler（akd 的 `runtimeHandler` 字段；None 是还没准入）
    pub runtime_handler: Option<String>,
}

impl TaskSpec {
    /// 端口按什么收请求：`http`、`tcp`（原始 TCP）或 `line`（按行）。
    pub fn port_proto(&self, port: u16) -> &'static str {
        if self.udp_ports.contains(&port) {
            return "udp";
        }
        match self.raw_ports.iter().find(|(p, _)| *p == port) {
            Some((_, n)) if n == "line" || n.starts_with("line-") => "line",
            Some(_) => "tcp",
            None => "http",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EnvVar {
    /// `env: [{name, value}]`
    Value { name: String, value: String },
    /// `env: [{name, valueFrom: {configMapKeyRef|secretKeyRef: {name, key, optional}}}]`
    KeyRef {
        name: String,
        secret: bool,
        source: String,
        key: String,
        optional: bool,
    },
    /// `envFrom: [{configMapRef|secretRef: {name, optional}, prefix}]`
    All {
        secret: bool,
        source: String,
        prefix: String,
        optional: bool,
    },
}

/// k8s 风格的对象元数据。
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub name: String,
    pub namespace: String,
    pub labels: Vec<(String, String)>,
    /// 属主（kind, name），比如 ("Job", "crawl")
    pub owner: Option<(String, String)>,
    /// metadata.uid：创建时分配的随机 UUID，之后不变（见 `uid.rs`；新对象是空的，由 `uid::ensure` 填）
    pub uid: String,
    /// 属主的 uid（ownerReferences[].uid）；建对象时属主的 uid，删掉重建的同名属主不认
    pub owner_uid: String,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: u64,
    /// meta、spec、output 序列化起来贵，包一层记下“可能改了”（`fieldtrack.rs`）：读的时候就是 `Meta` /
    /// `TaskSpec` / `String`，提交时没改的不重新序列化
    pub meta: crate::fieldtrack::Tr<Meta>,
    pub spec: crate::fieldtrack::Tr<TaskSpec>,
    pub phase: Phase,
    pub node: Option<String>,
    pub attempts: u32,
    pub output: crate::fieldtrack::Tr<String>,
    pub fuel_used: u64,
    /// 用户态程序（`binary`）的退出码（RESULT 的 `code=`）；AgentScript 任务按成功/失败给 0/1
    pub exit_code: Option<i32>,
    pub reason: String,
    pub created: u64,
    pub finished: Option<u64>,
    /// 最近一次开始运行（绑定到节点）的时间
    pub started: Option<u64>,
    /// 绑定时节点的 IP（Pod 和节点共用网络，相当于 hostNetwork）
    pub host_ip: Option<String>,
    /// 服务型 Pod：Pod 网络上的地址（节点的 Pod IP）和处理过的请求数
    pub pod_ip: Option<String>,
    pub served: u64,
    pub serve_errors: u64,
    pub denied: u64,
    /// 上次下发给节点的 NetworkPolicy 来源白名单（变了才重发）
    pub policy_sent: Option<String>,
    /// 控制面重启或切换主副本后接手的 Running Pod：等节点重新注册时确认它还在跑，到这个时间还没确认就重排
    pub adopt_by: Option<std::time::Instant>,
    /// 上次为这个 Pod 发 FailedScheduling 事件的时间（每 10 秒最多一次，内容一样的由事件聚合计数）
    pub sched_event_at: Option<std::time::Instant>,
    /// 抢占后选中的节点（status.nominatedNodeName），等它空出来
    pub nominated: Option<String>,
    /// 探针结果、优雅终止（见 `lifecycle.rs`）
    pub life: crate::lifecycle::PodLife,
}

impl Task {
    pub fn to_json(&self, with_src: bool) -> String {
        let mut o = Obj::new()
            .n("id", self.id)
            .s("name", &self.meta.name)
            .s("namespace", &self.meta.namespace)
            .s("phase", self.phase.name())
            .opt_s("node", self.node.as_deref())
            .n("fuel", self.spec.fuel)
            .n("fuel_used", self.fuel_used)
            .raw(
                "exit_code",
                &self
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or("null".into()),
            )
            .raw("caps", &json::str_arr(&self.spec.caps))
            .b("require_vmx", self.spec.require_vmx)
            .n("attempts", self.attempts)
            .s("output", &self.output)
            .s("reason", &self.reason)
            .n("created", self.created)
            .raw(
                "finished",
                &self
                    .finished
                    .map(|t| t.to_string())
                    .unwrap_or("null".into()),
            );
        if with_src {
            o = o.s("program", &self.spec.src);
        }
        o.finish()
    }
}

#[derive(Debug, Clone)]
pub struct HookReg {
    pub id: u64,
    pub point: String,
    pub owner: String,
    /// 注册这个 Hook 的用户（认证过的身份；没开认证时是 anonymous）
    pub user: String,
    /// 只看这个命名空间（None 是全集群）
    pub ns: Option<String>,
    /// 签名用的密钥名（`--hook-keys` 里的），没签名是 None
    pub signer: Option<String>,
    pub caps: Vec<String>,
    pub src: String,
    /// 每个节点的安装结果：ok 或错误信息
    pub installed: BTreeMap<String, String>,
    /// 控制面上的点（admission、schedule）：编译好的程序
    pub prog: Option<ak_vm::Program>,
}

/// 注册一个 Hook 要的东西
#[derive(Debug, Clone, Default)]
pub struct NewHook {
    pub point: String,
    pub owner: String,
    pub user: String,
    pub ns: Option<String>,
    pub caps: Vec<String>,
    pub src: String,
    pub signer: Option<String>,
}

impl HookReg {
    /// 节点上的点才下发给节点
    pub fn on_nodes(&self) -> bool {
        !crate::governance::is_cp_point(&self.point)
    }
    pub fn line(&self) -> String {
        let caps = if self.caps.is_empty() {
            "-".to_string()
        } else {
            self.caps.join(",")
        };
        ak_proto::Line::new("HOOK")
            .num("id", self.id)
            .kv("point", &self.point)
            .kv("owner", &self.owner)
            .kv("caps", &caps)
            .kv("ns", self.ns.as_deref().unwrap_or("-"))
            .text("user", &self.user)
            .text("prog", &self.src)
            .finish()
    }
    pub fn to_json(&self) -> String {
        let inst = json::arr(
            self.installed
                .iter()
                .map(|(n, s)| Obj::new().s("node", n).s("status", s).finish()),
        );
        Obj::new()
            .n("id", self.id)
            .s("point", &self.point)
            .s("owner", &self.owner)
            .s("user", &self.user)
            .opt_s("namespace", self.ns.as_deref())
            .opt_s("signer", self.signer.as_deref())
            .b("verified", self.signer.is_some())
            .raw("caps", &json::str_arr(&self.caps))
            .s("program", &self.src)
            .raw("installed", &inst)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub seq: u64,
    pub ts: u64,
    pub node: String,
    pub source: String,
    pub point: String,
    pub text: String,
    /// 事件关于哪个对象（kubectl describe / get events 用）
    pub obj: Option<ObjRef>,
    /// 聚合：10 分钟内同一对象、同一来源、同样内容的事件合成一条，`count` 加一，
    /// `ts` 是最近一次，`first_ts` 是第一次；`id` 是第一次的序号（对象名用它，聚合后不变），
    /// `seq` 是最近一次的序号（resourceVersion 用它，watch 看到 MODIFIED）
    pub id: u64,
    pub count: u32,
    pub first_ts: u64,
}

/// 多久以内的重复事件合成一条（k8s 的 EventCorrelator 也是 10 分钟）。
const EVENT_AGGREGATE_SECS: u64 = 600;

/// 事件涉及的对象：kind、命名空间、名字、uid（和对象 metadata.uid 一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct ObjRef {
    pub kind: String,
    pub ns: String,
    pub name: String,
    pub uid: String,
}

impl ObjRef {
    pub fn pod(t: &Task) -> ObjRef {
        ObjRef {
            kind: "Pod".into(),
            ns: t.meta.namespace.clone(),
            name: t.meta.name.clone(),
            uid: t.meta.uid.clone(),
        }
    }
    /// 存储的对象：uid 是它现在的 metadata.uid
    pub fn of(s: &State, kind: &str, ns: &str, name: &str) -> ObjRef {
        ObjRef {
            kind: kind.into(),
            ns: ns.into(),
            name: name.into(),
            uid: crate::uid::of(s, kind, ns, name).unwrap_or_default(),
        }
    }
    pub fn node(name: &str) -> ObjRef {
        ObjRef {
            kind: "Node".into(),
            ns: String::new(),
            name: name.into(),
            uid: name.into(),
        }
    }
}

impl Event {
    pub fn to_json(&self) -> String {
        Obj::new()
            .n("seq", self.seq)
            .n("ts", self.ts)
            .s("node", &self.node)
            .s("source", &self.source)
            .s("point", &self.point)
            .s("text", &self.text)
            .n("count", self.count)
            .finish()
    }
}

/// 控制面经节点链路转给服务型 Pod 的一次请求，结果交给谁。
pub enum Invoke {
    /// 节点上的任务（http 工具）：回 `ANSWER`，text 是 "状态码\n响应体"
    Task { node: String, task: u64 },
    /// 集群外的调用方（services/proxy）
    Waiter(std::sync::mpsc::Sender<(u16, String)>),
}

/// 一次 Service 调用的调用方。
pub struct Call {
    /// 调用方节点和任务（`call` 工具、`http` 工具）
    pub node: String,
    pub task: u64,
    /// 来自 `http` 工具：回答写成 "状态码\n响应体"
    pub http: bool,
    /// 集群外的调用方（`services/<名>/proxy`）在这里等结果
    pub waiter: Option<std::sync::mpsc::Sender<(bool, String)>>,
}

#[derive(Default)]
pub struct State {
    /// 节点内核最近一次报告的崩溃（节点名 → 崩溃时的寄存器和调用栈），`akctl node crash` 查看
    pub crash_reports: BTreeMap<String, String>,
    /// 显式创建过（或打过标签）的命名空间；其余命名空间由里面的对象隐式存在
    pub namespaces: Tracked<String, NamespaceObj>,
    pub nodes: BTreeMap<String, Node>,
    pub tasks: Tracked<u64, Task>,
    pub hooks: Tracked<u64, HookReg>,
    pub events: VecDeque<Event>,
    pub jobs: Tracked<(String, String), crate::k8s::Job>,
    pub deployments: Tracked<(String, String), crate::k8s::Deployment>,
    /// 单独创建的 ReplicaSet（Deployment 名下的 ReplicaSet 是从 Deployment 推出来的，不在这里）
    pub replicasets: Tracked<(String, String), crate::k8s::Deployment>,
    pub leases: Tracked<(String, String), crate::lease::Lease>,
    pub netpols: Tracked<(String, String), crate::netpol::NetworkPolicy>,
    pub ingresses: Tracked<(String, String), crate::ingress::Ingress>,
    /// CustomResourceDefinition（名字 `<plural>.<group>`）和它们的对象（CRD 名 → (命名空间, 名字) → 对象）
    pub crds: Tracked<String, crate::crd::Crd>,
    /// CRD 名 → 它的自定义对象（两层都记下改动：提交时只序列化改了的那几个对象，见 `persist::take_custom`）
    pub custom: Tracked<String, Tracked<(String, String), crate::crd::CustomObj>>,
    pub next_custom_uid: u64,
    /// StatefulSet / DaemonSet 的模板历史（ControllerRevision）
    pub revisions: Tracked<(String, String, String), Vec<crate::revision::Revision>>,
    pub quotas: Tracked<(String, String), crate::quota::ResourceQuota>,
    pub limitranges: Tracked<(String, String), crate::quota::LimitRange>,
    pub configmaps: Tracked<(String, String), crate::k8s::ConfigMap>,
    pub secrets: Tracked<(String, String), crate::k8s::Secret>,
    pub services: Tracked<(String, String), crate::k8s::Service>,
    pub daemonsets: Tracked<(String, String), crate::workloads::DaemonSet>,
    pub statefulsets: Tracked<(String, String), crate::workloads::StatefulSet>,
    pub cronjobs: Tracked<(String, String), crate::workloads::CronJob>,
    /// metadata.annotations：(kind, 命名空间, 名字) → 键值（kubectl apply 的 last-applied-configuration 存在这里）
    pub annotations: Tracked<(String, String, String), Vec<(String, String)>>,
    /// metadata.managedFields（server-side apply），键和 annotations 一样：(kind, namespace, name)
    pub managed: Tracked<(String, String, String), Vec<crate::ssa::Entry>>,
    pub serviceaccounts: Tracked<(String, String), crate::serviceaccount::ServiceAccount>,
    pub storage_classes: Tracked<String, crate::storage::StorageClass>,
    /// 用户建的 PriorityClass（内置的两个见 `priority::builtins`）
    pub priority_classes: Tracked<String, crate::priority::PriorityClass>,
    /// CertificateSigningRequest（见 `certs.rs`），按名字
    pub csrs: Tracked<String, crate::certs::Csr>,
    /// `--client-ca` + `--client-ca-key`：签发客户端证书用的 CA
    pub csr_signer: Option<std::sync::Arc<crate::certs::Signer>>,
    /// 节点经 API 改的部分（标签、污点、cordon），节点重连时带上
    pub node_users: Tracked<String, crate::placement::NodeUser>,
    /// PodDisruptionBudget：(命名空间, 名字)
    pub pdbs: Tracked<(String, String), crate::pdb::Pdb>,
    pub pvs: Tracked<String, crate::storage::Pv>,
    pub pvcs: Tracked<(String, String), crate::storage::Pvc>,
    pub next_pvc_uid: u64,
    /// emptyDir 卷的内容：(任务 id, 卷名) → 文件
    pub empty_dirs: BTreeMap<(u64, String), BTreeMap<String, Vec<u8>>>,
    /// ServiceAccount 令牌的签名密钥（随状态持久化）
    pub sa_key: Vec<u8>,
    /// ServiceAccount JWT 令牌的 ES256 签名密钥（PKCS#8）
    pub sa_jwt_key: Vec<u8>,
    /// `--cluster-ca`：给 Pod 的 /var/run/secrets/kubernetes.io/serviceaccount/ca.crt
    pub cluster_ca: Option<String>,
    pub next_sa_uid: u64,
    /// Role / ClusterRole（ClusterRole 的命名空间为空）
    pub roles: Tracked<(String, String), crate::auth::Role>,
    /// RoleBinding / ClusterRoleBinding（ClusterRoleBinding 的命名空间为空）
    pub bindings: Tracked<(String, String), crate::auth::Binding>,
    /// Service 调用：被调用的 Pod id → 调用方
    pub calls: BTreeMap<u64, Call>,
    /// 集群 DNS 的 UDP 端口（`akd --dns`），在 WELCOME 里告诉节点
    pub dns_port: Option<u16>,
    /// Pod 网络：节点名 → 编号（Pod IP 是 10.244.<编号>.1 或 127.10.<编号>.1），随状态持久化
    pub pod_index: BTreeMap<String, u32>,
    /// 控制面转给服务型 Pod 的请求（`INVOKE`）：编号 → 等结果的一方
    pub invokes: BTreeMap<u64, Invoke>,
    /// Pod 的实时输出和标准输入（见 `stdio.rs`，不持久化）
    pub stdio: BTreeMap<u64, crate::stdio::Stdio>,
    pub next_invoke: u64,
    /// 高可用时调度结果先复制给多数副本再下发（写前复制）：等着发的 RUN（节点名, 消息）
    pub held_runs: Vec<(String, String)>,
    /// 删掉的 local 卷：等节点上线后让它清掉磁盘上的文件（节点名, 路径）
    pub disk_gc: Vec<(String, String)>,
    /// 内置的 local-path 存储类已经加过（用户删了就不再加回来）
    pub local_class_added: bool,
    pub auth: crate::auth::AuthConfig,
    /// 多副本高可用（`akd --peers` 时）
    pub ha: Option<crate::ha::HaState>,
    /// Agent 的记忆：作用域 → 内容（见 `memory.rs`）
    pub memory: Tracked<String, crate::memory::Store>,
    /// 检查点：Pod（任务 id）→ 最新的检查点（见 `checkpoint.rs`）
    pub checkpoints: Tracked<u64, crate::checkpoint::Checkpoint>,
    /// 有副作用的工具调用日志（幂等键）：Pod → 编号 → 调用
    pub journal: Tracked<u64, crate::checkpoint::Journal>,
    /// 人工批准请求（见 `governance.rs`）
    pub approvals: Tracked<u64, crate::governance::Approval>,
    /// 审计记录
    pub audit: Tracked<u64, crate::governance::AuditRec>,
    pub next_approval: u64,
    pub next_audit: u64,
    /// `--hook-keys`：校验 Hook 签名的密钥（配置，不持久化）
    pub hook_keys: Vec<crate::governance::HookKey>,
    /// `--require-signed-hooks`
    pub require_signed_hooks: bool,
    pub next_task: u64,
    pub next_hook: u64,
    next_event: u64,
    next_conn: u64,
    /// 模型 harness 的持久状态（见 `hstore.rs`）：chat 会话
    pub model_sessions: Tracked<(String, String, String), crate::hstore::Session>,
    /// 执行记录（按块）
    pub model_traces: Tracked<(String, String, u64), crate::hstore::Chunk>,
    /// 用量账本（命名空间、Pod、模型；累计、当天、当月）
    pub model_usage: Tracked<String, crate::hstore::Ledger>,
    /// 每个命名空间的限速窗口
    pub model_rate: Tracked<String, crate::hstore::Window>,
    /// 进行中的 ask / chat / agent 请求和 Agent 循环的状态：(任务, 动词) → 请求
    pub model_runs: Tracked<(u64, String), crate::hstore::Run>,
    /// 这一轮被驱逐、抢占、NoExecute 污点删掉的 Pod（Job 的 podFailurePolicy 按 DisruptionTarget 处理，见 jobx.rs）
    pub disrupted: std::collections::BTreeSet<u64>,
    /// 探针和钩子正在等的回答（只在本进程里，见 lifecycle.rs）
    pub life_rt: crate::lifecycle::Runtime,
    /// watch 缓存的持久部分（见 rv.rs）：每个对象的版本号、删掉的对象、计数器。随状态持久化和复制，
    /// 重启和换主副本以后客户端手里的 resourceVersion 还能接着 watch
    pub watch_cache: Tracked<String, String>,
    /// 检查点的内容（见 `checkpoint.rs`）：每个 Pod 一份底（整份）和其后的增量，一块一个对象，
    /// 持久化和复制时只写新的那一块（`checkpoints` 里只有概要）
    pub ckpt_parts: Tracked<String, crate::checkpoint::Part>,
    /// Hook 签名的信任配置（复制的密钥表、CA 证书、CRL，见 `hookpki.rs`）：随持久化保存、随高可用复制
    pub hook_trust: crate::hookpki::Trust,
    /// 批准通知的投递记录（见 approval_notify.rs）：随状态持久化、随高可用复制，最近 500 条
    pub notify_log: Tracked<u64, crate::approval_notify::Delivery>,
    pub next_notify: u64,
    /// 节点上 Hook 的 kv（见 hookkv.rs）：节点名 → 键值，`*` 是节点之间共享的；持久化、复制
    pub hook_kv: Tracked<String, crate::hookkv::NodeKv>,
    /// 有副作用的调用的大结果，分块存（见 bigresult.rs）：`任务/编号/块号` → 一块
    pub journal_parts: Tracked<String, String>,
}

impl State {
    /// 没开高可用时总是主副本。
    pub fn is_leader(&self) -> bool {
        self.ha
            .as_ref()
            .is_none_or(|h| h.role == crate::ha::Role::Leader)
    }

    /// dryRun=All 用的副本：存储的对象、计数器、配置都拷一份，连到节点的通道、高可用、进行中的调用都不拷。
    /// 请求在副本上照常跑（解析、默认值、校验、准入、冲突检查），跑完副本丢掉，真正的状态一点不变。
    pub fn dry_copy(&self) -> State {
        let nodes = self
            .nodes
            .iter()
            .map(|(k, n)| (k.clone(), n.detached()))
            .collect();
        State {
            crash_reports: self.crash_reports.clone(),
            namespaces: self.namespaces.clone(),
            nodes,
            tasks: self.tasks.clone(),
            hooks: self.hooks.clone(),
            events: self.events.clone(),
            jobs: self.jobs.clone(),
            deployments: self.deployments.clone(),
            replicasets: self.replicasets.clone(),
            leases: self.leases.clone(),
            netpols: self.netpols.clone(),
            ingresses: self.ingresses.clone(),
            crds: self.crds.clone(),
            custom: self.custom.clone(),
            next_custom_uid: self.next_custom_uid,
            revisions: self.revisions.clone(),
            quotas: self.quotas.clone(),
            limitranges: self.limitranges.clone(),
            configmaps: self.configmaps.clone(),
            secrets: self.secrets.clone(),
            services: self.services.clone(),
            daemonsets: self.daemonsets.clone(),
            statefulsets: self.statefulsets.clone(),
            cronjobs: self.cronjobs.clone(),
            annotations: self.annotations.clone(),
            managed: self.managed.clone(),
            serviceaccounts: self.serviceaccounts.clone(),
            storage_classes: self.storage_classes.clone(),
            priority_classes: self.priority_classes.clone(),
            csrs: self.csrs.clone(),
            // 副本里不签证书：dry run 批准 CSR 不该发出能用的证书
            csr_signer: None,
            node_users: self.node_users.clone(),
            pdbs: self.pdbs.clone(),
            pvs: self.pvs.clone(),
            pvcs: self.pvcs.clone(),
            next_pvc_uid: self.next_pvc_uid,
            // emptyDir 的内容和 API 的回答无关，不拷（可能很大）
            empty_dirs: BTreeMap::new(),
            sa_key: self.sa_key.clone(),
            sa_jwt_key: self.sa_jwt_key.clone(),
            cluster_ca: self.cluster_ca.clone(),
            next_sa_uid: self.next_sa_uid,
            roles: self.roles.clone(),
            bindings: self.bindings.clone(),
            calls: BTreeMap::new(),
            dns_port: self.dns_port,
            pod_index: self.pod_index.clone(),
            invokes: BTreeMap::new(),
            stdio: BTreeMap::new(),
            next_invoke: self.next_invoke,
            held_runs: Vec::new(),
            disk_gc: self.disk_gc.clone(),
            local_class_added: self.local_class_added,
            auth: self.auth.clone(),
            ha: None,
            memory: self.memory.clone(),
            checkpoints: self.checkpoints.clone(),
            journal: self.journal.clone(),
            approvals: self.approvals.clone(),
            audit: self.audit.clone(),
            next_approval: self.next_approval,
            next_audit: self.next_audit,
            hook_keys: self.hook_keys.clone(),
            require_signed_hooks: self.require_signed_hooks,
            next_task: self.next_task,
            next_hook: self.next_hook,
            next_event: self.next_event,
            next_conn: self.next_conn,
            model_sessions: self.model_sessions.clone(),
            model_traces: self.model_traces.clone(),
            model_usage: self.model_usage.clone(),
            model_rate: self.model_rate.clone(),
            model_runs: self.model_runs.clone(),
            disrupted: self.disrupted.clone(),
            life_rt: Default::default(),
            watch_cache: Default::default(),
            ckpt_parts: self.ckpt_parts.clone(),
            hook_trust: self.hook_trust.clone(),
            notify_log: self.notify_log.clone(),
            next_notify: self.next_notify,
            hook_kv: self.hook_kv.clone(),
            journal_parts: self.journal_parts.clone(),
        }
    }

    /// 替换状态时保留只在本进程里有意义的计数器。
    pub fn copy_counters_from(&mut self, other: &State) {
        self.next_event = self.next_event.max(other.next_event);
        self.next_conn = self.next_conn.max(other.next_conn);
    }

    /// 回给节点的一行：开了高可用时等这次改动提交（复制给多数副本）以后再发
    pub fn send_after_commit(&mut self, node: &str, line: String) {
        let line = crate::lanes::tag_current(line);
        if self.ha.is_some() {
            self.held_runs.push((node.to_string(), line));
        } else if let Some(n) = self.nodes.get(node) {
            n.send(line);
        }
    }

    pub fn conn_id(&mut self) -> u64 {
        self.next_conn += 1;
        self.next_conn
    }

    /// 旧式提交接口（/tasks）：放在 default 命名空间，名字自动生成。
    pub fn submit(&mut self, spec: TaskSpec) -> u64 {
        self.try_submit(spec)
            .expect("generated name is unique and no quota applies")
    }

    /// 同上，配额或 LimitRange 不允许时返回错误。
    pub fn try_submit(&mut self, spec: TaskSpec) -> Result<u64, String> {
        let meta = Meta {
            name: format!("task-{}", self.next_task + 1),
            namespace: "default".into(),
            ..Meta::default()
        };
        self.create_pod(meta, spec)
            .map_err(|e| e.trim_start_matches("FORBIDDEN:").to_string())
    }

    pub fn find_pod(&self, ns: &str, name: &str) -> Option<u64> {
        self.tasks
            .values()
            .find(|t| t.meta.namespace == ns && t.meta.name == name)
            .map(|t| t.id)
    }

    /// 删除 Pod。正在运行的 Pod 会被立刻移出状态，节点的任务槽在结果回来时释放。
    pub fn delete_pod(&mut self, id: u64) -> bool {
        let Some(t) = self.tasks.remove(&id) else {
            return false;
        };
        // emptyDir 跟着 Pod 走，Pod 自己的记忆、检查点也是
        self.empty_dirs.retain(|(task, _), _| *task != id);
        // 注解和字段管理者（优雅终止的 Pod 到这里才真的删掉）
        let akey = (
            "Pod".to_string(),
            t.meta.namespace.clone(),
            t.meta.name.clone(),
        );
        self.annotations.remove(&akey);
        self.managed.remove(&akey);
        crate::memory::on_pod_deleted(self, &t.meta);
        crate::checkpoint::forget(self, id);
        crate::hstore::on_pod_deleted(self, id, &t.meta.namespace, &t.meta.name);
        self.stdio.remove(&id);
        // 服务型 Pod：让节点停止监听；正在跑的任务：让节点停下来（下一个 tick 就停，结果不再要）
        if t.phase == Phase::Running {
            if let Some(n) = t.node.as_ref().and_then(|n| self.nodes.get(n)) {
                let verb = if t.spec.ports.is_empty() {
                    "CANCEL"
                } else {
                    "UNSERVE"
                };
                let mut l = ak_proto::Line::new(verb).num("task", id);
                // 镜像容器：节点先发 SIGTERM，过了宽限期再强制结束
                if let Some(pi) = t.spec.image.as_ref() {
                    l = l.num("grace", pi.grace());
                }
                n.send(l.finish());
            }
        }
        let msg = format!("pod {}/{} deleted", t.meta.namespace, t.meta.name);
        self.event_for(
            Some(ObjRef::pod(&t)),
            "control-plane",
            "api",
            "pod.delete",
            &msg,
        );
        true
    }

    pub fn create_pod(&mut self, meta: Meta, spec: TaskSpec) -> Result<u64, String> {
        if self.find_pod(&meta.namespace, &meta.name).is_some() {
            return Err(format!("pods \"{}\" already exists", meta.name));
        }
        // LimitRange 的默认值和范围、ResourceQuota（API 和控制器建的 Pod 都要过这一关）
        let mut spec = spec;
        let admitted = crate::runtimeclass::admit(self, &mut spec)
            .and_then(|()| crate::priority::admit(self, &mut spec))
            .and_then(|()| crate::quota::admit_pod(self, &meta.namespace, &mut spec))
            .and_then(|()| crate::governance::admit(self, &meta, &spec));
        if let Err(e) = admitted {
            let msg = format!("{}/{}: {e}", meta.namespace, meta.name);
            let owner = meta.owner.clone();
            if let Some((k, n)) = owner {
                let obj = Some(ObjRef::of(self, &k, &meta.namespace, &n));
                self.event_for(obj, "control-plane", "admission", "pod.forbidden", &msg);
            }
            return Err(format!("FORBIDDEN:{e}"));
        }
        // 新 Pod 的 uid 和属主的 uid（属主删掉重建了，旧属主的 Pod 不会被新属主认领）
        let mut meta = meta;
        if meta.uid.is_empty() {
            meta.uid = crate::uid::new();
        }
        if meta.owner_uid.is_empty() {
            if let Some((k, n)) = &meta.owner {
                meta.owner_uid = crate::uid::of(self, k, &meta.namespace, n).unwrap_or_default();
            }
        }
        self.next_task += 1;
        let id = self.next_task;
        let msg = format!("pod {}/{} created (task {id})", meta.namespace, meta.name);
        self.tasks.insert(
            id,
            Task {
                id,
                meta: meta.into(),
                spec: spec.into(),
                phase: Phase::Pending,
                node: None,
                attempts: 0,
                output: String::new().into(),
                fuel_used: 0,
                exit_code: None,
                reason: String::new(),
                created: unix_now(),
                finished: None,
                started: None,
                host_ip: None,
                pod_ip: None,
                served: 0,
                serve_errors: 0,
                denied: 0,
                policy_sent: None,
                adopt_by: None,
                sched_event_at: None,
                nominated: None,
                life: Default::default(),
            },
        );
        let obj = self.tasks.get(&id).map(ObjRef::pod);
        self.event_for(obj, "control-plane", "api", "pod.create", &msg);
        Ok(id)
    }

    pub fn add_hook(&mut self, point: &str, owner: &str, caps: Vec<String>, src: String) -> u64 {
        self.add_hook_full(NewHook {
            point: point.into(),
            owner: owner.into(),
            user: owner.into(),
            caps,
            src,
            ..NewHook::default()
        })
        .expect("node hooks are checked on the nodes")
    }

    /// 注册 Hook：控制面上的点在这里编译（编译不过就不收），节点上的点下发给所有节点。
    pub fn add_hook_full(&mut self, n: NewHook) -> Result<u64, String> {
        let mut h = HookReg {
            id: self.next_hook + 1,
            point: n.point,
            owner: n.owner,
            user: n.user,
            ns: n.ns,
            signer: n.signer,
            caps: n.caps,
            src: n.src,
            installed: BTreeMap::new(),
            prog: None,
        };
        if !h.on_nodes() {
            h.prog = Some(crate::governance::compile_cp(&h)?);
            h.installed.insert("control-plane".into(), "ok".into());
        }
        self.next_hook += 1;
        let id = self.next_hook;
        if h.on_nodes() {
            let line = h.line();
            for n in self.nodes.values().filter(|n| n.connected) {
                n.send(line.clone());
            }
        }
        let msg = format!(
            "hook {id} at {} by {} (user {}{}{})",
            h.point,
            h.owner,
            h.user,
            h.ns.as_ref()
                .map(|n| format!(", namespace {n}"))
                .unwrap_or_default(),
            h.signer
                .as_ref()
                .map(|k| format!(", signed by {k}"))
                .unwrap_or_default()
        );
        let (user, point) = (h.user.clone(), h.point.clone());
        self.hooks.insert(id, h);
        self.event("control-plane", &format!("hook:{id}"), "hook.add", &msg);
        crate::governance::audit(self, "hook.add", &user, id, "", "", &point, &msg);
        Ok(id)
    }

    pub fn remove_hook(&mut self, id: u64) -> bool {
        self.remove_hook_by(id, "")
    }

    pub fn remove_hook_by(&mut self, id: u64, user: &str) -> bool {
        let Some(h) = self.hooks.remove(&id) else {
            return false;
        };
        if h.on_nodes() {
            let line = ak_proto::Line::new("UNHOOK").num("id", id).finish();
            for n in self.nodes.values().filter(|n| n.connected) {
                n.send(line.clone());
            }
        }
        let detail = format!("hook {id} at {} (registered by {})", h.point, h.user);
        crate::governance::audit(self, "hook.remove", user, id, "", "", &h.point, &detail);
        true
    }

    pub fn event(&mut self, node: &str, source: &str, point: &str, text: &str) {
        // 任务自己发的事件（source = task:<id>）归到它的 Pod
        let obj = source
            .strip_prefix("task:")
            .and_then(|id| id.parse::<u64>().ok())
            .and_then(|id| self.tasks.get(&id))
            .map(ObjRef::pod);
        self.event_for(obj, node, source, point, text);
    }

    /// 带上涉及对象的事件。
    pub fn event_for(
        &mut self,
        obj: Option<ObjRef>,
        node: &str,
        source: &str,
        point: &str,
        text: &str,
    ) {
        self.next_event += 1;
        let now = unix_now();
        // 从新往旧找，超出时间窗就停
        let dup = self
            .events
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, e)| now.saturating_sub(e.ts) <= EVENT_AGGREGATE_SECS)
            .find(|(_, e)| {
                e.obj == obj
                    && e.node == node
                    && e.source == source
                    && e.point == point
                    && e.text == text
                    && now.saturating_sub(e.ts) <= EVENT_AGGREGATE_SECS
            })
            .map(|(i, _)| i);
        if let Some(i) = dup {
            let mut e = self.events.remove(i).expect("index from enumerate");
            e.count += 1;
            e.ts = now;
            e.seq = self.next_event;
            self.events.push_back(e);
            return;
        }
        self.events.push_back(Event {
            seq: self.next_event,
            ts: now,
            node: node.into(),
            source: source.into(),
            point: point.into(),
            text: text.into(),
            obj,
            id: self.next_event,
            count: 1,
            first_ts: now,
        });
        while self.events.len() > MAX_EVENTS {
            self.events.pop_front();
        }
    }

    /// 任务回到等待队列（节点掉线等），超过重试次数则失败。
    pub fn requeue(&mut self, id: u64, why: &str) {
        let Some(t) = self.tasks.get_mut(&id) else {
            return;
        };
        if t.phase.finished() {
            return;
        }
        t.adopt_by = None;
        // 镜像容器按 restartPolicy 的重启不算重试次数
        let restarts = if t.spec.image.is_some() {
            crate::oci::restarts(id)
        } else {
            0
        };
        if t.attempts.saturating_sub(restarts) >= MAX_ATTEMPTS {
            t.phase = Phase::Failed;
            t.reason = format!("{why}; gave up after {} attempts", t.attempts);
            t.finished = Some(unix_now());
            let reason = t.reason.clone();
            self.resolve_call(id, false, &reason);
        } else {
            t.phase = Phase::Pending;
            t.reason = why.into();
            t.node = None;
        }
        let msg = format!("task {id}: {why}");
        let obj = self.tasks.get(&id).map(ObjRef::pod);
        self.event_for(obj, "control-plane", "scheduler", "task.requeue", &msg);
    }

    pub fn finish_task(&mut self, node: &str, id: u64, ok: bool, out: String, fuel: u64) {
        if let Some(n) = self.nodes.get_mut(node) {
            n.running.retain(|&r| r != id);
        }
        let Some(t) = self.tasks.get_mut(&id) else {
            return;
        };
        if t.phase != Phase::Running || t.node.as_deref() != Some(node) {
            return;
        }
        t.adopt_by = None;
        t.phase = if ok { Phase::Succeeded } else { Phase::Failed };
        // 跑完了：检查点和调用日志都不要了
        crate::checkpoint::forget(self, id);
        let t = self.tasks.get_mut(&id).expect("checked above");
        t.output.set(out);
        t.fuel_used = fuel;
        t.finished = Some(unix_now());
        t.reason = if ok {
            String::new()
        } else if t.output.contains("memory limit exceeded (OOMKilled)")
            // 节点内存耗尽时内核的 OOM killer 挑中的（kernel/src/linuxswap.rs）
            || t.output.contains("OOMKilled: the node ran out of memory")
        {
            "OOMKilled".into()
        } else {
            "task error".into()
        };
        let out = t.output.clone();
        let obj = Some(ObjRef::pod(t));
        let msg = if ok {
            format!("agent exited successfully (fuel {fuel})")
        } else {
            let first = out
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("task error");
            format!(
                "agent failed: {}",
                first.chars().take(200).collect::<String>()
            )
        };
        self.event_for(obj, node, "kubelet", "task.exit", &msg);
        self.resolve_call(id, ok, &out);
    }

    /// Pod 是某次 Service 调用的被调用方时，把结果作为 ANSWER 发回调用方任务。
    pub fn resolve_call(&mut self, callee: u64, ok: bool, text: &str) {
        let Some(c) = self.calls.remove(&callee) else {
            return;
        };
        if let Some(w) = c.waiter {
            let _ = w.send((ok, text.to_string()));
            return;
        }
        let (node, task) = (c.node, c.task);
        let late = format!("call:{callee}");
        let line = ak_proto::Line::new("ANSWER").num("task", task);
        let line = if c.http {
            line.text(
                "text",
                &if ok {
                    format!("200\n{text}")
                } else {
                    format!("502\nservice backend failed: {}", text.trim_end())
                },
            )
        } else if ok {
            line.text("text", text)
        } else {
            line.text(
                "error",
                &format!("service call failed: {}", text.trim_end()),
            )
        };
        if let Some(n) = self.nodes.get(&node) {
            n.send(crate::lanes::recall(&late, line.finish()));
        }
    }

    /// 节点断开或失联：释放它上面的任务。
    /// 节点（重新）注册时报告了它手上的任务（HELLO 的 `busy=` 正在跑的、`serving=` 服务型 Pod）：
    /// 控制面记成在这个节点上 Running 的就接着用（不重跑），没报告的重排；节点报告了但控制面已经
    /// 不认的服务型 Pod 返回出来，由调用方让节点停掉。
    pub fn adopt_on_register(
        &mut self,
        name: &str,
        busy: &[u64],
        serving: &[u64],
        finished: &[u64],
    ) -> Vec<u64> {
        let mine: Vec<u64> = self
            .tasks
            .values()
            .filter(|t| t.phase == Phase::Running && t.node.as_deref() == Some(name))
            .map(|t| t.id)
            .collect();
        let pod_ip = self.nodes.get(name).and_then(|n| n.pod_ip.clone());
        for id in &mine {
            let reported = busy.contains(id) || serving.contains(id);
            if !reported && finished.contains(id) {
                // 节点说已经跑完了，结果马上重发过来：等结果，别重跑
                if let Some(t) = self.tasks.get_mut(id) {
                    t.adopt_by = Some(std::time::Instant::now() + RECONNECT_GRACE);
                }
                continue;
            }
            if !reported {
                self.requeue(*id, &format!("node {name} re-registered without it"));
                continue;
            }
            let was_adopting = self.tasks.get(id).is_some_and(|t| t.adopt_by.is_some());
            if let Some(t) = self.tasks.get_mut(id) {
                t.adopt_by = None;
                // 控制面重启后不知道 Pod 自己的 IP：先用节点地址（按端口还能找到它）
                if t.pod_ip.is_none() {
                    t.pod_ip = pod_ip.clone();
                }
            }
            let is_server = self.tasks.get(id).is_some_and(|t| !t.spec.ports.is_empty());
            if !is_server {
                if let Some(n) = self.nodes.get_mut(name) {
                    if !n.running.contains(id) {
                        n.running.push(*id);
                    }
                }
            }
            if was_adopting {
                let obj = self.tasks.get(id).map(ObjRef::pod);
                self.event_for(
                    obj,
                    name,
                    "gateway",
                    "pod.adopted",
                    &format!("task {id} is still running on {name}; kept without restarting it"),
                );
            }
        }
        serving
            .iter()
            .copied()
            .filter(|id| !mine.contains(id))
            .collect()
    }

    /// 节点连接断了：它手上的 Pod 先等一会儿（[`RECONNECT_GRACE`]），节点重连并报告还在跑就接着用。
    pub fn node_disconnected(&mut self, name: &str) {
        if let Some(n) = self.nodes.get_mut(name) {
            n.running.clear();
        }
        let deadline = std::time::Instant::now() + RECONNECT_GRACE;
        let ids: Vec<u64> = self
            .tasks
            .values()
            .filter(|t| {
                t.phase == Phase::Running && t.node.as_deref() == Some(name) && t.adopt_by.is_none()
            })
            .map(|t| t.id)
            .collect();
        for id in ids {
            if let Some(t) = self.tasks.get_mut(&id) {
                t.adopt_by = Some(deadline);
            }
        }
    }

    /// 接手的 Running Pod 过了宽限期节点还没回来报告：重排。
    pub fn expire_adoptions(&mut self) {
        let now = std::time::Instant::now();
        let late: Vec<u64> = self
            .tasks
            .values()
            .filter(|t| {
                t.phase == Phase::Running
                    && (t.node.is_none() || t.adopt_by.is_some_and(|d| now >= d))
            })
            .map(|t| t.id)
            .collect();
        for id in late {
            let node = self
                .tasks
                .get(&id)
                .and_then(|t| t.node.clone())
                .unwrap_or_default();
            self.requeue(
                id,
                &format!("node {node} did not come back after the control plane restarted"),
            );
        }
    }

    pub fn node_lost(&mut self, name: &str, why: &str) {
        let running = self
            .nodes
            .get_mut(name)
            .map(|n| std::mem::take(&mut n.running))
            .unwrap_or_default();
        for id in running {
            self.requeue(id, &format!("node {name} {why}"));
        }
        // 节点上的服务型 Pod 也要重新调度（attempts 不算，节点掉线不是 Pod 的错）
        let servers: Vec<u64> = self
            .tasks
            .values()
            .filter(|t| {
                !t.spec.ports.is_empty()
                    && t.phase == Phase::Running
                    && t.node.as_deref() == Some(name)
            })
            .map(|t| t.id)
            .collect();
        for id in servers {
            if let Some(t) = self.tasks.get_mut(&id) {
                t.attempts = t.attempts.saturating_sub(1);
            }
            // 连接还在（只是心跳超时）的话让节点停掉它，免得节点恢复后同一个 Pod 两处在跑
            if let Some(n) = self.nodes.get(name) {
                n.send(ak_proto::Line::new("UNSERVE").num("task", id).finish());
            }
            self.requeue(id, &format!("node {name} {why}"));
        }
    }
}

#[cfg(test)]
mod event_tests {
    use super::*;

    #[test]
    fn repeated_events_are_aggregated() {
        let mut s = State::default();
        let pod = ObjRef {
            kind: "Pod".into(),
            ns: "default".into(),
            name: "p".into(),
            uid: "u1".into(),
        };
        s.event_for(
            Some(pod.clone()),
            "n",
            "sched",
            "pod.unschedulable",
            "no nodes",
        );
        s.event_for(Some(pod.clone()), "n", "sched", "other", "x");
        s.event_for(
            Some(pod.clone()),
            "n",
            "sched",
            "pod.unschedulable",
            "no nodes",
        );
        assert_eq!(s.events.len(), 2);
        let last = s.events.back().unwrap();
        assert_eq!((last.count, last.id, last.seq), (2, 1, 3));
        assert_eq!(last.point, "pod.unschedulable");
        // 别的对象或者内容不同的事件不合并
        let other = ObjRef {
            uid: "u2".into(),
            ..pod
        };
        s.event_for(Some(other), "n", "sched", "pod.unschedulable", "no nodes");
        assert_eq!(s.events.len(), 3);
    }
}
