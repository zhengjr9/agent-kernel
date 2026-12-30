//! 内置的扩展资源：准入 webhook 的配置（`admissionregistration.k8s.io/v1`）、CSI 的对象
//! （`storage.k8s.io/v1` 的 CSIDriver、CSINode、VolumeAttachment）和卷快照（`snapshot.storage.k8s.io/v1`）。
//!
//! 这些资源不进 `k8s_api::Kind`（那样要改一大片共享的代码），而是像自定义资源一样存在
//! `State::custom` 里，用的是一组内置的、看不见的 CRD 定义（`kubectl get crd` 不列出它们，也不能删改）。
//! 所以 list / get / watch / 表格 / server-side apply / dryRun / 持久化 / 高可用复制都和自定义资源走同一条路。
//! 每种资源在 schema 之外还有一个 Rust 写的校验函数：填默认值、检查必填字段和不可变字段，
//! 和 Kubernetes 的 API 校验对应。
use crate::crd::Crd;
use crate::json::{self, Json, Obj};
use std::sync::OnceLock;

pub const ADMISSION: &str = "admissionregistration.k8s.io";
pub const STORAGE: &str = "storage.k8s.io";
pub const SNAPSHOT: &str = "snapshot.storage.k8s.io";

pub const MUTATING: &str = "mutatingwebhookconfigurations.admissionregistration.k8s.io";
pub const VALIDATING: &str = "validatingwebhookconfigurations.admissionregistration.k8s.io";
pub const CSI_DRIVER: &str = "csidrivers.storage.k8s.io";
pub const CSI_NODE: &str = "csinodes.storage.k8s.io";
pub const ATTACHMENT: &str = "volumeattachments.storage.k8s.io";
pub const SNAP_CLASS: &str = "volumesnapshotclasses.snapshot.storage.k8s.io";
pub const SNAPSHOT_RES: &str = "volumesnapshots.snapshot.storage.k8s.io";
pub const SNAP_CONTENT: &str = "volumesnapshotcontents.snapshot.storage.k8s.io";
/// Agent 的人工批准（`approvals.rs`）：控制面镜像出来的只读视图，`kubectl get approvals`；
/// 决定写 `spec.decision`（`kubectl patch`），由 `approvals::cr_write` 处理
pub const AGENT: &str = "agent.ak.dev";
pub const APPROVALS: &str = "approvals.agent.ak.dev";

/// 一种内置资源的定义
struct Def {
    group: &'static str,
    /// 版本（只有一个）
    version: &'static str,
    plural: &'static str,
    kind: &'static str,
    namespaced: bool,
    short: &'static [&'static str],
    categories: &'static [&'static str],
    /// 有 status 子资源
    status: bool,
    /// 顶层字段：(名字, 类型)
    props: &'static [(&'static str, &'static str)],
    /// 表格的列：(名字, 类型, jsonPath)
    columns: &'static [(&'static str, &'static str, &'static str)],
}

