//! 多集群联邦（`akd --federation NAME`）：仿照 Karmada / KubeFed，把普通的资源分发到多个 akd 成员集群。
//!
//! 联邦控制面就是一个不跑工作负载控制器、不接节点的 akd：同一套 API、认证、RBAC、watch、持久化，
//! kubectl 照常用。它启动时注册这些 CRD（组 `fed.ak.agent/v1alpha1`）：
//!
//! | 资源 | 范围 | 作用 |
//! |------|------|------|
//! | `Cluster` | 集群 | 成员集群：API 地址、凭据 Secret、网关地址、region / zone；状态是控制器探测到的健康和容量 |
//! | `PropagationPolicy` | 命名空间 | 选资源（resourceSelectors）+ 放到哪里（placement）+ 故障转移（failover） |
//! | `ClusterPropagationPolicy` | 集群 | 同上，还能选集群范围的资源（ClusterRole、CRD、Hook……） |
//! | `OverridePolicy` | 命名空间 | 按集群改字段（见 `overrides.rs`） |
//! | `ResourceBinding` | 命名空间 | 控制器写的调度结果和每个集群的状态（集群范围资源的放在 `fed-system`） |
//!
//! 控制器每秒一轮（`run`）：
//! 1. **探测**：并行访问每个成员的 `/version`、`/api/v1/nodes`、`/api/v1/pods`，算出 Ready 节点数、可分配和
//!    已请求的 CPU / 内存，写进 `Cluster.status`；连不上或者没有 Ready 节点就是不健康；
//! 2. **引导**：成员集群第一次健康时（之后每 30 秒查一次），在它里面装上 MCS 的 CRD（ServiceExport /
//!    ServiceImport），用联邦 CA 给它签网关证书，写进它的 Secret `fed-system/fed-gateway`；
//! 3. **调度**：每个被策略选中的资源模板算一份 ResourceBinding（`placement.rs`）；
//! 4. **分发**：按 ResourceBinding 在每个成员里建 / 改 / 删对象（`PUT` 整个对象，内容没变不写）。联邦建的
//!    对象带标签 `fed.ak.agent/managed-by=<联邦名>` 和注解 `fed.ak.agent/binding`、`fed.ak.agent/hash`；
//!    成员里已经有同名、不是这个联邦管的对象时不碰它，在 ResourceBinding 里报冲突，策略写了
//!    `conflictResolution: Overwrite` 才接管；
//! 5. **状态汇总**：读回每个成员里对象的 status，写进 ResourceBinding 的 `aggregatedStatus`，
//!    Deployment 的 readyReplicas 等加总后写回联邦里的模板（`kubectl get deploy` 看到的是全局的数）；
//! 6. **故障转移**：成员不健康超过策略的 `failover.tolerationSeconds` 后，它的副本按策略重新分给别的集群；
//!    `purgeMode` 决定旧副本什么时候删（`Graciously`：别处的副本 Ready 了或者过了 `gracePeriodSeconds`；
//!    `Immediately`；`Never`），`recovery` 决定它恢复后副本搬不搬回来（`Return` / `Stay`）；
//! 7. **多集群服务**：见 `mcs.rs`（成员一侧）和本文件的 `sync_mcs`（ServiceExport → ServiceImport）；
//! 8. **退出**：`akctl fed unjoin` 给 Cluster 打上 `fed.ak.agent/unjoin=true`，控制器删掉联邦在这个成员里建的
//!    所有东西（对象、ServiceImport、Hook、网关证书），再删掉 Cluster 和它的凭据。
pub mod ca;
pub mod client;
pub mod member;
pub mod overrides;
pub mod placement;
pub mod tunnel;

use crate::json::{self, Json};
use crate::Shared;
use client::Member;
use placement::{ClusterInfo, Placement};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub const GROUP: &str = "fed.ak.agent";
pub const VERSION: &str = "v1alpha1";
pub const API: &str = "fed.ak.agent/v1alpha1";
/// 联邦自己的命名空间：成员凭据、CA、集群范围资源的 ResourceBinding
pub const NS: &str = "fed-system";
pub const MCS_GROUP: &str = "multicluster.x-k8s.io";
pub const MCS_API: &str = "multicluster.x-k8s.io/v1alpha1";
pub const MANAGED_BY: &str = "fed.ak.agent/managed-by";
pub const ANN_BINDING: &str = "fed.ak.agent/binding";
pub const ANN_HASH: &str = "fed.ak.agent/hash";
pub const UNJOIN: &str = "fed.ak.agent/unjoin";
/// 成员集群里放网关证书的 Secret
pub const GATEWAY_SECRET: &str = "fed-gateway";
const CA_SECRET: &str = "fed-ca";
const VIP_CONFIGMAP: &str = "clusterset-ips";
/// 联邦签过的网关证书：序列号 → `集群 notAfter [revoked]`，`revoke-handled.<集群>` → 处理过的吊销请求
const CERTS_CONFIGMAP: &str = "fed-gateway-certs";
/// Cluster 上的注解：网关证书的有效期（秒，默认一年）、吊销请求（值变了就吊销这个集群到现在为止的所有证书）
pub const ANN_CERT_SECONDS: &str = "fed.ak.agent/gateway-certificate-seconds";
pub const ANN_REVOKE: &str = "fed.ak.agent/revoke-certificates";
const CRD_CLUSTERS: &str = "clusters.fed.ak.agent";
const CRD_PP: &str = "propagationpolicies.fed.ak.agent";
const CRD_CPP: &str = "clusterpropagationpolicies.fed.ak.agent";
const CRD_OP: &str = "overridepolicies.fed.ak.agent";
const CRD_RB: &str = "resourcebindings.fed.ak.agent";
const CRD_COP: &str = "clusteroverridepolicies.fed.ak.agent";
const CRD_CRB: &str = "clusterresourcebindings.fed.ak.agent";

// ------------------------------------------------------------------ CRD

fn crd(
    group: &str,
    kind: &str,
    plural: &str,
    short: &[&str],
    namespaced: bool,
    status_sub: bool,
    columns: &[(&str, &str, &str)],
) -> String {
    let cols = json::arr(columns.iter().map(|(n, t, p)| {
        json::Obj::new()
            .s("name", n)
            .s("type", t)
            .s("jsonPath", p)
            .finish()
    }));
    let sub = if status_sub {
        r#""subresources":{"status":{}},"#
    } else {
        ""
    };
    format!(
        r#"{{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition","metadata":{{"name":"{plural}.{group}","labels":{{"{MANAGED_BY}":"builtin"}}}},"spec":{{"group":"{group}","scope":"{}","names":{{"kind":"{kind}","plural":"{plural}","singular":"{}","listKind":"{kind}List","shortNames":{},"categories":["federation"]}},"versions":[{{"name":"v1alpha1","served":true,"storage":true,{sub}"additionalPrinterColumns":{cols},"schema":{{"openAPIV3Schema":{{"type":"object","properties":{{"spec":{{"type":"object","x-kubernetes-preserve-unknown-fields":true}},"status":{{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}}}}}}}}]}}}}"#,
        if namespaced { "Namespaced" } else { "Cluster" },
        kind.to_ascii_lowercase(),
        json::str_arr(&short.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
    )
}

/// 联邦控制面自己的 CRD。
pub fn federation_crds() -> Vec<String> {
    vec![
        crd(
            GROUP,
            "Cluster",
            "clusters",
            &["mc"],
            false,
            true,
            &[
                ("Ready", "string", ".status.ready"),
                ("Nodes", "string", ".status.nodes"),
                ("Region", "string", ".spec.region"),
                ("Zone", "string", ".spec.zone"),
                ("Endpoint", "string", ".spec.apiEndpoint"),
            ],
        ),
        crd(
            GROUP,
            "PropagationPolicy",
            "propagationpolicies",
            &["pp"],
            true,
            true,
            &[("Valid", "string", ".status.valid")],
        ),
        crd(
            GROUP,
            "ClusterPropagationPolicy",
            "clusterpropagationpolicies",
            &["cpp"],
            false,
            true,
            &[("Valid", "string", ".status.valid")],
        ),
        crd(
            GROUP,
            "OverridePolicy",
            "overridepolicies",
            &["op"],
            true,
            true,
            &[],
        ),
        crd(
            GROUP,
            "ResourceBinding",
            "resourcebindings",
            &["rb"],
            true,
            true,
            &[
                ("Kind", "string", ".spec.resource.kind"),
                ("Resource", "string", ".spec.resource.name"),
                ("Scheduled", "string", ".status.placement"),
                ("Ready", "string", ".status.ready"),
            ],
        ),
        // 后来加的：集群范围的覆盖策略（对所有命名空间和集群范围的资源，先于 OverridePolicy 应用）、
        // 集群范围资源和 Hook 的绑定（以前放在 fed-system 的 ResourceBinding 里）
        crd(
            GROUP,
            "ClusterOverridePolicy",
            "clusteroverridepolicies",
            &["cop"],
            false,
            true,
            &[],
        ),
        crd(
            GROUP,
            "ClusterResourceBinding",
            "clusterresourcebindings",
            &["crb"],
            false,
            true,
            &[
                ("Kind", "string", ".spec.resource.kind"),
                ("Resource", "string", ".spec.resource.name"),
                ("Scheduled", "string", ".status.placement"),
                ("Ready", "string", ".status.ready"),
            ],
        ),
    ]
}

/// 绑定的路径：命名空间是空的是 ClusterResourceBinding
fn binding_base(ns: &str) -> String {
    if ns.is_empty() {
        format!("/apis/{API}/clusterresourcebindings")
    } else {
        format!("/apis/{API}/namespaces/{ns}/resourcebindings")
    }
}

/// 登记表里 `cluster` 的证书都标成吊销，返回新吊销的个数
fn revoke_in(reg: &mut BTreeMap<String, String>, cluster: &str) -> usize {
    let mut n = 0;
    for (k, v) in reg.iter_mut() {
        if k.starts_with("revoke-handled.") {
            continue;
        }
        let f: Vec<&str> = v.split_whitespace().collect();
        if f.first() == Some(&cluster) && f.get(2) != Some(&"revoked") {
            *v = format!("{} {} revoked", f[0], f.get(1).unwrap_or(&"0"));
            n += 1;
        }
    }
    n
}

/// 在成员里写联邦管的 ConfigMap（`fed-system` 里，只有一个键 `serials`）
fn write_member_configmap(m: &Member, name: &str, fed: &str, serials: &str) -> Result<(), String> {
    let path = format!("/api/v1/namespaces/{NS}/configmaps/{name}");
    let body = obj(vec![
        ("apiVersion", s("v1")),
        ("kind", s("ConfigMap")),
        (
            "metadata",
            obj(vec![
                ("name", s(name)),
                ("namespace", s(NS)),
                ("labels", obj(vec![(MANAGED_BY, s(fed))])),
            ]),
        ),
        ("data", obj(vec![("serials", s(serials))])),
    ])
    .to_string();
    let (mut code, mut b) = m.req("PUT", &path, &body)?;
    if code == 404 {
        (code, b) = m.req(
            "POST",
            &format!("/api/v1/namespaces/{NS}/configmaps"),
            &body,
        )?;
    }
    if code >= 300 {
        return Err(format!("write {name}: HTTP {code}: {}", client::msg(&b)));
    }
    Ok(())
}

/// 成员集群里的多集群服务 CRD（KEP-1645，`multicluster.x-k8s.io/v1alpha1`）。
pub fn mcs_crds() -> Vec<String> {
    vec![
        crd(
            MCS_GROUP,
            "ServiceExport",
            "serviceexports",
            &["svcex"],
            true,
            false,
            &[("Exported", "string", ".status.exported")],
        ),
        crd(
            MCS_GROUP,
            "ServiceImport",
            "serviceimports",
            &["svcim"],
            true,
            false,
            &[
                ("Type", "string", ".spec.type"),
                ("IP", "string", ".spec.ips[0]"),
                ("Clusters", "string", ".status.exporters"),
            ],
        ),
    ]
}

// ------------------------------------------------------------------ 进程内 API

fn api(st: &Shared, method: &str, target: &str, body: &str) -> (u16, String) {
    let (path, query) = crate::api::split_target(target);
    let ctype = if method == "PATCH" {
        "application/merge-patch+json"
    } else {
        "application/json"
    };
    let req = crate::api::Req {
        method: method.into(),
        path,
        query,
        body: body.into(),
        raw: body.as_bytes().to_vec(),
        ctype: ctype.into(),
        target: target.into(),
        ..Default::default()
    };
    crate::api::call_as(st, crate::auth::User::admin(), req)
}

fn api_json(st: &Shared, target: &str) -> Option<Json> {
    let (code, body) = api(st, "GET", target, "");
    (code == 200).then(|| Json::parse(&body).ok()).flatten()
}

/// 对象在 API 里的路径。
pub fn obj_path(api_version: &str, plural: &str, ns: &str, name: &str) -> String {
    let base = if api_version == "v1" {
        "/api/v1".to_string()
    } else {
        format!("/apis/{api_version}")
    };
    let mut p = base;
    if !ns.is_empty() {
        p.push_str(&format!("/namespaces/{ns}"));
    }
    p.push('/');
    p.push_str(plural);
    if !name.is_empty() {
        p.push('/');
        p.push_str(name);
    }
    p
}

fn s(v: &str) -> Json {
    Json::Str(v.to_string())
}
fn n(v: u64) -> Json {
    Json::Num(v as f64)
}
fn obj(items: Vec<(&str, Json)>) -> Json {
    Json::Obj(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
fn labels_of(j: Option<&Json>) -> Vec<(String, String)> {
    j.and_then(Json::obj)
        .unwrap_or(&[])
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
        .collect()
}
fn str_at<'a>(j: &'a Json, path: &[&str]) -> &'a str {
    j.at(path).and_then(Json::str).unwrap_or("")
}

fn custom_objs(st: &Shared, crd: &str) -> Vec<Json> {
    let s = st.lock().unwrap();
    s.custom
        .get(crd)
        .map(|m| m.values().map(|o| o.obj.clone()).collect())
        .unwrap_or_default()
}

/// 查询参数的百分号编码。
pub fn enc(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// (能用的策略, OverridePolicy, 解析不了的策略 (kind, 命名空间, 名字))
type Policies = (
    Vec<Policy>,
    Vec<(String, String, Vec<Sel>, Json)>,
    BTreeSet<(String, String, String)>,
);

/// 一个成员这一轮的同步结果：每个 binding 的结果、回收时看到还在的 binding、Hook 的结果
type SyncOut = (
    BTreeMap<(String, String), Applied>,
    BTreeSet<(String, String)>,
    BTreeMap<String, String>,
);

fn hex(h: u64) -> String {
    format!("{h:016x}")
}

// ------------------------------------------------------------------ 启动

/// 联邦模式的启动：起控制器线程。注册 CRD、准备 CA 在控制器线程里、当上主副本以后做
/// （开了高可用时，启动的那一刻谁都还不是主副本，跟随者上的写也会被拒绝）。
pub fn start(st: Shared, name: String) {
    eprintln!("[fed] federation {name:?}: control plane for member clusters (no nodes, no workload controllers)");
    std::thread::spawn(move || run(st, name));
}

/// 注册联邦的 CRD（没有的才建）、准备 CA。主副本上做；成功了返回 true。
fn ensure_setup(st: &Shared, name: &str) -> bool {
    let mut ok = true;
    for c in federation_crds() {
        let j = Json::parse(&c).expect("builtin CRD");
        let n = str_at(&j, &["metadata", "name"]).to_string();
        if api_json(
            st,
            &format!("/apis/apiextensions.k8s.io/v1/customresourcedefinitions/{n}"),
        )
        .is_none()
        {
            let (code, body) = api(
                st,
                "POST",
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
                &c,
            );
            if code >= 300 && code != 409 {
                eprintln!("[fed] register {n}: HTTP {code}: {}", client::msg(&body));
                ok = false;
            }
        }
    }
    if let Err(e) = ensure_ca(st, name) {
        eprintln!("[fed] federation CA: {e}");
        ok = false;
    }
    // 拉模式的隧道地址：akctl fed join --pull 从这里读（主副本的地址）
    if let Some(addr) = tunnel::ADDR.lock().unwrap().clone() {
        let body = obj(vec![
            ("apiVersion", s("v1")),
            ("kind", s("ConfigMap")),
            (
                "metadata",
                obj(vec![("name", s(tunnel::CONFIGMAP)), ("namespace", s(NS))]),
            ),
            ("data", obj(vec![("address", s(&addr))])),
        ])
        .to_string();
        let path = format!("/api/v1/namespaces/{NS}/configmaps/{}", tunnel::CONFIGMAP);
        if api(st, "PUT", &path, &body).0 == 404 {
            let _ = api(
                st,
                "POST",
                &format!("/api/v1/namespaces/{NS}/configmaps"),
                &body,
            );
        }
    }
    ok
}

fn ensure_ca(st: &Shared, fed: &str) -> Result<(), String> {
    if api_json(st, &format!("/api/v1/namespaces/{NS}/secrets/{CA_SECRET}")).is_some() {
        return Ok(());
    }
    let (crt, key) = ca::generate_ca(&format!("ak federation {fed} CA"), crate::state::unix_now())?;
    let body = obj(vec![
        ("apiVersion", s("v1")),
        ("kind", s("Secret")),
        (
            "metadata",
            obj(vec![("name", s(CA_SECRET)), ("namespace", s(NS))]),
        ),
        ("type", s("kubernetes.io/tls")),
        (
            "data",
            obj(vec![
                ("tls.crt", s(&json::b64_encode(crt.as_bytes()))),
                ("tls.key", s(&json::b64_encode(key.as_bytes()))),
            ]),
        ),
    ]);
    let (code, b) = api(
        st,
        "POST",
        &format!("/api/v1/namespaces/{NS}/secrets"),
        &body.to_string(),
    );
    if code >= 300 {
        return Err(format!("HTTP {code}: {}", client::msg(&b)));
    }
    eprintln!("[fed] generated the federation CA (secret {NS}/{CA_SECRET})");
    Ok(())
}

fn secret_data(st: &Shared, ns: &str, name: &str) -> Option<BTreeMap<String, String>> {
    let s = st.lock().unwrap();
    let sec = s.secrets.get(&(ns.to_string(), name.to_string()))?;
    Some(sec.data.iter().cloned().collect())
}

// ------------------------------------------------------------------ 成员集群

#[derive(Debug, Clone)]
struct ClusterObj {
    name: String,
    endpoint: String,
    secret: (String, String),
    gateway: Option<String>,
    region: String,
    zone: String,
    labels: Vec<(String, String)>,
    unjoin: bool,
    /// 网关证书的有效期（秒）和吊销请求（注解 `fed.ak.agent/gateway-certificate-seconds` / `revoke-certificates`）
    cert_secs: u64,
    revoke: String,
}

fn parse_cluster(j: &Json) -> ClusterObj {
    let labels = labels_of(j.at(&["metadata", "labels"]));
    let lab = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| labels.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone()))
            .unwrap_or_default()
    };
    let spec = j.get("spec").cloned().unwrap_or(Json::Null);
    let name = str_at(j, &["metadata", "name"]).to_string();
    let region = match str_at(&spec, &["region"]) {
        "" => lab(&["region", "topology.kubernetes.io/region"]),
        r => r.to_string(),
    };
    let zone = match str_at(&spec, &["zone"]) {
        "" => lab(&["zone", "topology.kubernetes.io/zone"]),
        z => z.to_string(),
    };
    // 拉模式：成员自己连进来，没有 API 地址和凭据，只有加入令牌（Secret `<集群>-pull`）
    let pull = str_at(&spec, &["syncMode"]) == "Pull";
    ClusterObj {
        endpoint: if pull {
            format!("tunnel://{name}")
        } else {
            str_at(&spec, &["apiEndpoint"]).to_string()
        },
        secret: if pull {
            (NS.to_string(), format!("{name}-pull"))
        } else {
            (
                match str_at(&spec, &["secretRef", "namespace"]) {
                    "" => NS.to_string(),
                    x => x.to_string(),
                },
                match str_at(&spec, &["secretRef", "name"]) {
                    "" => format!("{name}-credentials"),
                    x => x.to_string(),
                },
            )
        },
        gateway: Some(str_at(&spec, &["gatewayEndpoint"]).to_string()).filter(|g| !g.is_empty()),
        unjoin: labels.iter().any(|(k, v)| k == UNJOIN && v == "true"),
        cert_secs: str_at(j, &["metadata", "annotations", ANN_CERT_SECONDS])
            .parse::<u64>()
            .ok()
            .filter(|v| *v >= 10)
            .unwrap_or(365 * 86400),
        revoke: str_at(j, &["metadata", "annotations", ANN_REVOKE]).to_string(),
        name,
        region,
        zone,
        labels,
    }
}

