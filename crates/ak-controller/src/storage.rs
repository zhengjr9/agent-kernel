//! 存储卷：StorageClass、PersistentVolume、PersistentVolumeClaim，以及 Pod 的 volumes / volumeMounts。
//!
//! 默认的卷数据放在控制面（随状态持久化到 `state.json`），节点上的 Agent 用
//! `file@` / `file!` / `files` 工具按挂载路径读写，请求经节点链路送到这里（`FILE` 行，结果用
//! `ANSWER` 返回）。所以卷跟着 Pod 走：Pod 换到哪个节点，数据都在。相当于一个由控制面提供的
//! 网络存储（CSI 驱动 `ak.agent/akd`）。
//!
//! - StorageClass `standard` 是内置的默认类（`provisioner: ak.agent/akd`，`reclaimPolicy: Delete`）；
//! - PVC 没有指定 `volumeName` 时先找能用的静态 PV，找不到就按存储类动态创建一个（`pvc-<uid>`）；
//! - 删除 PVC：还有没结束的 Pod 在用时先标记为 Terminating，等不用了再删；PV 按回收策略删除
//!   （Delete）或保留数据变成 Released（Retain）；
//! - ReadWriteOnce：同一时间只能在一个节点上被使用；ReadWriteOncePod：只能被一个运行中的 Pod 使用；
//! - 写入时检查容量（PV 的 `capacity.storage`）。
//!
//! Pod 里还支持 `emptyDir`（跟着 Pod 的临时卷，Pod 删除时清掉）、`configMap`、`secret`（只读，键就是文件名）。
//!
//! 接了磁盘的节点（内核的 virtio-blk + akfs，模拟节点的 `--disk` 目录）上还有节点本地的卷：`hostPath`、
//! `local` PV（必须有 nodeAffinity）和内置的 `local-path` 存储类（WaitForFirstConsumer：第一个用它的 Pod
//! 调度好后在那个节点上建卷）。这些卷的文件由节点自己读写（RUN 的 `local=`），不经过控制面。
use crate::json::{self, Json, Obj};
use crate::k8s::{labels_json, labels_of, meta_json, rfc3339};
use crate::state::{unix_now, Meta, Phase, State, Task};
use std::collections::BTreeMap;

pub const PROVISIONER: &str = "ak.agent/akd";
pub const DEFAULT_CLASS: &str = "standard";
/// 控制面把卷数据放在状态文件里，所以每个卷不能太大
pub const MAX_VOLUME_BYTES: u64 = 1 << 30;
/// 外部 CSI 驱动的卷的上限（数据在驱动那里，只是防止写错单位）
pub const MAX_EXTERNAL_BYTES: u64 = 1 << 50;
/// 一次读写的上限（节点链路一行最多 256 KiB 十六进制）
pub const MAX_FILE_BYTES: usize = 96 * 1024;

// ------------------------------------------------------------------ 类型