const DEFS: &[Def] = &[
    Def {
        group: ADMISSION,
        version: "v1",
        plural: "mutatingwebhookconfigurations",
        kind: "MutatingWebhookConfiguration",
        namespaced: false,
        short: &[],
        categories: &["api-extensions"],
        status: false,
        props: &[("webhooks", "array")],
        columns: &[],
    },
    Def {
        group: ADMISSION,
        version: "v1",
        plural: "validatingwebhookconfigurations",
        kind: "ValidatingWebhookConfiguration",
        namespaced: false,
        short: &[],
        categories: &["api-extensions"],
        status: false,
        props: &[("webhooks", "array")],
        columns: &[],
    },
    Def {
        group: STORAGE,
        version: "v1",
        plural: "csidrivers",
        kind: "CSIDriver",
        namespaced: false,
        short: &[],
        categories: &[],
        status: false,
        props: &[("spec", "object")],
        columns: &[
            ("AttachRequired", "boolean", ".spec.attachRequired"),
            ("PodInfoOnMount", "boolean", ".spec.podInfoOnMount"),
            ("StorageCapacity", "boolean", ".spec.storageCapacity"),
            ("Modes", "string", ".spec.volumeLifecycleModes"),
        ],
    },
    Def {
        group: STORAGE,
        version: "v1",
        plural: "csinodes",
        kind: "CSINode",
        namespaced: false,
        short: &[],
        categories: &[],
        status: false,
        props: &[("spec", "object")],
        columns: &[("Drivers", "string", ".spec.drivers[0].name")],
    },
    Def {
        group: STORAGE,
        version: "v1",
        plural: "volumeattachments",
        kind: "VolumeAttachment",
        namespaced: false,
        short: &[],
        categories: &[],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("Attacher", "string", ".spec.attacher"),
            ("PV", "string", ".spec.source.persistentVolumeName"),
            ("Node", "string", ".spec.nodeName"),
            ("Attached", "boolean", ".status.attached"),
        ],
    },
    Def {
        group: SNAPSHOT,
        version: "v1",
        plural: "volumesnapshotclasses",
        kind: "VolumeSnapshotClass",
        namespaced: false,
        short: &["vsclass", "vsclasses"],
        categories: &[],
        status: false,
        props: &[
            ("driver", "string"),
            ("deletionPolicy", "string"),
            ("parameters", "object"),
        ],
        columns: &[
            ("Driver", "string", ".driver"),
            ("DeletionPolicy", "string", ".deletionPolicy"),
        ],
    },
    Def {
        group: SNAPSHOT,
        version: "v1",
        plural: "volumesnapshots",
        kind: "VolumeSnapshot",
        namespaced: true,
        short: &["vs"],
        categories: &[],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("ReadyToUse", "boolean", ".status.readyToUse"),
            (
                "SourcePVC",
                "string",
                ".spec.source.persistentVolumeClaimName",
            ),
            (
                "SourceSnapshotContent",
                "string",
                ".spec.source.volumeSnapshotContentName",
            ),
            ("RestoreSize", "string", ".status.restoreSize"),
            ("SnapshotClass", "string", ".spec.volumeSnapshotClassName"),
            (
                "SnapshotContent",
                "string",
                ".status.boundVolumeSnapshotContentName",
            ),
            ("CreationTime", "date", ".status.creationTime"),
        ],
    },
    Def {
        group: SNAPSHOT,
        version: "v1",
        plural: "volumesnapshotcontents",
        kind: "VolumeSnapshotContent",
        namespaced: false,
        short: &["vsc", "vscs"],
        categories: &[],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("ReadyToUse", "boolean", ".status.readyToUse"),
            ("RestoreSize", "integer", ".status.restoreSize"),
            ("DeletionPolicy", "string", ".spec.deletionPolicy"),
            ("Driver", "string", ".spec.driver"),
            (
                "VolumeSnapshotClass",
                "string",
                ".spec.volumeSnapshotClassName",
            ),
            ("VolumeSnapshot", "string", ".spec.volumeSnapshotRef.name"),
            (
                "VolumeSnapshotNamespace",
                "string",
                ".spec.volumeSnapshotRef.namespace",
            ),
        ],
    },
    Def {
        group: AGENT,
        version: "v1",
        plural: "approvals",
        kind: "Approval",
        namespaced: true,
        short: &["appr"],
        categories: &["ak-agent"],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("Pod", "string", ".spec.pod"),
            ("Tool", "string", ".spec.tool"),
            ("Status", "string", ".status.phase"),
            ("Level", "string", ".status.level"),
            ("Waiting-For", "string", ".status.waitingFor"),
        ],
    },
    Def {
        group: "autoscaling",
        version: "v2",
        plural: "horizontalpodautoscalers",
        kind: "HorizontalPodAutoscaler",
        namespaced: true,
        short: &["hpa"],
        categories: &["all"],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("Reference", "string", ".spec.scaleTargetRef.name"),
            (
                "CPU%",
                "integer",
                ".status.currentMetrics[0].resource.current.averageUtilization",
            ),
            ("MinPods", "integer", ".spec.minReplicas"),
            ("MaxPods", "integer", ".spec.maxReplicas"),
            ("Replicas", "integer", ".status.currentReplicas"),
        ],
    },
    Def {
        group: crate::gatewayapi::GROUP,
        version: "v1",
        plural: "gatewayclasses",
        kind: "GatewayClass",
        namespaced: false,
        short: &["gc"],
        categories: &["gateway-api"],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("Controller", "string", ".spec.controllerName"),
            (
                "Accepted",
                "string",
                ".status.conditions[?(@.type==\"Accepted\")].status",
            ),
        ],
    },
    Def {
        group: crate::gatewayapi::GROUP,
        version: "v1",
        plural: "gateways",
        kind: "Gateway",
        namespaced: true,
        short: &["gtw"],
        categories: &["gateway-api"],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("Class", "string", ".spec.gatewayClassName"),
            ("Address", "string", ".status.addresses[0].value"),
            (
                "Programmed",
                "string",
                ".status.conditions[?(@.type==\"Programmed\")].status",
            ),
        ],
    },
    Def {
        group: crate::gatewayapi::GROUP,
        version: "v1",
        plural: "httproutes",
        kind: "HTTPRoute",
        namespaced: true,
        short: &[],
        categories: &["gateway-api"],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[("Hostnames", "string", ".spec.hostnames")],
    },
    Def {
        group: crate::runtimeclass::GROUP,
        version: "v1",
        plural: "runtimeclasses",
        kind: "RuntimeClass",
        namespaced: false,
        short: &[],
        categories: &[],
        status: false,
        props: &[
            ("handler", "string"),
            ("overhead", "object"),
            ("scheduling", "object"),
        ],
        columns: &[("Handler", "string", ".handler")],
    },
    Def {
        group: ADMISSION,
        version: "v1",
        plural: "validatingadmissionpolicies",
        kind: "ValidatingAdmissionPolicy",
        namespaced: false,
        short: &[],
        categories: &["api-extensions"],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[("ParamKind", "string", ".spec.paramKind.kind")],
    },
    Def {
        group: ADMISSION,
        version: "v1",
        plural: "validatingadmissionpolicybindings",
        kind: "ValidatingAdmissionPolicyBinding",
        namespaced: false,
        short: &[],
        categories: &["api-extensions"],
        status: false,
        props: &[("spec", "object")],
        columns: &[
            ("PolicyName", "string", ".spec.policyName"),
            ("ParamRef", "string", ".spec.paramRef.name"),
        ],
    },
    Def {
        group: crate::aggregator::GROUP,
        version: "v1",
        plural: "apiservices",
        kind: "APIService",
        namespaced: false,
        short: &[],
        categories: &["api-extensions"],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("Service", "string", ".spec.service.name"),
            (
                "Available",
                "string",
                ".status.conditions[?(@.type==\"Available\")].status",
            ),
        ],
    },
    Def {
        group: crate::apf::GROUP,
        version: "v1",
        plural: "flowschemas",
        kind: "FlowSchema",
        namespaced: false,
        short: &[],
        categories: &[],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            (
                "PriorityLevel",
                "string",
                ".spec.priorityLevelConfiguration.name",
            ),
            ("MatchingPrecedence", "integer", ".spec.matchingPrecedence"),
            (
                "DistinguisherMethod",
                "string",
                ".spec.distinguisherMethod.type",
            ),
            (
                "MissingPL",
                "string",
                ".status.conditions[?(@.type==\"Dangling\")].status",
            ),
        ],
    },
    Def {
        group: crate::apf::GROUP,
        version: "v1",
        plural: "prioritylevelconfigurations",
        kind: "PriorityLevelConfiguration",
        namespaced: false,
        short: &[],
        categories: &[],
        status: true,
        props: &[("spec", "object"), ("status", "object")],
        columns: &[
            ("Type", "string", ".spec.type"),
            (
                "NominalConcurrencyShares",
                "integer",
                ".spec.limited.nominalConcurrencyShares",
            ),
            (
                "Queues",
                "integer",
                ".spec.limited.limitResponse.queuing.queues",
            ),
            (
                "HandSize",
                "integer",
                ".spec.limited.limitResponse.queuing.handSize",
            ),
            (
                "QueueLengthLimit",
                "integer",
                ".spec.limited.limitResponse.queuing.queueLengthLimit",
            ),
        ],
    },
];