#[derive(Debug, Clone, Default)]
struct Probe {
    version: String,
    nodes: u64,
    ready_nodes: u64,
    alloc_cpu_m: u64,
    alloc_mem_mb: u64,
    used_cpu_m: u64,
    used_mem_mb: u64,
    pods: u64,
}

fn probe(m: &Member) -> Result<Probe, String> {
    let mut p = Probe::default();
    let v = m.get("/version")?.ok_or("no /version")?;
    p.version = str_at(&v, &["gitVersion"]).to_string();
    let nodes = m.get("/api/v1/nodes")?.ok_or("no /api/v1/nodes")?;
    for nd in nodes.get("items").and_then(Json::arr).unwrap_or(&[]) {
        p.nodes += 1;
        let ready = nd
            .at(&["status", "conditions"])
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .any(|c| str_at(c, &["type"]) == "Ready" && str_at(c, &["status"]) == "True");
        if !ready {
            continue;
        }
        p.ready_nodes += 1;
        if let Some(a) = nd.at(&["status", "allocatable"]) {
            p.alloc_cpu_m += quantity_cpu(a.get("cpu"));
            p.alloc_mem_mb += quantity_mem(a.get("memory"));
        }
    }
    let pods = m.get("/api/v1/pods")?.ok_or("no /api/v1/pods")?;
    for pd in pods.get("items").and_then(Json::arr).unwrap_or(&[]) {
        let phase = str_at(pd, &["status", "phase"]);
        if phase == "Succeeded" || phase == "Failed" {
            continue;
        }
        p.pods += 1;
        if let Some(spec) = pd.get("spec") {
            if let Ok(r) = crate::resources::parse(spec) {
                p.used_cpu_m += r.cpu_req;
                p.used_mem_mb += r.mem_req / (1024 * 1024);
            }
        }
    }
    Ok(p)
}

fn qty(j: Option<&Json>) -> Option<String> {
    match j? {
        Json::Str(s) => Some(s.clone()),
        n @ Json::Num(_) => Some(n.to_string()),
        _ => None,
    }
}
fn quantity_cpu(j: Option<&Json>) -> u64 {
    qty(j)
        .and_then(|q| crate::resources::parse_cpu(&q).ok())
        .unwrap_or(0)
}
fn quantity_mem(j: Option<&Json>) -> u64 {
    qty(j)
        .and_then(|q| crate::storage::parse_quantity(&q).ok())
        .unwrap_or(0)
        / (1024 * 1024)
}

/// 控制器记在内存里的每个集群的健康（状态每轮重新探测，不持久化）。
#[derive(Debug, Clone)]
struct Health {
    ready: bool,
    /// 上一次 ready 变化的时间
    since: Instant,
    since_unix: u64,
    probe: Probe,
    message: String,
    /// 上次写进 Cluster.status 的内容和时间
    written: String,
    written_at: Option<Instant>,
    /// 上次引导（CRD、网关证书）的时间
    booted: Option<Instant>,
    /// 上次报过的网关证书错误（一样的不再报）
    cert_err: String,
}

impl Health {
    fn unhealthy_for(&self) -> Option<Duration> {
        (!self.ready).then(|| self.since.elapsed())
    }
}

// ------------------------------------------------------------------ 策略

#[derive(Debug, Clone)]
struct Sel {
    api: String,
    kind: String,
    ns: Option<String>,
    name: Option<String>,
    labels: Option<crate::netpol::Selector>,
}

impl Sel {
    fn matches(&self, t: &Tmpl) -> bool {
        self.api == t.api
            && self.kind == t.kind
            && self.ns.as_ref().is_none_or(|n| *n == t.ns)
            && self.name.as_ref().is_none_or(|n| *n == t.name)
            && self.labels.as_ref().is_none_or(|l| l.matches(&t.labels))
    }
    /// 选择器有多精确（Karmada 的隐式优先级）：按名字 3、按标签 2、只按类型 1
    fn specificity(&self) -> u8 {
        if self.name.is_some() {
            3
        } else if self.labels.is_some() {
            2
        } else {
            1
        }
    }
}

fn parse_selectors(spec: &Json) -> Result<Vec<Sel>, String> {
    let mut out = Vec::new();
    for (i, r) in spec
        .get("resourceSelectors")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let api = str_at(r, &["apiVersion"]);
        let kind = str_at(r, &["kind"]);
        if api.is_empty() || kind.is_empty() {
            return Err(format!(
                "resourceSelectors[{i}]: apiVersion and kind are required"
            ));
        }
        out.push(Sel {
            api: api.into(),
            kind: kind.into(),
            ns: r.get("namespace").and_then(Json::str).map(String::from),
            name: r.get("name").and_then(Json::str).map(String::from),
            labels: r
                .get("labelSelector")
                .map(crate::netpol::Selector::parse)
                .transpose()
                .map_err(|e| format!("resourceSelectors[{i}].labelSelector: {e}"))?,
        });
    }
    if out.is_empty() {
        return Err("resourceSelectors: at least one selector is required".into());
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Purge {
    Graciously,
    Immediately,
    Never,
}

#[derive(Debug, Clone)]
struct Failover {
    toleration: u64,
    purge: Purge,
    grace: u64,
    stay: bool,
}

impl Failover {
    fn parse(j: Option<&Json>) -> Result<Failover, String> {
        let g = |k: &str| j.and_then(|f| f.get(k));
        Ok(Failover {
            toleration: g("tolerationSeconds").and_then(Json::u64).unwrap_or(60),
            purge: match g("purgeMode").and_then(Json::str) {
                None | Some("Graciously") => Purge::Graciously,
                Some("Immediately") => Purge::Immediately,
                Some("Never") => Purge::Never,
                Some(o) => return Err(format!("failover.purgeMode: Unsupported value: {o:?}: supported values: \"Graciously\", \"Immediately\", \"Never\"")),
            },
            grace: g("gracePeriodSeconds").and_then(Json::u64).unwrap_or(600),
            stay: match g("recovery").and_then(Json::str) {
                None | Some("Return") => false,
                Some("Stay") => true,
                Some(o) => return Err(format!("failover.recovery: Unsupported value: {o:?}: supported values: \"Return\", \"Stay\"")),
            },
        })
    }
}

#[derive(Debug, Clone)]
struct Policy {
    cluster_scoped: bool,
    ns: String,
    name: String,
    selectors: Vec<Sel>,
    priority: i64,
    placement: Placement,
    raw: String,
    overwrite: bool,
    failover: Failover,
    /// `propagateDeps: true`：工作负载引用的 ConfigMap、Secret、PVC、ServiceAccount 跟着分到同样的集群
    propagate_deps: bool,
}

impl Policy {
    fn kind(&self) -> &'static str {
        if self.cluster_scoped {
            "ClusterPropagationPolicy"
        } else {
            "PropagationPolicy"
        }
    }
}

fn parse_policy(j: &Json, cluster_scoped: bool) -> Result<Policy, String> {
    let spec = j.get("spec").ok_or("spec is required")?;
    let conflict = match spec.get("conflictResolution").and_then(Json::str) {
        None | Some("Abort") => false,
        Some("Overwrite") => true,
        Some(o) => return Err(format!("conflictResolution: Unsupported value: {o:?}: supported values: \"Abort\", \"Overwrite\"")),
    };
    Ok(Policy {
        cluster_scoped,
        ns: str_at(j, &["metadata", "namespace"]).into(),
        name: str_at(j, &["metadata", "name"]).into(),
        selectors: parse_selectors(spec)?,
        priority: match spec.get("priority") {
            Some(Json::Num(x)) => *x as i64,
            _ => 0,
        },
        placement: Placement::parse(spec.get("placement"))
            .map_err(|e| format!("placement: {e}"))?,
        raw: format!(
            "{}{}",
            spec.get("placement")
                .map(|p| p.to_string())
                .unwrap_or_default(),
            spec.get("failover")
                .map(|p| p.to_string())
                .unwrap_or_default()
        ),
        overwrite: conflict,
        failover: Failover::parse(spec.get("failover"))?,
        propagate_deps: spec.get("propagateDeps").and_then(Json::bool) == Some(true),
    })
}

// ------------------------------------------------------------------ 资源模板

/// 联邦里能分发的内置资源：(apiVersion, kind, plural, 命名空间)
const KINDS: &[(&str, &str, &str, bool)] = &[
    (
        "apiextensions.k8s.io/v1",
        "CustomResourceDefinition",
        "customresourcedefinitions",
        false,
    ),
    ("v1", "Namespace", "namespaces", false),
    ("v1", "ConfigMap", "configmaps", true),
    ("v1", "Secret", "secrets", true),
    ("v1", "ServiceAccount", "serviceaccounts", true),
    (
        "v1",
        "PersistentVolumeClaim",
        "persistentvolumeclaims",
        true,
    ),
    ("v1", "Service", "services", true),
    (
        "rbac.authorization.k8s.io/v1",
        "ClusterRole",
        "clusterroles",
        false,
    ),
    (
        "rbac.authorization.k8s.io/v1",
        "ClusterRoleBinding",
        "clusterrolebindings",
        false,
    ),
    ("rbac.authorization.k8s.io/v1", "Role", "roles", true),
    (
        "rbac.authorization.k8s.io/v1",
        "RoleBinding",
        "rolebindings",
        true,
    ),
    (
        "networking.k8s.io/v1",
        "NetworkPolicy",
        "networkpolicies",
        true,
    ),
    ("networking.k8s.io/v1", "Ingress", "ingresses", true),
    (
        "scheduling.k8s.io/v1",
        "PriorityClass",
        "priorityclasses",
        false,
    ),
    (
        "policy/v1",
        "PodDisruptionBudget",
        "poddisruptionbudgets",
        true,
    ),
    ("apps/v1", "Deployment", "deployments", true),
    ("apps/v1", "StatefulSet", "statefulsets", true),
    ("apps/v1", "DaemonSet", "daemonsets", true),
    ("apps/v1", "ReplicaSet", "replicasets", true),
    ("batch/v1", "Job", "jobs", true),
    ("batch/v1", "CronJob", "cronjobs", true),
];

/// Hook（akd 原生的 AI Agent Hook）当成集群范围的资源：`apiVersion: ak.agent/v1, kind: Hook`，
/// 名字是 Hook 的 owner。
pub const HOOK_API: &str = "ak.agent/v1";

#[derive(Debug, Clone)]
struct Tmpl {
    api: String,
    kind: String,
    plural: String,
    namespaced: bool,
    ns: String,
    name: String,
    labels: Vec<(String, String)>,
    obj: Json,
    /// Hook：(联邦里的 id, 挂载点, caps, 程序)
    hook: Option<(u64, String, Vec<String>, String)>,
}

impl Tmpl {
    /// 绑定的 (命名空间, 名字)：集群范围的资源和 Hook 的命名空间是空的（ClusterResourceBinding）
    fn binding_key(&self) -> (String, String) {
        let ns = if self.namespaced && self.hook.is_none() {
            self.ns.clone()
        } else {
            String::new()
        };
        let base = match &self.hook {
            Some((id, ..)) => format!("hook-{id}"),
            None => format!("{}-{}", self.name, self.kind.to_ascii_lowercase()),
        };
        let name: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        (ns, name)
    }
    /// 能按副本划分的数：Deployment 这些是 `spec.replicas`；Job 是 `spec.parallelism`（没写是 1），
    /// CronJob 是 `spec.jobTemplate.spec.parallelism`（completions 按同样的比例分，见 `split_job`）
    fn replicas(&self) -> Option<u64> {
        match self.kind.as_str() {
            "Job" => Some(
                self.obj
                    .at(&["spec", "parallelism"])
                    .and_then(Json::u64)
                    .unwrap_or(1),
            ),
            "CronJob" => Some(
                self.obj
                    .at(&["spec", "jobTemplate", "spec", "parallelism"])
                    .and_then(Json::u64)
                    .unwrap_or(1),
            ),
            _ => self.obj.at(&["spec", "replicas"]).and_then(Json::u64),
        }
    }
}

/// 按 `shares`（每个集群分到的 parallelism）的比例分 `total`（Job 的 completions）：
/// 每个集群都是完整的 parallelism（Duplicated）时每个集群都是完整的 completions；
/// 否则最大余数法，余数一样时按集群名。返回 `me` 的份数。
pub fn split_job(total: u64, shares: &[(String, u64)], full: u64, me: &str) -> u64 {
    let sum: u64 = shares.iter().map(|x| x.1).sum();
    if sum == 0 || shares.iter().all(|x| x.1 == full) {
        return total;
    }
    let mut parts: Vec<(String, u64, u64)> = shares
        .iter()
        .map(|(c, r)| {
            let exact = total as u128 * *r as u128;
            (
                c.clone(),
                (exact / sum as u128) as u64,
                (exact % sum as u128) as u64,
            )
        })
        .collect();
    let mut left = total - parts.iter().map(|p| p.1).sum::<u64>();
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by(|a, b| {
        parts[*b]
            .2
            .cmp(&parts[*a].2)
            .then(parts[*a].0.cmp(&parts[*b].0))
    });
    for i in order {
        if left == 0 {
            break;
        }
        parts[i].1 += 1;
        left -= 1;
    }
    parts.iter().find(|p| p.0 == me).map(|p| p.1).unwrap_or(0)
}