#[derive(Debug, Clone)]
pub struct StorageClass {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub provisioner: String,
    pub reclaim: String,
    pub default: bool,
    pub created: u64,
    /// Immediate（马上绑定）或 WaitForFirstConsumer（等第一个用它的 Pod 调度好再按那个节点建卷）
    pub binding_mode: String,
    /// metadata.uid（创建时分配，见 `uid.rs`）
    pub uid: String,
    /// `parameters`：外部 CSI 驱动建卷时传给 CreateVolume（见 `csi/`）
    pub parameters: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct Pv {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub capacity: u64,
    pub access_modes: Vec<String>,
    pub reclaim: String,
    pub class: String,
    /// 绑定的 PVC（命名空间, 名字）
    pub claim: Option<(String, String)>,
    /// Available / Bound / Released
    pub phase: String,
    pub created: u64,
    /// 卷里的文件：路径（不带开头的 /）→ 内容（数据在控制面的卷）
    pub files: BTreeMap<String, Vec<u8>>,
    /// `local` 卷：数据在节点本地磁盘上的这个路径下，由节点直接读写
    pub local: Option<String>,
    /// `nodeAffinity`：local 卷所在的节点（`kubernetes.io/hostname`）
    pub node: Option<String>,
    /// metadata.uid（创建时分配，见 `uid.rs`）
    pub uid: String,
    /// `spec.csi`：外部 CSI 驱动的卷（数据不在控制面里，见 `csi/`）
    pub csi: Option<crate::csi::CsiSource>,
}

impl Pv {
    pub fn used(&self) -> u64 {
        self.files.values().map(|f| f.len() as u64).sum()
    }
}

#[derive(Debug, Clone)]
pub struct Pvc {
    pub meta: Meta,
    pub request: u64,
    pub access_modes: Vec<String>,
    pub class: Option<String>,
    /// 绑定的 PV
    pub volume: Option<String>,
    pub created: u64,
    /// 创建序号：动态建的 PV 叫 `pvc-<命名空间>-<序号>`（metadata.uid 是 `meta.uid`）
    pub uid: u64,
    /// 删除请求已收到，还有 Pod 在用
    pub deleting: bool,
    /// WaitForFirstConsumer：调度器给第一个用它的 Pod 选好的节点（注解 `volume.kubernetes.io/selected-node`）
    pub selected_node: Option<String>,
    /// `spec.dataSource` / `dataSourceRef`：从快照恢复或者克隆（外部 CSI 驱动，见 `csi/`）
    pub data_source: Option<crate::csi::DataSource>,
}

/// Pod 的一个卷。
#[derive(Debug, Clone, PartialEq)]
pub enum VolSource {
    Pvc {
        claim: String,
        read_only: bool,
    },
    ConfigMap {
        name: String,
        optional: bool,
    },
    Secret {
        name: String,
        optional: bool,
    },
    /// `sizeLimit`（字节）：这个卷里的文件加起来不能超过
    EmptyDir {
        size_limit: Option<u64>,
    },
    /// 节点本地磁盘上的路径（Pod 只能调度到有磁盘的节点，数据跟着节点）
    HostPath {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Volume {
    pub name: String,
    pub source: VolSource,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    pub volume: String,
    pub path: String,
    pub read_only: bool,
}

// ------------------------------------------------------------------ 数量

/// `1Gi`、`500Mi`、`10Ki`、`2G`、`100M`、`1000` 这类数量，换成字节。
pub fn parse_quantity(q: &str) -> Result<u64, String> {
    let q = q.trim();
    let split = q
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(q.len());
    let (num, unit) = q.split_at(split);
    let n: f64 = num.parse().map_err(|_| format!("invalid quantity {q:?}"))?;
    let mul: f64 = match unit {
        "" => 1.0,
        "Ki" => 1024.0,
        "Mi" => 1024.0 * 1024.0,
        "Gi" => 1024.0 * 1024.0 * 1024.0,
        "Ti" => 1024f64.powi(4),
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        _ => return Err(format!("invalid quantity unit in {q:?}")),
    };
    Ok((n * mul) as u64)
}

pub fn format_quantity(b: u64) -> String {
    for (u, m) in [("Gi", 1u64 << 30), ("Mi", 1 << 20), ("Ki", 1 << 10)] {
        if b >= m && b.is_multiple_of(m) {
            return format!("{}{u}", b / m);
        }
    }
    b.to_string()
}

fn modes(j: Option<&Json>) -> Result<Vec<String>, String> {
    let m: Vec<String> = j
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect();
    for x in &m {
        if !matches!(
            x.as_str(),
            "ReadWriteOnce" | "ReadOnlyMany" | "ReadWriteMany" | "ReadWriteOncePod"
        ) {
            return Err(format!("unsupported access mode {x:?}"));
        }
    }
    Ok(if m.is_empty() {
        vec!["ReadWriteOnce".into()]
    } else {
        m
    })
}

fn short_modes(m: &[String]) -> String {
    m.iter()
        .map(|x| match x.as_str() {
            "ReadWriteOnce" => "RWO",
            "ReadOnlyMany" => "ROX",
            "ReadWriteMany" => "RWX",
            "ReadWriteOncePod" => "RWOP",
            o => o,
        })
        .collect::<Vec<_>>()
        .join(",")
}

// ------------------------------------------------------------------ 解析

pub fn parse_class(name: &str, j: &Json, now: u64) -> Result<StorageClass, String> {
    let provisioner = j
        .get("provisioner")
        .and_then(Json::str)
        .ok_or("provisioner is required")?;
    let reclaim = j
        .get("reclaimPolicy")
        .and_then(Json::str)
        .unwrap_or("Delete");
    if reclaim != "Delete" && reclaim != "Retain" {
        return Err(format!(
            "reclaimPolicy {reclaim:?} not supported (Delete or Retain)"
        ));
    }
    let default = j
        .at(&[
            "metadata",
            "annotations",
            "storageclass.kubernetes.io/is-default-class",
        ])
        .and_then(Json::str)
        == Some("true");
    let binding_mode = j
        .get("volumeBindingMode")
        .and_then(Json::str)
        .unwrap_or("Immediate");
    if binding_mode != "Immediate" && binding_mode != "WaitForFirstConsumer" {
        return Err(format!(
            "volumeBindingMode {binding_mode:?} not supported (Immediate or WaitForFirstConsumer)"
        ));
    }
    Ok(StorageClass {
        name: name.into(),
        labels: labels_of(j.at(&["metadata", "labels"])),
        provisioner: provisioner.into(),
        reclaim: reclaim.into(),
        default,
        created: now,
        binding_mode: binding_mode.into(),
        uid: String::new(),
        parameters: labels_of(j.get("parameters")),
    })
}

pub fn parse_pv(name: &str, j: &Json, now: u64) -> Result<Pv, String> {
    let cap = j
        .at(&["spec", "capacity", "storage"])
        .and_then(Json::str)
        .ok_or("spec.capacity.storage is required")?;
    let capacity = parse_quantity(cap)?;
    // 外部 CSI 驱动的卷：数据不在控制面上，不受控制面的大小上限限制
    let external = j
        .at(&["spec", "csi", "driver"])
        .and_then(Json::str)
        .is_some_and(|d| d != PROVISIONER);
    let limit = if external {
        MAX_EXTERNAL_BYTES
    } else {
        MAX_VOLUME_BYTES
    };
    if capacity > limit {
        return Err(format!(
            "capacity {cap} is larger than this control plane allows ({})",
            format_quantity(limit)
        ));
    }
    let local = match j.at(&["spec", "local", "path"]).and_then(Json::str) {
        Some(p) => Some(clean_path(p)?),
        None => None,
    };
    // local 卷必须用 nodeAffinity 指明在哪个节点上（和 k8s 一样）
    let node = node_affinity_host(j.at(&["spec", "nodeAffinity"]));
    if local.is_some() && node.is_none() {
        return Err(
            "local volumes need spec.nodeAffinity.required with kubernetes.io/hostname In [node]"
                .into(),
        );
    }
    Ok(Pv {
        name: name.into(),
        labels: labels_of(j.at(&["metadata", "labels"])),
        capacity,
        access_modes: modes(j.at(&["spec", "accessModes"]))?,
        reclaim: j
            .at(&["spec", "persistentVolumeReclaimPolicy"])
            .and_then(Json::str)
            .unwrap_or("Retain")
            .into(),
        class: j
            .at(&["spec", "storageClassName"])
            .and_then(Json::str)
            .unwrap_or("")
            .into(),
        claim: None,
        phase: "Available".into(),
        created: now,
        files: BTreeMap::new(),
        local,
        node,
        uid: String::new(),
        // spec.csi 写的是外部驱动时记下来（akd 自己的卷不用）
        csi: j
            .at(&["spec", "csi"])
            .and_then(crate::csi::CsiSource::parse)
            .filter(|c| c.driver != PROVISIONER),
    })
}

/// `nodeAffinity.required.nodeSelectorTerms[].matchExpressions[]` 里 `kubernetes.io/hostname In [x]` 的 x。
fn node_affinity_host(j: Option<&Json>) -> Option<String> {
    let terms = j?.at(&["required", "nodeSelectorTerms"])?.arr()?;
    terms.iter().find_map(|t| {
        t.get("matchExpressions")?.arr()?.iter().find_map(|e| {
            (e.get("key")?.str()? == "kubernetes.io/hostname" && e.get("operator")?.str()? == "In")
                .then(|| e.get("values")?.arr()?.first()?.str().map(String::from))
                .flatten()
        })
    })
}

/// PVC 请求的大小：控制面自己的卷（默认存储类、local-path）不超过 [`MAX_VOLUME_BYTES`]；
/// 存储类的 provisioner 是外部 CSI 驱动时不限（见 `csi/`）。
pub fn size_ok(s: &State, request: u64, class: Option<&str>) -> Result<(), String> {
    let external = class
        .map(String::from)
        .or_else(|| default_class(s))
        .and_then(|n| s.storage_classes.get(&n))
        .is_some_and(|c| crate::csi::external_driver(s, &c.provisioner));
    if !external && request > MAX_VOLUME_BYTES {
        return Err(format!(
            "requested {} is larger than this control plane allows ({})",
            format_quantity(request),
            format_quantity(MAX_VOLUME_BYTES)
        ));
    }
    Ok(())
}

pub fn parse_pvc(meta: Meta, j: &Json, now: u64, uid: u64) -> Result<Pvc, String> {
    let req = j
        .at(&["spec", "resources", "requests", "storage"])
        .and_then(Json::str)
        .ok_or("spec.resources.requests.storage is required")?;
    let request = parse_quantity(req)?;
    // 控制面自己的卷的上限由 [`size_ok`] 按存储类查（外部 CSI 驱动的卷不受限）
    if request > MAX_EXTERNAL_BYTES {
        return Err(format!(
            "requested {req} is larger than this control plane allows ({})",
            format_quantity(MAX_EXTERNAL_BYTES)
        ));
    }
    Ok(Pvc {
        meta,
        request,
        access_modes: modes(j.at(&["spec", "accessModes"]))?,
        class: j
            .at(&["spec", "storageClassName"])
            .and_then(Json::str)
            .map(String::from),
        volume: j
            .at(&["spec", "volumeName"])
            .and_then(Json::str)
            .filter(|v| !v.is_empty())
            .map(String::from),
        created: now,
        uid,
        deleting: false,
        selected_node: j
            .at(&[
                "metadata",
                "annotations",
                "volume.kubernetes.io/selected-node",
            ])
            .and_then(Json::str)
            .map(String::from),
        data_source: j.get("spec").and_then(crate::csi::DataSource::parse),
    })
}

/// Pod 规格里的 `volumes` 和 `volumeMounts`（写在 spec 下，或者写在 `containers[0]` 下）。
pub fn parse_pod_volumes(spec: &Json) -> Result<(Vec<Volume>, Vec<Mount>), String> {
    let mut vols = Vec::new();
    for v in spec.get("volumes").and_then(Json::arr).unwrap_or(&[]) {
        let name = v
            .get("name")
            .and_then(Json::str)
            .ok_or("volumes[].name is required")?
            .to_string();
        let source = if let Some(p) = v.get("persistentVolumeClaim") {
            VolSource::Pvc {
                claim: p
                    .get("claimName")
                    .and_then(Json::str)
                    .ok_or("persistentVolumeClaim.claimName is required")?
                    .into(),
                read_only: p.get("readOnly").and_then(Json::bool).unwrap_or(false),
            }
        } else if let Some(c) = v.get("configMap") {
            VolSource::ConfigMap {
                name: c
                    .get("name")
                    .and_then(Json::str)
                    .ok_or("configMap.name is required")?
                    .into(),
                optional: c.get("optional").and_then(Json::bool).unwrap_or(false),
            }
        } else if let Some(c) = v.get("secret") {
            VolSource::Secret {
                name: c
                    .get("secretName")
                    .and_then(Json::str)
                    .ok_or("secret.secretName is required")?
                    .into(),
                optional: c.get("optional").and_then(Json::bool).unwrap_or(false),
            }
        } else if let Some(e) = v.get("emptyDir") {
            VolSource::EmptyDir {
                size_limit: match e.get("sizeLimit") {
                    None | Some(Json::Null) => None,
                    Some(Json::Str(q)) => Some(parse_quantity(q)?),
                    Some(n @ Json::Num(_)) => Some(parse_quantity(&n.to_string())?),
                    Some(_) => return Err("emptyDir.sizeLimit must be a quantity".into()),
                },
            }
        } else if let Some(h) = v.get("hostPath") {
            let path = clean_path(
                h.get("path")
                    .and_then(Json::str)
                    .ok_or("hostPath.path is required")?,
            )?;
            match h.get("type").and_then(Json::str).unwrap_or("") {
                "" | "DirectoryOrCreate" | "Directory" => {}
                t => {
                    return Err(format!(
                        "volume {name}: hostPath type {t:?} not supported (Directory or DirectoryOrCreate)"
                    ))
                }
            }
            if path == "/" || path.starts_with("/local-path") {
                return Err(format!("volume {name}: hostPath {path} is not allowed"));
            }
            VolSource::HostPath { path }
        } else {
            return Err(format!(
                "volume {name}: only persistentVolumeClaim, hostPath, emptyDir, configMap and secret are supported"
            ));
        };
        if vols.iter().any(|x: &Volume| x.name == name) {
            return Err(format!("duplicate volume name {name}"));
        }
        vols.push(Volume { name, source });
    }
    let mounts_json = spec
        .get("volumeMounts")
        .and_then(Json::arr)
        .or_else(|| {
            spec.get("containers")
                .and_then(Json::arr)
                .and_then(|c| c.first())
                .and_then(|c| c.get("volumeMounts"))
                .and_then(Json::arr)
        })
        .unwrap_or(&[]);
    let mut mounts = Vec::new();
    for m in mounts_json {
        let volume = m
            .get("name")
            .and_then(Json::str)
            .ok_or("volumeMounts[].name is required")?
            .to_string();
        let path = clean_path(
            m.get("mountPath")
                .and_then(Json::str)
                .ok_or("volumeMounts[].mountPath is required")?,
        )?;
        if !vols.iter().any(|v| v.name == volume) {
            return Err(format!("volumeMount {volume} refers to no volume"));
        }
        if path == "/" {
            return Err("mountPath / is not allowed".into());
        }
        mounts.push(Mount {
            volume,
            path,
            read_only: m.get("readOnly").and_then(Json::bool).unwrap_or(false),
        });
    }
    Ok((vols, mounts))
}

/// 规范化绝对路径：去掉多余的 `/`，不许 `.` 和 `..`。
pub fn clean_path(p: &str) -> Result<String, String> {
    if !p.starts_with('/') {
        return Err(format!("path {p:?} must be absolute"));
    }
    let parts: Vec<&str> = p.split('/').filter(|x| !x.is_empty()).collect();
    if parts.iter().any(|x| *x == "." || *x == "..") {
        return Err(format!("path {p:?} must not contain . or .."));
    }
    Ok(format!("/{}", parts.join("/")))
}

// ------------------------------------------------------------------ JSON

pub fn volumes_json(vols: &[Volume]) -> String {
    json::arr(vols.iter().map(|v| {
        let src = match &v.source {
            VolSource::Pvc { claim, read_only } => (
                "persistentVolumeClaim",
                Obj::new()
                    .s("claimName", claim)
                    .b("readOnly", *read_only)
                    .finish(),
            ),
            VolSource::ConfigMap { name, optional } => (
                "configMap",
                Obj::new().s("name", name).b("optional", *optional).finish(),
            ),
            VolSource::Secret { name, optional } => (
                "secret",
                Obj::new()
                    .s("secretName", name)
                    .b("optional", *optional)
                    .finish(),
            ),
            VolSource::EmptyDir { size_limit } => (
                "emptyDir",
                match size_limit {
                    Some(l) => Obj::new().s("sizeLimit", &format_quantity(*l)).finish(),
                    None => "{}".to_string(),
                },
            ),
            VolSource::HostPath { path } => (
                "hostPath",
                Obj::new()
                    .s("path", path)
                    .s("type", "DirectoryOrCreate")
                    .finish(),
            ),
        };
        Obj::new().s("name", &v.name).raw(src.0, &src.1).finish()
    }))
}

pub fn mounts_json(m: &[Mount]) -> String {
    json::arr(m.iter().map(|m| {
        Obj::new()
            .s("name", &m.volume)
            .s("mountPath", &m.path)
            .b("readOnly", m.read_only)
            .finish()
    }))
}

fn cluster_meta(name: &str, labels: &[(String, String)], uid: &str, created: u64) -> String {
    let uid = if uid.is_empty() {
        crate::uid::derived(&["unassigned", name])
    } else {
        uid.to_string()
    };
    Obj::new()
        .s("name", name)
        .s("uid", &uid)
        .s("resourceVersion", "0")
        .raw("labels", &labels_json(labels))
        .s("creationTimestamp", &rfc3339(created))
        .finish()
}

pub fn class_json(c: &StorageClass) -> String {
    let mut meta = Obj::new()
        .s("name", &c.name)
        .s("uid", &c.uid)
        .s("resourceVersion", "0")
        .raw("labels", &labels_json(&c.labels))
        .s("creationTimestamp", &rfc3339(c.created));
    if c.default {
        meta = meta.raw(
            "annotations",
            r#"{"storageclass.kubernetes.io/is-default-class":"true"}"#,
        );
    }
    Obj::new()
        .s("apiVersion", "storage.k8s.io/v1")
        .s("kind", "StorageClass")
        .raw("metadata", &meta.finish())
        .s("provisioner", &c.provisioner)
        .s("reclaimPolicy", &c.reclaim)
        .s("volumeBindingMode", &c.binding_mode)
        .b("allowVolumeExpansion", true)
        .raw_items(
            (!c.parameters.is_empty())
                .then(|| ("parameters".to_string(), labels_json(&c.parameters))),
        )
        .finish()
}

pub fn pv_json(p: &Pv) -> String {
    let mut spec = Obj::new()
        .raw(
            "capacity",
            &Obj::new()
                .s("storage", &format_quantity(p.capacity))
                .finish(),
        )
        .raw("accessModes", &json::str_arr(&p.access_modes))
        .s("persistentVolumeReclaimPolicy", &p.reclaim)
        .s("storageClassName", &p.class)
        .s("volumeMode", "Filesystem");
    spec = match (&p.local, &p.csi) {
        (Some(path), _) => spec.raw("local", &Obj::new().s("path", path).finish()),
        (None, Some(c)) => spec.raw("csi", &c.json()),
        (None, None) => spec.raw(
            "csi",
            &Obj::new()
                .s("driver", PROVISIONER)
                .s("volumeHandle", &p.name)
                .finish(),
        ),
    };
    if let Some(n) = &p.node {
        spec = spec.raw(
            "nodeAffinity",
            &format!(
                r#"{{"required":{{"nodeSelectorTerms":[{{"matchExpressions":[{{"key":"kubernetes.io/hostname","operator":"In","values":[{}]}}]}}]}}}}"#,
                json::esc(n)
            ),
        );
    }
    if let Some((ns, n)) = &p.claim {
        spec = spec.raw(
            "claimRef",
            &Obj::new()
                .s("kind", "PersistentVolumeClaim")
                .s("namespace", ns)
                .s("name", n)
                .finish(),
        );
    }
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "PersistentVolume")
        .raw(
            "metadata",
            &cluster_meta(&p.name, &p.labels, &p.uid, p.created),
        )
        .raw("spec", &spec.finish())
        .raw(
            "status",
            &Obj::new()
                .s("phase", &p.phase)
                .s("used", &format_quantity(p.used()))
                .n("files", p.files.len() as u64)
                .finish(),
        )
        .finish()
}

pub fn pvc_json(c: &Pvc, s: &State) -> String {
    let pv = c.volume.as_ref().and_then(|v| s.pvs.get(v));
    let phase = match pv {
        Some(_) => "Bound",
        None if c.volume.is_some() => "Lost",
        None => "Pending",
    };
    let mut meta = Json::parse(&meta_json(&c.meta, c.created)).unwrap_or(Json::Null);
    if c.deleting {
        if let Json::Obj(m) = &mut meta {
            m.push(("deletionTimestamp".into(), Json::Str(rfc3339(unix_now()))));
        }
    }
    if let (Some(n), Json::Obj(m)) = (&c.selected_node, &mut meta) {
        let mut a = match m.iter().position(|(k, _)| k == "annotations") {
            Some(i) => m.remove(i).1,
            None => Json::Obj(vec![]),
        };
        a.set("volume.kubernetes.io/selected-node", Json::Str(n.clone()));
        m.push(("annotations".into(), a));
    }
    let mut status = Obj::new().s("phase", phase);
    if let Some(pv) = pv {
        status = status
            .raw("accessModes", &json::str_arr(&pv.access_modes))
            .raw(
                "capacity",
                &Obj::new()
                    .s("storage", &format_quantity(pv.capacity))
                    .finish(),
            )
            .s("used", &format_quantity(pv.used()));
    }
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "PersistentVolumeClaim")
        .raw("metadata", &meta.to_string())
        .raw(
            "spec",
            &Obj::new()
                .raw("accessModes", &json::str_arr(&c.access_modes))
                .raw(
                    "resources",
                    &Obj::new()
                        .raw(
                            "requests",
                            &Obj::new()
                                .s("storage", &format_quantity(c.request))
                                .finish(),
                        )
                        .finish(),
                )
                .opt_s("storageClassName", c.class.as_deref())
                .opt_s("volumeName", c.volume.as_deref())
                .s("volumeMode", "Filesystem")
                .raw_items(c.data_source.iter().flat_map(|d| {
                    [
                        ("dataSource".to_string(), d.json()),
                        ("dataSourceRef".to_string(), d.json()),
                    ]
                }))
                .finish(),
        )
        .raw("status", &status.finish())
        .finish()
}

/// `kubectl get pvc|pv|sc` 的表格行（第一行是表头）。
pub fn table(s: &State, kind: &str, names: &[(String, String)]) -> Vec<String> {
    let age = crate::k8s_api::age;
    let mut out = Vec::new();
    match kind {
        "PersistentVolumeClaim" => {
            out.push(format!(
                "{:<24} {:<9} {:<28} {:<9} {:<13} {:<14} {:>5}",
                "NAME", "STATUS", "VOLUME", "CAPACITY", "ACCESS-MODES", "STORAGECLASS", "AGE"
            ));
            for (ns, n) in names {
                let Some(c) = s.pvcs.get(&(ns.clone(), n.clone())) else {
                    continue;
                };
                let pv = c.volume.as_ref().and_then(|v| s.pvs.get(v));
                out.push(format!(
                    "{:<24} {:<9} {:<28} {:<9} {:<13} {:<14} {:>5}",
                    n,
                    if c.deleting {
                        "Terminating"
                    } else if pv.is_some() {
                        "Bound"
                    } else {
                        "Pending"
                    },
                    c.volume.as_deref().unwrap_or("-"),
                    pv.map(|p| format_quantity(p.capacity))
                        .unwrap_or_else(|| "-".into()),
                    short_modes(&c.access_modes),
                    c.class.as_deref().unwrap_or("-"),
                    age(c.created)
                ));
            }
        }
        "PersistentVolume" => {
            out.push(format!(
                "{:<28} {:<9} {:<13} {:<15} {:<10} {:<28} {:<14} {:>5}",
                "NAME",
                "CAPACITY",
                "ACCESS-MODES",
                "RECLAIM-POLICY",
                "STATUS",
                "CLAIM",
                "STORAGECLASS",
                "AGE"
            ));
            for (_, n) in names {
                let Some(p) = s.pvs.get(n) else { continue };
                out.push(format!(
                    "{:<28} {:<9} {:<13} {:<15} {:<10} {:<28} {:<14} {:>5}",
                    n,
                    format_quantity(p.capacity),
                    short_modes(&p.access_modes),
                    p.reclaim,
                    p.phase,
                    p.claim
                        .as_ref()
                        .map(|(a, b)| format!("{a}/{b}"))
                        .unwrap_or_else(|| "-".into()),
                    if p.class.is_empty() { "-" } else { &p.class },
                    age(p.created)
                ));
            }
        }
        _ => {
            out.push(format!(
                "{:<20} {:<16} {:<14} {:<18} {:>5}",
                "NAME", "PROVISIONER", "RECLAIMPOLICY", "VOLUMEBINDINGMODE", "AGE"
            ));
            for (_, n) in names {
                let Some(c) = s.storage_classes.get(n) else {
                    continue;
                };
                out.push(format!(
                    "{:<20} {:<16} {:<14} {:<18} {:>5}",
                    if c.default {
                        format!("{n}(default)")
                    } else {
                        n.clone()
                    },
                    c.provisioner,
                    c.reclaim,
                    c.binding_mode,
                    age(c.created)
                ));
            }
        }
    }
    out
}

// ------------------------------------------------------------------ 控制器

/// 内置的默认存储类。
pub fn bootstrap(s: &mut State) {
    if s.storage_classes.is_empty() {
        s.storage_classes.insert(
            DEFAULT_CLASS.into(),
            StorageClass {
                name: DEFAULT_CLASS.into(),
                labels: vec![],
                provisioner: PROVISIONER.into(),
                reclaim: "Delete".into(),
                default: true,
                created: unix_now(),
                binding_mode: "Immediate".into(),
                uid: crate::uid::new(),
                parameters: vec![],
            },
        );
    }
    // 节点本地磁盘上的卷（相当于 rancher 的 local-path-provisioner）：等第一个用它的 Pod 调度好，
    // 在那个节点的磁盘上建卷，之后用它的 Pod 都钉在那个节点上
    if !s.local_class_added {
        s.local_class_added = true;
        s.storage_classes
            .entry(LOCAL_CLASS.into())
            .or_insert_with(|| StorageClass {
                name: LOCAL_CLASS.into(),
                labels: vec![],
                provisioner: LOCAL_PROVISIONER.into(),
                reclaim: "Delete".into(),
                default: false,
                created: unix_now(),
                binding_mode: "WaitForFirstConsumer".into(),
                uid: crate::uid::new(),
                parameters: vec![],
            });
    }
}

pub const LOCAL_CLASS: &str = "local-path";
pub const LOCAL_PROVISIONER: &str = "ak.agent/local-path";

/// Pod 落在节点磁盘上的挂载（RUN 的 `local=`，一行 `挂载路径\t磁盘前缀\tro|rw\t容量`）。
pub fn local_mounts(s: &State, t: &Task) -> Vec<String> {
    local_mounts_for(s, t, &t.spec.mounts)
}

/// 同 [`local_mounts`]，挂载点是给定的（多容器 Pod 里别的容器的 volumeMounts）
pub fn local_mounts_for(s: &State, t: &Task, mounts: &[Mount]) -> Vec<String> {
    let mut out = Vec::new();
    for m in mounts {
        let Some(v) = t.spec.volumes.iter().find(|v| v.name == m.volume) else {
            continue;
        };
        let (prefix, ro, cap) = match &v.source {
            VolSource::HostPath { path } => (path.clone(), false, 0),
            VolSource::Pvc { claim, read_only } => {
                let Some(pv) = s
                    .pvcs
                    .get(&(t.meta.namespace.clone(), claim.clone()))
                    .and_then(|c| c.volume.as_ref())
                    .and_then(|v| s.pvs.get(v))
                else {
                    continue;
                };
                let Some(local) = &pv.local else { continue };
                (local.clone(), *read_only, pv.capacity)
            }
            _ => continue,
        };
        out.push(format!(
            "{}\t{}\t{}\t{}",
            m.path,
            prefix,
            if ro || m.read_only { "ro" } else { "rw" },
            cap
        ));
    }
    out
}

/// 一个 PVC 是不是在等第一个使用者（WaitForFirstConsumer 的类，还没绑定）。
fn waits_for_consumer(s: &State, c: &Pvc) -> bool {
    c.volume.is_none()
        && c.class
            .as_ref()
            .or(default_class(s).as_ref())
            .and_then(|n| s.storage_classes.get(n))
            .is_some_and(|sc| {
                // 外部 CSI 驱动的类按 Immediate 建卷（不支持拓扑，见 csi/）
                sc.binding_mode == "WaitForFirstConsumer"
                    && !crate::csi::external_driver(s, &sc.provisioner)
            })
}

fn default_class(s: &State) -> Option<String> {
    s.storage_classes
        .values()
        .find(|c| c.default)
        .map(|c| c.name.clone())
}

/// 正在使用某个 PVC 的活跃 Pod（还没结束的）。
fn users_of<'a>(s: &'a State, ns: &str, claim: &str) -> impl Iterator<Item = &'a Task> + 'a {
    let (ns, claim) = (ns.to_string(), claim.to_string());
    s.tasks.values().filter(move |t| {
        !t.phase.finished()
            && t.meta.namespace == ns
            && t.spec
                .volumes
                .iter()
                .any(|v| matches!(&v.source, VolSource::Pvc { claim: c, .. } if *c == claim))
    })
}