fn crd_json(d: &Def) -> String {
    let props = Obj::new().raw_items(d.props.iter().map(|(n, ty)| {
        let p = match *ty {
            "object" => r#"{"type":"object","x-kubernetes-preserve-unknown-fields":true}"#.into(),
            "array" => r#"{"type":"array","items":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}"#.into(),
            t => Obj::new().s("type", t).finish(),
        };
        (n.to_string(), p)
    }));
    let mut cols: Vec<String> = d
        .columns
        .iter()
        .map(|(n, t, p)| {
            Obj::new()
                .s("name", n)
                .s("type", t)
                .s("jsonPath", p)
                .finish()
        })
        .collect();
    if !cols.is_empty() {
        cols.push(
            Obj::new()
                .s("name", "Age")
                .s("type", "date")
                .s("jsonPath", ".metadata.creationTimestamp")
                .finish(),
        );
    }
    let mut version = Obj::new()
        .s("name", d.version)
        .b("served", true)
        .b("storage", true)
        .raw(
            "schema",
            &Obj::new()
                .raw(
                    "openAPIV3Schema",
                    &Obj::new()
                        .s("type", "object")
                        .raw("properties", &props.finish())
                        .finish(),
                )
                .finish(),
        );
    if d.status {
        version = version.raw("subresources", r#"{"status":{}}"#);
    }
    if !cols.is_empty() {
        version = version.raw("additionalPrinterColumns", &json::arr(cols));
    }
    let singular = d.kind.to_ascii_lowercase();
    let short: Vec<String> = d.short.iter().map(|s| s.to_string()).collect();
    let cats: Vec<String> = d.categories.iter().map(|s| s.to_string()).collect();
    Obj::new()
        .raw(
            "metadata",
            &Obj::new()
                .s("name", &format!("{}.{}", d.plural, d.group))
                .finish(),
        )
        .raw(
            "spec",
            &Obj::new()
                .s("group", d.group)
                .s(
                    "scope",
                    if d.namespaced {
                        "Namespaced"
                    } else {
                        "Cluster"
                    },
                )
                .raw(
                    "names",
                    &Obj::new()
                        .s("plural", d.plural)
                        .s("singular", &singular)
                        .s("kind", d.kind)
                        .s("listKind", &format!("{}List", d.kind))
                        .raw("shortNames", &json::str_arr(&short))
                        .raw("categories", &json::str_arr(&cats))
                        .finish(),
                )
                .raw("versions", &format!("[{}]", version.finish()))
                .finish(),
        )
        .finish()
}

/// 所有内置的扩展资源（解析一次）。
pub fn all() -> &'static [Crd] {
    static ALL: OnceLock<Vec<Crd>> = OnceLock::new();
    ALL.get_or_init(|| {
        DEFS.iter()
            .map(|d| {
                let j = Json::parse(&crd_json(d)).expect("built-in CRD json");
                let name = format!("{}.{}", d.plural, d.group);
                // uid 按名字固定（各副本、每次启动都一样）
                let uid = crate::uid::derived(&["builtin-crd", &name]);
                crate::crd::Crd::parse_builtin(&j, uid, 0).expect("built-in CRD")
            })
            .collect()
    })
}