/// 工作负载的 Pod 模板引用的对象：(kind, 名字)。卷（configMap / secret / persistentVolumeClaim / projected）、
/// env 的 valueFrom、envFrom（Pod 一级和每个容器的）、serviceAccountName、imagePullSecrets。
pub fn pod_deps(kind: &str, o: &Json) -> Vec<(String, String)> {
    let path: &[&str] = match kind {
        "Pod" => &["spec"],
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" => {
            &["spec", "template", "spec"]
        }
        "CronJob" => &["spec", "jobTemplate", "spec", "template", "spec"],
        _ => return vec![],
    };
    let Some(ps) = o.at(path) else { return vec![] };
    let mut out: BTreeSet<(String, String)> = BTreeSet::new();
    let mut add = |k: &str, n: &str| {
        if !n.is_empty() {
            out.insert((k.to_string(), n.to_string()));
        }
    };
    let arr = |j: &Json, k: &str| j.get(k).and_then(Json::arr).unwrap_or(&[]).to_vec();
    for v in arr(ps, "volumes") {
        add("ConfigMap", str_at(&v, &["configMap", "name"]));
        add("Secret", str_at(&v, &["secret", "secretName"]));
        add(
            "PersistentVolumeClaim",
            str_at(&v, &["persistentVolumeClaim", "claimName"]),
        );
        for src in v
            .at(&["projected", "sources"])
            .and_then(Json::arr)
            .unwrap_or(&[])
        {
            add("ConfigMap", str_at(src, &["configMap", "name"]));
            add("Secret", str_at(src, &["secret", "name"]));
        }
    }
    let mut envs = vec![ps.clone()];
    envs.extend(arr(ps, "containers"));
    envs.extend(arr(ps, "initContainers"));
    for c in &envs {
        for e in arr(c, "env") {
            add(
                "ConfigMap",
                str_at(&e, &["valueFrom", "configMapKeyRef", "name"]),
            );
            add("Secret", str_at(&e, &["valueFrom", "secretKeyRef", "name"]));
        }
        for e in arr(c, "envFrom") {
            add("ConfigMap", str_at(&e, &["configMapRef", "name"]));
            add("Secret", str_at(&e, &["secretRef", "name"]));
        }
    }
    match str_at(ps, &["serviceAccountName"]) {
        "" | "default" => {}
        sa => add("ServiceAccount", sa),
    }
    for s in arr(ps, "imagePullSecrets") {
        add("Secret", str_at(&s, &["name"]));
    }
    out.into_iter().collect()
}

/// 不分发的对象：系统自带的、联邦自己的。
fn skip(kind: &str, ns: &str, name: &str, j: &Json) -> bool {
    if ns == NS || ns == "kube-system" || ns == "kube-public" || ns == "kube-node-lease" {
        return true;
    }
    match kind {
        "ConfigMap" => name == "kube-root-ca.crt",
        "ServiceAccount" => name == "default",
        "Secret" => str_at(j, &["type"]) == "kubernetes.io/service-account-token",
        "ClusterRole" | "ClusterRoleBinding" => {
            name.starts_with("system:")
                || ["cluster-admin", "admin", "edit", "view"].contains(&name)
        }
        "PriorityClass" => name.starts_with("system-"),
        "Namespace" => [
            "default",
            NS,
            "kube-system",
            "kube-public",
            "kube-node-lease",
        ]
        .contains(&name),
        "CustomResourceDefinition" => {
            name.ends_with(&format!(".{GROUP}"))
                || j.at(&["metadata", "labels", MANAGED_BY]).is_some()
        }
        _ => false,
    }
}

fn load_templates(st: &Shared) -> Vec<Tmpl> {
    let mut out = Vec::new();
    for (apiv, kind, plural, namespaced) in KINDS {
        let Some(list) = api_json(st, &obj_path(apiv, plural, "", "")) else {
            continue;
        };
        for it in list.get("items").and_then(Json::arr).unwrap_or(&[]) {
            let name = str_at(it, &["metadata", "name"]).to_string();
            let ns = str_at(it, &["metadata", "namespace"]).to_string();
            if skip(kind, &ns, &name, it) {
                continue;
            }
            let mut o = it.clone();
            o.set("apiVersion", s(apiv));
            o.set("kind", s(kind));
            out.push(Tmpl {
                api: apiv.to_string(),
                kind: kind.to_string(),
                plural: plural.to_string(),
                namespaced: *namespaced,
                labels: labels_of(it.at(&["metadata", "labels"])),
                ns: if *namespaced { ns } else { String::new() },
                name,
                obj: o,
                hook: None,
            });
        }
    }
    // 自定义资源（联邦自己的 CRD 除外）
    let crds: Vec<(String, String, String, String, bool)> = {
        let s = st.lock().unwrap();
        s.crds
            .values()
            .filter(|c| c.group != GROUP)
            .filter_map(|c| {
                let v = c.versions.iter().find(|v| v.storage)?;
                Some((
                    c.name.clone(),
                    format!("{}/{}", c.group, v.name),
                    c.kind.clone(),
                    c.plural.clone(),
                    c.namespaced,
                ))
            })
            .collect()
    };
    for (_crd, apiv, kind, plural, namespaced) in crds {
        let Some(list) = api_json(st, &obj_path(&apiv, &plural, "", "")) else {
            continue;
        };
        for it in list.get("items").and_then(Json::arr).unwrap_or(&[]) {
            let name = str_at(it, &["metadata", "name"]).to_string();
            let ns = str_at(it, &["metadata", "namespace"]).to_string();
            if ns == NS {
                continue;
            }
            out.push(Tmpl {
                api: apiv.clone(),
                kind: kind.clone(),
                plural: plural.clone(),
                namespaced,
                labels: labels_of(it.at(&["metadata", "labels"])),
                ns,
                name,
                obj: it.clone(),
                hook: None,
            });
        }
    }
    let hooks: Vec<(u64, String, String, Vec<String>, String)> = {
        let s = st.lock().unwrap();
        s.hooks
            .values()
            .map(|h| {
                (
                    h.id,
                    h.point.clone(),
                    h.owner.clone(),
                    h.caps.clone(),
                    h.src.clone(),
                )
            })
            .collect()
    };
    for (id, point, owner, caps, src) in hooks {
        out.push(Tmpl {
            api: HOOK_API.into(),
            kind: "Hook".into(),
            plural: "hooks".into(),
            namespaced: false,
            ns: String::new(),
            name: owner,
            labels: vec![],
            obj: Json::Null,
            hook: Some((id, point, caps, src)),
        });
    }
    out
}

/// 发给成员的对象：去掉服务端字段（uid、resourceVersion、status……）和集群自己分配的字段（ClusterIP）。
fn clean(t: &Tmpl) -> Json {
    let mut o = t.obj.clone();
    o.remove("status");
    if let Some(m) = o.get_mut("metadata") {
        let keep: Vec<(String, Json)> = m
            .obj()
            .unwrap_or(&[])
            .iter()
            .filter(|(k, _)| matches!(k.as_str(), "name" | "namespace" | "labels" | "annotations"))
            .cloned()
            .collect();
        *m = Json::Obj(keep);
        if let Some(Json::Obj(a)) = m.get_mut("annotations") {
            a.retain(|(k, _)| {
                k != "kubectl.kubernetes.io/last-applied-configuration"
                    && !k.starts_with("fed.ak.agent/")
            });
        }
        if let Some(Json::Obj(l)) = m.get_mut("labels") {
            l.retain(|(k, _)| !k.starts_with("fed.ak.agent/"));
        }
    }
    if let Some(spec) = o.get_mut("spec") {
        match t.kind.as_str() {
            "Service" => {
                spec.remove("clusterIP");
                spec.remove("clusterIPs");
                spec.remove("healthCheckNodePort");
                if let Some(Json::Arr(ps)) = spec.get_mut("ports") {
                    for p in ps.iter_mut() {
                        p.remove("nodePort");
                    }
                }
            }
            "PersistentVolumeClaim" => {
                spec.remove("volumeName");
            }
            "Job" => {
                spec.remove("selector");
            }
            _ => {}
        }
    }
    if t.kind == "ServiceAccount" {
        o.remove("secrets");
    }
    o
}

fn set_meta(o: &mut Json, field: &str, k: &str, v: &str) {
    if o.get("metadata").is_none() {
        o.set("metadata", Json::Obj(vec![]));
    }
    let m = o.get_mut("metadata").unwrap();
    if !matches!(m.get(field), Some(Json::Obj(_))) {
        m.set(field, Json::Obj(vec![]));
    }
    m.get_mut(field).unwrap().set(k, s(v));
}

// ------------------------------------------------------------------ ResourceBinding

#[derive(Debug, Clone, PartialEq)]
struct Evict {
    cluster: String,
    replicas: u64,
    since: u64,
    purge: Purge,
    /// 可以删旧副本了
    ready: bool,
}

#[derive(Debug, Clone)]
struct Binding {
    ns: String,
    name: String,
    tmpl: usize,
    policy: Option<usize>,
    error: Option<String>,
    clusters: Vec<(String, u64)>,
    evicted: Vec<String>,
    schedule_key: String,
    tasks: Vec<Evict>,
    /// 联邦里模板的副本数（不能分的对象是 None）
    replicas: Option<u64>,
    overwrite: bool,
    /// 策略解析不了时保留的上一次的 `spec.policy`（调度结果原样保留，见 `frozen`）
    frozen: Option<Json>,
    /// 依赖分发：这个对象是被哪些工作负载带过去的（`spec.requiredBy`，见 `pod_deps`）
    required_by: Vec<String>,
}

fn binding_spec_json(b: &Binding, t: &Tmpl, p: Option<&Policy>) -> Json {
    let mut res = vec![
        ("apiVersion", s(&t.api)),
        ("kind", s(&t.kind)),
        ("name", s(&t.name)),
    ];
    if t.namespaced {
        res.push(("namespace", s(&t.ns)));
    }
    let mut spec = vec![
        ("resource", obj(res)),
        (
            "clusters",
            Json::Arr(
                b.clusters
                    .iter()
                    .map(|(c, r)| {
                        let mut v = vec![("name", s(c))];
                        if b.replicas.is_some() {
                            v.push(("replicas", n(*r)));
                        }
                        obj(v)
                    })
                    .collect(),
            ),
        ),
        (
            "evictedClusters",
            Json::Arr(b.evicted.iter().map(|c| s(c)).collect()),
        ),
        ("scheduleKey", s(&b.schedule_key)),
    ];
    if let Some(r) = b.replicas {
        spec.push(("replicas", n(r)));
    }
    if let Some(p) = p {
        let mut pr = vec![("kind", s(p.kind())), ("name", s(&p.name))];
        if !p.cluster_scoped {
            pr.push(("namespace", s(&p.ns)));
        }
        spec.push(("policy", obj(pr)));
    } else if let Some(r) = &b.frozen {
        spec.push(("policy", r.clone()));
    }
    if !b.required_by.is_empty() {
        spec.push((
            "requiredBy",
            Json::Arr(b.required_by.iter().map(|x| s(x)).collect()),
        ));
    }
    obj(spec)
}