/// 绑定 PVC、动态创建 PV、处理删除。
pub fn reconcile(s: &mut State) {
    bootstrap(s);
    let keys: Vec<(String, String)> = s.pvcs.keys().cloned().collect();
    for key in keys {
        let c = s.pvcs[&key].clone();
        if c.deleting {
            if users_of(s, &key.0, &key.1).next().is_none() {
                s.pvcs.remove(&key);
                release(s, &key, c.volume.as_deref());
            }
            continue;
        }
        if c.volume.as_ref().is_some_and(|v| s.pvs.contains_key(v)) {
            continue;
        }
        if waits_for_consumer(s, &c) && c.selected_node.is_none() {
            continue;
        }
        let class = c.class.clone().or_else(|| default_class(s));
        // 先找静态 PV：指定了 volumeName 就用它，否则找同类、够大、模式兼容、没被占用的
        let candidate = match &c.volume {
            Some(v) => s
                .pvs
                .get(v)
                .filter(|p| p.claim.is_none() && p.phase == "Available")
                .map(|p| p.name.clone()),
            None => s
                .pvs
                .values()
                .filter(|p| {
                    p.claim.is_none()
                        && p.phase == "Available"
                        && p.capacity >= c.request
                        && (p.node.is_none()
                            || c.selected_node.is_none()
                            || p.node == c.selected_node)
                        && class.as_deref().unwrap_or("") == p.class
                        && c.access_modes.iter().all(|m| p.access_modes.contains(m))
                })
                .min_by_key(|p| p.capacity)
                .map(|p| p.name.clone()),
        };
        let pv_name = match candidate {
            Some(n) => n,
            None if c.volume.is_some() => continue,
            None => {
                // 动态创建：只有 provisioner 是 akd 的存储类才能自动建
                let Some(sc) = class.as_ref().and_then(|n| s.storage_classes.get(n)) else {
                    continue;
                };
                let local = sc.provisioner == LOCAL_PROVISIONER;
                if sc.provisioner != PROVISIONER && !local {
                    continue;
                }
                if local && c.selected_node.is_none() {
                    continue;
                }
                let name = format!("pvc-{}-{}", c.meta.namespace, c.uid);
                let pv = Pv {
                    name: name.clone(),
                    labels: vec![],
                    capacity: c.request,
                    access_modes: c.access_modes.clone(),
                    reclaim: sc.reclaim.clone(),
                    class: sc.name.clone(),
                    claim: None,
                    phase: "Available".into(),
                    created: unix_now(),
                    files: BTreeMap::new(),
                    local: local.then(|| format!("/local-path/{name}")),
                    node: if local { c.selected_node.clone() } else { None },
                    uid: crate::uid::new(),
                    csi: None,
                };
                s.pvs.insert(name.clone(), pv);
                let msg = match (local, &c.selected_node) {
                    (true, Some(n)) => {
                        format!("Successfully provisioned volume {name} on node {n}'s local disk")
                    }
                    _ => format!("Successfully provisioned volume {name}"),
                };
                let obj = Some(crate::state::ObjRef {
                    kind: "PersistentVolumeClaim".into(),
                    ns: key.0.clone(),
                    name: key.1.clone(),
                    uid: c.meta.uid.clone(),
                });
                s.event_for(
                    obj,
                    "control-plane",
                    if local {
                        LOCAL_PROVISIONER
                    } else {
                        PROVISIONER
                    },
                    "pvc.provision",
                    &msg,
                );
                name
            }
        };
        if let Some(p) = s.pvs.get_mut(&pv_name) {
            p.claim = Some(key.clone());
            p.phase = "Bound".into();
        }
        if let Some(c) = s.pvcs.get_mut(&key) {
            c.volume = Some(pv_name);
            if c.class.is_none() {
                c.class = class;
            }
        }
    }
}