/// 按 `<plural>.<group>` 找内置的扩展资源。
pub fn find(name: &str) -> Option<&'static Crd> {
    all().iter().find(|c| c.name == name)
}

pub fn is_builtin(name: &str) -> bool {
    find(name).is_some()
}

/// 这个组版本是不是 akd 本来就有的内置组版本（发现文档要合并两边的资源）。
pub fn builtin_gv(gv: &str) -> bool {
    gv == "storage.k8s.io/v1"
}

// ------------------------------------------------------------------ 校验

/// 写入前的校验：填默认值，检查必填和不可变的字段。返回给客户端的警告（`Warning` 响应头）；
/// 出错时返回字段错误（422）。
pub fn check(crd: &str, j: &mut Json, old: Option<&Json>) -> Result<Vec<String>, Vec<String>> {
    match crd {
        MUTATING => crate::webhook::validate_config(j, true),
        VALIDATING => crate::webhook::validate_config(j, false),
        CSI_DRIVER => csi_driver(j).map(|_| vec![]),
        CSI_NODE => Ok(vec![]),
        ATTACHMENT => attachment(j, old).map(|_| vec![]),
        SNAP_CLASS => snap_class(j, old).map(|_| vec![]),
        SNAPSHOT_RES => snapshot(j, old).map(|_| vec![]),
        SNAP_CONTENT => content(j, old).map(|_| vec![]),
        crate::hpa::CRD => crate::hpa::check(j).map(|_| vec![]),
        crate::gatewayapi::CLASS_CRD
        | crate::gatewayapi::GATEWAY_CRD
        | crate::gatewayapi::ROUTE_CRD => crate::gatewayapi::check(crd, j),
        crate::runtimeclass::CRD => crate::runtimeclass::check(j, old),
        crate::vap::POLICY => crate::vap::check_policy(j).map(|_| vec![]),
        crate::vap::BINDING => crate::vap::check_binding(j).map(|_| vec![]),
        crate::aggregator::CRD => crate::aggregator::check(j).map(|_| vec![]),
        crate::apf::FS | crate::apf::PL => crate::apf::check(crd, j).map(|_| vec![]),
        _ => Ok(vec![]),
    }
}