fn parse_prev(j: &Json) -> (Vec<(String, u64)>, Vec<String>, String, Vec<Evict>) {
    let clusters = j
        .at(&["spec", "clusters"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .map(|c| {
            (
                str_at(c, &["name"]).to_string(),
                c.get("replicas").and_then(Json::u64).unwrap_or(0),
            )
        })
        .collect();
    let evicted = j
        .at(&["spec", "evictedClusters"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|c| c.str().map(String::from))
        .collect();
    let tasks = j
        .at(&["status", "gracefulEvictionTasks"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .map(|t| Evict {
            cluster: str_at(t, &["fromCluster"]).to_string(),
            replicas: t.get("replicas").and_then(Json::u64).unwrap_or(0),
            since: t.get("since").and_then(Json::u64).unwrap_or(0),
            purge: match str_at(t, &["purgeMode"]) {
                "Immediately" => Purge::Immediately,
                "Never" => Purge::Never,
                _ => Purge::Graciously,
            },
            ready: t.get("purgeReady").and_then(Json::bool).unwrap_or(false),
        })
        .collect();
    (
        clusters,
        evicted,
        str_at(j, &["spec", "scheduleKey"]).to_string(),
        tasks,
    )
}

// ------------------------------------------------------------------ 每个集群的分发结果

#[derive(Debug, Clone, Default)]
struct Applied {
    ok: bool,
    message: String,
    status: Option<Json>,
}

#[derive(Debug, Clone)]
struct Desired {
    binding: (String, String),
    body: Json,
    hash: String,
    path: String,
    collection: String,
    overwrite: bool,
}

// ------------------------------------------------------------------ 控制器

struct Ctl {
    st: Shared,
    fed: String,
    health: BTreeMap<String, Health>,
    /// 见过的成员（含凭据），集群被直接删掉时用它清理
    members: BTreeMap<String, Member>,
    /// 写过的策略状态（没变不再写）
    policy_status: BTreeMap<String, String>,
    /// ServiceExport 的状态（集群/命名空间/名字 → 内容）
    export_status: BTreeMap<String, String>,
    tick: u64,
    /// 正在退出的集群：开始清理的时间
    unjoining: BTreeMap<String, Instant>,
    /// 写到每个成员里的吊销列表（没变不再写）
    revoked_sent: BTreeMap<String, String>,
}

pub fn run(st: Shared, fed: String) {
    let mut c = Ctl {
        st,
        fed,
        health: BTreeMap::new(),
        members: BTreeMap::new(),
        policy_status: BTreeMap::new(),
        export_status: BTreeMap::new(),
        tick: 0,
        unjoining: BTreeMap::new(),
        revoked_sent: BTreeMap::new(),
    };
    let mut set_up = false;
    let mut was_leader = false;
    loop {
        let t0 = Instant::now();
        // 联邦控制面开了高可用（--peers）时只有主副本跑控制器；跟随者什么都不做（不探测成员、不写状态）
        if !c.st.lock().unwrap().is_leader() {
            if was_leader {
                eprintln!(
                    "[fed] no longer the leader: federation controllers stop on this replica"
                );
                was_leader = false;
                set_up = false;
            }
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        if !was_leader {
            eprintln!("[fed] this replica is the leader: running the federation controllers");
            was_leader = true;
            // 新的主副本从头开始：健康状况重新探测（容忍期从现在算），见过的成员从 Cluster 对象重新读
            c.health.clear();
        }
        if !set_up {
            set_up = ensure_setup(&c.st, &c.fed);
            if !set_up {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        }
        c.tick += 1;
        c.round();
        crate::k8s_api::observe_watched(&c.st.lock().unwrap());
        let spent = t0.elapsed();
        if spent < Duration::from_millis(1000) {
            std::thread::sleep(Duration::from_millis(1000) - spent);
        }
    }
}

impl Ctl {
    fn member_of(&self, c: &ClusterObj) -> Result<Member, String> {
        if c.endpoint.is_empty() {
            return Err("spec.apiEndpoint is empty".into());
        }
        if c.endpoint.starts_with("tunnel://") {
            return Member::new(&c.name, &c.endpoint, None, None);
        }
        let data = secret_data(&self.st, &c.secret.0, &c.secret.1);
        let token = data.as_ref().and_then(|d| d.get("token").cloned());
        let ca = data.as_ref().and_then(|d| d.get("ca.crt").cloned());
        Member::new(&c.name, &c.endpoint, token, ca.as_deref())
    }

    fn round(&mut self) {
        let clusters: Vec<ClusterObj> = custom_objs(&self.st, CRD_CLUSTERS)
            .iter()
            .map(parse_cluster)
            .collect();
        // 被直接删掉的集群：用记住的凭据尽量清理
        let gone: Vec<String> = self
            .members
            .keys()
            .filter(|k| !clusters.iter().any(|c| c.name == **k))
            .cloned()
            .collect();
        for g in gone {
            if let Some(m) = self.members.remove(&g) {
                eprintln!("[fed] cluster {g} was deleted: removing what the federation put there");
                let fed = self.fed.clone();
                let name = g.clone();
                std::thread::spawn(move || {
                    if let Err(e) = cleanup_member(&m, &fed) {
                        eprintln!("[fed] cleanup of {name}: {e}");
                    }
                });
            }
            self.health.remove(&g);
        }
        let mut members: BTreeMap<String, Result<Member, String>> = BTreeMap::new();
        for c in &clusters {
            let m = self.member_of(c);
            if let Ok(m) = &m {
                self.members.insert(c.name.clone(), m.clone());
            }
            members.insert(c.name.clone(), m);
        }
        // 1. 探测（并行）
        let probes: BTreeMap<String, Result<Probe, String>> = std::thread::scope(|sc| {
            let hs: Vec<_> = members
                .iter()
                .map(|(name, m)| {
                    let m = m.clone();
                    (name.clone(), sc.spawn(move || m.and_then(|m| probe(&m))))
                })
                .collect();
            hs.into_iter()
                .map(|(n, h)| (n, h.join().unwrap_or(Err("probe panicked".into()))))
                .collect()
        });
        for c in &clusters {
            let r = probes
                .get(&c.name)
                .cloned()
                .unwrap_or(Err("no probe".into()));
            self.observe(c, r);
        }
        // 2. 引导（CRD、网关证书）
        for c in &clusters {
            let Some(Ok(m)) = members.get(&c.name) else {
                continue;
            };
            let h = self.health.get(&c.name).unwrap();
            let due = h
                .booted
                .is_none_or(|t| t.elapsed() > Duration::from_secs(30));
            if h.ready && due && !c.unjoin {
                match self.bootstrap(c, m) {
                    Ok(()) => {
                        self.health.get_mut(&c.name).unwrap().booted = Some(Instant::now());
                    }
                    Err(e) => eprintln!("[fed] bootstrap {}: {e}", c.name),
                }
            }
            // 网关证书（签成员发来的 CSR、吊销）每轮都看，轮换和吊销不用等 30 秒
            let ready = self.health.get(&c.name).is_some_and(|h| h.ready);
            if ready && !c.unjoin {
                if let Err(e) = self.gateway_cert(c, m) {
                    let h = self.health.get_mut(&c.name).unwrap();
                    if h.cert_err != e {
                        eprintln!("[fed] gateway certificate for {}: {e}", c.name);
                        h.cert_err = e;
                    }
                } else if let Some(h) = self.health.get_mut(&c.name) {
                    h.cert_err.clear();
                }
            }
        }
        // 吊销列表发到每个健康的成员
        let revoked = self.revoked_list();
        for c in &clusters {
            let Some(Ok(m)) = members.get(&c.name) else {
                continue;
            };
            if c.unjoin || !self.health.get(&c.name).is_some_and(|h| h.ready) {
                continue;
            }
            if self.revoked_sent.get(&c.name) == Some(&revoked) {
                continue;
            }
            if write_member_configmap(m, member::REVOKED_CONFIGMAP, &self.fed, &revoked).is_ok() {
                self.revoked_sent.insert(c.name.clone(), revoked.clone());
            }
        }
        // 3. 退出
        for c in clusters.iter().filter(|c| c.unjoin) {
            self.unjoin(c, members.get(&c.name).and_then(|m| m.as_ref().ok()));
        }
        let active: Vec<&ClusterObj> = clusters.iter().filter(|c| !c.unjoin).collect();
        // 4. 策略、模板、调度
        let (policies, op_specs, invalid) = self.load_policies();
        let tmpls = load_templates(&self.st);
        let prev: BTreeMap<(String, String), Json> = custom_objs(&self.st, CRD_RB)
            .into_iter()
            .chain(custom_objs(&self.st, CRD_CRB))
            .map(|j| {
                (
                    (
                        str_at(&j, &["metadata", "namespace"]).to_string(),
                        str_at(&j, &["metadata", "name"]).to_string(),
                    ),
                    j,
                )
            })
            .collect();
        let mut bindings: Vec<Binding> = Vec::new();
        for (i, t) in tmpls.iter().enumerate() {
            match pick_policy(&policies, t) {
                Some(pi) => bindings.push(self.schedule(t, i, &policies[pi], pi, &active, &prev)),
                None => {
                    // 原来的策略改坏了（解析不了）：保留上一次的调度结果，不要因为一个笔误把成员里的对象都删掉
                    if let Some(b) = frozen_binding(t, i, &prev, &invalid) {
                        bindings.push(b);
                    }
                }
            }
        }
        // 依赖分发：策略写了 propagateDeps 的工作负载，它引用的对象（自己没有策略的）跟着放到同样的集群
        let bound: BTreeSet<usize> = bindings.iter().map(|b| b.tmpl).collect();
        let mut deps: BTreeMap<usize, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
        for b in &bindings {
            let Some(pi) = b.policy else { continue };
            if !policies[pi].propagate_deps {
                continue;
            }
            let t = &tmpls[b.tmpl];
            for (kind, name) in pod_deps(&t.kind, &t.obj) {
                let Some(j) = tmpls.iter().position(|x| {
                    x.api == "v1" && x.kind == kind && x.ns == t.ns && x.name == name
                }) else {
                    continue;
                };
                if bound.contains(&j) {
                    continue;
                }
                let e = deps.entry(j).or_default();
                e.0.insert(format!("{}/{}/{}", t.kind, t.ns, t.name));
                e.1.extend(b.clusters.iter().map(|(c, _)| c.clone()));
            }
        }
        for (j, (req, cls)) in deps {
            let (ns, name) = tmpls[j].binding_key();
            bindings.push(Binding {
                ns,
                name,
                tmpl: j,
                policy: None,
                error: None,
                clusters: cls.into_iter().map(|c| (c, 0)).collect(),
                evicted: vec![],
                schedule_key: String::new(),
                tasks: vec![],
                replicas: None,
                overwrite: false,
                frozen: None,
                required_by: req.into_iter().collect(),
            });
        }
        // 5. 每个集群要有的对象
        let infos: BTreeMap<String, ClusterInfo> = active
            .iter()
            .map(|c| (c.name.clone(), self.info(c, false)))
            .collect();
        let mut desired: BTreeMap<String, Vec<Desired>> = BTreeMap::new();
        let mut render_err: BTreeMap<((String, String), String), String> = BTreeMap::new();
        for b in &bindings {
            let t = &tmpls[b.tmpl];
            if t.hook.is_some() {
                continue;
            }
            for (cl, r) in &b.clusters {
                let Some(info) = infos.get(cl) else { continue };
                match render(t, b, *r, info, &op_specs, &self.fed) {
                    Ok(d) => desired.entry(cl.clone()).or_default().push(d),
                    Err(e) => {
                        render_err.insert(((b.ns.clone(), b.name.clone()), cl.clone()), e);
                    }
                }
            }
        }
        // 6. 分发、回收（并行，每个健康的集群一个线程）
        let gc = self.tick % 3 == 1;
        let keep: BTreeSet<((String, String), String)> = bindings
            .iter()
            .flat_map(|b| {
                b.tasks
                    .iter()
                    .filter(|t| {
                        t.purge == Purge::Never || (t.purge == Purge::Graciously && !t.ready)
                    })
                    .map(|t| ((b.ns.clone(), b.name.clone()), t.cluster.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let hook_desired: Vec<(String, Vec<(String, String, Vec<String>, String)>)> = active
            .iter()
            .map(|c| {
                let v = bindings
                    .iter()
                    .filter(|b| b.clusters.iter().any(|(x, _)| *x == c.name))
                    .filter_map(|b| {
                        let t = &tmpls[b.tmpl];
                        let (id, point, caps, src) = t.hook.clone()?;
                        Some((
                            format!("fed.{}.{id}.{}", self.fed, t.name),
                            point,
                            caps,
                            src,
                        ))
                    })
                    .collect();
                (c.name.clone(), v)
            })
            .collect();
        let ready_members: Vec<(String, Member)> = active
            .iter()
            .filter(|c| self.health.get(&c.name).is_some_and(|h| h.ready))
            .filter_map(|c| match members.get(&c.name) {
                Some(Ok(m)) => Some((c.name.clone(), m.clone())),
                _ => None,
            })
            .collect();
        let fed = self.fed.clone();
        let crd_kinds = custom_kinds(&self.st);
        let results: BTreeMap<String, SyncOut> = std::thread::scope(|sc| {
            let hs: Vec<_> = ready_members
                .iter()
                .map(|(name, m)| {
                    let want = desired.get(name).cloned().unwrap_or_default();
                    let hooks = hook_desired
                        .iter()
                        .find(|(c, _)| c == name)
                        .map(|x| x.1.clone())
                        .unwrap_or_default();
                    let keep: BTreeSet<(String, String)> = keep
                        .iter()
                        .filter(|(_, c)| c == name)
                        .map(|(b, _)| b.clone())
                        .collect();
                    let fed = fed.clone();
                    let crd_kinds = &crd_kinds;
                    (
                        name.clone(),
                        sc.spawn(move || sync_member(m, &fed, &want, &hooks, gc, &keep, crd_kinds)),
                    )
                })
                .collect();
            hs.into_iter()
                .filter_map(|(n, h)| Some((n, h.join().ok()?)))
                .collect()
        });
        // 7. 状态汇总
        self.write_bindings(
            &mut bindings,
            &tmpls,
            &policies,
            &results,
            &render_err,
            &prev,
            gc,
        );
        // 8. 多集群服务
        let gws: BTreeMap<String, String> = active
            .iter()
            .filter_map(|c| Some((c.name.clone(), c.gateway.clone()?)))
            .collect();
        let topo: BTreeMap<String, (String, String)> = active
            .iter()
            .map(|c| (c.name.clone(), (c.region.clone(), c.zone.clone())))
            .collect();
        self.sync_mcs(&ready_members, &gws, &topo);
    }

    fn observe(&mut self, c: &ClusterObj, r: Result<Probe, String>) {
        let now = Instant::now();
        let h = self.health.entry(c.name.clone()).or_insert(Health {
            ready: false,
            since: now,
            since_unix: crate::state::unix_now(),
            probe: Probe::default(),
            message: "not probed yet".into(),
            written: String::new(),
            written_at: None,
            booted: None,
            cert_err: String::new(),
        });
        let (ready, msg) = match &r {
            Ok(p) if p.ready_nodes > 0 => (
                true,
                format!("{} of {} node(s) ready", p.ready_nodes, p.nodes),
            ),
            Ok(p) => (
                false,
                format!("no ready node ({} node(s) registered)", p.nodes),
            ),
            Err(e) => (false, format!("unreachable: {e}")),
        };
        if ready != h.ready {
            eprintln!(
                "[fed] cluster {} is {}: {msg}",
                c.name,
                if ready { "Ready" } else { "NOT ready" }
            );
            h.ready = ready;
            h.since = now;
            h.since_unix = crate::state::unix_now();
            if !ready {
                h.booted = None;
            }
        }
        if let Ok(p) = r {
            h.probe = p;
        }
        h.message = msg;
        let p = &h.probe;
        let status = obj(vec![
            ("ready", s(if h.ready { "True" } else { "False" })),
            ("nodes", s(&format!("{}/{}", p.ready_nodes, p.nodes))),
            (
                "conditions",
                Json::Arr(vec![obj(vec![
                    ("type", s("Ready")),
                    ("status", s(if h.ready { "True" } else { "False" })),
                    (
                        "reason",
                        s(if h.ready {
                            "ClusterReady"
                        } else if h.message.starts_with("unreachable") {
                            "ClusterUnreachable"
                        } else {
                            "ClusterNotReady"
                        }),
                    ),
                    ("message", s(&h.message)),
                    ("lastTransitionTime", s(&crate::k8s::rfc3339(h.since_unix))),
                ])]),
            ),
            ("kubernetesVersion", s(&p.version)),
            (
                "nodeSummary",
                obj(vec![
                    ("totalNum", n(p.nodes)),
                    ("readyNum", n(p.ready_nodes)),
                ]),
            ),
            (
                "resourceSummary",
                obj(vec![
                    (
                        "allocatable",
                        obj(vec![
                            ("cpu", s(&crate::resources::format_cpu(p.alloc_cpu_m))),
                            ("memory", s(&format!("{}Mi", p.alloc_mem_mb))),
                        ]),
                    ),
                    (
                        "allocated",
                        obj(vec![
                            ("cpu", s(&crate::resources::format_cpu(p.used_cpu_m))),
                            ("memory", s(&format!("{}Mi", p.used_mem_mb))),
                            ("pods", n(p.pods)),
                        ]),
                    ),
                ]),
            ),
        ]);
        let text = status.to_string();
        let stale = h
            .written_at
            .is_none_or(|t| t.elapsed() > Duration::from_secs(30));
        if text != h.written || stale {
            let mut st2 = status;
            st2.set(
                "lastProbeTime",
                s(&crate::k8s::rfc3339(crate::state::unix_now())),
            );
            let body = obj(vec![
                ("apiVersion", s(API)),
                ("kind", s("Cluster")),
                ("metadata", obj(vec![("name", s(&c.name))])),
                ("status", st2),
            ]);
            let (code, b) = api(
                &self.st,
                "PUT",
                &format!("/apis/{API}/clusters/{}/status", c.name),
                &body.to_string(),
            );
            if code < 300 {
                h.written = text;
                h.written_at = Some(now);
            } else if code != 404 {
                eprintln!(
                    "[fed] cluster {} status: HTTP {code}: {}",
                    c.name,
                    client::msg(&b)
                );
            }
        }
    }

    /// 调度用的集群快照。`keep` 为真时把不健康但还在容忍期内的集群当成健康的。
    fn info(&self, c: &ClusterObj, keep: bool) -> ClusterInfo {
        let h = self.health.get(&c.name);
        let p = h.map(|h| h.probe.clone()).unwrap_or_default();
        ClusterInfo {
            name: c.name.clone(),
            labels: c.labels.clone(),
            region: c.region.clone(),
            zone: c.zone.clone(),
            ready: h.is_some_and(|h| h.ready) || keep,
            ready_nodes: p.ready_nodes,
            alloc_cpu_m: p.alloc_cpu_m,
            used_cpu_m: p.used_cpu_m,
            alloc_mem_mb: p.alloc_mem_mb,
            used_mem_mb: p.used_mem_mb,
        }
    }

    fn bootstrap(&self, c: &ClusterObj, m: &Member) -> Result<(), String> {
        for crd in mcs_crds() {
            let j = Json::parse(&crd).unwrap();
            let name = str_at(&j, &["metadata", "name"]).to_string();
            if m.get(&format!(
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions/{name}"
            ))?
            .is_none()
            {
                let (code, b) = m.req(
                    "POST",
                    "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
                    &crd,
                )?;
                if code >= 300 && code != 409 {
                    return Err(format!(
                        "install CRD {name}: HTTP {code}: {}",
                        client::msg(&b)
                    ));
                }
                eprintln!("[fed] installed {name} in {}", c.name);
            }
        }
        Ok(())
    }

    /// 网关证书：成员自己生成私钥、发 CSR（ConfigMap `fed-system/fed-gateway-csr`，见 `member.rs`），
    /// 联邦查过 CN 以后给请求里的公钥签证书，只把证书写回成员的 Secret `fed-system/fed-gateway`。
    /// 还没有 CSR 时先写一个没有证书的 Secret（集群名、CA、网关地址、拓扑），成员看到它才开始请求。
    fn gateway_cert(&self, c: &ClusterObj, m: &Member) -> Result<(), String> {
        let ca = secret_data(&self.st, NS, CA_SECRET).ok_or("federation CA secret is missing")?;
        let (ca_crt, ca_key) = (
            ca.get("tls.crt").cloned().unwrap_or_default(),
            ca.get("tls.key").cloned().unwrap_or_default(),
        );
        // 吊销请求：这个集群到现在为止签过的证书都吊销（成员看到以后换新私钥重新请求）
        if !c.revoke.is_empty() {
            let mut reg = self.cert_registry();
            let hk = format!("revoke-handled.{}", c.name);
            if reg.get(&hk) != Some(&c.revoke) {
                let n = revoke_in(&mut reg, &c.name);
                reg.insert(hk, c.revoke.clone());
                self.save_registry(&reg)?;
                eprintln!(
                    "[fed] revoked {n} gateway certificate(s) of {} on request",
                    c.name
                );
            }
        }
        let gw = c.gateway.clone().unwrap_or_default();
        let path = format!("/api/v1/namespaces/{NS}/secrets/{GATEWAY_SECRET}");
        let cur = m.get(&path)?;
        if let Some(cur) = &cur {
            if let Some(owner) = cur
                .at(&["metadata", "labels", MANAGED_BY])
                .and_then(Json::str)
            {
                if owner != self.fed {
                    return Err(format!(
                        "secret {NS}/{GATEWAY_SECRET} belongs to federation {owner:?}; a cluster can be in one federation"
                    ));
                }
            }
        }
        let csr = m
            .get(&format!(
                "/api/v1/namespaces/{NS}/configmaps/{}",
                member::CSR_CONFIGMAP
            ))?
            .map(|j| str_at(&j, &["data", "csr.pem"]).to_string())
            .unwrap_or_default();
        let req = if csr.is_empty() {
            None
        } else {
            let d = crate::certs::pem_decode(&csr, "CERTIFICATE REQUEST")
                .ok_or("the member's certificate request is not a PEM CERTIFICATE REQUEST")?;
            let (_, spki, cn, _) = crate::certs::parse_request(&d)?;
            if cn != c.name {
                return Err(format!(
                    "the member asked for a certificate for {cn:?}, but it joined as {:?}",
                    c.name
                ));
            }
            Some(spki)
        };
        let want_id = hex(json::fnv(&format!(
            "{}|{gw}|{ca_crt}|{}|{}|{}|{}|{}",
            c.name,
            self.fed,
            c.region,
            c.zone,
            c.cert_secs,
            req.as_ref()
                .map(|k| json::b64_encode(k))
                .unwrap_or_default()
        )));
        // 证书被吊销了：成员换新私钥重新请求，公钥不一样，want_id 跟着变，这里就重签
        let have = cur
            .as_ref()
            .map(|c| str_at(c, &["metadata", "annotations", "fed.ak.agent/issued-for"]))
            .unwrap_or("");
        if have == want_id {
            return Ok(());
        }
        let b64 = |v: &str| s(&json::b64_encode(v.as_bytes()));
        let mut data = vec![
            ("ca.crt", b64(&ca_crt)),
            ("cluster", b64(&c.name)),
            ("federation", b64(&self.fed)),
            ("gateway", b64(&gw)),
            // 本集群的拓扑：按拓扑选端点集群时调用方要知道自己在哪
            ("region", b64(&c.region)),
            ("zone", b64(&c.zone)),
        ];
        let mut issued = None;
        if let Some(spki) = &req {
            let ips: Vec<[u8; 4]> = gw
                .rsplit_once(':')
                .and_then(|(h, _)| ak_proto::dns::parse_ipv4(h))
                .into_iter()
                .collect();
            let now = crate::state::unix_now();
            let (crt, serial) = ca::issue_for(
                &ca_crt,
                &ca_key,
                &c.name,
                &[ca::gateway_name(&c.name)],
                &ips,
                spki,
                now,
                c.cert_secs,
            )?;
            data.insert(0, ("tls.crt", b64(&crt)));
            issued = Some((serial, now + c.cert_secs));
        }
        let mut body = obj(vec![
            ("apiVersion", s("v1")),
            ("kind", s("Secret")),
            (
                "metadata",
                obj(vec![
                    ("name", s(GATEWAY_SECRET)),
                    ("namespace", s(NS)),
                    ("labels", obj(vec![(MANAGED_BY, s(&self.fed))])),
                    (
                        "annotations",
                        obj(vec![(
                            "fed.ak.agent/issued-for",
                            s(if req.is_some() { &want_id } else { "" }),
                        )]),
                    ),
                ]),
            ),
            (
                "type",
                s(cur
                    .as_ref()
                    .map(|c| str_at(c, &["type"]))
                    .filter(|t| !t.is_empty())
                    .unwrap_or("Opaque")),
            ),
            ("data", obj(data)),
        ]);
        // 登记序列号（吊销要用）
        if let Some((serial, not_after)) = &issued {
            let mut reg = self.cert_registry();
            reg.insert(serial.clone(), format!("{} {not_after}", c.name));
            self.save_registry(&reg)?;
        }
        let (code, b) = if let Some(cur) = cur {
            if let Some(rv) = cur.at(&["metadata", "resourceVersion"]) {
                body.get_mut("metadata")
                    .unwrap()
                    .set("resourceVersion", rv.clone());
            }
            m.req("PUT", &path, &body.to_string())?
        } else {
            m.req(
                "POST",
                &format!("/api/v1/namespaces/{NS}/secrets"),
                &body.to_string(),
            )?
        };
        if code >= 300 {
            return Err(format!(
                "write gateway certificate: HTTP {code}: {}",
                client::msg(&b)
            ));
        }
        match &issued {
            Some((serial, _)) => eprintln!(
                "[fed] signed the gateway certificate request of {} (serial {serial}, {}s)",
                c.name, c.cert_secs
            ),
            None => eprintln!(
                "[fed] {}: waiting for the member's gateway certificate request",
                c.name
            ),
        }
        Ok(())
    }

    /// 联邦签过的证书的登记表（联邦自己的 ConfigMap）
    fn cert_registry(&self) -> BTreeMap<String, String> {
        api_json(
            &self.st,
            &format!("/api/v1/namespaces/{NS}/configmaps/{CERTS_CONFIGMAP}"),
        )
        .and_then(|j| j.get("data").cloned())
        .and_then(|d| {
            d.obj().map(|o| {
                o.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
                    .collect()
            })
        })
        .unwrap_or_default()
    }

    fn save_registry(&self, reg: &BTreeMap<String, String>) -> Result<(), String> {
        // 过期了的证书不用再记（吊销列表只要还没过期的）
        let now = crate::state::unix_now();
        let keep: Vec<(String, Json)> = reg
            .iter()
            .filter(|(k, v)| {
                k.starts_with("revoke-handled.")
                    || v.split_whitespace()
                        .nth(1)
                        .and_then(|t| t.parse::<u64>().ok())
                        .is_none_or(|t| t > now)
            })
            .map(|(k, v)| (k.clone(), s(v)))
            .collect();
        let body = obj(vec![
            ("apiVersion", s("v1")),
            ("kind", s("ConfigMap")),
            (
                "metadata",
                obj(vec![("name", s(CERTS_CONFIGMAP)), ("namespace", s(NS))]),
            ),
            ("data", Json::Obj(keep)),
        ])
        .to_string();
        let path = format!("/api/v1/namespaces/{NS}/configmaps/{CERTS_CONFIGMAP}");
        let (mut code, mut b) = api(&self.st, "PUT", &path, &body);
        if code == 404 {
            (code, b) = api(
                &self.st,
                "POST",
                &format!("/api/v1/namespaces/{NS}/configmaps"),
                &body,
            );
        }
        if code >= 300 {
            return Err(format!(
                "certificate registry: HTTP {code}: {}",
                client::msg(&b)
            ));
        }
        Ok(())
    }

    /// 吊销了、还没过期的序列号（一行一个，排好序）
    fn revoked_list(&self) -> String {
        let now = crate::state::unix_now();
        let mut v: Vec<&String> = Vec::new();
        let reg = self.cert_registry();
        for (k, val) in &reg {
            let f: Vec<&str> = val.split_whitespace().collect();
            if f.get(2) == Some(&"revoked")
                && f.get(1)
                    .and_then(|t| t.parse::<u64>().ok())
                    .is_some_and(|t| t > now)
            {
                v.push(k);
            }
        }
        v.iter().map(|x| format!("{x}\n")).collect()
    }

    fn unjoin(&mut self, c: &ClusterObj, m: Option<&Member>) {
        let started = *self
            .unjoining
            .entry(c.name.clone())
            .or_insert_with(Instant::now);
        let done = match m {
            Some(m) => match cleanup_member(m, &self.fed) {
                Ok(n) => {
                    eprintln!(
                        "[fed] unjoin {}: removed {n} object(s) from the member",
                        c.name
                    );
                    true
                }
                Err(e) => {
                    // 成员连不上：等 30 秒，之后只在联邦这边删掉（成员里的对象留下，日志里说明）
                    if started.elapsed() > Duration::from_secs(30) {
                        eprintln!("[fed] unjoin {}: member not reachable ({e}); its objects stay in the member", c.name);
                        true
                    } else {
                        false
                    }
                }
            },
            None => true,
        };
        if !done {
            return;
        }
        // 退出的集群的网关证书全部吊销：别的成员的网关从此不收它
        let mut reg = self.cert_registry();
        let n = revoke_in(&mut reg, &c.name);
        if n > 0 && self.save_registry(&reg).is_ok() {
            eprintln!(
                "[fed] unjoin {}: revoked {n} gateway certificate(s)",
                c.name
            );
        }
        let _ = api(
            &self.st,
            "DELETE",
            &format!("/apis/{API}/clusters/{}", c.name),
            "",
        );
        if c.secret.0 == NS {
            let _ = api(
                &self.st,
                "DELETE",
                &format!("/api/v1/namespaces/{}/secrets/{}", c.secret.0, c.secret.1),
                "",
            );
        }
        self.members.remove(&c.name);
        self.health.remove(&c.name);
        self.unjoining.remove(&c.name);
        eprintln!("[fed] cluster {} left the federation", c.name);
    }

    fn load_policies(&mut self) -> Policies {
        let mut out = Vec::new();
        let mut invalid = BTreeSet::new();
        for (crd, cluster_scoped, kind) in [
            (CRD_PP, false, "propagationpolicies"),
            (CRD_CPP, true, "clusterpropagationpolicies"),
        ] {
            for j in custom_objs(&self.st, crd) {
                let r = parse_policy(&j, cluster_scoped);
                let ns = str_at(&j, &["metadata", "namespace"]).to_string();
                let name = str_at(&j, &["metadata", "name"]).to_string();
                let (valid, msg) = match &r {
                    Ok(_) => ("True", String::new()),
                    Err(e) => ("False", e.clone()),
                };
                self.policy_cond(kind, &ns, &name, valid, &msg);
                match r {
                    Ok(p) => out.push(p),
                    Err(_) => {
                        let k = if cluster_scoped {
                            "ClusterPropagationPolicy"
                        } else {
                            "PropagationPolicy"
                        };
                        invalid.insert((k.to_string(), ns.clone(), name.clone()));
                    }
                }
            }
        }
        let mut ops = Vec::new();
        for j in custom_objs(&self.st, CRD_OP) {
            let ns = str_at(&j, &["metadata", "namespace"]).to_string();
            let name = str_at(&j, &["metadata", "name"]).to_string();
            let spec = j.get("spec").cloned().unwrap_or(Json::Null);
            match parse_selectors(&spec) {
                Ok(sels) => {
                    self.policy_cond("overridepolicies", &ns, &name, "True", "");
                    ops.push((ns, name, sels, spec));
                }
                Err(e) => self.policy_cond("overridepolicies", &ns, &name, "False", &e),
            }
        }
        // ClusterOverridePolicy：命名空间记成空的（对所有命名空间都生效），排在 OverridePolicy 前面
        // 先应用（同一个字段两边都改时 OverridePolicy 的说了算，和 Karmada 一样）
        for j in custom_objs(&self.st, CRD_COP) {
            let name = str_at(&j, &["metadata", "name"]).to_string();
            let spec = j.get("spec").cloned().unwrap_or(Json::Null);
            match parse_selectors(&spec) {
                Ok(sels) => {
                    self.policy_cond("clusteroverridepolicies", "", &name, "True", "");
                    ops.push((String::new(), name, sels, spec));
                }
                Err(e) => self.policy_cond("clusteroverridepolicies", "", &name, "False", &e),
            }
        }
        ops.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        (out, ops, invalid)
    }

    fn policy_cond(&mut self, plural: &str, ns: &str, name: &str, valid: &str, msg: &str) {
        let key = format!("{plural}/{ns}/{name}");
        let text = format!("{valid}|{msg}");
        if self.policy_status.get(&key) == Some(&text) {
            return;
        }
        let status = obj(vec![
            ("valid", s(valid)),
            (
                "conditions",
                Json::Arr(vec![obj(vec![
                    ("type", s("Valid")),
                    ("status", s(valid)),
                    (
                        "reason",
                        s(if valid == "True" {
                            "Accepted"
                        } else {
                            "Invalid"
                        }),
                    ),
                    ("message", s(msg)),
                ])]),
            ),
        ]);
        let path = if ns.is_empty() {
            format!("/apis/{API}/{plural}/{name}/status")
        } else {
            format!("/apis/{API}/namespaces/{ns}/{plural}/{name}/status")
        };
        let body = obj(vec![
            ("metadata", obj(vec![("name", s(name))])),
            ("status", status),
        ]);
        if api(&self.st, "PUT", &path, &body.to_string()).0 < 300 {
            self.policy_status.insert(key, text);
        }
    }

    fn schedule(
        &self,
        t: &Tmpl,
        ti: usize,
        p: &Policy,
        pi: usize,
        clusters: &[&ClusterObj],
        prev: &BTreeMap<(String, String), Json>,
    ) -> Binding {
        let key = t.binding_key();
        let (prev_clusters, mut evicted, prev_key, mut tasks) =
            prev.get(&key).map(parse_prev).unwrap_or_default();
        let replicas = t.replicas();
        let schedule_key = hex(json::fnv(&format!("{}|{:?}", p.raw, replicas)));
        if schedule_key != prev_key {
            // 策略或副本数变了：重新调度，Stay 记下的排除名单作废
            evicted.clear();
        }
        let fo = &p.failover;
        let mut infos = Vec::new();
        let mut newly_failed = Vec::new();
        for c in clusters {
            let h = self.health.get(&c.name);
            let had = prev_clusters.iter().any(|(n, _)| *n == c.name);
            // 刚失联、还在容忍期内的集群保留原来的副本
            let tolerated = had
                && h.and_then(|h| h.unhealthy_for())
                    .is_some_and(|d| d < Duration::from_secs(fo.toleration));
            let failed = had
                && h.and_then(|h| h.unhealthy_for())
                    .is_some_and(|d| d >= Duration::from_secs(fo.toleration));
            if failed {
                newly_failed.push(c.name.clone());
            }
            infos.push(self.info(c, tolerated));
        }
        let mut pl = p.placement.clone();
        pl.exclude.extend(evicted.iter().cloned());
        let per = placement::per_replica(&t.obj);
        let (assigned, error) =
            match placement::schedule(&pl, &infos, replicas, per, &prev_clusters) {
                Ok(a) => (a, None),
                // 调度不了时保留原来的结果（比如所有集群都暂时不健康），等下一轮
                Err(e) => (prev_clusters.clone(), Some(e)),
            };
        let now = crate::state::unix_now();
        for c in &newly_failed {
            if assigned.iter().any(|(n, _)| n == c) {
                continue;
            }
            if fo.stay && !evicted.contains(c) {
                evicted.push(c.clone());
            }
            if !tasks.iter().any(|x| x.cluster == *c) {
                let r = prev_clusters
                    .iter()
                    .find(|(n, _)| n == c)
                    .map(|x| x.1)
                    .unwrap_or(0);
                eprintln!(
                    "[fed] {}/{}: cluster {c} failed for more than {}s, moving its share elsewhere",
                    key.0, key.1, fo.toleration
                );
                tasks.push(Evict {
                    cluster: c.clone(),
                    replicas: r,
                    since: now,
                    purge: fo.purge,
                    ready: fo.purge == Purge::Immediately,
                });
            }
        }
        // 又分到副本的集群（Return）不再算被驱逐
        tasks.retain(|x| !assigned.iter().any(|(n, _)| *n == x.cluster));
        Binding {
            ns: key.0,
            name: key.1,
            tmpl: ti,
            policy: Some(pi),
            error,
            clusters: assigned,
            evicted,
            schedule_key,
            tasks,
            replicas,
            overwrite: p.overwrite,
            frozen: None,
            required_by: vec![],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_bindings(
        &mut self,
        bindings: &mut [Binding],
        tmpls: &[Tmpl],
        policies: &[Policy],
        results: &BTreeMap<String, SyncOut>,
        render_err: &BTreeMap<((String, String), String), String>,
        prev: &BTreeMap<(String, String), Json>,
        gc: bool,
    ) {
        let now = crate::state::unix_now();
        let mut live: BTreeSet<(String, String)> = BTreeSet::new();
        for b in bindings.iter_mut() {
            let key = (b.ns.clone(), b.name.clone());
            live.insert(key.clone());
            let t = &tmpls[b.tmpl];
            let p = b.policy.map(|i| &policies[i]);
            let mut agg = Vec::new();
            let mut ready_total = 0u64;
            let mut applied_all = true;
            let mut applied_n = 0usize;
            let mut sums: BTreeMap<&str, u64> = BTreeMap::new();
            let prev_agg = prev
                .get(&key)
                .and_then(|j| j.at(&["status", "aggregatedStatus"]).cloned());
            for (cl, _) in &b.clusters {
                let healthy = self.health.get(cl).is_some_and(|h| h.ready);
                let r = results.get(cl).and_then(|r| {
                    if t.hook.is_some() {
                        r.2.get(&b.name).map(|m| Applied {
                            ok: m == "ok",
                            message: m.clone(),
                            status: None,
                        })
                    } else {
                        r.0.get(&key).cloned()
                    }
                });
                let r = match (r, render_err.get(&(key.clone(), cl.clone()))) {
                    (_, Some(e)) => Applied {
                        ok: false,
                        message: format!("override failed: {e}"),
                        status: None,
                    },
                    (Some(r), _) => r,
                    (None, _) => {
                        // 这一轮没访问到（集群不健康）：沿用上一轮的状态
                        let old = prev_agg.as_ref().and_then(|a| {
                            a.arr()?
                                .iter()
                                .find(|x| str_at(x, &["clusterName"]) == cl)
                                .cloned()
                        });
                        Applied {
                            ok: old
                                .as_ref()
                                .and_then(|o| o.get("applied").and_then(Json::bool))
                                .unwrap_or(false),
                            message: if healthy {
                                "pending".into()
                            } else {
                                "cluster is not ready".into()
                            },
                            status: old.and_then(|o| o.get("status").cloned()),
                        }
                    }
                };
                applied_all &= r.ok;
                applied_n += usize::from(r.ok);
                let mut item = vec![
                    ("clusterName", s(cl)),
                    ("applied", Json::Bool(r.ok)),
                    (
                        "health",
                        s(if !healthy {
                            "Unknown"
                        } else if r.ok {
                            "Healthy"
                        } else {
                            "Unhealthy"
                        }),
                    ),
                ];
                if !r.message.is_empty() && !r.ok {
                    item.push(("appliedMessage", s(&r.message)));
                }
                if let Some(stj) = &r.status {
                    for k in [
                        "replicas",
                        "readyReplicas",
                        "availableReplicas",
                        "updatedReplicas",
                        // Job
                        "active",
                        "succeeded",
                        "failed",
                        // DaemonSet
                        "desiredNumberScheduled",
                        "currentNumberScheduled",
                        "numberReady",
                        "numberAvailable",
                        "updatedNumberScheduled",
                    ] {
                        if let Some(v) = stj.get(k).and_then(Json::u64).filter(|_| healthy) {
                            *sums.entry(k).or_default() += v;
                            if k == "readyReplicas" {
                                ready_total += v;
                            }
                        }
                    }
                    item.push(("status", stj.clone()));
                }
                agg.push(obj(item));
            }
            // 优雅驱逐：别处的副本都 Ready 了，或者过了宽限期，旧副本就可以删了
            let grace = p.map(|p| p.failover.grace).unwrap_or(600);
            let desired_total = b.replicas.unwrap_or(0);
            for task in b.tasks.iter_mut() {
                if task.purge == Purge::Graciously && !task.ready {
                    if ready_total >= desired_total || now.saturating_sub(task.since) >= grace {
                        task.ready = true;
                    }
                }
            }
            // 旧副本已经删掉（集群健康，回收时没再看到对象）的任务结束
            if gc {
                b.tasks.retain(|task| {
                    let healthy = self.health.get(&task.cluster).is_some_and(|h| h.ready);
                    let present = results
                        .get(&task.cluster)
                        .is_some_and(|r| r.1.contains(&key));
                    !(healthy && task.ready && !present)
                });
            }
            let placement_txt = if b.clusters.is_empty() {
                "-".to_string()
            } else {
                b.clusters
                    .iter()
                    .map(|(c, r)| {
                        if b.replicas.is_some() {
                            format!("{c}:{r}")
                        } else {
                            c.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let conds = vec![
                obj(vec![
                    ("type", s("Scheduled")),
                    (
                        "status",
                        s(if b.error.is_none() { "True" } else { "False" }),
                    ),
                    (
                        "reason",
                        s(if b.error.is_none() {
                            "Success"
                        } else {
                            "SchedulingFailed"
                        }),
                    ),
                    ("message", s(b.error.as_deref().unwrap_or(""))),
                ]),
                obj(vec![
                    ("type", s("FullyApplied")),
                    (
                        "status",
                        s(if applied_all && !b.clusters.is_empty() {
                            "True"
                        } else {
                            "False"
                        }),
                    ),
                    (
                        "reason",
                        s(if applied_all && !b.clusters.is_empty() {
                            "FullyAppliedSuccess"
                        } else {
                            "FullyAppliedFailed"
                        }),
                    ),
                ]),
            ];
            let mut status = vec![
                ("placement", s(&placement_txt)),
                ("conditions", Json::Arr(conds)),
                ("aggregatedStatus", Json::Arr(agg)),
                (
                    "gracefulEvictionTasks",
                    Json::Arr(
                        b.tasks
                            .iter()
                            .map(|x| {
                                obj(vec![
                                    ("fromCluster", s(&x.cluster)),
                                    ("replicas", n(x.replicas)),
                                    ("since", n(x.since)),
                                    ("creationTimestamp", s(&crate::k8s::rfc3339(x.since))),
                                    (
                                        "purgeMode",
                                        s(match x.purge {
                                            Purge::Graciously => "Graciously",
                                            Purge::Immediately => "Immediately",
                                            Purge::Never => "Never",
                                        }),
                                    ),
                                    ("purgeReady", Json::Bool(x.ready)),
                                    ("reason", s("ClusterUnhealthy")),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ];
            let sum = |k: &str| sums.get(k).copied().unwrap_or(0);
            if t.kind == "Job" {
                // Job：各集群的 completions 加起来就是模板的 completions
                let want = t.obj.at(&["spec", "completions"]).and_then(Json::u64);
                status.push((
                    "ready",
                    s(&match want {
                        Some(c) => format!("{}/{c}", sum("succeeded")),
                        None => format!("{} succeeded", sum("succeeded")),
                    }),
                ));
                for k in ["active", "succeeded", "failed"] {
                    status.push((k, n(sum(k))));
                }
            } else if t.kind == "DaemonSet" {
                // DaemonSet：每个选中的集群都放一份（不能划分），每个集群的每个节点一个 Pod
                status.push((
                    "ready",
                    s(&format!(
                        "{}/{}",
                        sum("numberReady"),
                        sum("desiredNumberScheduled")
                    )),
                ));
                status.push(("numberReady", n(sum("numberReady"))));
                status.push(("desiredNumberScheduled", n(sum("desiredNumberScheduled"))));
            } else if b.replicas.is_some() {
                status.push(("ready", s(&format!("{ready_total}/{desired_total}"))));
                status.push(("readyReplicas", n(ready_total)));
            } else {
                status.push(("ready", s(&format!("{applied_n}/{}", b.clusters.len()))));
            }
            let spec = binding_spec_json(b, t, p);
            self.put_binding(&key, spec, obj(status), prev.get(&key));
            // 联邦里的 Deployment / StatefulSet 显示全局的副本状态
            if t.hook.is_none() {
                self.write_template_status(t, &sums);
            }
        }
        // 模板或策略没了的 ResourceBinding 删掉（成员里的对象下一次回收时删）
        for k in prev.keys() {
            if !live.contains(k) {
                let _ = api(
                    &self.st,
                    "DELETE",
                    &format!("{}/{}", binding_base(&k.0), k.1),
                    "",
                );
            }
        }
    }

    fn put_binding(&self, key: &(String, String), spec: Json, status: Json, prev: Option<&Json>) {
        let base = binding_base(&key.0);
        let spec_same = prev.and_then(|p| p.get("spec")) == Some(&spec);
        let status_same = prev.and_then(|p| p.get("status")) == Some(&status);
        if prev.is_none() {
            let mut meta = vec![
                ("name", s(&key.1)),
                ("labels", obj(vec![(MANAGED_BY, s(&self.fed))])),
            ];
            if !key.0.is_empty() {
                meta.push(("namespace", s(&key.0)));
            }
            let body = obj(vec![
                ("apiVersion", s(API)),
                (
                    "kind",
                    s(if key.0.is_empty() {
                        "ClusterResourceBinding"
                    } else {
                        "ResourceBinding"
                    }),
                ),
                ("metadata", obj(meta)),
                ("spec", spec.clone()),
            ]);
            let (code, b) = api(&self.st, "POST", &base, &body.to_string());
            if code >= 300 {
                eprintln!(
                    "[fed] create binding {}/{}: HTTP {code}: {}",
                    key.0,
                    key.1,
                    client::msg(&b)
                );
                return;
            }
        } else if !spec_same {
            let mut cur = prev.unwrap().clone();
            cur.set("spec", spec.clone());
            if let Some(m) = cur.get_mut("metadata") {
                m.remove("resourceVersion");
            }
            let _ = api(
                &self.st,
                "PUT",
                &format!("{base}/{}", key.1),
                &cur.to_string(),
            );
        }
        if !status_same {
            let body = obj(vec![
                ("metadata", obj(vec![("name", s(&key.1))])),
                ("status", status),
            ]);
            let _ = api(
                &self.st,
                "PUT",
                &format!("{base}/{}/status", key.1),
                &body.to_string(),
            );
        }
    }

    fn write_template_status(&self, t: &Tmpl, sums: &BTreeMap<&str, u64>) {
        let g = |k: &str| sums.get(k).copied().unwrap_or(0);
        let mut s = self.st.lock().unwrap();
        let key = (t.ns.clone(), t.name.clone());
        match t.kind.as_str() {
            "Deployment" => {
                let same = s.deployments.get(&key).is_some_and(|d| {
                    d.active == g("replicas")
                        && d.running == g("readyReplicas")
                        && d.available == g("availableReplicas")
                        && d.updated == g("updatedReplicas")
                        && d.observed == d.revision
                });
                if !same {
                    if let Some(d) = s.deployments.get_mut(&key) {
                        d.active = g("replicas");
                        d.running = g("readyReplicas");
                        d.available = g("availableReplicas");
                        d.updated = g("updatedReplicas");
                        d.observed = d.revision;
                    }
                }
            }
            "StatefulSet" => {
                let same = s.statefulsets.get(&key).is_some_and(|d| {
                    d.ready == g("readyReplicas")
                        && d.current == g("replicas")
                        && d.updated == g("updatedReplicas")
                        && d.observed == d.generation
                });
                if !same {
                    if let Some(d) = s.statefulsets.get_mut(&key) {
                        d.ready = g("readyReplicas");
                        d.current = g("replicas");
                        d.updated = g("updatedReplicas");
                        d.observed = d.generation;
                    }
                }
            }
            _ => {}
        }
    }
}

/// 策略解析不了时按上一次的 ResourceBinding 原样保留调度结果。
fn frozen_binding(
    t: &Tmpl,
    ti: usize,
    prev: &BTreeMap<(String, String), Json>,
    invalid: &BTreeSet<(String, String, String)>,
) -> Option<Binding> {
    let key = t.binding_key();
    let j = prev.get(&key)?;
    let r = j.at(&["spec", "policy"])?;
    let want = (
        str_at(r, &["kind"]).to_string(),
        str_at(r, &["namespace"]).to_string(),
        str_at(r, &["name"]).to_string(),
    );
    if !invalid.contains(&want) {
        return None;
    }
    let (clusters, evicted, schedule_key, tasks) = parse_prev(j);
    Some(Binding {
        error: Some(format!(
            "{} {} is invalid; keeping the last placement",
            want.0, want.2
        )),
        ns: key.0,
        name: key.1,
        tmpl: ti,
        policy: None,
        replicas: t.replicas().map(|_| clusters.iter().map(|c| c.1).sum()),
        clusters,
        evicted,
        schedule_key,
        tasks,
        overwrite: false,
        frozen: Some(r.clone()),
        required_by: vec![],
    })
}

/// 一个资源用哪条策略：同命名空间的 PropagationPolicy 优先于 ClusterPropagationPolicy，
/// 同一类里 `priority` 大的优先，再按名字。
fn pick_policy(ps: &[Policy], t: &Tmpl) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, p) in ps.iter().enumerate() {
        if !p.cluster_scoped && (!t.namespaced || p.ns != t.ns) {
            continue;
        }
        if !p.selectors.iter().any(|s| s.matches(t)) {
            continue;
        }
        best = match best {
            None => Some(i),
            Some(j) => {
                let q = &ps[j];
                // PropagationPolicy 先于 ClusterPropagationPolicy，再看 priority，再看选中它的选择器有多精确
                // （按名字 > 按标签 > 只按类型），最后按名字
                let spec = |p: &Policy| {
                    p.selectors
                        .iter()
                        .filter(|s| s.matches(t))
                        .map(Sel::specificity)
                        .max()
                        .unwrap_or(0)
                };
                let rank = |p: &Policy| (!p.cluster_scoped, p.priority, spec(p));
                if rank(p) > rank(q) || (rank(p) == rank(q) && p.name < q.name) {
                    Some(i)
                } else {
                    Some(j)
                }
            }
        };
    }
    best
}

fn render(
    t: &Tmpl,
    b: &Binding,
    replicas: u64,
    info: &ClusterInfo,
    ops: &[(String, String, Vec<Sel>, Json)],
    fed: &str,
) -> Result<Desired, String> {
    let mut body = clean(t);
    if let Some(full) = b.replicas {
        match t.kind.as_str() {
            // Job / CronJob：parallelism 按副本分，completions 按同样的比例分
            "Job" | "CronJob" => {
                let path: &[&str] = if t.kind == "Job" {
                    &["spec"]
                } else {
                    &["spec", "jobTemplate", "spec"]
                };
                let total_c = t
                    .obj
                    .at(&[path, &["completions"]].concat())
                    .and_then(Json::u64);
                let mut spec = body.at(path).cloned().unwrap_or(obj(vec![]));
                spec.set("parallelism", n(replicas));
                if let Some(c) = total_c {
                    spec.set(
                        "completions",
                        n(split_job(c, &b.clusters, full, &info.name)),
                    );
                }
                set_path(&mut body, path, spec);
            }
            _ => {
                if let Some(spec) = body.get_mut("spec") {
                    spec.set("replicas", n(replicas));
                }
            }
        }
    }
    for (ns, _name, sels, spec) in ops {
        // OverridePolicy 只管自己命名空间的资源；ClusterOverridePolicy（命名空间是空的）管所有的
        if t.namespaced && !ns.is_empty() && *ns != t.ns {
            continue;
        }
        if !sels.iter().any(|s| s.matches(t)) {
            continue;
        }
        overrides::apply_policy(&mut body, &t.kind, spec, info)?;
    }
    set_meta(&mut body, "labels", MANAGED_BY, fed);
    set_meta(
        &mut body,
        "annotations",
        ANN_BINDING,
        &format!("{}/{}", b.ns, b.name),
    );
    let hash = hex(json::fnv(&body.to_string()));
    set_meta(&mut body, "annotations", ANN_HASH, &hash);
    Ok(Desired {
        binding: (b.ns.clone(), b.name.clone()),
        path: obj_path(&t.api, &t.plural, &t.ns, &t.name),
        collection: obj_path(&t.api, &t.plural, &t.ns, ""),
        body,
        hash,
        overwrite: b.overwrite,
    })
}

/// 把 `v` 放到 `path`（中间的对象没有就建）
fn set_path(o: &mut Json, path: &[&str], v: Json) {
    match path.split_first() {
        None => *o = v,
        Some((k, rest)) => {
            if o.get(k).is_none() {
                o.set(k, obj(vec![]));
            }
            if let Some(c) = o.get_mut(k) {
                set_path(c, rest, v);
            }
        }
    }
}

/// 漂移检测：`want`（发下去的内容）里的每个字段在 `have`（成员里现在的对象）里都要一样；成员自己加的
/// 字段不算。返回不一样的字段的路径（列表按下标比，长度不一样就是整个列表不一样）。
pub fn drift(want: &Json, have: Option<&Json>, path: &str, out: &mut Vec<String>) {
    match (want, have) {
        (Json::Obj(w), Some(Json::Obj(_))) => {
            let h = have.unwrap();
            for (k, v) in w {
                drift(v, h.get(k), &format!("{path}.{k}"), out);
            }
        }
        (Json::Arr(w), Some(Json::Arr(h))) if w.len() == h.len() => {
            for (i, (a, b)) in w.iter().zip(h).enumerate() {
                drift(a, Some(b), &format!("{path}[{i}]"), out);
            }
        }
        (Json::Null, None) => {}
        (w, Some(h)) if w == h => {}
        // 数字和字符串写法不一样但值一样（"1" 和 1）
        (Json::Num(a), Some(Json::Str(b))) | (Json::Str(b), Some(Json::Num(a)))
            if b.parse::<f64>().ok() == Some(*a) => {}
        _ => out.push(path.to_string()),
    }
}

/// 发下去以后成员自己改写了的字段（规范化、默认值）：漂移检测不看这些，免得每轮都改一遍。
/// (集群, 对象路径, 内容哈希) → 字段
type Normalized = BTreeMap<(String, String, String), BTreeSet<String>>;
static NORMALIZED: std::sync::Mutex<Normalized> = std::sync::Mutex::new(BTreeMap::new());

/// 要比的部分：去掉服务端字段以后的内容（metadata 只比 labels 和 annotations）
fn drift_view(j: &Json) -> Json {
    let mut v = j.clone();
    if let Json::Obj(items) = &mut v {
        items.retain(|(k, _)| k != "status");
        for (k, m) in items.iter_mut() {
            if k == "metadata" {
                let keep: Vec<(String, Json)> = m
                    .obj()
                    .unwrap_or(&[])
                    .iter()
                    .filter(|(k, _)| k == "labels" || k == "annotations")
                    .cloned()
                    .collect();
                *m = Json::Obj(keep);
            }
        }
    }
    v
}

/// 联邦里注册的自定义资源（成员里回收时也要列这些）：(apiVersion, plural, 命名空间)
fn custom_kinds(st: &Shared) -> Vec<(String, String, bool)> {
    let s = st.lock().unwrap();
    s.crds
        .values()
        .filter(|c| c.group != GROUP)
        .filter_map(|c| {
            let v = c.versions.iter().find(|v| v.storage)?;
            Some((
                format!("{}/{}", c.group, v.name),
                c.plural.clone(),
                c.namespaced,
            ))
        })
        .collect()
}

/// 把一个成员同步到想要的样子。返回 (每个 binding 的结果, 回收时看到还在的 binding, Hook 结果)。
fn sync_member(
    m: &Member,
    fed: &str,
    want: &[Desired],
    hooks: &[(String, String, Vec<String>, String)],
    gc: bool,
    keep: &BTreeSet<(String, String)>,
    crd_kinds: &[(String, String, bool)],
) -> SyncOut {
    let mut out = BTreeMap::new();
    for d in want {
        out.insert(d.binding.clone(), apply_one(m, fed, d));
    }
    let mut present = BTreeSet::new();
    if gc {
        let wanted: BTreeSet<String> = want.iter().map(|d| d.path.clone()).collect();
        let mut kinds: Vec<(String, String, bool)> = KINDS
            .iter()
            .map(|(a, _, p, ns)| (a.to_string(), p.to_string(), *ns))
            .collect();
        kinds.extend(crd_kinds.iter().cloned());
        for (apiv, plural, namespaced) in kinds {
            let list = obj_path(&apiv, &plural, "", "");
            let Ok(Some(l)) = m.get(&format!(
                "{list}?labelSelector={}",
                enc(&format!("{MANAGED_BY}={fed}"))
            )) else {
                continue;
            };
            for it in l.get("items").and_then(Json::arr).unwrap_or(&[]) {
                let name = str_at(it, &["metadata", "name"]);
                let ns = if namespaced {
                    str_at(it, &["metadata", "namespace"])
                } else {
                    ""
                };
                let path = obj_path(&apiv, &plural, ns, name);
                let b = str_at(it, &["metadata", "annotations", ANN_BINDING]);
                // 网关证书这类联邦自己管的对象没有 binding 注解，不归回收管
                if b.is_empty() {
                    continue;
                }
                let bkey = b
                    .split_once('/')
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .unwrap_or_default();
                present.insert(bkey.clone());
                if wanted.contains(&path) || keep.contains(&bkey) {
                    continue;
                }
                match m.req("DELETE", &path, "") {
                    Ok((c, _)) if c < 300 || c == 404 => {
                        eprintln!("[fed] {}: deleted {path} (no longer placed there)", m.name);
                        present.remove(&bkey);
                    }
                    Ok((c, b)) => eprintln!(
                        "[fed] {}: delete {path}: HTTP {c}: {}",
                        m.name,
                        client::msg(&b)
                    ),
                    Err(e) => eprintln!("[fed] delete {path}: {e}"),
                }
            }
        }
    }
    let hook_out = sync_hooks(m, fed, hooks);
    (out, present, hook_out)
}

fn apply_one(m: &Member, fed: &str, d: &Desired) -> Applied {
    let fail = |message: String| Applied {
        ok: false,
        message,
        status: None,
    };
    let cur = match m.get(&d.path) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let mut body = d.body.clone();
    match cur {
        None => {
            let (code, b) = match m.req("POST", &d.collection, &body.to_string()) {
                Ok(x) => x,
                Err(e) => return fail(e),
            };
            if code >= 300 {
                return fail(format!("create: HTTP {code}: {}", client::msg(&b)));
            }
            eprintln!("[fed] {}: created {}", m.name, d.path);
            Applied {
                ok: true,
                message: String::new(),
                status: Json::parse(&b).ok().and_then(|j| j.get("status").cloned()),
            }
        }
        Some(cur) => {
            let owner = str_at(&cur, &["metadata", "labels", MANAGED_BY]);
            if owner != fed && !d.overwrite {
                return fail(format!(
                    "conflict: {} already exists in {} and is not managed by federation {fed:?}{}; set conflictResolution: Overwrite in the policy to take it over",
                    d.path,
                    m.name,
                    if owner.is_empty() { String::new() } else { format!(" (it belongs to {owner:?})") }
                ));
            }
            // 漂移：哈希和副本数以外，发下去的每个字段（成员自己规范化了的除外）都要还是那样
            let nkey = (m.name.clone(), d.path.clone(), d.hash.clone());
            let mut diffs = Vec::new();
            drift(&drift_view(&d.body), Some(&cur), "", &mut diffs);
            {
                let norm = NORMALIZED.lock().unwrap();
                if let Some(ign) = norm.get(&nkey) {
                    diffs.retain(|p| !ign.contains(p));
                }
            }
            let same = str_at(&cur, &["metadata", "annotations", ANN_HASH]) == d.hash
                && owner == fed
                && cur.at(&["spec", "replicas"]) == d.body.at(&["spec", "replicas"])
                && diffs.is_empty();
            if !diffs.is_empty() && str_at(&cur, &["metadata", "annotations", ANN_HASH]) == d.hash {
                eprintln!(
                    "[fed] {}: {} drifted ({}): correcting it",
                    m.name,
                    d.path,
                    diffs.join(", ")
                );
            }
            if same {
                return Applied {
                    ok: true,
                    message: String::new(),
                    status: cur.get("status").cloned(),
                };
            }
            if let Some(rv) = cur.at(&["metadata", "resourceVersion"]) {
                if let Some(meta) = body.get_mut("metadata") {
                    meta.set("resourceVersion", rv.clone());
                }
            }
            // 成员自己分配的字段（Service 的 ClusterIP）沿用成员里的值，PUT 不改它
            if str_at(&body, &["kind"]) == "Service" {
                for k in ["clusterIP", "clusterIPs"] {
                    if let (Some(v), Some(spec)) =
                        (cur.at(&["spec", k]).cloned(), body.get_mut("spec"))
                    {
                        spec.set(k, v);
                    }
                }
            }
            let (code, b) = match m.req("PUT", &d.path, &body.to_string()) {
                Ok(x) => x,
                Err(e) => return fail(e),
            };
            if code >= 300 {
                return fail(format!("update: HTTP {code}: {}", client::msg(&b)));
            }
            // 成员把哪些字段改写了（默认值、规范化）：记下来，以后不当漂移
            if let Ok(after) = Json::parse(&b) {
                let mut still = Vec::new();
                drift(&drift_view(&d.body), Some(&after), "", &mut still);
                let mut norm = NORMALIZED.lock().unwrap();
                norm.retain(|k, _| !(k.0 == nkey.0 && k.1 == nkey.1 && k.2 != nkey.2));
                if !still.is_empty() {
                    norm.entry(nkey.clone()).or_default().extend(still);
                }
            }
            eprintln!(
                "[fed] {}: {} {}",
                m.name,
                if owner == fed { "updated" } else { "took over" },
                d.path
            );
            Applied {
                ok: true,
                message: String::new(),
                status: Json::parse(&b).ok().and_then(|j| j.get("status").cloned()),
            }
        }
    }
}

/// Hook：成员里 owner 以 `fed.<联邦名>.` 开头的是联邦装的。Hook 不能改，内容变了就先删再装。
/// 返回 binding 名（`hook-<id>`）→ ok / 错误。
fn sync_hooks(
    m: &Member,
    fed: &str,
    want: &[(String, String, Vec<String>, String)],
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let prefix = format!("fed.{fed}.");
    let have = match m.get("/hooks") {
        Ok(Some(j)) => j.arr().map(|a| a.to_vec()).unwrap_or_default(),
        _ => return out,
    };
    let mut matched = BTreeSet::new();
    for h in &have {
        let owner = str_at(h, &["owner"]);
        if !owner.starts_with(&prefix) {
            continue;
        }
        let id = h.get("id").and_then(Json::u64).unwrap_or(0);
        let caps: Vec<String> = h
            .get("caps")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|c| c.str().map(String::from))
            .collect();
        let ok = want.iter().any(|(o, p, c, src)| {
            o == owner && p == str_at(h, &["point"]) && *c == caps && src == str_at(h, &["program"])
        });
        if ok && matched.insert(owner.to_string()) {
            continue;
        }
        let _ = m.req("DELETE", &format!("/hooks/{id}"), "");
        eprintln!("[fed] {}: removed hook {id} ({owner})", m.name);
    }
    for (owner, point, caps, src) in want {
        let fed_id = owner
            .strip_prefix(&prefix)
            .and_then(|r| r.split('.').next())
            .unwrap_or("0");
        let bname = format!("hook-{fed_id}");
        if matched.contains(owner) {
            out.insert(bname, "ok".into());
            continue;
        }
        let q = format!(
            "/hooks?point={}&owner={}&caps={}",
            enc(point),
            enc(owner),
            enc(&caps.join(","))
        );
        match m.req("POST", &q, src) {
            Ok((c, _)) if c < 300 => {
                eprintln!("[fed] {}: installed hook {owner} at {point}", m.name);
                out.insert(bname, "ok".into());
            }
            Ok((c, b)) => {
                out.insert(
                    bname,
                    format!("install hook: HTTP {c}: {}", client::msg(&b)),
                );
            }
            Err(e) => {
                out.insert(bname, e);
            }
        }
    }
    out
}

/// 删掉联邦在一个成员里建的所有东西。返回删了几个。
fn cleanup_member(m: &Member, fed: &str) -> Result<usize, String> {
    m.get("/version")?;
    let sel = enc(&format!("{MANAGED_BY}={fed}"));
    let mut n = 0;
    let mut kinds: Vec<(String, String)> = KINDS
        .iter()
        .map(|(a, _, p, _)| (a.to_string(), p.to_string()))
        .collect();
    kinds.push((MCS_API.into(), "serviceimports".into()));
    if let Ok(Some(crds)) = m.get("/apis/apiextensions.k8s.io/v1/customresourcedefinitions") {
        for c in crds.get("items").and_then(Json::arr).unwrap_or(&[]) {
            let g = str_at(c, &["spec", "group"]);
            let p = str_at(c, &["spec", "names", "plural"]);
            if g == MCS_GROUP {
                continue;
            }
            if let Some(v) = c
                .at(&["spec", "versions"])
                .and_then(Json::arr)
                .and_then(|v| v.first())
            {
                kinds.push((format!("{g}/{}", str_at(v, &["name"])), p.to_string()));
            }
        }
    }
    // CRD 最后删（里面的对象先删）
    kinds.sort_by_key(|(a, _)| a.starts_with("apiextensions"));
    for (apiv, plural) in kinds {
        let Ok(Some(l)) = m.get(&format!(
            "{}?labelSelector={sel}",
            obj_path(&apiv, &plural, "", "")
        )) else {
            continue;
        };
        for it in l.get("items").and_then(Json::arr).unwrap_or(&[]) {
            let path = obj_path(
                &apiv,
                &plural,
                str_at(it, &["metadata", "namespace"]),
                str_at(it, &["metadata", "name"]),
            );
            if let Ok((c, _)) = m.req("DELETE", &path, "") {
                if c < 300 {
                    n += 1;
                }
            }
        }
    }
    for (id, _) in sync_hooks_list(m, fed) {
        if let Ok((c, _)) = m.req("DELETE", &format!("/hooks/{id}"), "") {
            if c < 300 {
                n += 1;
            }
        }
    }
    let gw = format!("/api/v1/namespaces/{NS}/secrets/{GATEWAY_SECRET}");
    if let Ok(Some(sec)) = m.get(&gw) {
        if str_at(&sec, &["metadata", "labels", MANAGED_BY]) == fed {
            if let Ok((c, _)) = m.req("DELETE", &gw, "") {
                if c < 300 {
                    n += 1;
                }
            }
        }
    }
    Ok(n)
}

fn sync_hooks_list(m: &Member, fed: &str) -> Vec<(u64, String)> {
    let prefix = format!("fed.{fed}.");
    match m.get("/hooks") {
        Ok(Some(j)) => j
            .arr()
            .unwrap_or(&[])
            .iter()
            .filter(|h| str_at(h, &["owner"]).starts_with(&prefix))
            .map(|h| {
                (
                    h.get("id").and_then(Json::u64).unwrap_or(0),
                    str_at(h, &["owner"]).to_string(),
                )
            })
            .collect(),
        _ => vec![],
    }
}

// ------------------------------------------------------------------ 多集群服务（联邦一侧）

#[derive(Debug, Clone)]
struct Exporter {
    cluster: String,
    gateway: String,
    ports: Json,
    endpoints: u64,
    backends: u64,
    created: String,
    /// ServiceExport 的注解 `fed.ak.agent/weight`（按权重选端点集群时用，默认 1）
    weight: u64,
    /// ServiceExport 的注解 `fed.ak.agent/endpoint-selection`（最早导出的那个集群的说了算）
    selection: String,
    region: String,
    zone: String,
    /// 导出的是无头服务（`clusterIP: None`）：ServiceImport 是 Headless 类型，每个集群一个地址
    headless: bool,
    /// 端点 Pod 的名字（无头服务的 `<pod>.<集群>.<svc>.<ns>.svc.clusterset.local` 和 SRV 用）
    hosts: Vec<String>,
    /// 后端 Pod 的标签（Service 的选择器）和端口（第一个端口的 targetPort）：调用方的出站策略按这个判断
    selector: Json,
    target_port: u64,
}

/// ServiceExport 上选端点集群的注解
pub const ANN_WEIGHT: &str = "fed.ak.agent/weight";
pub const ANN_SELECTION: &str = "fed.ak.agent/endpoint-selection";

impl Ctl {
    /// ServiceExport → ServiceImport：每个健康成员里导出的 Service 汇总起来，在所有成员里建同名的
    /// ServiceImport（clusterset 虚拟 IP、端口、哪些集群导出了它和它们的网关地址）。
    fn sync_mcs(
        &mut self,
        members: &[(String, Member)],
        gws: &BTreeMap<String, String>,
        topo: &BTreeMap<String, (String, String)>,
    ) {
        // (ns, 名字) → 导出它的集群
        let mut imports: BTreeMap<(String, String), Vec<Exporter>> = BTreeMap::new();
        let mut export_status: Vec<(String, String, String, Json)> = Vec::new();
        let lists: Vec<(String, Member, Option<Json>)> = std::thread::scope(|sc| {
            let hs: Vec<_> = members
                .iter()
                .map(|(n, m)| {
                    (
                        n.clone(),
                        m.clone(),
                        sc.spawn(move || {
                            m.get(&format!("/apis/{MCS_API}/serviceexports"))
                                .ok()
                                .flatten()
                        }),
                    )
                })
                .collect();
            hs.into_iter()
                .map(|(n, m, h)| (n, m, h.join().ok().flatten()))
                .collect()
        });
        for (cl, m, list) in &lists {
            for ex in list
                .as_ref()
                .and_then(|l| l.get("items"))
                .and_then(Json::arr)
                .unwrap_or(&[])
            {
                let ns = str_at(ex, &["metadata", "namespace"]).to_string();
                let name = str_at(ex, &["metadata", "name"]).to_string();
                let svc = m
                    .get(&format!("/api/v1/namespaces/{ns}/services/{name}"))
                    .ok()
                    .flatten();
                let Some(svc) = svc else {
                    export_status.push((
                        cl.clone(),
                        ns,
                        name,
                        cond_status(
                            false,
                            "ServiceNotFound",
                            "the exported service does not exist in this cluster",
                            false,
                        ),
                    ));
                    continue;
                };
                let ep_obj = m
                    .get(&format!("/api/v1/namespaces/{ns}/endpoints/{name}"))
                    .ok()
                    .flatten();
                let mut hosts: Vec<String> = ep_obj
                    .as_ref()
                    .and_then(|e| e.get("subsets"))
                    .and_then(Json::arr)
                    .unwrap_or(&[])
                    .iter()
                    .flat_map(|s| s.get("addresses").and_then(Json::arr).unwrap_or(&[]).iter())
                    .map(|a| match str_at(a, &["hostname"]) {
                        "" => str_at(a, &["targetRef", "name"]).to_string(),
                        h => h.to_string(),
                    })
                    .filter(|h| !h.is_empty())
                    .collect();
                hosts.sort();
                let eps = ep_obj
                    .as_ref()
                    .and_then(|e| e.get("subsets"))
                    .and_then(Json::arr)
                    .unwrap_or(&[])
                    .iter()
                    .map(|s| {
                        s.get("addresses")
                            .and_then(Json::arr)
                            .map(|a| a.len())
                            .unwrap_or(0) as u64
                    })
                    .sum();
                let backends = svc
                    .at(&["status", "backends"])
                    .and_then(Json::arr)
                    .map(|a| a.len() as u64)
                    .unwrap_or(0);
                let ports = Json::Arr(
                    svc.at(&["spec", "ports"])
                        .and_then(Json::arr)
                        .unwrap_or(&[])
                        .iter()
                        .map(|p| {
                            let mut v = vec![
                                ("port", p.get("port").cloned().unwrap_or(Json::Num(80.0))),
                                (
                                    "protocol",
                                    s(match str_at(p, &["protocol"]) {
                                        "" => "TCP",
                                        x => x,
                                    }),
                                ),
                            ];
                            if !str_at(p, &["name"]).is_empty() {
                                v.insert(0, ("name", s(str_at(p, &["name"]))));
                            }
                            obj(v)
                        })
                        .collect(),
                );
                imports
                    .entry((ns.clone(), name.clone()))
                    .or_default()
                    .push(Exporter {
                        cluster: cl.clone(),
                        gateway: gws.get(cl).cloned().unwrap_or_default(),
                        ports,
                        endpoints: eps,
                        backends,
                        created: str_at(ex, &["metadata", "creationTimestamp"]).to_string(),
                        weight: str_at(ex, &["metadata", "annotations", ANN_WEIGHT])
                            .parse()
                            .unwrap_or(1),
                        selection: str_at(ex, &["metadata", "annotations", ANN_SELECTION])
                            .to_string(),
                        region: topo.get(cl).map(|t| t.0.clone()).unwrap_or_default(),
                        zone: topo.get(cl).map(|t| t.1.clone()).unwrap_or_default(),
                        headless: str_at(&svc, &["spec", "clusterIP"]) == "None",
                        hosts,
                        selector: svc
                            .at(&["spec", "selector"])
                            .cloned()
                            .unwrap_or(obj(vec![])),
                        target_port: svc
                            .at(&["spec", "ports"])
                            .and_then(Json::arr)
                            .and_then(|a| a.first())
                            .and_then(|p| {
                                p.get("targetPort")
                                    .and_then(Json::u64)
                                    .or_else(|| p.get("port").and_then(Json::u64))
                            })
                            .unwrap_or(80),
                    });
            }
        }
        // 端口不一致：用最早导出的那个集群的端口（KEP-1645 的冲突处理），其他的报 Conflict
        for ((ns, name), exps) in imports.iter_mut() {
            exps.sort_by(|a, b| (&a.created, &a.cluster).cmp(&(&b.created, &b.cluster)));
            let first = exps[0].ports.clone();
            for e in exps.iter() {
                let conflict = e.ports != first;
                export_status.push((
                    e.cluster.clone(),
                    ns.clone(),
                    name.clone(),
                    cond_status(
                        true,
                        if conflict { "PortConflict" } else { "Exported" },
                        &if conflict {
                            format!("ports differ from the oldest export ({}); the clusterset uses those", exps[0].cluster)
                        } else {
                            format!(
                                "exported to the clusterset as {name}.{ns}.svc.clusterset.local"
                            )
                        },
                        conflict,
                    ),
                ));
            }
        }
        for (cl, ns, name, st) in export_status {
            let key = format!("{cl}/{ns}/{name}");
            let text = st.to_string();
            if self.export_status.get(&key) == Some(&text) {
                continue;
            }
            let Some((_, m)) = members.iter().find(|(n, _)| *n == cl) else {
                continue;
            };
            let path = format!("/apis/{MCS_API}/namespaces/{ns}/serviceexports/{name}");
            if let Ok(Some(mut cur)) = m.get(&path) {
                cur.set("status", st);
                if let Ok((c, _)) = m.req("PUT", &path, &cur.to_string()) {
                    if c < 300 {
                        self.export_status.insert(key, text);
                    }
                }
            }
        }
        let vips = self.vips(&imports);
        // 每个健康成员：建 / 改 / 删 ServiceImport
        let fed = self.fed.clone();
        std::thread::scope(|sc| {
            for (cl, m) in members {
                let imports = &imports;
                let vips = &vips;
                let fed = fed.clone();
                sc.spawn(move || sync_imports(cl, m, &fed, imports, vips));
            }
        });
    }

    /// clusterset 虚拟 IP：每个导出的 Service 一个，从 10.96.255.254 往下分（ClusterIP 从 10.96.0.10 往上分），
    /// 存在联邦的 ConfigMap `fed-system/clusterset-ips` 里，所有成员里同一个。
    fn vips(
        &self,
        imports: &BTreeMap<(String, String), Vec<Exporter>>,
    ) -> BTreeMap<String, String> {
        let path = format!("/api/v1/namespaces/{NS}/configmaps/{VIP_CONFIGMAP}");
        let cur = api_json(&self.st, &path);
        let mut map: BTreeMap<String, String> = cur
            .as_ref()
            .and_then(|c| c.get("data"))
            .and_then(Json::obj)
            .unwrap_or(&[])
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
            .collect();
        let before = map.clone();
        // 键：ClusterSetIP 的是 `<ns>.<名字>`，Headless 的每个导出集群一个 `<ns>.<名字>.<集群>`
        let keys: Vec<String> = imports
            .iter()
            .flat_map(|((ns, name), exps)| {
                if exps[0].headless {
                    exps.iter()
                        .map(|e| format!("{ns}.{name}.{}", e.cluster))
                        .collect()
                } else {
                    vec![format!("{ns}.{name}")]
                }
            })
            .collect();
        for k in keys {
            if map.contains_key(&k) {
                continue;
            }
            let used: BTreeSet<&String> = map.values().collect();
            let ip = (1..0x0fff_u32)
                .map(|i| {
                    let v = 0x0a60_ffff - i;
                    format!("10.96.{}.{}", (v >> 8) & 0xff, v & 0xff)
                })
                .find(|ip| !used.contains(ip) && !ip.ends_with(".0") && !ip.ends_with(".255"));
            if let Some(ip) = ip {
                map.insert(k, ip);
            }
        }
        if map != before || cur.is_none() {
            let body = obj(vec![
                ("apiVersion", s("v1")),
                ("kind", s("ConfigMap")),
                (
                    "metadata",
                    obj(vec![("name", s(VIP_CONFIGMAP)), ("namespace", s(NS))]),
                ),
                (
                    "data",
                    Json::Obj(map.iter().map(|(k, v)| (k.clone(), s(v))).collect()),
                ),
            ]);
            if cur.is_some() {
                let _ = api(&self.st, "PUT", &path, &body.to_string());
            } else {
                let _ = api(
                    &self.st,
                    "POST",
                    &format!("/api/v1/namespaces/{NS}/configmaps"),
                    &body.to_string(),
                );
            }
        }
        map
    }
}

fn cond_status(valid: bool, reason: &str, msg: &str, conflict: bool) -> Json {
    obj(vec![
        (
            "exported",
            s(if valid && !conflict { "True" } else { "False" }),
        ),
        (
            "conditions",
            Json::Arr(vec![
                obj(vec![
                    ("type", s("Valid")),
                    ("status", s(if valid { "True" } else { "False" })),
                    ("reason", s(reason)),
                    ("message", s(msg)),
                ]),
                obj(vec![
                    ("type", s("Conflict")),
                    ("status", s(if conflict { "True" } else { "False" })),
                ]),
            ]),
        ),
    ])
}

fn sync_imports(
    cl: &str,
    m: &Member,
    fed: &str,
    imports: &BTreeMap<(String, String), Vec<Exporter>>,
    vips: &BTreeMap<String, String>,
) {
    let mut want: BTreeSet<String> = BTreeSet::new();
    for ((ns, name), exps) in imports {
        let headless = exps[0].headless;
        // Headless：每个导出集群一个地址（集群之间的 Pod 网络不通，地址是那个集群的网关入口）
        let cluster_ip = |c: &str| vips.get(&format!("{ns}.{name}.{c}")).cloned();
        let ips: Vec<String> = if headless {
            exps.iter().filter_map(|e| cluster_ip(&e.cluster)).collect()
        } else {
            vips.get(&format!("{ns}.{name}"))
                .cloned()
                .into_iter()
                .collect()
        };
        if ips.is_empty() {
            continue;
        }
        let ip = ips.join(",");
        let path = format!("/apis/{MCS_API}/namespaces/{ns}/serviceimports/{name}");
        want.insert(path.clone());
        let spec = obj(vec![
            (
                "type",
                s(if headless { "Headless" } else { "ClusterSetIP" }),
            ),
            ("ips", Json::Arr(ips.iter().map(|i| s(i)).collect())),
            ("ports", exps[0].ports.clone()),
            ("sessionAffinity", s("None")),
        ]);
        let status = obj(vec![
            (
                "clusters",
                Json::Arr(
                    exps.iter()
                        .map(|e| {
                            let mut v = vec![
                                ("cluster", s(&e.cluster)),
                                ("gateway", s(&e.gateway)),
                                ("endpoints", n(e.endpoints)),
                                ("backends", n(e.backends)),
                                ("ready", Json::Bool(e.endpoints > 0 || e.backends > 0)),
                                ("weight", n(e.weight)),
                                ("region", s(&e.region)),
                                ("zone", s(&e.zone)),
                                ("hosts", Json::Arr(e.hosts.iter().map(|h| s(h)).collect())),
                            ];
                            if let Some(ip) = cluster_ip(&e.cluster).filter(|_| headless) {
                                v.push(("ip", s(&ip)));
                            }
                            obj(v)
                        })
                        .collect(),
                ),
            ),
            (
                "exporters",
                s(&exps
                    .iter()
                    .map(|e| e.cluster.as_str())
                    .collect::<Vec<_>>()
                    .join(",")),
            ),
            // 选端点集群的方式：最早导出的、写了注解的那个集群的说了算
            (
                "endpointSelection",
                s(exps
                    .iter()
                    .map(|e| e.selection.as_str())
                    .find(|x| !x.is_empty())
                    .unwrap_or("round-robin")),
            ),
            (
                "backend",
                obj(vec![
                    ("selector", exps[0].selector.clone()),
                    ("port", n(exps[0].target_port)),
                ]),
            ),
        ]);
        let mut body = obj(vec![
            ("apiVersion", s(MCS_API)),
            ("kind", s("ServiceImport")),
            (
                "metadata",
                obj(vec![
                    ("name", s(name)),
                    ("namespace", s(ns)),
                    ("labels", obj(vec![(MANAGED_BY, s(fed))])),
                ]),
            ),
            ("spec", spec),
            ("status", status),
        ]);
        match m.get(&path) {
            Ok(None) => {
                let r = m.req(
                    "POST",
                    &format!("/apis/{MCS_API}/namespaces/{ns}/serviceimports"),
                    &body.to_string(),
                );
                if let Ok((c, _)) = r {
                    if c < 300 {
                        eprintln!("[fed] {cl}: imported {ns}/{name} (clusterset IP {ip})");
                    }
                }
            }
            Ok(Some(cur)) => {
                if cur.get("spec") == body.get("spec") && cur.get("status") == body.get("status") {
                    continue;
                }
                if !str_at(&cur, &["metadata", "labels", MANAGED_BY]).eq(fed) {
                    eprintln!("[fed] {cl}: ServiceImport {ns}/{name} exists and is not managed by this federation");
                    continue;
                }
                if let Some(rv) = cur.at(&["metadata", "resourceVersion"]) {
                    body.get_mut("metadata")
                        .unwrap()
                        .set("resourceVersion", rv.clone());
                }
                let _ = m.req("PUT", &path, &body.to_string());
            }
            Err(_) => {}
        }
    }
    let sel = enc(&format!("{MANAGED_BY}={fed}"));
    if let Ok(Some(l)) = m.get(&format!(
        "/apis/{MCS_API}/serviceimports?labelSelector={sel}"
    )) {
        for it in l.get("items").and_then(Json::arr).unwrap_or(&[]) {
            let path = format!(
                "/apis/{MCS_API}/namespaces/{}/serviceimports/{}",
                str_at(it, &["metadata", "namespace"]),
                str_at(it, &["metadata", "name"])
            );
            if !want.contains(&path) {
                let _ = m.req("DELETE", &path, "");
                eprintln!("[fed] {cl}: removed {path} (no cluster exports it any more)");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpl(kind: &str, ns: &str, name: &str, labels: &[(&str, &str)]) -> Tmpl {
        Tmpl {
            api: "apps/v1".into(),
            kind: kind.into(),
            plural: "deployments".into(),
            namespaced: true,
            ns: ns.into(),
            name: name.into(),
            labels: labels
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            obj: Json::Null,
            hook: None,
        }
    }

    #[test]
    fn policy_priority_and_selectors() {
        let p = |y: &str, cluster: bool, ns: &str| {
            let mut j = Json::parse(y).unwrap();
            j.set(
                "metadata",
                Json::parse(&format!(r#"{{"name":"p","namespace":"{ns}"}}"#)).unwrap(),
            );
            parse_policy(&j, cluster).unwrap()
        };
        let mut a = p(
            r#"{"spec":{"resourceSelectors":[{"apiVersion":"apps/v1","kind":"Deployment"}]}}"#,
            true,
            "",
        );
        a.name = "cpp".into();
        let mut b = p(
            r#"{"spec":{"resourceSelectors":[{"apiVersion":"apps/v1","kind":"Deployment","labelSelector":{"matchLabels":{"app":"web"}}}]}}"#,
            false,
            "default",
        );
        b.name = "pp".into();
        let mut c = p(
            r#"{"spec":{"priority":5,"resourceSelectors":[{"apiVersion":"apps/v1","kind":"Deployment","name":"web"}]}}"#,
            false,
            "default",
        );
        c.name = "zz".into();
        let ps = vec![a, b, c];
        assert_eq!(
            pick_policy(
                &ps,
                &tmpl("Deployment", "default", "web", &[("app", "web")])
            ),
            Some(2)
        );
        assert_eq!(
            pick_policy(
                &ps,
                &tmpl("Deployment", "default", "api", &[("app", "web")])
            ),
            Some(1)
        );
        assert_eq!(
            pick_policy(&ps, &tmpl("Deployment", "other", "web", &[("app", "web")])),
            Some(0)
        );
        assert_eq!(
            pick_policy(&ps, &tmpl("StatefulSet", "default", "web", &[])),
            None
        );
        // 同样的 priority：按名字选中的 > 按标签选中的 > 只按类型选中的（名字排序在后也一样）
        let mut by_kind = p(
            r#"{"spec":{"resourceSelectors":[{"apiVersion":"apps/v1","kind":"Deployment"}]}}"#,
            false,
            "default",
        );
        by_kind.name = "a-kind".into();
        let mut by_label = p(
            r#"{"spec":{"resourceSelectors":[{"apiVersion":"apps/v1","kind":"Deployment","labelSelector":{"matchLabels":{"app":"web"}}}]}}"#,
            false,
            "default",
        );
        by_label.name = "b-label".into();
        let mut by_name = p(
            r#"{"spec":{"resourceSelectors":[{"apiVersion":"apps/v1","kind":"Deployment","name":"web"}]}}"#,
            false,
            "default",
        );
        by_name.name = "c-name".into();
        let ps = vec![by_kind, by_label, by_name];
        let web = tmpl("Deployment", "default", "web", &[("app", "web")]);
        assert_eq!(pick_policy(&ps, &web), Some(2));
        assert_eq!(pick_policy(&ps[..2], &web), Some(1));
        assert_eq!(
            pick_policy(&ps, &tmpl("Deployment", "default", "api", &[])),
            Some(0)
        );
        let bad =
            Json::parse(r#"{"metadata":{"name":"x"},"spec":{"resourceSelectors":[]}}"#).unwrap();
        assert!(parse_policy(&bad, false).is_err());
        let bad = Json::parse(r#"{"metadata":{"name":"x"},"spec":{"resourceSelectors":[{"apiVersion":"v1","kind":"ConfigMap"}],"failover":{"purgeMode":"Later"}}}"#).unwrap();
        assert!(parse_policy(&bad, false).unwrap_err().contains("purgeMode"));
    }

    #[test]
    fn clean_drops_server_fields() {
        let t = Tmpl {
            api: "v1".into(),
            kind: "Service".into(),
            plural: "services".into(),
            namespaced: true,
            ns: "default".into(),
            name: "web".into(),
            labels: vec![],
            obj: Json::parse(r#"{"apiVersion":"v1","kind":"Service","metadata":{"name":"web","namespace":"default","uid":"x","resourceVersion":"7","annotations":{"kubectl.kubernetes.io/last-applied-configuration":"{}","keep":"1"}},"spec":{"clusterIP":"10.96.0.12","clusterIPs":["10.96.0.12"],"ports":[{"port":80,"nodePort":30001}]},"status":{"backends":[]}}"#).unwrap(),
            hook: None,
        };
        assert_eq!(
            clean(&t).to_string(),
            r#"{"apiVersion":"v1","kind":"Service","metadata":{"name":"web","namespace":"default","annotations":{"keep":"1"}},"spec":{"ports":[{"port":80}]}}"#
        );
        assert_eq!(t.binding_key(), ("default".into(), "web-service".into()));
        assert_eq!(
            obj_path("apps/v1", "deployments", "ns", "x"),
            "/apis/apps/v1/namespaces/ns/deployments/x"
        );
        assert_eq!(obj_path("v1", "nodes", "", ""), "/api/v1/nodes");
    }

    #[test]
    fn builtin_crds_parse() {
        for c in federation_crds().into_iter().chain(mcs_crds()) {
            let j = Json::parse(&c).unwrap();
            crate::crd::Crd::parse(&j, String::new(), 0).unwrap();
        }
    }

    #[test]
    fn dependencies_of_a_pod_template() {
        let d = Json::parse(r#"{"spec":{"template":{"spec":{
            "serviceAccountName":"runner",
            "env":[{"name":"T","valueFrom":{"secretKeyRef":{"name":"creds","key":"t"}}}],
            "envFrom":[{"configMapRef":{"name":"settings"}}],
            "volumes":[{"name":"a","configMap":{"name":"files"}},{"name":"b","persistentVolumeClaim":{"claimName":"data"}},
                       {"name":"c","projected":{"sources":[{"secret":{"name":"proj"}}]}}],
            "containers":[{"name":"x","envFrom":[{"secretRef":{"name":"more"}}]}],
            "imagePullSecrets":[{"name":"pull"}]}}}}"#).unwrap();
        let got: Vec<String> = pod_deps("Deployment", &d)
            .into_iter()
            .map(|(k, n)| format!("{k}/{n}"))
            .collect();
        assert_eq!(
            got,
            vec![
                "ConfigMap/files",
                "ConfigMap/settings",
                "PersistentVolumeClaim/data",
                "Secret/creds",
                "Secret/more",
                "Secret/proj",
                "Secret/pull",
                "ServiceAccount/runner"
            ]
        );
        assert!(pod_deps("ConfigMap", &d).is_empty());
        let cj = Json::parse(r#"{"spec":{"jobTemplate":{"spec":{"template":{"spec":{"serviceAccountName":"default","envFrom":[{"configMapRef":{"name":"c"}}]}}}}}}"#).unwrap();
        assert_eq!(
            pod_deps("CronJob", &cj),
            vec![("ConfigMap".into(), "c".into())]
        );
    }

    #[test]
    fn job_completions_follow_the_parallelism_split() {
        let sh = |v: &[(&str, u64)]| -> Vec<(String, u64)> {
            v.iter().map(|(c, r)| (c.to_string(), *r)).collect()
        };
        // parallelism 4 按 2:1:1 分，completions 8 也按 2:1:1 分
        let s = sh(&[("m1", 2), ("m2", 1), ("m3", 1)]);
        assert_eq!(split_job(8, &s, 4, "m1"), 4);
        assert_eq!(split_job(8, &s, 4, "m2"), 2);
        assert_eq!(split_job(8, &s, 4, "m3"), 2);
        // 除不尽：最大余数法，余数一样按集群名，总数不变
        let s = sh(&[("m1", 1), ("m2", 1), ("m3", 1)]);
        let parts: Vec<u64> = ["m1", "m2", "m3"]
            .iter()
            .map(|c| split_job(10, &s, 3, c))
            .collect();
        assert_eq!(parts, vec![4, 3, 3]);
        // Duplicated（每个集群都是完整的 parallelism）：每个集群都是完整的 completions
        let s = sh(&[("m1", 3), ("m2", 3)]);
        assert_eq!(split_job(10, &s, 3, "m2"), 10);
        // 划分时没分到的集群是 0
        let s = sh(&[("m1", 2), ("m2", 1)]);
        assert_eq!(split_job(10, &s, 4, "m9"), 0);
    }

    #[test]
    fn drift_compares_every_field_that_was_sent() {
        let want = Json::parse(
            r#"{"metadata":{"labels":{"app":"web"}},"spec":{"replicas":2,"template":{"spec":{"env":[{"name":"A","value":"1"}]}}}}"#,
        )
        .unwrap();
        // 成员自己加的字段（status、uid、默认值）不算漂移
        let have = Json::parse(
            r#"{"metadata":{"labels":{"app":"web"},"uid":"x"},"spec":{"replicas":2,"paused":false,"template":{"spec":{"env":[{"name":"A","value":"1"}]}}},"status":{"replicas":2}}"#,
        )
        .unwrap();
        let mut out = vec![];
        drift(&drift_view(&want), Some(&drift_view(&have)), "", &mut out);
        assert!(out.is_empty(), "{out:?}");
        // 改了的字段报出路径；列表长度不一样就是整个列表
        let have = Json::parse(
            r#"{"metadata":{"labels":{"app":"x"}},"spec":{"replicas":"2","template":{"spec":{"env":[]}}}}"#,
        )
        .unwrap();
        let mut out = vec![];
        drift(&want, Some(&have), "", &mut out);
        assert_eq!(out, vec![".metadata.labels.app", ".spec.template.spec.env"]);
        // 缺了的字段也算
        let mut out = vec![];
        drift(
            &want,
            Some(&Json::parse(r#"{"spec":{}}"#).unwrap()),
            "",
            &mut out,
        );
        assert_eq!(out.len(), 3, "{out:?}");
    }
}