/// PVC 删掉后按回收策略处理它的 PV。
fn release(s: &mut State, claim: &(String, String), volume: Option<&str>) {
    let Some(v) = volume else { return };
    let Some(p) = s.pvs.get_mut(v) else { return };
    if p.claim.as_ref() != Some(claim) {
        return;
    }
    // 外部 CSI 驱动的卷：先变成 Released，DeleteVolume 成功以后由 csi/ 删掉 PV
    let external = p.csi.is_some();
    if p.reclaim == "Delete" && !external {
        let pv = s.pvs.remove(v);
        if let Some((Some(path), Some(node))) = pv.map(|p| (p.local, p.node)) {
            disk_cleanup(s, &node, &path);
        }
    } else {
        p.phase = "Released".into();
    }
}

/// 让节点删掉磁盘上一个 local 卷的文件；节点不在线就等它注册时再发。
pub fn disk_cleanup(s: &mut State, node: &str, path: &str) {
    let line = ak_proto::Line::new("DISKRM").text("prefix", path).finish();
    let sent = s
        .nodes
        .get(node)
        .is_some_and(|n| n.connected && n.send(line));
    if !sent {
        s.disk_gc.push((node.to_string(), path.to_string()));
    }
}

/// 删除 PVC：没人用就立刻删，否则先标记 Terminating。
pub fn delete_pvc(s: &mut State, ns: &str, name: &str) -> bool {
    let key = (ns.to_string(), name.to_string());
    let Some(c) = s.pvcs.get_mut(&key) else {
        return false;
    };
    c.deleting = true;
    reconcile(s);
    true
}