fn s<'a>(j: &'a Json, path: &[&str]) -> Option<&'a str> {
    j.at(path).and_then(Json::str).filter(|v| !v.is_empty())
}

fn set_default(j: &mut Json, path: &[&str], v: Json) {
    let (last, parents) = path.split_last().unwrap();
    let mut cur = j;
    for p in parents {
        if cur.get(p).is_none() {
            cur.set(p, Json::Obj(vec![]));
        }
        cur = cur.get_mut(p).unwrap();
    }
    if cur.get(last).is_none_or(|x| *x == Json::Null) {
        cur.set(last, v);
    }
}

fn immutable(j: &Json, old: Option<&Json>, path: &[&str], errs: &mut Vec<String>) {
    if let Some(o) = old {
        if j.at(path) != o.at(path) {
            errs.push(format!(
                "{}: Invalid value: {}: field is immutable",
                path.join("."),
                j.at(path).map(|v| v.to_string()).unwrap_or("null".into())
            ));
        }
    }
}

fn csi_driver(j: &mut Json) -> Result<(), Vec<String>> {
    if j.get("spec").is_none() {
        j.set("spec", Json::Obj(vec![]));
    }
    set_default(j, &["spec", "attachRequired"], Json::Bool(true));
    set_default(j, &["spec", "podInfoOnMount"], Json::Bool(false));
    set_default(j, &["spec", "storageCapacity"], Json::Bool(false));
    set_default(j, &["spec", "requiresRepublish"], Json::Bool(false));
    set_default(j, &["spec", "seLinuxMount"], Json::Bool(false));
    set_default(
        j,
        &["spec", "fsGroupPolicy"],
        Json::Str("ReadWriteOnceWithFSType".into()),
    );
    set_default(
        j,
        &["spec", "volumeLifecycleModes"],
        Json::Arr(vec![Json::Str("Persistent".into())]),
    );
    let mut errs = Vec::new();
    for m in j
        .at(&["spec", "volumeLifecycleModes"])
        .and_then(Json::arr)
        .unwrap_or_default()
    {
        if !matches!(m.str(), Some("Persistent" | "Ephemeral")) {
            errs.push(format!("spec.volumeLifecycleModes: Unsupported value: {m}: supported values: \"Persistent\", \"Ephemeral\""));
        }
    }
    if let Some(p) = s(j, &["spec", "fsGroupPolicy"]) {
        if !matches!(p, "ReadWriteOnceWithFSType" | "File" | "None") {
            errs.push(format!("spec.fsGroupPolicy: Unsupported value: {p:?}: supported values: \"File\", \"None\", \"ReadWriteOnceWithFSType\""));
        }
    }
    if let Some(e) = j
        .at(&["metadata", "annotations", crate::csi::ENDPOINT_ANNOTATION])
        .and_then(Json::str)
    {
        if let Err(m) = crate::csi::grpc::Endpoint::parse(e) {
            errs.push(format!(
                "metadata.annotations[{}]: Invalid value: {e:?}: {m}",
                crate::csi::ENDPOINT_ANNOTATION
            ));
        }
    }
    errs.is_empty().then_some(()).ok_or(errs)
}

fn attachment(j: &mut Json, old: Option<&Json>) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    for (p, f) in [
        (&["spec", "attacher"][..], "spec.attacher"),
        (&["spec", "nodeName"][..], "spec.nodeName"),
    ] {
        if s(j, p).is_none() {
            errs.push(format!("{f}: Required value"));
        }
    }
    let pv = s(j, &["spec", "source", "persistentVolumeName"]).is_some();
    let inline = j.at(&["spec", "source", "inlineVolumeSpec"]).is_some();
    if pv == inline {
        errs.push("spec.source: Required value: must specify exactly one of persistentVolumeName and inlineVolumeSpec".into());
    }
    immutable(j, old, &["spec"], &mut errs);
    errs.is_empty().then_some(()).ok_or(errs)
}

