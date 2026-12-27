//! 外部 CSI 驱动：akd 里同时扮演 external-provisioner、external-attacher、external-resizer、
//! external-snapshotter 和 kubelet 的 CSI 卷管理器，用 CSI 的 gRPC（Identity / Controller / Node 服务，
//! 见 `grpc.rs`、`pb.rs`）和驱动说话。
//!
//! **注册驱动**：`akd --csi-driver 名字=unix:///路径.sock`（或 `tcp://主机:端口`），或者 CSIDriver 对象带注解
//! `csi.ak.agent/endpoint`（参数一样）。节点服务的地址默认和它一样，也可以用注解
//! `csi.ak.agent/node-endpoint` 另给一个，里面的 `{node}` 换成节点名（每个节点一个节点插件实例时用）。
//! StorageClass 的 `provisioner` 是注册过的驱动名时，这个类的 PVC 由驱动建卷。
//!
//! **控制面一侧**（后台线程 [`run`]，只在主副本上跑，调驱动时不拿状态锁）：
//! - 建卷：没绑定的 PVC → `CreateVolume`（名字 `pvc-<PVC 的 uid>`，参数是存储类的 `parameters`，
//!   `csi.storage.k8s.io/fstype` 当文件系统类型；`dataSource` 是 VolumeSnapshot 时从快照恢复，是 PVC 时克隆），
//!   成功后建 PV（`spec.csi`）并绑定；失败记 `ProvisioningFailed` 事件，退避重试。
//! - 删卷：回收策略 Delete 的 PV 在 PVC 删掉后先变成 Released，`DeleteVolume` 成功后才删 PV。
//! - attach：驱动的 CSIDriver `attachRequired`（默认 true）而且 Controller 有 PUBLISH_UNPUBLISH_VOLUME 时，
//!   Pod 要在节点 N 上用卷，就建 VolumeAttachment（`csi-<哈希>`），`ControllerPublishVolume` 成功后
//!   `status.attached: true`、`attachmentMetadata` 是 publish_context；不再需要时 `ControllerUnpublishVolume`
//!   再删掉 VolumeAttachment。节点的 node_id 来自节点插件的 `NodeGetInfo`，记在 CSINode 对象里。
//! - 扩容：PVC 的 `requests.storage` 改大 → `ControllerExpandVolume`，驱动说要节点上扩时对挂着的卷
//!   `NodeExpandVolume`。
//! - 快照：VolumeSnapshot（源是 PVC）→ 建 VolumeSnapshotContent（`snapcontent-<uid>`）→ `CreateSnapshot`，
//!   `readyToUse` 之前反复调（CSI 规定按名字幂等）；VolumeSnapshot 删掉后按 `deletionPolicy` 调
//!   `DeleteSnapshot` 并删 VolumeSnapshotContent，或者留着（Retain）。预先建好的 VolumeSnapshotContent
//!   （`snapshotHandle`）直接绑定。
//!
//! **节点一侧**：内核节点跑不了 CSI 节点插件（没有 mount、没有块设备驱动栈，节点上也没有 gRPC），所以由
//! akd 替节点调节点插件：调度器给用 CSI 卷的 Pod 选好节点 N 以后，Pod 先不发 RUN（[`node_ready`]，原因
//! 写在 Pod 的 status 里），后台线程替 N 做 attach、`NodeStageVolume`（插件有 STAGE_UNSTAGE_VOLUME 时，
//! `--csi-dir/nodes/N/plugins/kubernetes.io/csi/<驱动>/<卷哈希>/globalmount`）和 `NodePublishVolume`
//! （`--csi-dir/nodes/N/pods/<Pod uid>/volumes/kubernetes.io~csi/<PV>/mount`，和 kubelet 的目录一样），
//! 都好了 Pod 才绑定到 N。Pod 的文件工具（`file@` / `file!` / `files`）对这个卷的请求和控制面的卷一样经
//! 节点链路送到 akd，由 akd 在 publish 出来的目录里读写（[`file_op`]）。Pod 结束或删掉后
//! `NodeUnpublishVolume`，节点上没人用了再 `NodeUnstageVolume` 和 detach。
//! 所以节点插件要跑在 akd 所在的机器上（或者能看到同一个目录），数据经 akd 进出；只有文件系统卷，
//! 没有块设备卷（`volumeMode: Block`）。
use crate::crd::CustomObj;
use crate::extres::{ATTACHMENT, CSI_DRIVER, CSI_NODE, SNAPSHOT_RES, SNAP_CLASS, SNAP_CONTENT};
use crate::json::{self, Json, Obj};
use crate::state::{ObjRef, Phase, State};
use crate::storage::{format_quantity, StorageClass};
use crate::Shared;
use pb::{Cap, Source};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub mod grpc;
pub mod pb;

use grpc::Endpoint;

pub const ENDPOINT_ANNOTATION: &str = "csi.ak.agent/endpoint";
pub const NODE_ENDPOINT_ANNOTATION: &str = "csi.ak.agent/node-endpoint";
/// akd 自己建的 VolumeAttachment（不再需要时由 akd 删掉）
const MANAGED: &str = "csi.ak.agent/managed";

/// 这些事件是 Warning 类型（`kubectl describe` 里标成 Warning）
pub const WARNING_REASONS: &[&str] = &[
    "ProvisioningFailed",
    "VolumeFailedDelete",
    "FailedAttachVolume",
    "FailedDetachVolume",
    "FailedMount",
    "FailedUnMount",
    "VolumeResizeFailed",
    "FileSystemResizeFailed",
    "SnapshotCreationFailed",
    "SnapshotDeleteError",
    "SnapshotContentCreationFailed",
    "CSIDriverError",
];

/// 卷的 CSI 来源（PV 的 `spec.csi`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CsiSource {
    pub driver: String,
    pub handle: String,
    pub fs_type: String,
    pub attrs: Vec<(String, String)>,
    pub read_only: bool,
}

impl CsiSource {
    pub fn parse(j: &Json) -> Option<CsiSource> {
        let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
        let driver = g("driver");
        if driver.is_empty() {
            return None;
        }
        Some(CsiSource {
            driver,
            handle: g("volumeHandle"),
            fs_type: g("fsType"),
            attrs: crate::k8s::labels_of(j.get("volumeAttributes")),
            read_only: j.get("readOnly").and_then(Json::bool).unwrap_or(false),
        })
    }
    pub fn json(&self) -> String {
        let mut o = Obj::new()
            .s("driver", &self.driver)
            .s("volumeHandle", &self.handle);
        if !self.fs_type.is_empty() {
            o = o.s("fsType", &self.fs_type);
        }
        if !self.attrs.is_empty() {
            o = o.raw("volumeAttributes", &crate::k8s::labels_json(&self.attrs));
        }
        if self.read_only {
            o = o.b("readOnly", true);
        }
        o.finish()
    }
}

/// PVC 的 `spec.dataSource`（或 `dataSourceRef`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DataSource {
    pub group: String,
    pub kind: String,
    pub name: String,
}

impl DataSource {
    pub fn parse(spec: &Json) -> Option<DataSource> {
        let d = spec
            .get("dataSourceRef")
            .filter(|d| **d != Json::Null)
            .or_else(|| spec.get("dataSource").filter(|d| **d != Json::Null))?;
        let g = |k: &str| d.get(k).and_then(Json::str).unwrap_or("").to_string();
        Some(DataSource {
            group: g("apiGroup"),
            kind: g("kind"),
            name: g("name"),
        })
    }
    pub fn json(&self) -> String {
        let mut o = Obj::new();
        if !self.group.is_empty() {
            o = o.s("apiGroup", &self.group);
        }
        o.s("kind", &self.kind).s("name", &self.name).finish()
    }
}

// ------------------------------------------------------------------ 驱动

static FLAG_DRIVERS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// `--csi-driver 名字=地址`
pub fn add_flag_driver(spec: &str) -> Result<(), String> {
    let (name, ep) = spec
        .split_once('=')
        .ok_or("--csi-driver needs NAME=unix:///path.sock or NAME=tcp://host:port")?;
    Endpoint::parse(ep)?;
    if name.is_empty() {
        return Err("--csi-driver: empty driver name".into());
    }
    FLAG_DRIVERS
        .lock()
        .unwrap()
        .push((name.to_string(), ep.to_string()));
    Ok(())
}

/// `--csi-dir`：节点一侧 staging / publish 的目录
pub fn set_dir(p: PathBuf) {
    *DIR.lock().unwrap() = Some(p);
}

pub fn dir() -> PathBuf {
    DIR.lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("ak-csi-{}", std::process::id())))
}

#[derive(Debug, Clone)]
struct Driver {
    name: String,
    ep: String,
    node_ep: String,
    attach_required: bool,
    pod_info: bool,
}

impl Driver {
    fn ep(&self) -> Result<Endpoint, String> {
        Endpoint::parse(&self.ep)
    }
    fn node_ep(&self, node: &str) -> Result<Endpoint, String> {
        Endpoint::parse(&self.node_ep.replace("{node}", node))
    }
}