/// 调度前检查 Pod 的卷：返回 Err(原因) 表示现在不能调度；Ok(Some(节点)) 表示只能去那个节点
/// （ReadWriteOnce 的卷已经在那个节点上被用着）。
pub fn schedule_check(s: &State, t: &Task) -> Result<Option<String>, String> {
    let mut pin: Option<String> = None;
    for v in &t.spec.volumes {
        match &v.source {
            VolSource::Pvc { claim, .. } => {
                let c = s
                    .pvcs
                    .get(&(t.meta.namespace.clone(), claim.clone()))
                    .ok_or_else(|| format!("persistentvolumeclaim \"{claim}\" not found"))?;
                if c.deleting {
                    return Err(format!(
                        "persistentvolumeclaim \"{claim}\" is being deleted"
                    ));
                }
                if waits_for_consumer(s, c) {
                    // 等这个 Pod 选好节点再建卷（调度器调用 select_node_for_claims）
                    continue;
                }
                if !c.volume.as_ref().is_some_and(|v| s.pvs.contains_key(v)) {
                    return Err(format!("persistentvolumeclaim \"{claim}\" is not bound"));
                }
                // local 卷在哪个节点上，用它的 Pod 就只能去那个节点
                if let Some(n) = c
                    .volume
                    .as_ref()
                    .and_then(|v| s.pvs.get(v))
                    .and_then(|p| p.node.clone())
                {
                    if pin.as_ref().is_some_and(|p| *p != n) {
                        return Err(format!(
                            "persistentvolumeclaim \"{claim}\" is on node {n}'s local disk, other volumes need another node"
                        ));
                    }
                    pin = Some(n);
                }
                let others: Vec<&Task> = users_of(s, &t.meta.namespace, claim)
                    .filter(|o| o.id != t.id && o.phase == Phase::Running)
                    .collect();
                let modes = &c.access_modes;
                if modes.iter().any(|m| m == "ReadWriteOncePod") && !others.is_empty() {
                    return Err(format!(
                        "persistentvolumeclaim \"{claim}\" (ReadWriteOncePod) is in use by pod {}",
                        others[0].meta.name
                    ));
                }
                let rwo_only = modes.iter().all(|m| m == "ReadWriteOnce");
                if rwo_only {
                    if let Some(n) = others.iter().find_map(|o| o.node.clone()) {
                        if pin.as_ref().is_some_and(|p| *p != n) {
                            return Err(
                                "ReadWriteOnce volumes are attached to different nodes".into()
                            );
                        }
                        pin = Some(n);
                    }
                }
            }
            VolSource::ConfigMap { name, optional } => {
                if !optional
                    && !s
                        .configmaps
                        .contains_key(&(t.meta.namespace.clone(), name.clone()))
                {
                    return Err(format!("configmap \"{name}\" not found"));
                }
            }
            VolSource::Secret { name, optional } => {
                if !optional
                    && !s
                        .secrets
                        .contains_key(&(t.meta.namespace.clone(), name.clone()))
                {
                    return Err(format!("secret \"{name}\" not found"));
                }
            }
            VolSource::EmptyDir { .. } | VolSource::HostPath { .. } => {}
        }
    }
    Ok(pin)
}