fn policy(j: &Json, path: &[&str], errs: &mut Vec<String>) {
    match s(j, path) {
        Some("Delete" | "Retain") => {}
        Some(p) => errs.push(format!(
            "{}: Unsupported value: {p:?}: supported values: \"Delete\", \"Retain\"",
            path.join(".")
        )),
        None => errs.push(format!("{}: Required value", path.join("."))),
    }
}

fn snap_class(j: &mut Json, old: Option<&Json>) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    if s(j, &["driver"]).is_none() {
        errs.push("driver: Required value".into());
    }
    policy(j, &["deletionPolicy"], &mut errs);
    immutable(j, old, &["driver"], &mut errs);
    immutable(j, old, &["parameters"], &mut errs);
    errs.is_empty().then_some(()).ok_or(errs)
}

fn snapshot(j: &mut Json, old: Option<&Json>) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    let pvc = s(j, &["spec", "source", "persistentVolumeClaimName"]).is_some();
    let vsc = s(j, &["spec", "source", "volumeSnapshotContentName"]).is_some();
    if pvc == vsc {
        errs.push("spec.source: Required value: exactly one of persistentVolumeClaimName and volumeSnapshotContentName should be set".into());
    }
    immutable(j, old, &["spec", "source"], &mut errs);
    errs.is_empty().then_some(()).ok_or(errs)
}

fn content(j: &mut Json, old: Option<&Json>) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    if s(j, &["spec", "driver"]).is_none() {
        errs.push("spec.driver: Required value".into());
    }
    policy(j, &["spec", "deletionPolicy"], &mut errs);
    let vh = s(j, &["spec", "source", "volumeHandle"]).is_some();
    let sh = s(j, &["spec", "source", "snapshotHandle"]).is_some();
    if vh == sh {
        errs.push("spec.source: Required value: exactly one of volumeHandle and snapshotHandle should be set".into());
    }
    for f in ["name", "namespace"] {
        if s(j, &["spec", "volumeSnapshotRef", f]).is_none() {
            errs.push(format!("spec.volumeSnapshotRef.{f}: Required value"));
        }
    }
    immutable(j, old, &["spec", "source"], &mut errs);
    errs.is_empty().then_some(()).ok_or(errs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_parse_and_validate() {
        assert_eq!(all().len(), DEFS.len());
        let vs = find(SNAPSHOT_RES).unwrap();
        assert!(vs.namespaced && vs.short.contains(&"vs".to_string()));
        assert!(vs.version("v1").unwrap().status);
        // CSIDriver：默认值
        let mut d = Json::parse(r#"{"metadata":{"name":"x.csi"},"spec":{}}"#).unwrap();
        check(CSI_DRIVER, &mut d, None).unwrap();
        assert_eq!(d.at(&["spec", "attachRequired"]), Some(&Json::Bool(true)));
        assert_eq!(
            d.at(&["spec", "volumeLifecycleModes"])
                .map(|v| v.to_string()),
            Some(r#"["Persistent"]"#.into())
        );
        // VolumeSnapshot：source 二选一，而且不能改
        let mut bad = Json::parse(r#"{"spec":{"source":{}}}"#).unwrap();
        assert!(check(SNAPSHOT_RES, &mut bad, None).unwrap_err()[0].contains("exactly one"));
        let old = Json::parse(r#"{"spec":{"source":{"persistentVolumeClaimName":"a"}}}"#).unwrap();
        let mut new =
            Json::parse(r#"{"spec":{"source":{"persistentVolumeClaimName":"b"}}}"#).unwrap();
        assert!(check(SNAPSHOT_RES, &mut new, Some(&old)).unwrap_err()[0].contains("immutable"));
        // VolumeSnapshotClass：deletionPolicy 必填
        let mut c = Json::parse(r#"{"driver":"d"}"#).unwrap();
        assert!(check(SNAP_CLASS, &mut c, None).unwrap_err()[0].contains("deletionPolicy"));
        // VolumeAttachment：spec 不可变
        let old = Json::parse(
            r#"{"spec":{"attacher":"d","nodeName":"n","source":{"persistentVolumeName":"p"}}}"#,
        )
        .unwrap();
        let mut new = Json::parse(
            r#"{"spec":{"attacher":"d","nodeName":"m","source":{"persistentVolumeName":"p"}}}"#,
        )
        .unwrap();
        assert!(check(ATTACHMENT, &mut new, Some(&old)).unwrap_err()[0].contains("immutable"));
    }
}