/// 注册过的驱动：命令行的优先，其次是带地址注解的 CSIDriver 对象。
fn drivers(s: &State) -> Vec<Driver> {
    let objs: BTreeMap<String, Json> = s
        .custom
        .get(CSI_DRIVER)
        .map(|m| {
            m.iter()
                .map(|((_, n), o)| (n.clone(), o.obj.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut out: Vec<Driver> = Vec::new();
    let ann = |o: Option<&Json>, k: &str| {
        o.and_then(|o| o.at(&["metadata", "annotations", k]))
            .and_then(Json::str)
            .map(String::from)
    };
    let mk = |name: &str, ep: String, o: Option<&Json>| Driver {
        name: name.to_string(),
        node_ep: ann(o, NODE_ENDPOINT_ANNOTATION).unwrap_or_else(|| ep.clone()),
        ep,
        attach_required: o
            .and_then(|o| o.at(&["spec", "attachRequired"]))
            .and_then(Json::bool)
            .unwrap_or(true),
        pod_info: o
            .and_then(|o| o.at(&["spec", "podInfoOnMount"]))
            .and_then(Json::bool)
            .unwrap_or(false),
    };
    for (name, ep) in FLAG_DRIVERS.lock().unwrap().iter() {
        if !out.iter().any(|d| d.name == *name) {
            out.push(mk(name, ep.clone(), objs.get(name)));
        }
    }
    for (name, o) in &objs {
        if out.iter().any(|d| d.name == *name) {
            continue;
        }
        if let Some(ep) = ann(Some(o), ENDPOINT_ANNOTATION) {
            out.push(mk(name, ep, Some(o)));
        }
    }
    out
}

/// 这个名字是不是注册过的外部 CSI 驱动（存储类的 provisioner、PV 的 `spec.csi.driver`）。
pub fn external_driver(s: &State, name: &str) -> bool {
    name != crate::storage::PROVISIONER
        && name != crate::storage::LOCAL_PROVISIONER
        && drivers(s).iter().any(|d| d.name == name)
}

// ------------------------------------------------------------------ 运行时的记录（不持久化）

#[derive(Debug, Clone)]
struct Published {
    node: String,
    driver: String,
    handle: String,
    target: String,
    staging: String,
}

#[derive(Default)]
struct Runtime {
    /// 驱动 → (Controller 的能力, 查的时间)
    ctrl_caps: BTreeMap<String, (Vec<u64>, Instant)>,
    /// (驱动, 节点) → (节点服务的能力, node_id)
    node_caps: BTreeMap<(String, String), (Vec<u64>, String)>,
    /// 调度器想把 Pod（uid）放到这个节点上，在等卷
    want: BTreeMap<String, String>,
    /// (Pod uid, PV, 节点)：卷在这个节点上为这个 Pod publish 好了
    ready: BTreeSet<(String, String, String)>,
    /// (Pod uid, PV) → publish 的记录
    published: BTreeMap<(String, String), Published>,
    /// (节点, PV) → staging 目录
    staged: BTreeMap<(String, String), (String, String, String)>,
    /// akd 调过 ControllerPublish 的 VolumeAttachment → (驱动, 卷, node_id)
    attached: BTreeMap<String, (String, String, String)>,
    /// 失败的操作：键 → (下次再试的时间, 连续失败次数)
    retry: BTreeMap<String, (Instant, u32)>,
    /// Pod uid → 最近一次 attach / mount 的错误（写进 Pod 的原因）
    errors: BTreeMap<String, String>,
    /// 只报一次的提示（键）
    noted: BTreeSet<String>,
}

static RT: Mutex<Option<Runtime>> = Mutex::new(None);

fn rt<T>(f: impl FnOnce(&mut Runtime) -> T) -> T {
    let mut g = RT.lock().unwrap();
    f(g.get_or_insert_with(Runtime::default))
}

fn due(key: &str) -> bool {
    rt(|r| r.retry.get(key).is_none_or(|(t, _)| Instant::now() >= *t))
}

fn failed(key: &str) {
    rt(|r| {
        let n = r.retry.get(key).map(|(_, n)| n + 1).unwrap_or(1);
        // 1 秒、2 秒、4 秒……最多 15 秒
        let secs = (1u64 << (n - 1).min(4)).min(15);
        r.retry.insert(
            key.to_string(),
            (Instant::now() + Duration::from_secs(secs), n),
        );
    })
}

fn succeeded(key: &str) {
    rt(|r| {
        r.retry.remove(key);
    })
}

/// 只做一次的提示：第一次返回 true
fn first_time(key: &str) -> bool {
    rt(|r| r.noted.insert(key.to_string()))
}

fn ctrl_caps(d: &Driver) -> Result<Vec<u64>, String> {
    if let Some(c) = rt(|r| {
        r.ctrl_caps
            .get(&d.name)
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(30))
            .map(|(c, _)| c.clone())
    }) {
        return Ok(c);
    }
    let ep = d.ep()?;
    let (name, _) = pb::plugin_info(&ep).map_err(|e| e.to_string())?;
    if name != d.name {
        return Err(format!(
            "driver at {ep} reports name {name:?}, not {:?}",
            d.name
        ));
    }
    let (controller, _) = pb::plugin_caps(&ep).map_err(|e| e.to_string())?;
    let caps = if controller {
        pb::controller_caps(&ep).map_err(|e| e.to_string())?
    } else {
        vec![]
    };
    rt(|r| {
        r.ctrl_caps
            .insert(d.name.clone(), (caps.clone(), Instant::now()))
    });
    Ok(caps)
}

/// 节点插件的能力和 node_id（第一次用时问 NodeGetCapabilities / NodeGetInfo）
fn node_caps(d: &Driver, node: &str) -> Result<(Vec<u64>, String), String> {
    let key = (d.name.clone(), node.to_string());
    if let Some(c) = rt(|r| r.node_caps.get(&key).cloned()) {
        return Ok(c);
    }
    let ep = d.node_ep(node)?;
    let caps = pb::node_caps(&ep).map_err(|e| e.to_string())?;
    let id = pb::node_info(&ep).map_err(|e| e.to_string())?;
    if id.is_empty() {
        return Err("NodeGetInfo returned an empty node_id".into());
    }
    rt(|r| r.node_caps.insert(key, (caps.clone(), id.clone())));
    Ok((caps, id))
}

// ------------------------------------------------------------------ 路径

fn safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_') {
                c
            } else {
                '~'
            }
        })
        .collect()
}