/// Pod 有没有落在节点磁盘上的卷（hostPath、local PV、等着建在节点上的 local-path PVC）：只能去有磁盘的节点。
pub fn needs_disk(s: &State, t: &Task) -> bool {
    t.spec.volumes.iter().any(|v| match &v.source {
        VolSource::HostPath { .. } => true,
        VolSource::Pvc { claim, .. } => s
            .pvcs
            .get(&(t.meta.namespace.clone(), claim.clone()))
            .is_some_and(|c| {
                waits_for_consumer(s, c)
                    || c.volume
                        .as_ref()
                        .and_then(|v| s.pvs.get(v))
                        .is_some_and(|p| p.local.is_some())
            }),
        _ => false,
    })
}

/// 调度器给 Pod 选好节点以后：它用的 WaitForFirstConsumer PVC 记下这个节点，马上建卷、绑定。
/// 绑不上（比如没有这个节点上的静态 local PV）返回原因，这次不调度。
pub fn select_node_for_claims(s: &mut State, id: u64, node: &str) -> Result<(), String> {
    let Some(t) = s.tasks.get(&id) else {
        return Ok(());
    };
    let ns = t.meta.namespace.clone();
    let claims: Vec<String> = t
        .spec
        .volumes
        .iter()
        .filter_map(|v| match &v.source {
            VolSource::Pvc { claim, .. } => Some(claim.clone()),
            _ => None,
        })
        .filter(|c| {
            s.pvcs
                .get(&(ns.clone(), c.clone()))
                .is_some_and(|p| waits_for_consumer(s, p))
        })
        .collect();
    if claims.is_empty() {
        return Ok(());
    }
    for c in &claims {
        if let Some(p) = s.pvcs.get_mut(&(ns.clone(), c.clone())) {
            p.selected_node = Some(node.to_string());
        }
    }
    reconcile(s);
    for c in &claims {
        let key = (ns.clone(), c.clone());
        if s.pvcs.get(&key).is_some_and(|p| p.volume.is_none()) {
            // 绑不上：撤回选择，下次换节点再试
            if let Some(p) = s.pvcs.get_mut(&key) {
                p.selected_node = None;
            }
            return Err(format!(
                "persistentvolumeclaim \"{c}\": no volume could be provisioned on node {node}"
            ));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ 文件操作

/// [`file_op`] 的错误以它结尾：这个路径的卷在节点的本地磁盘上，要在节点上读写（shell 据此改用 AgentScript）。
pub const ON_NODE: &str = "(the node handles it, not the control plane)";

/// Agent 的 `file@` / `file!` / `files`：按 Pod 的挂载表找到卷，在卷里读写。
pub fn file_op(
    s: &mut State,
    task: u64,
    op: &str,
    path: &str,
    data: &str,
) -> Result<String, String> {
    file_op_bytes(s, task, op, path, data.as_bytes()).map(|b| match String::from_utf8(b) {
        Ok(t) => t,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// 同 [`file_op`]，内容按字节（`kubectl cp` 拷二进制文件用；外部 CSI 驱动的卷仍按文本）。
pub fn file_op_bytes(
    s: &mut State,
    task: u64,
    op: &str,
    path: &str,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let t = s.tasks.get(&task).ok_or("task not found")?;
    let path = clean_path(path)?;
    // 多容器 Pod 里别的容器（节点写成 `/.ak-ctr/<容器名>/路径`）：按那个容器的挂载点找卷
    let (ctr_mounts, path) = match crate::oci::multi::ctr_mounts(t, &path) {
        Some((m, p)) => (Some(m), p),
        None => (None, path),
    };
    let mounts: &[Mount] = ctr_mounts.as_deref().unwrap_or(&t.spec.mounts);
    // 自动挂载的 ServiceAccount 令牌（显式挂载到同一路径时以显式的为准）
    let shadowed = mounts.iter().any(|m| {
        path == m.path
            || path.starts_with(&format!("{}/", m.path))
            || m.path.starts_with(&format!("{SA_DIR}/"))
            || m.path == SA_DIR
    });
    let sa_name = t
        .spec
        .service_account
        .clone()
        .unwrap_or_else(|| crate::serviceaccount::DEFAULT.into());
    let automount = t.spec.automount.unwrap_or_else(|| {
        s.serviceaccounts
            .get(&(t.meta.namespace.clone(), sa_name))
            .and_then(|a| a.automount)
            .unwrap_or(true)
    });
    if automount && !shadowed && (path == SA_DIR || path.starts_with(&format!("{SA_DIR}/"))) {
        return sa_file(s, task, op, &path).map(String::into_bytes);
    }
    // 最长前缀匹配的挂载点
    let m = mounts
        .iter()
        .filter(|m| path == m.path || path.starts_with(&format!("{}/", m.path)))
        .max_by_key(|m| m.path.len())
        .cloned()
        .ok_or_else(|| format!("no volume is mounted at {path}"))?;
    let rel = path[m.path.len()..].trim_start_matches('/').to_string();
    let vol = t
        .spec
        .volumes
        .iter()
        .find(|v| v.name == m.volume)
        .cloned()
        .ok_or("mount refers to a missing volume")?;
    let ns = t.meta.namespace.clone();
    let writing = op == "write" || op == "delete";
    let ro = m.read_only
        || matches!(
            vol.source,
            VolSource::Pvc {
                read_only: true,
                ..
            }
        )
        || matches!(
            vol.source,
            VolSource::ConfigMap { .. } | VolSource::Secret { .. }
        );
    if writing && ro {
        return Err(format!("{path}: read-only file system"));
    }
    match &vol.source {
        VolSource::ConfigMap { name, .. } | VolSource::Secret { name, .. } => {
            let secret = matches!(vol.source, VolSource::Secret { .. });
            let data: BTreeMap<String, String> = if secret {
                s.secrets
                    .get(&(ns, name.clone()))
                    .map(|x| x.data.iter().cloned().collect())
            } else {
                s.configmaps
                    .get(&(ns, name.clone()))
                    .map(|x| x.data.iter().cloned().collect())
            }
            .unwrap_or_default();
            files_read(
                op,
                &rel,
                &path,
                |f| data.get(f).map(|v| v.as_bytes().to_vec()),
                || data.keys().cloned().collect(),
            )
        }
        VolSource::HostPath { path: hp } => Err(format!(
            "{path}: hostPath {hp} is on the node's local disk {ON_NODE}"
        )),
        VolSource::Pvc { claim, .. }
            if s.pvcs
                .get(&(ns.clone(), claim.clone()))
                .and_then(|c| c.volume.as_ref())
                .and_then(|v| s.pvs.get(v))
                .is_some_and(|p| p.local.is_some()) =>
        {
            Err(format!(
                "{path}: persistentvolumeclaim \"{claim}\" is on a node's local disk {ON_NODE}"
            ))
        }
        // 外部 CSI 驱动的卷：在节点插件 publish 出来的目录里读写
        VolSource::Pvc { claim, .. }
            if s.pvcs
                .get(&(ns.clone(), claim.clone()))
                .and_then(|c| c.volume.as_ref())
                .and_then(|v| s.pvs.get(v))
                .is_some_and(|p| p.csi.is_some()) =>
        {
            let pv = s
                .pvcs
                .get(&(ns.clone(), claim.clone()))
                .and_then(|c| c.volume.as_ref())
                .and_then(|v| s.pvs.get(v))
                .cloned()
                .ok_or("persistent volume is gone")?;
            crate::csi::file_op(
                s,
                task,
                &pv,
                op,
                &rel,
                &path,
                &String::from_utf8_lossy(data),
            )
            .map(String::into_bytes)
        }
        VolSource::EmptyDir { .. } | VolSource::Pvc { .. } => {
            let pod_eph_limit = t.spec.resources.eph_lim;
            let files: &mut BTreeMap<String, Vec<u8>> = match &vol.source {
                VolSource::Pvc { claim, .. } => {
                    let pv = s
                        .pvcs
                        .get(&(ns, claim.clone()))
                        .and_then(|c| c.volume.clone())
                        .ok_or_else(|| format!("persistentvolumeclaim \"{claim}\" is not bound"))?;
                    let pv = s.pvs.get_mut(&pv).ok_or("persistent volume is gone")?;
                    if writing && op == "write" {
                        let old = pv.files.get(&rel).map(|f| f.len() as u64).unwrap_or(0);
                        let new_used = pv.used() - old + data.len() as u64;
                        if new_used > pv.capacity {
                            return Err(format!(
                                "{path}: no space left on device (volume capacity {})",
                                format_quantity(pv.capacity)
                            ));
                        }
                    }
                    &mut pv.files
                }
                VolSource::EmptyDir { size_limit } => {
                    // exec 的伴随 Pod 和目标 Pod 共用 emptyDir
                    let owner = s
                        .tasks
                        .get(&task)
                        .and_then(|t| match &t.meta.owner {
                            Some((k, n)) if k == "Pod" => s.find_pod(&t.meta.namespace, n),
                            _ => None,
                        })
                        .unwrap_or(task);
                    if writing && op == "write" {
                        let size = |m: &BTreeMap<String, Vec<u8>>| -> u64 {
                            m.iter()
                                .filter(|(f, _)| **f != rel)
                                .map(|(_, d)| d.len() as u64)
                                .sum()
                        };
                        let add = data.len() as u64;
                        let this = s
                            .empty_dirs
                            .get(&(owner, vol.name.clone()))
                            .map(size)
                            .unwrap_or(0)
                            + add;
                        if size_limit.is_some_and(|l| this > l) {
                            return Err(format!(
                                "{path}: no space left on device (emptyDir sizeLimit {})",
                                format_quantity(size_limit.unwrap())
                            ));
                        }
                        let limit = s
                            .tasks
                            .get(&owner)
                            .map(|o| o.spec.resources.eph_lim)
                            .unwrap_or(pod_eph_limit);
                        let all: u64 = s
                            .empty_dirs
                            .iter()
                            .filter(|((id, v), _)| *id == owner && *v != vol.name)
                            .map(|(_, m)| m.values().map(|d| d.len() as u64).sum::<u64>())
                            .sum::<u64>()
                            + this;
                        if limit > 0 && all > limit {
                            return Err(format!(
                                "{path}: no space left on device (ephemeral-storage limit {})",
                                format_quantity(limit)
                            ));
                        }
                    }
                    s.empty_dirs.entry((owner, vol.name.clone())).or_default()
                }
                _ => unreachable!(),
            };
            match op {
                "write" => {
                    if rel.is_empty() {
                        return Err(format!("{path} is a directory"));
                    }
                    if data.len() > MAX_FILE_BYTES {
                        return Err(format!(
                            "{path}: file is larger than {MAX_FILE_BYTES} bytes"
                        ));
                    }
                    files.insert(rel, data.to_vec());
                    Ok(Vec::new())
                }
                "delete" => {
                    files.remove(&rel);
                    Ok(Vec::new())
                }
                _ => {
                    let snapshot = files.clone();
                    files_read(
                        op,
                        &rel,
                        &path,
                        |f| snapshot.get(f).cloned(),
                        || snapshot.keys().cloned().collect(),
                    )
                }
            }
        }
    }
}

/// Pod 里 ServiceAccount 令牌的目录（和 Kubernetes 一样）。
pub const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// 自动挂载的令牌目录：`token`（绑定这个 Pod 的 JWT，1 小时）、`namespace`，有集群 CA 时还有 `ca.crt`。只读。
fn sa_file(s: &mut State, task: u64, op: &str, path: &str) -> Result<String, String> {
    if op == "write" || op == "delete" {
        return Err(format!("{path}: read-only file system"));
    }
    let t = s.tasks.get(&task).ok_or("task not found")?;
    let ns = t.meta.namespace.clone();
    let sa = t
        .spec
        .service_account
        .clone()
        .unwrap_or_else(|| crate::serviceaccount::DEFAULT.to_string());
    // exec 的伴随 Pod 用目标 Pod 的身份（伴随 Pod 跑完就删，绑在它身上的令牌会马上失效）
    let pod = match &t.meta.owner {
        Some((k, n)) if k == "Pod" => match s.find_pod(&ns, n) {
            Some(id) => (n.clone(), s.tasks[&id].meta.uid.clone()),
            None => (t.meta.name.clone(), t.meta.uid.clone()),
        },
        _ => (t.meta.name.clone(), t.meta.uid.clone()),
    };
    let rel = path[SA_DIR.len()..].trim_start_matches('/').to_string();
    let ca = s.cluster_ca.clone();
    let mut names = vec!["namespace".to_string(), "token".to_string()];
    if ca.is_some() {
        names.insert(0, "ca.crt".into());
    }
    let content = match rel.as_str() {
        "token" => Some(crate::serviceaccount::issue_jwt(s, &ns, &sa, 3600, &[], Some(pod))?.0),
        "namespace" => Some(ns),
        "ca.crt" => ca,
        _ => None,
    };
    files_read(
        op,
        &rel,
        path,
        |f| {
            (f == rel)
                .then(|| content.clone())
                .flatten()
                .map(String::into_bytes)
        },
        || names.clone(),
    )
    .map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn files_read(
    op: &str,
    rel: &str,
    path: &str,
    get: impl Fn(&str) -> Option<Vec<u8>>,
    all: impl Fn() -> Vec<String>,
) -> Result<Vec<u8>, String> {
    match op {
        "read" => get(rel).ok_or_else(|| format!("{path}: no such file")),
        "list" => {
            // 只列一层：目录下的文件名和子目录名（子目录带 /）
            let prefix = if rel.is_empty() {
                String::new()
            } else {
                format!("{rel}/")
            };
            let mut names: Vec<String> = all()
                .into_iter()
                .filter_map(|f| {
                    let r = f.strip_prefix(&prefix)?;
                    Some(match r.split_once('/') {
                        Some((d, _)) => format!("{d}/"),
                        None => r.to_string(),
                    })
                })
                .collect();
            names.dedup();
            if names.is_empty() && get(rel).is_some() {
                return Err(format!("{path}: not a directory"));
            }
            Ok(names.join("\n").into_bytes())
        }
        o => Err(format!("unknown file operation {o}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities_and_paths() {
        assert_eq!(parse_quantity("1Mi").unwrap(), 1 << 20);
        assert_eq!(parse_quantity("1.5Ki").unwrap(), 1536);
        assert_eq!(parse_quantity("2G").unwrap(), 2_000_000_000);
        assert_eq!(parse_quantity("100").unwrap(), 100);
        assert!(parse_quantity("1Xi").is_err());
        assert_eq!(format_quantity(64 << 20), "64Mi");
        assert_eq!(clean_path("/data//a/").unwrap(), "/data/a");
        assert!(clean_path("/data/../etc").is_err());
        assert!(clean_path("data").is_err());
    }

    fn req(method: &str, path: &str, body: &str) -> crate::api::Req {
        crate::api::Req {
            method: method.into(),
            path: path.into(),
            body: body.into(),
            raw: body.as_bytes().to_vec(),
            ctype: "application/json".into(),
            user: Some(crate::auth::User::admin()),
            ..Default::default()
        }
    }

    #[test]
    fn local_path_waits_for_first_consumer() {
        use crate::api::route;
        let st = crate::new_state();
        let post = |path: &str, body: &str| {
            let r = route(&req("POST", path, body), &st);
            assert_eq!(r.code, 201, "{path}: {}", r.body);
        };
        post(
            "/api/v1/namespaces/default/persistentvolumeclaims",
            r#"{"metadata":{"name":"loc"},"spec":{"storageClassName":"local-path","accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Ki"}}}}"#,
        );
        post(
            "/api/v1/namespaces/default/pods",
            r#"{"metadata":{"name":"p"},"spec":{"program":"1 .","volumes":[{"name":"l","persistentVolumeClaim":{"claimName":"loc"}},{"name":"h","hostPath":{"path":"/data"}}],"volumeMounts":[{"name":"l","mountPath":"/l"},{"name":"h","mountPath":"/h","readOnly":true}]}}"#,
        );
        let mut s = st.lock().unwrap();
        let key = ("default".to_string(), "loc".to_string());
        // 没有 Pod 调度之前不绑定
        assert!(s.pvcs[&key].volume.is_none());
        let id = s.find_pod("default", "p").unwrap();
        assert_eq!(schedule_check(&s, &s.tasks[&id]), Ok(None));
        assert!(needs_disk(&s, &s.tasks[&id]));
        // 调度器选了节点 d1：在 d1 的磁盘上建卷
        select_node_for_claims(&mut s, id, "d1").unwrap();
        let pv = s.pvcs[&key]
            .volume
            .clone()
            .expect("bound after a node was picked");
        assert_eq!(s.pvs[&pv].node.as_deref(), Some("d1"));
        assert_eq!(
            s.pvs[&pv].local.as_deref(),
            Some(format!("/local-path/{pv}").as_str())
        );
        // RUN 的 local= 挂载
        let m = local_mounts(&s, &s.tasks[&id]);
        assert_eq!(
            m,
            vec![
                format!("/l\t/local-path/{pv}\trw\t1024"),
                "/h\t/data\tro\t0".to_string()
            ]
        );
        // 之后用这个 PVC 的 Pod 只能去 d1；控制面不代理本地卷的文件
        assert_eq!(schedule_check(&s, &s.tasks[&id]), Ok(Some("d1".into())));
        assert!(file_op(&mut s, id, "read", "/l/x", "")
            .unwrap_err()
            .contains("local disk"));
        // local PV 必须有 nodeAffinity
        let bad = Json::parse(r#"{"spec":{"capacity":{"storage":"1Ki"},"local":{"path":"/x"}}}"#)
            .unwrap();
        assert!(parse_pv("x", &bad, 0).unwrap_err().contains("nodeAffinity"));
    }

    #[test]
    fn claims_bind_mount_and_hold_files() {
        use crate::api::route;
        let st = crate::new_state();
        let post = |path: &str, body: &str| {
            let r = route(&req("POST", path, body), &st);
            assert_eq!(r.code, 201, "{path}: {}", r.body);
        };
        post(
            "/api/v1/namespaces/default/persistentvolumeclaims",
            r#"{"metadata":{"name":"data"},"spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"16"}}}}"#,
        );
        post(
            "/api/v1/namespaces/default/configmaps",
            r#"{"metadata":{"name":"cfg"},"data":{"greeting":"hi"}}"#,
        );
        post(
            "/api/v1/namespaces/default/pods",
            r#"{"metadata":{"name":"w"},"spec":{"program":"1 .","volumes":[{"name":"d","persistentVolumeClaim":{"claimName":"data"}},{"name":"c","configMap":{"name":"cfg"}},{"name":"tmp","emptyDir":{}}],"containers":[{"name":"agent","volumeMounts":[{"name":"d","mountPath":"/data"},{"name":"c","mountPath":"/etc/cfg"},{"name":"tmp","mountPath":"/tmp"}]}]}}"#,
        );
        let mut s = st.lock().unwrap();
        // 默认存储类动态创建了 PV 并绑定
        let c = &s.pvcs[&("default".to_string(), "data".to_string())];
        let pv = c.volume.clone().expect("bound");
        assert_eq!(s.pvs[&pv].capacity, 16);
        assert_eq!(s.pvs[&pv].phase, "Bound");
        let id = s.find_pod("default", "w").unwrap();
        assert_eq!(schedule_check(&s, &s.tasks[&id]), Ok(None));
        // 读写
        file_op(&mut s, id, "write", "/data/notes/a.txt", "hello").unwrap();
        assert_eq!(
            file_op(&mut s, id, "read", "/data/notes/a.txt", "").unwrap(),
            "hello"
        );
        assert_eq!(file_op(&mut s, id, "list", "/data", "").unwrap(), "notes/");
        assert_eq!(
            file_op(&mut s, id, "list", "/data/notes", "").unwrap(),
            "a.txt"
        );
        // 容量 16 字节
        let e = file_op(&mut s, id, "write", "/data/b", "0123456789ab").unwrap_err();
        assert!(e.contains("no space left"), "{e}");
        // configMap 只读，键就是文件
        assert_eq!(
            file_op(&mut s, id, "read", "/etc/cfg/greeting", "").unwrap(),
            "hi"
        );
        assert!(file_op(&mut s, id, "write", "/etc/cfg/x", "1")
            .unwrap_err()
            .contains("read-only"));
        // 没挂载的路径、越界路径
        assert!(file_op(&mut s, id, "read", "/etc/passwd", "")
            .unwrap_err()
            .contains("no volume"));
        assert!(file_op(&mut s, id, "read", "/data/../etc", "").is_err());
        // emptyDir 跟着 Pod
        file_op(&mut s, id, "write", "/tmp/x", "1").unwrap();
        assert_eq!(s.empty_dirs.len(), 1);
        // RWO：Pod 在 a 节点上跑着时，另一个用同一个 PVC 的 Pod 只能去 a
        s.tasks.get_mut(&id).unwrap().phase = Phase::Running;
        s.tasks.get_mut(&id).unwrap().node = Some("a".into());
        drop(s);
        post(
            "/api/v1/namespaces/default/pods",
            r#"{"metadata":{"name":"w2"},"spec":{"program":"1 .","volumes":[{"name":"d","persistentVolumeClaim":{"claimName":"data"}}]}}"#,
        );
        let mut s = st.lock().unwrap();
        let id2 = s.find_pod("default", "w2").unwrap();
        assert_eq!(schedule_check(&s, &s.tasks[&id2]), Ok(Some("a".into())));
        // 删除 PVC：还有 Pod 在用，先 Terminating；不用了再删，PV 按 Delete 策略一起删
        assert!(delete_pvc(&mut s, "default", "data"));
        assert!(s
            .pvcs
            .contains_key(&("default".to_string(), "data".to_string())));
        assert!(schedule_check(&s, &s.tasks[&id2])
            .unwrap_err()
            .contains("being deleted"));
        s.tasks.get_mut(&id).unwrap().phase = Phase::Succeeded;
        s.tasks.get_mut(&id2).unwrap().phase = Phase::Failed;
        reconcile(&mut s);
        assert!(!s
            .pvcs
            .contains_key(&("default".to_string(), "data".to_string())));
        assert!(!s.pvs.contains_key(&pv));
        s.delete_pod(id);
        assert!(s.empty_dirs.is_empty());
    }
}