fn sha_hex(s: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, s.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// NodePublishVolume 的目标目录（和 kubelet 的一样的结构）
pub fn target_path(node: &str, pod_uid: &str, pv: &str) -> PathBuf {
    dir()
        .join("nodes")
        .join(safe(node))
        .join("pods")
        .join(safe(pod_uid))
        .join("volumes/kubernetes.io~csi")
        .join(safe(pv))
        .join("mount")
}

fn staging_path(node: &str, driver: &str, handle: &str) -> PathBuf {
    dir()
        .join("nodes")
        .join(safe(node))
        .join("plugins/kubernetes.io/csi")
        .join(safe(driver))
        .join(sha_hex(handle))
        .join("globalmount")
}

fn va_name(driver: &str, node: &str, pv: &str) -> String {
    format!("csi-{}", sha_hex(&format!("{pv}{driver}{node}")))
}

/// Pod 的 uid（还没分配时用任务号）
fn pod_key(t: &crate::state::Task) -> String {
    if t.meta.uid.is_empty() {
        format!("task-{}", t.id)
    } else {
        t.meta.uid.clone()
    }
}

/// Pod 用的外部 CSI 卷：(PV 名, 来源, 只读, PVC 名)
fn pod_volumes(s: &State, t: &crate::state::Task) -> Vec<(String, CsiSource, bool, String)> {
    let mut out = Vec::new();
    for v in &t.spec.volumes {
        let crate::storage::VolSource::Pvc { claim, read_only } = &v.source else {
            continue;
        };
        let Some(pv) = s
            .pvcs
            .get(&(t.meta.namespace.clone(), claim.clone()))
            .and_then(|c| c.volume.as_ref())
            .and_then(|n| s.pvs.get(n))
        else {
            continue;
        };
        let Some(src) = pv.csi.clone().filter(|c| external_driver(s, &c.driver)) else {
            continue;
        };
        let mounts: Vec<&crate::storage::Mount> = t
            .spec
            .mounts
            .iter()
            .filter(|m| m.volume == v.name)
            .collect();
        let ro = *read_only
            || src.read_only
            || (!mounts.is_empty() && mounts.iter().all(|m| m.read_only));
        out.push((pv.name.clone(), src, ro, claim.clone()));
    }
    out
}

/// PVC 的访问模式 → CSI 的 AccessMode
fn access_mode(modes: &[String]) -> u64 {
    if modes.iter().any(|m| m == "ReadWriteMany") {
        5
    } else if modes.iter().any(|m| m == "ReadOnlyMany") && modes.len() == 1 {
        3
    } else {
        1
    }
}

fn cap_of(modes: &[String], fs_type: &str) -> Cap {
    Cap {
        mode: access_mode(modes),
        fs_type: fs_type.to_string(),
        mount_flags: vec![],
    }
}

/// 存储类 / 快照类的参数里去掉 `csi.storage.k8s.io/` 开头的（那些是给 sidecar 的）
fn driver_params(p: &[(String, String)]) -> Vec<(String, String)> {
    p.iter()
        .filter(|(k, _)| !k.starts_with("csi.storage.k8s.io/"))
        .cloned()
        .collect()
}

// ------------------------------------------------------------------ 调度器的入口

/// 调度器给 Pod 选好了节点：它的 CSI 卷在这个节点上都准备好了才返回 Ok（然后发 RUN），
/// 否则记下要求（后台线程去做），返回写进 Pod 状态的原因。
pub fn node_ready(s: &State, id: u64, node: &str) -> Result<(), String> {
    let Some(t) = s.tasks.get(&id) else {
        return Ok(());
    };
    let vols = pod_volumes(s, t);
    if vols.is_empty() {
        return Ok(());
    }
    let uid = pod_key(t);
    rt(|r| {
        r.want.insert(uid.clone(), node.to_string());
        let missing: Vec<&str> = vols
            .iter()
            .filter(|(pv, ..)| {
                !r.ready
                    .contains(&(uid.clone(), pv.clone(), node.to_string()))
            })
            .map(|(pv, ..)| pv.as_str())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let err = r
            .errors
            .get(&uid)
            .map(|e| format!(": {e}"))
            .unwrap_or_default();
        Err(format!(
            "ContainerCreating: waiting for CSI volume {} on node {node}{err}",
            missing.join(", ")
        ))
    })
}

// ------------------------------------------------------------------ 后台线程

pub fn run(st: Shared) {
    loop {
        if st.lock().unwrap().is_leader() {
            step(&st);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 一轮：各个角色依次做一遍。
pub fn step(st: &Shared) {
    if drivers(&st.lock().unwrap()).is_empty() {
        return;
    }
    provision(st);
    attach_and_mount(st);
    cleanup(st);
    expand(st);
    snapshots(st);
    delete_released(st);
}

fn event(s: &mut State, obj: ObjRef, source: &str, reason: &str, msg: &str) {
    s.event_for(Some(obj), "control-plane", source, reason, msg);
}

fn pvc_ref(s: &State, ns: &str, name: &str) -> ObjRef {
    ObjRef::of(s, "PersistentVolumeClaim", ns, name)
}

fn custom_ref(s: &State, crd: &str, kind: &str, ns: &str, name: &str) -> ObjRef {
    ObjRef {
        kind: kind.into(),
        ns: ns.into(),
        name: name.into(),
        uid: s
            .custom
            .get(crd)
            .and_then(|m| m.get(&(ns.to_string(), name.to_string())))
            .map(|o| o.uid.clone())
            .unwrap_or_default(),
    }
}

fn custom_get(s: &State, crd: &str, ns: &str, name: &str) -> Option<CustomObj> {
    s.custom
        .get(crd)?
        .get(&(ns.to_string(), name.to_string()))
        .cloned()
}

fn custom_list(s: &State, crd: &str) -> Vec<((String, String), CustomObj)> {
    s.custom
        .get(crd)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// 建或者整个替换一个内置扩展资源的对象（保留 uid、创建时间）
fn custom_put(s: &mut State, crd: &str, ns: &str, name: &str, obj: Json) {
    let key = (ns.to_string(), name.to_string());
    let m = s.custom.entry(crd.to_string()).or_default();
    match m.get_mut(&key) {
        Some(o) => {
            if o.obj != obj {
                o.obj = obj;
            }
        }
        None => {
            m.insert(
                key,
                CustomObj {
                    obj,
                    created: crate::state::unix_now(),
                    uid: crate::uid::new(),
                    generation: 1,
                    managed: vec![],
                },
            );
        }
    }
}

/// 改一个对象的 status（对象不在了就不改）
fn set_status(s: &mut State, crd: &str, ns: &str, name: &str, f: impl FnOnce(&mut Json)) {
    let key = (ns.to_string(), name.to_string());
    let Some(m) = s.custom.get_mut(crd) else {
        return;
    };
    let Some(o) = m.get_mut(&key) else { return };
    let mut st = o.obj.get("status").cloned().unwrap_or(Json::Obj(vec![]));
    if !matches!(st, Json::Obj(_)) {
        st = Json::Obj(vec![]);
    }
    let before = st.clone();
    f(&mut st);
    if st != before {
        o.obj.set("status", st);
    }
}

fn custom_delete(s: &mut State, crd: &str, ns: &str, name: &str) {
    if let Some(m) = s.custom.get_mut(crd) {
        m.remove(&(ns.to_string(), name.to_string()));
    }
}

fn now_rfc3339() -> String {
    crate::k8s::rfc3339(crate::state::unix_now())
}

fn error_json(msg: &str) -> Json {
    Json::Obj(vec![
        ("message".into(), Json::Str(msg.into())),
        ("time".into(), Json::Str(now_rfc3339())),
    ])
}

// ------------------------------------------------------------------ 建卷 / 删卷

struct ProvJob {
    key: (String, String),
    pvc_uid: String,
    pv: String,
    bytes: u64,
    modes: Vec<String>,
    class: StorageClass,
    driver: Driver,
    source: Option<Source>,
}

fn default_class(s: &State) -> Option<String> {
    s.storage_classes
        .values()
        .find(|c| c.default)
        .map(|c| c.name.clone())
}

fn provision(st: &Shared) {
    let jobs: Vec<ProvJob> = {
        let mut s = st.lock().unwrap();
        let ds = drivers(&s);
        let mut jobs = Vec::new();
        let mut notes: Vec<(ObjRef, String, String)> = Vec::new();
        for (key, c) in s.pvcs.iter() {
            if c.deleting || c.volume.is_some() {
                continue;
            }
            let Some(sc) = c
                .class
                .clone()
                .or_else(|| default_class(&s))
                .and_then(|n| s.storage_classes.get(&n).cloned())
            else {
                continue;
            };
            let Some(d) = ds.iter().find(|d| d.name == sc.provisioner) else {
                continue;
            };
            let pvc_uid = if c.meta.uid.is_empty() {
                continue;
            } else {
                c.meta.uid.clone()
            };
            if !due(&format!("prov:{pvc_uid}")) {
                continue;
            }
            // 数据来源：快照（要先 readyToUse）或者另一个 PVC（克隆）
            let source = match &c.data_source {
                None => None,
                Some(ds) if ds.kind == "VolumeSnapshot" && ds.group == crate::extres::SNAPSHOT => {
                    let vs = custom_get(&s, SNAPSHOT_RES, &key.0, &ds.name);
                    let ready = vs.as_ref().and_then(|v| {
                        (v.obj.at(&["status", "readyToUse"]).and_then(Json::bool) == Some(true))
                            .then(|| {
                                v.obj
                                    .at(&["status", "boundVolumeSnapshotContentName"])
                                    .and_then(Json::str)
                                    .map(String::from)
                            })
                            .flatten()
                    });
                    let handle = ready
                        .as_ref()
                        .and_then(|n| custom_get(&s, SNAP_CONTENT, "", n))
                        .and_then(|vc| {
                            vc.obj
                                .at(&["status", "snapshotHandle"])
                                .and_then(Json::str)
                                .map(String::from)
                        });
                    match handle {
                        Some(h) => Some(Source::Snapshot(h)),
                        None => {
                            let why = if vs.is_none() {
                                format!("volumesnapshot \"{}\" not found", ds.name)
                            } else {
                                format!(
                                    "waiting for volumesnapshot {}/{} to be ready",
                                    key.0, ds.name
                                )
                            };
                            notes.push((pvc_ref(&s, &key.0, &key.1), "Provisioning".into(), why));
                            continue;
                        }
                    }
                }
                Some(ds) if ds.kind == "PersistentVolumeClaim" && ds.group.is_empty() => {
                    let src = s
                        .pvcs
                        .get(&(key.0.clone(), ds.name.clone()))
                        .and_then(|p| p.volume.as_ref())
                        .and_then(|v| s.pvs.get(v))
                        .and_then(|pv| pv.csi.clone());
                    match src {
                        Some(cs) if cs.driver == d.name => Some(Source::Volume(cs.handle)),
                        _ => {
                            notes.push((
                                pvc_ref(&s, &key.0, &key.1),
                                "ProvisioningFailed".into(),
                                format!("failed to provision volume with StorageClass {:?}: the source claim {:?} is not bound to a volume of driver {}", sc.name, ds.name, d.name),
                            ));
                            continue;
                        }
                    }
                }
                Some(ds) => {
                    notes.push((
                        pvc_ref(&s, &key.0, &key.1),
                        "ProvisioningFailed".into(),
                        format!("failed to provision volume with StorageClass {:?}: data source {}/{} is not supported", sc.name, ds.kind, ds.name),
                    ));
                    continue;
                }
            };
            jobs.push(ProvJob {
                key: key.clone(),
                pvc_uid: pvc_uid.clone(),
                pv: format!("pvc-{pvc_uid}"),
                bytes: c.request,
                modes: c.access_modes.clone(),
                class: sc.clone(),
                driver: d.clone(),
                source,
            });
        }
        for (o, reason, msg) in notes {
            let src = format!("{}_akd", "external-provisioner");
            event(&mut s, o, &src, &reason, &msg);
        }
        jobs
    };
    for j in jobs {
        let rkey = format!("prov:{}", j.pvc_uid);
        let params: Vec<(String, String)> = j.class.parameters.clone();
        let fs_type = params
            .iter()
            .find(|(k, _)| k == "csi.storage.k8s.io/fstype")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        {
            let mut s = st.lock().unwrap();
            let o = pvc_ref(&s, &j.key.0, &j.key.1);
            event(
                &mut s,
                o,
                &j.driver.name,
                "Provisioning",
                &format!(
                    "External provisioner is provisioning volume for claim \"{}/{}\"",
                    j.key.0, j.key.1
                ),
            );
        }
        let r = j.driver.ep().map_err(|e| e.to_string()).and_then(|ep| {
            let caps = ctrl_caps(&j.driver)?;
            if !caps.contains(&1) {
                return Err(format!(
                    "driver {} does not support dynamic provisioning (no CREATE_DELETE_VOLUME controller capability)",
                    j.driver.name
                ));
            }
            pb::create_volume(
                &ep,
                &j.pv,
                j.bytes,
                &[cap_of(&j.modes, &fs_type)],
                &driver_params(&params),
                j.source.as_ref(),
            )
            .map_err(|e| e.to_string())
        });
        let mut s = st.lock().unwrap();
        match r {
            Err(e) => {
                failed(&rkey);
                let o = pvc_ref(&s, &j.key.0, &j.key.1);
                event(
                    &mut s,
                    o,
                    &j.driver.name,
                    "ProvisioningFailed",
                    &format!(
                        "failed to provision volume with StorageClass {:?}: {e}",
                        j.class.name
                    ),
                );
            }
            Ok(vol) => {
                succeeded(&rkey);
                let still = s
                    .pvcs
                    .get(&j.key)
                    .is_some_and(|c| c.meta.uid == j.pvc_uid && c.volume.is_none() && !c.deleting);
                if !still {
                    // PVC 在建卷的时候删掉了：卷马上删掉
                    drop(s);
                    if let Ok(ep) = j.driver.ep() {
                        let _ = pb::delete_volume(&ep, &vol.id);
                    }
                    continue;
                }
                let pv = crate::storage::Pv {
                    name: j.pv.clone(),
                    labels: vec![],
                    capacity: if vol.capacity > 0 {
                        vol.capacity
                    } else {
                        j.bytes
                    },
                    access_modes: j.modes.clone(),
                    reclaim: j.class.reclaim.clone(),
                    class: j.class.name.clone(),
                    claim: Some(j.key.clone()),
                    phase: "Bound".into(),
                    created: crate::state::unix_now(),
                    files: BTreeMap::new(),
                    local: None,
                    node: None,
                    uid: crate::uid::new(),
                    csi: Some(CsiSource {
                        driver: j.driver.name.clone(),
                        handle: vol.id.clone(),
                        fs_type: fs_type.clone(),
                        attrs: vol.context.clone(),
                        read_only: false,
                    }),
                };
                s.pvs.insert(j.pv.clone(), pv);
                if let Some(c) = s.pvcs.get_mut(&j.key) {
                    c.volume = Some(j.pv.clone());
                    if c.class.is_none() {
                        c.class = Some(j.class.name.clone());
                    }
                }
                let o = pvc_ref(&s, &j.key.0, &j.key.1);
                event(
                    &mut s,
                    o,
                    &j.driver.name,
                    "ProvisioningSucceeded",
                    &format!("Successfully provisioned volume {}", j.pv),
                );
            }
        }
    }
}

/// 回收策略 Delete 的 PV，PVC 删掉以后：DeleteVolume 成功了才删 PV。
fn delete_released(st: &Shared) {
    let jobs: Vec<(String, Driver, String)> = {
        let s = st.lock().unwrap();
        let ds = drivers(&s);
        s.pvs
            .values()
            .filter(|p| p.phase == "Released" && p.reclaim == "Delete")
            .filter_map(|p| {
                let c = p.csi.as_ref()?;
                let d = ds.iter().find(|d| d.name == c.driver)?;
                // 还 attach 在节点上的先等 detach
                let attached = custom_list(&s, ATTACHMENT).iter().any(|(_, o)| {
                    o.obj
                        .at(&["spec", "source", "persistentVolumeName"])
                        .and_then(Json::str)
                        == Some(p.name.as_str())
                });
                let mounted = rt(|r| r.staged.keys().any(|(_, pv)| *pv == p.name));
                (!attached && !mounted && due(&format!("del:{}", p.name)))
                    .then(|| (p.name.clone(), d.clone(), c.handle.clone()))
            })
            .collect()
    };
    for (pv, d, handle) in jobs {
        let r = d
            .ep()
            .map_err(|e| e.to_string())
            .and_then(|ep| pb::delete_volume(&ep, &handle).map_err(|e| e.to_string()));
        let mut s = st.lock().unwrap();
        let o = ObjRef::of(&s, "PersistentVolume", "", &pv);
        match r {
            Ok(()) => {
                succeeded(&format!("del:{pv}"));
                s.pvs.remove(&pv);
                event(
                    &mut s,
                    o,
                    &d.name,
                    "VolumeDeleted",
                    &format!("Deleted volume {handle} (persistentvolume {pv})"),
                );
            }
            Err(e) => {
                failed(&format!("del:{pv}"));
                event(&mut s, o, &d.name, "VolumeFailedDelete", &e);
            }
        }
    }
}

// ------------------------------------------------------------------ attach、stage、publish

/// 一个 Pod 在一个节点上要用的一个卷
#[derive(Debug, Clone)]
struct Need {
    pod_uid: String,
    pod: (String, String),
    sa: String,
    node: String,
    pv: String,
    src: CsiSource,
    ro: bool,
    modes: Vec<String>,
    driver: Driver,
}

/// 现在要挂着的卷：在跑的 Pod 和调度器在等卷的 Pod
fn needs(s: &State) -> Vec<Need> {
    let ds = drivers(s);
    let want = rt(|r| r.want.clone());
    let mut out = Vec::new();
    for t in s.tasks.values() {
        if t.phase.finished() {
            continue;
        }
        let uid = pod_key(t);
        let node = match (t.phase, &t.node) {
            (Phase::Running, Some(n)) => n.clone(),
            (Phase::Pending, _) => match want.get(&uid) {
                Some(n) => n.clone(),
                None => continue,
            },
            _ => continue,
        };
        for (pv, src, ro, claim) in pod_volumes(s, t) {
            let Some(d) = ds.iter().find(|d| d.name == src.driver) else {
                continue;
            };
            let modes = s
                .pvcs
                .get(&(t.meta.namespace.clone(), claim))
                .map(|c| c.access_modes.clone())
                .unwrap_or_default();
            out.push(Need {
                pod_uid: uid.clone(),
                pod: (t.meta.namespace.clone(), t.meta.name.clone()),
                sa: t
                    .spec
                    .service_account
                    .clone()
                    .unwrap_or_else(|| crate::serviceaccount::DEFAULT.into()),
                node: node.clone(),
                pv,
                src,
                ro,
                modes,
                driver: d.clone(),
            });
        }
    }
    out
}

fn pod_event(st: &Shared, n: &Need, reason: &str, msg: &str) {
    let mut s = st.lock().unwrap();
    let o = ObjRef::of(&s, "Pod", &n.pod.0, &n.pod.1);
    // attach 是 attachdetach-controller 的事，mount 是 kubelet 的（和 Kubernetes 的事件来源一样）
    let source = if reason.contains("Attach") {
        "attachdetach-controller"
    } else {
        "kubelet"
    };
    s.event_for(Some(o), &n.node, source, reason, msg);
}

fn mount_error(st: &Shared, n: &Need, reason: &str, msg: String) {
    rt(|r| r.errors.insert(n.pod_uid.clone(), msg.clone()));
    pod_event(st, n, reason, &msg);
}

/// 卷在节点上 attach 好（需要的话），返回 publish_context。
fn ensure_attached(st: &Shared, n: &Need) -> Result<Vec<(String, String)>, String> {
    let caps = ctrl_caps(&n.driver)?;
    if !n.driver.attach_required || !caps.contains(&2) {
        return Ok(vec![]);
    }
    let name = va_name(&n.driver.name, &n.node, &n.pv);
    let va = {
        let mut s = st.lock().unwrap();
        match custom_get(&s, ATTACHMENT, "", &name) {
            Some(v) => v.obj,
            None => {
                let obj = Json::parse(
                    &Obj::new()
                        .s("apiVersion", "storage.k8s.io/v1")
                        .s("kind", "VolumeAttachment")
                        .raw(
                            "metadata",
                            &Obj::new()
                                .s("name", &name)
                                .raw("annotations", &format!(r#"{{"{MANAGED}":"true"}}"#))
                                .finish(),
                        )
                        .raw(
                            "spec",
                            &Obj::new()
                                .s("attacher", &n.driver.name)
                                .s("nodeName", &n.node)
                                .raw(
                                    "source",
                                    &Obj::new().s("persistentVolumeName", &n.pv).finish(),
                                )
                                .finish(),
                        )
                        .raw("status", r#"{"attached":false}"#)
                        .finish(),
                )
                .unwrap_or(Json::Null);
                custom_put(&mut s, ATTACHMENT, "", &name, obj.clone());
                obj
            }
        }
    };
    if va.at(&["status", "attached"]).and_then(Json::bool) == Some(true) {
        return Ok(crate::k8s::labels_of(
            va.at(&["status", "attachmentMetadata"]),
        ));
    }
    let rkey = format!("attach:{name}");
    if !due(&rkey) {
        return Err(format!(
            "AttachVolume.Attach of volume {:?} is being retried",
            n.pv
        ));
    }
    let (_, node_id) = node_caps(&n.driver, &n.node)?;
    let ep = n.driver.ep()?;
    let r = pb::controller_publish(
        &ep,
        &n.src.handle,
        &node_id,
        &cap_of(&n.modes, &n.src.fs_type),
        n.ro,
        &n.src.attrs,
    );
    let mut s = st.lock().unwrap();
    match r {
        Ok(ctx) => {
            succeeded(&rkey);
            rt(|r| {
                r.attached.insert(
                    name.clone(),
                    (n.driver.name.clone(), n.src.handle.clone(), node_id.clone()),
                )
            });
            set_status(&mut s, ATTACHMENT, "", &name, |st| {
                st.set("attached", Json::Bool(true));
                st.set(
                    "attachmentMetadata",
                    Json::parse(&crate::k8s::labels_json(&ctx)).unwrap_or(Json::Null),
                );
                st.remove("attachError");
            });
            let o = ObjRef::of(&s, "Pod", &n.pod.0, &n.pod.1);
            s.event_for(
                Some(o),
                &n.node,
                "attachdetach-controller",
                "SuccessfulAttachVolume",
                &format!("AttachVolume.Attach succeeded for volume {:?}", n.pv),
            );
            Ok(ctx)
        }
        Err(e) => {
            failed(&rkey);
            set_status(&mut s, ATTACHMENT, "", &name, |st| {
                st.set("attached", Json::Bool(false));
                st.set("attachError", error_json(&e.to_string()));
            });
            drop(s);
            let msg = format!("AttachVolume.Attach failed for volume {:?} : {e}", n.pv);
            mount_error(st, n, "FailedAttachVolume", msg.clone());
            Err(msg)
        }
    }
}

fn attach_and_mount(st: &Shared) {
    let list = needs(&st.lock().unwrap());
    for n in list {
        if rt(|r| r.published.contains_key(&(n.pod_uid.clone(), n.pv.clone()))) {
            rt(|r| {
                r.ready
                    .insert((n.pod_uid.clone(), n.pv.clone(), n.node.clone()))
            });
            continue;
        }
        let ctx = match ensure_attached(st, &n) {
            Ok(c) => c,
            Err(e) => {
                rt(|r| r.errors.insert(n.pod_uid.clone(), e));
                continue;
            }
        };
        let mkey = format!("mount:{}:{}", n.pod_uid, n.pv);
        if !due(&mkey) {
            continue;
        }
        let r: Result<Published, (String, String)> = (|| {
            let (caps, _) =
                node_caps(&n.driver, &n.node).map_err(|e| ("FailedMount".to_string(), e))?;
            let ep = n
                .driver
                .node_ep(&n.node)
                .map_err(|e| ("FailedMount".to_string(), e))?;
            let cap = cap_of(&n.modes, &n.src.fs_type);
            let mut staging = String::new();
            if caps.contains(&1) {
                let sp = staging_path(&n.node, &n.driver.name, &n.src.handle);
                staging = sp.display().to_string();
                let key = (n.node.clone(), n.pv.clone());
                if !rt(|r| r.staged.contains_key(&key)) {
                    std::fs::create_dir_all(&sp).map_err(|e| {
                        (
                            "FailedMount".to_string(),
                            format!("mkdir {}: {e}", sp.display()),
                        )
                    })?;
                    pb::node_stage(&ep, &n.src.handle, &ctx, &staging, &cap, &n.src.attrs)
                        .map_err(|e| {
                            (
                                "FailedMount".to_string(),
                                format!(
                                    "MountVolume.MountDevice failed for volume {:?} : {e}",
                                    n.pv
                                ),
                            )
                        })?;
                    rt(|r| {
                        r.staged.insert(
                            key,
                            (staging.clone(), n.driver.name.clone(), n.src.handle.clone()),
                        )
                    });
                }
            }
            let tp = target_path(&n.node, &n.pod_uid, &n.pv);
            if let Some(parent) = tp.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    (
                        "FailedMount".to_string(),
                        format!("mkdir {}: {e}", parent.display()),
                    )
                })?;
            }
            let target = tp.display().to_string();
            let mut vctx = n.src.attrs.clone();
            if n.driver.pod_info {
                for (k, v) in [
                    ("csi.storage.k8s.io/pod.name", n.pod.1.clone()),
                    ("csi.storage.k8s.io/pod.namespace", n.pod.0.clone()),
                    ("csi.storage.k8s.io/pod.uid", n.pod_uid.clone()),
                    ("csi.storage.k8s.io/serviceAccount.name", n.sa.clone()),
                    ("csi.storage.k8s.io/ephemeral", "false".into()),
                ] {
                    vctx.push((k.into(), v));
                }
            }
            pb::node_publish(
                &ep,
                &n.src.handle,
                &ctx,
                &staging,
                &target,
                &cap,
                n.ro,
                &vctx,
            )
            .map_err(|e| {
                (
                    "FailedMount".to_string(),
                    format!("MountVolume.SetUp failed for volume {:?} : {e}", n.pv),
                )
            })?;
            Ok(Published {
                node: n.node.clone(),
                driver: n.driver.name.clone(),
                handle: n.src.handle.clone(),
                target,
                staging,
            })
        })();
        match r {
            Ok(p) => {
                succeeded(&mkey);
                rt(|r| {
                    r.published.insert((n.pod_uid.clone(), n.pv.clone()), p);
                    r.ready
                        .insert((n.pod_uid.clone(), n.pv.clone(), n.node.clone()));
                    r.errors.remove(&n.pod_uid);
                });
                record_node_id(st, &n);
            }
            Err((reason, msg)) => {
                failed(&mkey);
                mount_error(st, &n, &reason, msg);
            }
        }
    }
}

/// CSINode：节点上每个驱动的 node_id（和 kubelet 注册插件时写的一样）
fn record_node_id(st: &Shared, n: &Need) {
    let Some((_, id)) = rt(|r| {
        r.node_caps
            .get(&(n.driver.name.clone(), n.node.clone()))
            .cloned()
    }) else {
        return;
    };
    let mut s = st.lock().unwrap();
    let mut drivers: Vec<Json> = custom_get(&s, CSI_NODE, "", &n.node)
        .and_then(|o| {
            o.obj
                .at(&["spec", "drivers"])
                .and_then(Json::arr)
                .map(<[Json]>::to_vec)
        })
        .unwrap_or_default();
    if drivers.iter().any(|d| {
        d.get("name").and_then(Json::str) == Some(&n.driver.name)
            && d.get("nodeID").and_then(Json::str) == Some(&id)
    }) {
        return;
    }
    drivers.retain(|d| d.get("name").and_then(Json::str) != Some(&n.driver.name));
    drivers.push(Json::Obj(vec![
        ("name".into(), Json::Str(n.driver.name.clone())),
        ("nodeID".into(), Json::Str(id)),
        ("topologyKeys".into(), Json::Null),
    ]));
    let obj = Json::Obj(vec![
        ("apiVersion".into(), Json::Str("storage.k8s.io/v1".into())),
        ("kind".into(), Json::Str("CSINode".into())),
        (
            "metadata".into(),
            Json::Obj(vec![("name".into(), Json::Str(n.node.clone()))]),
        ),
        (
            "spec".into(),
            Json::Obj(vec![("drivers".into(), Json::Arr(drivers))]),
        ),
    ]);
    custom_put(&mut s, CSI_NODE, "", &n.node, obj);
}

/// 不再需要的：NodeUnpublish、NodeUnstage、detach（ControllerUnpublish 后删 VolumeAttachment）。
fn cleanup(st: &Shared) {
    let (list, ds, vas, pods) = {
        let s = st.lock().unwrap();
        let pods: BTreeMap<String, (Phase, Option<String>)> = s
            .tasks
            .values()
            .map(|t| (pod_key(t), (t.phase, t.node.clone())))
            .collect();
        (needs(&s), drivers(&s), custom_list(&s, ATTACHMENT), pods)
    };
    let wanted: BTreeSet<(String, String, String)> = list
        .iter()
        .map(|n| (n.pod_uid.clone(), n.pv.clone(), n.node.clone()))
        .collect();
    let on_node: BTreeSet<(String, String)> = list
        .iter()
        .map(|n| (n.node.clone(), n.pv.clone()))
        .collect();
    // 调度器的要求：Pod 已经在跑、或者没了的，去掉
    rt(|r| {
        // 只留还在 Pending 的（绑定以后按它在跑的节点算）
        r.want
            .retain(|uid, _| matches!(pods.get(uid), Some((Phase::Pending, _))));
        r.ready.retain(|k| wanted.contains(k));
        r.errors.retain(|uid, _| pods.contains_key(uid));
    });
    let find = |name: &str| ds.iter().find(|d| d.name == name).cloned();
    // NodeUnpublish
    let stale: Vec<((String, String), Published)> = rt(|r| {
        r.published
            .iter()
            .filter(|((uid, pv), p)| !wanted.contains(&(uid.clone(), pv.clone(), p.node.clone())))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    });
    for ((uid, pv), p) in stale {
        let key = format!("unpublish:{uid}:{pv}");
        if !due(&key) {
            continue;
        }
        let Some(d) = find(&p.driver) else { continue };
        let r = d
            .node_ep(&p.node)
            .map_err(|e| e.to_string())
            .and_then(|ep| {
                pb::node_unpublish(&ep, &p.handle, &p.target).map_err(|e| e.to_string())
            });
        match r {
            Ok(()) => {
                succeeded(&key);
                rt(|r| r.published.remove(&(uid.clone(), pv.clone())));
                // kubelet 也会删掉空的 Pod 卷目录
                remove_empty_dirs(Path::new(&p.target), &dir());
            }
            Err(e) => {
                failed(&key);
                let mut s = st.lock().unwrap();
                let o = ObjRef::of(&s, "PersistentVolume", "", &pv);
                s.event_for(
                    Some(o),
                    &p.node,
                    "kubelet",
                    "FailedUnMount",
                    &format!("UnmountVolume.TearDown failed for volume {pv:?} : {e}"),
                );
            }
        }
    }
    // NodeUnstage：这个节点上没有 Pod 再用这个卷
    let unstage: Vec<((String, String), (String, String, String))> = rt(|r| {
        r.staged
            .iter()
            .filter(|((node, pv), _)| {
                !on_node.contains(&(node.clone(), pv.clone()))
                    && !r
                        .published
                        .iter()
                        .any(|((_, p), x)| p == pv && x.node == *node)
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    });
    for ((node, pv), (staging, driver, handle)) in unstage {
        let key = format!("unstage:{node}:{pv}");
        if !due(&key) {
            continue;
        }
        let Some(d) = find(&driver) else { continue };
        let r = d
            .node_ep(&node)
            .map_err(|e| e.to_string())
            .and_then(|ep| pb::node_unstage(&ep, &handle, &staging).map_err(|e| e.to_string()));
        match r {
            Ok(()) => {
                succeeded(&key);
                rt(|r| r.staged.remove(&(node.clone(), pv.clone())));
                remove_empty_dirs(Path::new(&staging), &dir());
            }
            Err(e) => {
                failed(&key);
                let mut s = st.lock().unwrap();
                let o = ObjRef::of(&s, "PersistentVolume", "", &pv);
                s.event_for(
                    Some(o),
                    &node,
                    "kubelet",
                    "FailedUnMount",
                    &format!("UnmountDevice failed for volume {pv:?} : {e}"),
                );
            }
        }
    }
    // detach：akd 建的 VolumeAttachment 不再需要时；用户删掉了的 VolumeAttachment 也要 ControllerUnpublish
    let (staged, published) = rt(|r| (r.staged.clone(), r.published.clone()));
    let mut detach: Vec<(String, String, String, String, String, bool)> = Vec::new();
    for ((_, name), o) in &vas {
        let g = |p: &[&str]| o.obj.at(p).and_then(Json::str).unwrap_or("").to_string();
        let (driver, node, pv) = (
            g(&["spec", "attacher"]),
            g(&["spec", "nodeName"]),
            g(&["spec", "source", "persistentVolumeName"]),
        );
        let managed = o
            .obj
            .at(&["metadata", "annotations", MANAGED])
            .and_then(Json::str)
            == Some("true");
        let busy = on_node.contains(&(node.clone(), pv.clone()))
            || staged.contains_key(&(node.clone(), pv.clone()))
            || published
                .values()
                .any(|p| p.node == node && published_pv(&published, p, &pv));
        if managed && !busy {
            detach.push((name.clone(), driver, node, pv, String::new(), true));
        }
    }
    let gone: Vec<(String, (String, String, String))> = rt(|r| {
        r.attached
            .iter()
            .filter(|(name, _)| !vas.iter().any(|((_, n), _)| n == *name))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    });
    for (name, (driver, handle, node_id)) in gone {
        detach.push((
            name,
            driver,
            String::new(),
            String::new(),
            format!("{handle}\n{node_id}"),
            false,
        ));
    }
    for (name, driver, node, pv, known, delete_obj) in detach {
        let key = format!("detach:{name}");
        if !due(&key) {
            continue;
        }
        let Some(d) = find(&driver) else { continue };
        // 卷和 node_id：VolumeAttachment 还在的从 PV 和 CSINode 里找，不在了的用记下的
        let ids = if let Some((h, n)) = known.split_once('\n') {
            Some((h.to_string(), n.to_string()))
        } else {
            let s = st.lock().unwrap();
            let handle = s
                .pvs
                .get(&pv)
                .and_then(|p| p.csi.as_ref())
                .map(|c| c.handle.clone());
            let node_id = rt(|r| r.attached.get(&name).map(|x| x.2.clone()))
                .or_else(|| {
                    rt(|r| {
                        r.node_caps
                            .get(&(driver.clone(), node.clone()))
                            .map(|x| x.1.clone())
                    })
                })
                .or_else(|| {
                    custom_get(&s, CSI_NODE, "", &node).and_then(|o| {
                        o.obj
                            .at(&["spec", "drivers"])
                            .and_then(Json::arr)
                            .and_then(|a| {
                                a.iter()
                                    .find(|x| x.get("name").and_then(Json::str) == Some(&driver))
                                    .and_then(|x| {
                                        x.get("nodeID").and_then(Json::str).map(String::from)
                                    })
                            })
                    })
                });
            handle.zip(node_id)
        };
        let r = match &ids {
            // PV 已经没了（或者从没 attach 成功过）：没有可 detach 的
            None => Ok(()),
            Some((h, nid)) => d
                .ep()
                .map_err(|e| e.to_string())
                .and_then(|ep| pb::controller_unpublish(&ep, h, nid).map_err(|e| e.to_string())),
        };
        let mut s = st.lock().unwrap();
        match r {
            Ok(()) => {
                succeeded(&key);
                rt(|r| r.attached.remove(&name));
                if delete_obj {
                    custom_delete(&mut s, ATTACHMENT, "", &name);
                }
            }
            Err(e) => {
                failed(&key);
                set_status(&mut s, ATTACHMENT, "", &name, |st| {
                    st.set("detachError", error_json(&e));
                });
                let o = ObjRef::of(&s, "PersistentVolume", "", &pv);
                s.event_for(
                    Some(o),
                    &node,
                    "attachdetach-controller",
                    "FailedDetachVolume",
                    &format!("DetachVolume.Detach failed for volume {pv:?} : {e}"),
                );
            }
        }
    }
}

fn published_pv(all: &BTreeMap<(String, String), Published>, p: &Published, pv: &str) -> bool {
    all.iter()
        .any(|((_, v), x)| v == pv && x.target == p.target)
}

/// 删掉 path 往上的空目录（到 base 为止）
fn remove_empty_dirs(path: &Path, base: &Path) {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p == base || !p.starts_with(base) {
            break;
        }
        // 已经不在了（驱动删掉了 publish 的目标）就接着往上删
        if std::fs::symlink_metadata(p).is_ok() && std::fs::remove_dir(p).is_err() {
            break;
        }
        cur = p.parent();
    }
}

// ------------------------------------------------------------------ 扩容

fn expand(st: &Shared) {
    let jobs: Vec<(
        String,
        (String, String),
        u64,
        CsiSource,
        Vec<String>,
        Driver,
    )> = {
        let s = st.lock().unwrap();
        let ds = drivers(&s);
        s.pvcs
            .iter()
            .filter_map(|(k, c)| {
                let pv = s.pvs.get(c.volume.as_ref()?)?;
                let src = pv.csi.clone()?;
                let d = ds.iter().find(|d| d.name == src.driver)?;
                (c.request > pv.capacity && due(&format!("expand:{}", pv.name))).then(|| {
                    (
                        pv.name.clone(),
                        k.clone(),
                        c.request,
                        src,
                        c.access_modes.clone(),
                        d.clone(),
                    )
                })
            })
            .collect()
    };
    for (pv, claim, want, src, modes, d) in jobs {
        let key = format!("expand:{pv}");
        let caps = match ctrl_caps(&d) {
            Ok(c) => c,
            Err(e) => {
                failed(&key);
                let mut s = st.lock().unwrap();
                let o = pvc_ref(&s, &claim.0, &claim.1);
                event(&mut s, o, &d.name, "VolumeResizeFailed", &e);
                continue;
            }
        };
        if !caps.contains(&9) {
            failed(&key);
            if first_time(&format!("noexpand:{pv}:{want}")) {
                let mut s = st.lock().unwrap();
                let o = pvc_ref(&s, &claim.0, &claim.1);
                event(&mut s, o, &d.name, "VolumeResizeFailed", &format!("resize volume {pv:?} failed: driver {} does not support volume expansion (no EXPAND_VOLUME controller capability)", d.name));
            }
            continue;
        }
        {
            let mut s = st.lock().unwrap();
            let o = pvc_ref(&s, &claim.0, &claim.1);
            event(
                &mut s,
                o,
                &d.name,
                "Resizing",
                &format!("External resizer is resizing volume {pv}"),
            );
        }
        let r = d.ep().map_err(|e| e.to_string()).and_then(|ep| {
            pb::controller_expand(&ep, &src.handle, want, &cap_of(&modes, &src.fs_type))
                .map_err(|e| e.to_string())
        });
        match r {
            Err(e) => {
                failed(&key);
                let mut s = st.lock().unwrap();
                let o = pvc_ref(&s, &claim.0, &claim.1);
                event(
                    &mut s,
                    o,
                    &d.name,
                    "VolumeResizeFailed",
                    &format!("resize volume {pv:?} by resizer {:?} failed: {e}", d.name),
                );
            }
            Ok((bytes, node_needed)) => {
                succeeded(&key);
                {
                    let mut s = st.lock().unwrap();
                    if let Some(p) = s.pvs.get_mut(&pv) {
                        p.capacity = bytes.max(want);
                    }
                    let o = pvc_ref(&s, &claim.0, &claim.1);
                    event(
                        &mut s,
                        o,
                        &d.name,
                        "VolumeResizeSuccessful",
                        "Resize volume succeeded",
                    );
                }
                if node_needed {
                    node_expand(st, &d, &pv, &src.handle, bytes.max(want), &claim);
                }
            }
        }
    }
}

/// 挂着这个卷的节点上做 NodeExpandVolume
fn node_expand(
    st: &Shared,
    d: &Driver,
    pv: &str,
    handle: &str,
    bytes: u64,
    claim: &(String, String),
) {
    let targets: Vec<Published> = rt(|r| {
        r.published
            .iter()
            .filter(|((_, v), _)| v == pv)
            .map(|(_, p)| p.clone())
            .collect()
    });
    for p in targets {
        let r = node_caps(d, &p.node).and_then(|(caps, _)| {
            if !caps.contains(&3) {
                return Ok(());
            }
            let ep = d.node_ep(&p.node)?;
            pb::node_expand(&ep, handle, &p.target, bytes, &p.staging)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        let mut s = st.lock().unwrap();
        let o = pvc_ref(&s, &claim.0, &claim.1);
        match r {
            Ok(()) => event(
                &mut s,
                o,
                "kubelet",
                "FileSystemResizeSuccessful",
                &format!(
                    "MountVolume.NodeExpandVolume succeeded for volume {pv:?} {}",
                    p.node
                ),
            ),
            Err(e) => event(
                &mut s,
                o,
                "kubelet",
                "FileSystemResizeFailed",
                &format!("MountVolume.NodeExpandVolume failed for volume {pv:?} : {e}"),
            ),
        }
    }
}

// ------------------------------------------------------------------ 快照

fn snapshots(st: &Shared) {
    let (vss, classes, ds) = {
        let s = st.lock().unwrap();
        (
            custom_list(&s, SNAPSHOT_RES),
            custom_list(&s, SNAP_CLASS),
            drivers(&s),
        )
    };
    let find = |name: &str| ds.iter().find(|d| d.name == name).cloned();
    // 1. 还没绑定的 VolumeSnapshot：建 VolumeSnapshotContent（或者绑预先建好的）
    for ((ns, name), vs) in &vss {
        let bound = vs
            .obj
            .at(&["status", "boundVolumeSnapshotContentName"])
            .and_then(Json::str)
            .is_some_and(|b| !b.is_empty());
        if bound {
            continue;
        }
        let g = |p: &[&str]| vs.obj.at(p).and_then(Json::str).map(String::from);
        let mut s = st.lock().unwrap();
        if let Some(content) = g(&["spec", "source", "volumeSnapshotContentName"]) {
            // 预先建好的快照
            let Some(vc) = custom_get(&s, SNAP_CONTENT, "", &content) else {
                set_status(&mut s, SNAPSHOT_RES, ns, name, |st| {
                    st.set("readyToUse", Json::Bool(false));
                    st.set(
                        "error",
                        error_json(&format!("VolumeSnapshotContent {content:?} not found")),
                    );
                });
                continue;
            };
            let r = |k: &str| {
                vc.obj
                    .at(&["spec", "volumeSnapshotRef", k])
                    .and_then(Json::str)
                    .unwrap_or("")
                    .to_string()
            };
            if r("name") != *name || r("namespace") != *ns {
                set_status(&mut s, SNAPSHOT_RES, ns, name, |st| {
                    st.set("readyToUse", Json::Bool(false));
                    st.set("error", error_json(&format!("VolumeSnapshotContent {content:?} is bound to a different VolumeSnapshot")));
                });
                continue;
            }
            let handle = vc
                .obj
                .at(&["spec", "source", "snapshotHandle"])
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            let size = vc.obj.at(&["status", "restoreSize"]).and_then(Json::u64);
            set_status(&mut s, SNAP_CONTENT, "", &content, |st| {
                st.set("snapshotHandle", Json::Str(handle.clone()));
                st.set("readyToUse", Json::Bool(true));
            });
            set_status(&mut s, SNAPSHOT_RES, ns, name, |st| {
                st.set("boundVolumeSnapshotContentName", Json::Str(content.clone()));
                st.set("readyToUse", Json::Bool(true));
                if let Some(b) = size {
                    st.set("restoreSize", Json::Str(format_quantity(b)));
                }
                st.remove("error");
            });
            continue;
        }
        let Some(claim) = g(&["spec", "source", "persistentVolumeClaimName"]) else {
            continue;
        };
        let pv = s
            .pvcs
            .get(&(ns.clone(), claim.clone()))
            .and_then(|c| c.volume.as_ref())
            .and_then(|v| s.pvs.get(v))
            .cloned();
        let Some(src) = pv.and_then(|p| p.csi) else {
            let why = format!("failed to get input parameters to create snapshot for content: persistentvolumeclaim {claim:?} is not bound to a CSI volume");
            set_status(&mut s, SNAPSHOT_RES, ns, name, |st| {
                st.set("readyToUse", Json::Bool(false));
                st.set("error", error_json(&why));
            });
            if first_time(&format!("vsnopvc:{}:{claim}", vs.uid)) {
                let o = custom_ref(&s, SNAPSHOT_RES, "VolumeSnapshot", ns, name);
                event(
                    &mut s,
                    o,
                    "snapshot-controller",
                    "SnapshotContentCreationFailed",
                    &why,
                );
            }
            continue;
        };
        // 快照类：写了就用它，没写就用这个驱动的默认快照类
        let class = g(&["spec", "volumeSnapshotClassName"]).or_else(|| {
            classes
                .iter()
                .find(|(_, c)| {
                    c.obj.get("driver").and_then(Json::str) == Some(&src.driver)
                        && c.obj
                            .at(&[
                                "metadata",
                                "annotations",
                                "snapshot.storage.kubernetes.io/is-default-class",
                            ])
                            .and_then(Json::str)
                            == Some("true")
                })
                .map(|((_, n), _)| n.clone())
        });
        let class_obj = class.as_ref().and_then(|c| {
            classes
                .iter()
                .find(|((_, n), _)| n == c)
                .map(|(_, o)| o.obj.clone())
        });
        let Some(class_obj) =
            class_obj.filter(|c| c.get("driver").and_then(Json::str) == Some(&src.driver))
        else {
            let why = match &class {
                Some(c) => format!("failed to get input parameters to create snapshot: volumesnapshotclass {c:?} not found or not for driver {}", src.driver),
                None => format!("cannot find default snapshot class for driver {}", src.driver),
            };
            set_status(&mut s, SNAPSHOT_RES, ns, name, |st| {
                st.set("readyToUse", Json::Bool(false));
                st.set("error", error_json(&why));
            });
            if first_time(&format!("vsnoclass:{}", vs.uid)) {
                let o = custom_ref(&s, SNAPSHOT_RES, "VolumeSnapshot", ns, name);
                event(
                    &mut s,
                    o,
                    "snapshot-controller",
                    "SnapshotContentCreationFailed",
                    &why,
                );
            }
            continue;
        };
        let class = class.unwrap_or_default();
        let content = format!("snapcontent-{}", vs.uid);
        let policy = class_obj
            .get("deletionPolicy")
            .and_then(Json::str)
            .unwrap_or("Delete")
            .to_string();
        let vc = Obj::new()
            .s("apiVersion", "snapshot.storage.k8s.io/v1")
            .s("kind", "VolumeSnapshotContent")
            .raw("metadata", &Obj::new().s("name", &content).finish())
            .raw(
                "spec",
                &Obj::new()
                    .s("driver", &src.driver)
                    .s("deletionPolicy", &policy)
                    .raw(
                        "source",
                        &Obj::new().s("volumeHandle", &src.handle).finish(),
                    )
                    .s("volumeSnapshotClassName", &class)
                    .s("sourceVolumeMode", "Filesystem")
                    .raw(
                        "volumeSnapshotRef",
                        &Obj::new()
                            .s("apiVersion", "snapshot.storage.k8s.io/v1")
                            .s("kind", "VolumeSnapshot")
                            .s("name", name)
                            .s("namespace", ns)
                            .s("uid", &vs.uid)
                            .finish(),
                    )
                    .finish(),
            )
            .raw("status", r#"{"readyToUse":false}"#)
            .finish();
        if custom_get(&s, SNAP_CONTENT, "", &content).is_none() {
            custom_put(
                &mut s,
                SNAP_CONTENT,
                "",
                &content,
                Json::parse(&vc).unwrap_or(Json::Null),
            );
        }
        // 默认快照类写回 spec（和 snapshot-controller 一样）
        if vs.obj.at(&["spec", "volumeSnapshotClassName"]).is_none() {
            if let Some(o) = s
                .custom
                .get_mut(SNAPSHOT_RES)
                .and_then(|m| m.get_mut(&(ns.clone(), name.clone())))
            {
                if let Some(sp) = o.obj.get_mut("spec") {
                    sp.set("volumeSnapshotClassName", Json::Str(class.clone()));
                }
            }
        }
        set_status(&mut s, SNAPSHOT_RES, ns, name, |st| {
            st.set("boundVolumeSnapshotContentName", Json::Str(content.clone()));
            st.set("readyToUse", Json::Bool(false));
            st.remove("error");
        });
    }
    // 2. 没 ready 的 VolumeSnapshotContent（源是卷）：CreateSnapshot
    let (vss, vscs) = {
        let s = st.lock().unwrap();
        (custom_list(&s, SNAPSHOT_RES), custom_list(&s, SNAP_CONTENT))
    };
    for ((_, cname), vc) in &vscs {
        let g = |p: &[&str]| vc.obj.at(p).and_then(Json::str).unwrap_or("").to_string();
        let handle = g(&["spec", "source", "volumeHandle"]);
        if handle.is_empty()
            || vc.obj.at(&["status", "readyToUse"]).and_then(Json::bool) == Some(true)
        {
            continue;
        }
        let (rns, rname, ruid) = (
            g(&["spec", "volumeSnapshotRef", "namespace"]),
            g(&["spec", "volumeSnapshotRef", "name"]),
            g(&["spec", "volumeSnapshotRef", "uid"]),
        );
        let Some((_, vs)) = vss
            .iter()
            .find(|((n, m), o)| *n == rns && *m == rname && (ruid.is_empty() || o.uid == ruid))
        else {
            continue;
        };
        let Some(d) = find(&g(&["spec", "driver"])) else {
            continue;
        };
        let key = format!("snap:{cname}");
        if !due(&key) {
            continue;
        }
        let params: Vec<(String, String)> = {
            let class = g(&["spec", "volumeSnapshotClassName"]);
            classes
                .iter()
                .find(|((_, n), _)| *n == class)
                .map(|(_, c)| crate::k8s::labels_of(c.obj.get("parameters")))
                .unwrap_or_default()
        };
        let r = ctrl_caps(&d).and_then(|caps| {
            if !caps.contains(&5) {
                return Err(format!("driver {} does not support snapshots (no CREATE_DELETE_SNAPSHOT controller capability)", d.name));
            }
            let ep = d.ep()?;
            pb::create_snapshot(&ep, &handle, &format!("snapshot-{}", vs.uid), &driver_params(&params))
                .map_err(|e| e.to_string())
        });
        let mut s = st.lock().unwrap();
        let o = custom_ref(&s, SNAPSHOT_RES, "VolumeSnapshot", &rns, &rname);
        match r {
            Err(e) => {
                failed(&key);
                let msg = format!("Failed to create snapshot: failed to take snapshot of the volume {handle}: {e}");
                set_status(&mut s, SNAP_CONTENT, "", cname, |st| {
                    st.set("readyToUse", Json::Bool(false));
                    st.set("error", error_json(&msg));
                });
                set_status(&mut s, SNAPSHOT_RES, &rns, &rname, |st| {
                    st.set("readyToUse", Json::Bool(false));
                    st.set("error", error_json(&msg));
                });
                event(
                    &mut s,
                    o,
                    "snapshot-controller",
                    "SnapshotCreationFailed",
                    &msg,
                );
            }
            Ok(snap) => {
                if snap.ready {
                    succeeded(&key);
                } else {
                    // 还没好：过一会儿再调（CreateSnapshot 按名字幂等）
                    failed(&key);
                }
                let created_ns = snap.created.0 * 1_000_000_000 + snap.created.1;
                let ts = if snap.created.0 > 0 {
                    crate::k8s::rfc3339(snap.created.0)
                } else {
                    now_rfc3339()
                };
                let first = vc.obj.at(&["status", "snapshotHandle"]).is_none();
                set_status(&mut s, SNAP_CONTENT, "", cname, |st| {
                    st.set("snapshotHandle", Json::Str(snap.id.clone()));
                    st.set("readyToUse", Json::Bool(snap.ready));
                    st.set("restoreSize", Json::Num(snap.size as f64));
                    st.set("creationTime", Json::Num(created_ns as f64));
                    st.remove("error");
                });
                set_status(&mut s, SNAPSHOT_RES, &rns, &rname, |st| {
                    st.set("boundVolumeSnapshotContentName", Json::Str(cname.clone()));
                    st.set("readyToUse", Json::Bool(snap.ready));
                    st.set("restoreSize", Json::Str(format_quantity(snap.size)));
                    st.set("creationTime", Json::Str(ts.clone()));
                    st.remove("error");
                });
                if first {
                    event(
                        &mut s,
                        o.clone(),
                        "snapshot-controller",
                        "SnapshotCreated",
                        &format!(
                            "Snapshot {rns}/{rname} was successfully created by the CSI driver."
                        ),
                    );
                }
                if snap.ready {
                    event(
                        &mut s,
                        o,
                        "snapshot-controller",
                        "SnapshotReady",
                        &format!("Snapshot {rns}/{rname} is ready to use."),
                    );
                }
            }
        }
    }
    // 3. VolumeSnapshot 删掉了：按 deletionPolicy 删快照和 VolumeSnapshotContent
    for ((_, cname), vc) in &vscs {
        let g = |p: &[&str]| vc.obj.at(p).and_then(Json::str).unwrap_or("").to_string();
        let (rns, rname, ruid) = (
            g(&["spec", "volumeSnapshotRef", "namespace"]),
            g(&["spec", "volumeSnapshotRef", "name"]),
            g(&["spec", "volumeSnapshotRef", "uid"]),
        );
        let alive = vss
            .iter()
            .any(|((n, m), o)| *n == rns && *m == rname && (ruid.is_empty() || o.uid == ruid));
        if alive || g(&["spec", "deletionPolicy"]) != "Delete" {
            continue;
        }
        let key = format!("snapdel:{cname}");
        if !due(&key) {
            continue;
        }
        let handle = {
            let h = g(&["status", "snapshotHandle"]);
            if h.is_empty() {
                g(&["spec", "source", "snapshotHandle"])
            } else {
                h
            }
        };
        let r = if handle.is_empty() {
            Ok(())
        } else {
            match find(&g(&["spec", "driver"])) {
                None => Err(format!(
                    "driver {} is not registered",
                    g(&["spec", "driver"])
                )),
                Some(d) => d
                    .ep()
                    .map_err(|e| e.to_string())
                    .and_then(|ep| pb::delete_snapshot(&ep, &handle).map_err(|e| e.to_string())),
            }
        };
        let mut s = st.lock().unwrap();
        match r {
            Ok(()) => {
                succeeded(&key);
                custom_delete(&mut s, SNAP_CONTENT, "", cname);
            }
            Err(e) => {
                failed(&key);
                let msg = format!("Failed to delete snapshot: {e}");
                set_status(&mut s, SNAP_CONTENT, "", cname, |st| {
                    st.set("error", error_json(&msg));
                });
                let o = custom_ref(&s, SNAP_CONTENT, "VolumeSnapshotContent", "", cname);
                event(&mut s, o, "csi-snapshotter", "SnapshotDeleteError", &msg);
            }
        }
    }
}

// ------------------------------------------------------------------ 文件操作

fn du(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => du(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Pod 的文件工具在 CSI 卷上：在节点插件 publish 出来的目录里读写（`rel` 已经由 storage 清理过，
/// 没有 `.` 和 `..`）。
pub fn file_op(
    s: &State,
    task: u64,
    pv: &crate::storage::Pv,
    op: &str,
    rel: &str,
    shown: &str,
    data: &str,
) -> Result<String, String> {
    let t = s.tasks.get(&task).ok_or("task not found")?;
    let node = t
        .node
        .clone()
        .ok_or_else(|| format!("{shown}: the pod is not running on a node"))?;
    let base = target_path(&node, &pod_key(t), &pv.name);
    if !base.is_dir() {
        return Err(format!(
            "{shown}: CSI volume {} is not mounted on node {node} (NodePublishVolume has not completed)",
            pv.name
        ));
    }
    let p = if rel.is_empty() {
        base.clone()
    } else {
        base.join(rel)
    };
    match op {
        "read" => {
            let b = std::fs::read(&p).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => format!("{shown}: no such file"),
                _ => format!("{shown}: {e}"),
            })?;
            Ok(String::from_utf8_lossy(&b).into_owned())
        }
        "write" => {
            if rel.is_empty() || p.is_dir() {
                return Err(format!("{shown} is a directory"));
            }
            if data.len() > crate::storage::MAX_FILE_BYTES {
                return Err(format!(
                    "{shown}: file is larger than {} bytes",
                    crate::storage::MAX_FILE_BYTES
                ));
            }
            let old = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            if du(&base) - old.min(du(&base)) + data.len() as u64 > pv.capacity {
                return Err(format!(
                    "{shown}: no space left on device (volume capacity {})",
                    format_quantity(pv.capacity)
                ));
            }
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{shown}: {e}"))?;
            }
            std::fs::write(&p, data.as_bytes()).map_err(|e| format!("{shown}: {e}"))?;
            Ok(String::new())
        }
        "delete" => {
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) if p.is_dir() => {
                    std::fs::remove_dir(&p).map_err(|e| format!("{shown}: {e}"))?;
                }
                Err(e) => return Err(format!("{shown}: {e}")),
            }
            Ok(String::new())
        }
        "list" => {
            if p.is_file() {
                return Err(format!("{shown}: not a directory"));
            }
            let mut names: Vec<String> = std::fs::read_dir(&p)
                .map_err(|e| format!("{shown}: {e}"))?
                .flatten()
                .map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if e.path().is_dir() {
                        format!("{n}/")
                    } else {
                        n
                    }
                })
                .collect();
            names.sort();
            Ok(names.join("\n"))
        }
        o => Err(format!("unknown file operation {o}")),
    }
}

/// `kubectl describe` / 调试用：节点一侧现在 publish 着的卷（Pod uid, PV, 节点, 目标目录）
pub fn published() -> Vec<(String, String, String, String)> {
    rt(|r| {
        r.published
            .iter()
            .map(|((u, pv), p)| (u.clone(), pv.clone(), p.node.clone(), p.target.clone()))
            .collect()
    })
}

/// 状态快照的 JSON（单元测试和调试用）
pub fn debug_json() -> String {
    rt(|r| {
        Obj::new()
            .raw(
                "published",
                &json::arr(r.published.iter().map(|((u, pv), p)| {
                    Obj::new()
                        .s("pod", u)
                        .s("pv", pv)
                        .s("node", &p.node)
                        .s("target", &p.target)
                        .finish()
                })),
            )
            .raw(
                "staged",
                &json::arr(r.staged.iter().map(|((n, pv), (sp, _, _))| {
                    Obj::new()
                        .s("node", n)
                        .s("pv", pv)
                        .s("staging", sp)
                        .finish()
                })),
            )
            .finish()
    })
}

#[cfg(test)]
mod tests;
