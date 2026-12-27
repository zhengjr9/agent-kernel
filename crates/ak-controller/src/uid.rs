//! 对象的 `metadata.uid`。
//!
//! 存储的对象在创建时拿一个 RFC 4122 第 4 版（随机）的 UUID（随机数来自系统的随机源，经 ring），
//! 之后更新、akd 重启（随状态持久化，见 `persist.rs`）、高可用切换主副本（随对象复制）都不变；
//! 删掉再建同名的对象拿到新的 uid。uid 放在对象自己身上：带 `Meta` 的对象是 `Meta.uid`，
//! 命名空间、StorageClass、PV、CRD、自定义资源、ControllerRevision、节点（`NodeUser`）各有自己的字段。
//!
//! 新对象一开始 uid 是空的，[`ensure`] 在每次 API 写入和每轮控制器之后给它们填上（同时把属主的 uid
//! 填进 `Meta.owner_uid`，ownerReferences 用它）；更新时 [`slot`] 把旧对象的 uid 搬到新对象上。
//! 老的状态文件里没有 uid，读回来以后由 [`ensure`] 补上一次，再随下一次持久化写回。
//!
//! 不存储、由别的对象推出来的只读对象（Deployment 名下的 ReplicaSet、Endpoints / EndpointSlice、
//! 内置的 IngressClass、隐含的命名空间和 default ServiceAccount）用 [`derived`]：按来源对象的 uid
//! 和名字算出的第 5 版 UUID，来源对象重建了它也跟着变。
use crate::state::{Meta, State};
use ring::rand::SecureRandom;

/// 一个新的随机 UUID（第 4 版）
pub fn new() -> String {
    let mut b = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .expect("the system random source failed");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    fmt(&b)
}

/// akd 推导 uid 用的名字空间（第 5 版 UUID 的 namespace）
const NS: [u8; 16] = [
    0x6b, 0x2c, 0x1e, 0x0a, 0x93, 0x5d, 0x4f, 0x61, 0xa4, 0x07, 0x3e, 0x9b, 0x51, 0xc8, 0x2d, 0x70,
];

/// 由几个部分（来源对象的 uid、kind、名字……）确定地算出的 UUID（第 5 版，SHA-1）
pub fn derived(parts: &[&str]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(&NS);
    ctx.update(parts.join("\0").as_bytes());
    let d = ctx.finish();
    let mut b = [0u8; 16];
    b.copy_from_slice(&d.as_ref()[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    fmt(&b)
}

fn fmt(b: &[u8; 16]) -> String {
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// 是不是 RFC 4122 格式的 UUID（8-4-4-4-12 个十六进制数字，版本 1–8，变体 10xx）
pub fn valid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
        && (b'1'..=b'8').contains(&b[14])
        && matches!(b[19].to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b')
}

/// 事件的 uid：事件只在内存里（编号每次启动从头数），用这次启动的随机编号加上事件编号推出来，
/// 重启前后不会重复
pub fn event(id: u64) -> String {
    static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    derived(&[BOOT.get_or_init(new), "Event", &id.to_string()])
}

/// generateName 后面接的 5 个随机字符（和 Kubernetes 用的字母表一样）
pub fn name_suffix() -> String {
    const ALPHA: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";
    let mut b = [0u8; 5];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .expect("the system random source failed");
    b.iter()
        .map(|x| ALPHA[*x as usize % ALPHA.len()] as char)
        .collect()
}

/// 隐含（没有显式建过）的命名空间的 uid；显式建过的用它自己的
pub fn namespace(s: &State, ns: &str) -> String {
    match s.namespaces.get(ns) {
        Some(n) if !n.uid.is_empty() => n.uid.clone(),
        _ => derived(&["Namespace", ns]),
    }
}

/// 存储的对象（或推出来的只读对象）现在的 uid；kind 是 Kubernetes 的 kind 名字。
pub fn of(s: &State, kind: &str, ns: &str, name: &str) -> Option<String> {
    let k = (ns.to_string(), name.to_string());
    let m = |m: &Meta| m.uid.clone();
    let u = match kind {
        "Pod" => s.find_pod(ns, name).map(|id| m(&s.tasks[&id].meta)),
        "Job" => s.jobs.get(&k).map(|x| m(&x.meta)),
        "Deployment" => s.deployments.get(&k).map(|x| m(&x.meta)),
        "ReplicaSet" => s.replicasets.get(&k).map(|x| m(&x.meta)).or_else(|| {
            // Deployment 名下的 ReplicaSet：<deployment>-<pod-template-hash>
            crate::replicaset::all(s, Some(ns))
                .into_iter()
                .find(|r| r.name == name)
                .map(|r| r.uid)
        }),
        "DaemonSet" => s.daemonsets.get(&k).map(|x| m(&x.meta)),
        "StatefulSet" => s.statefulsets.get(&k).map(|x| m(&x.meta)),
        "CronJob" => s.cronjobs.get(&k).map(|x| m(&x.meta)),
        "Service" => s.services.get(&k).map(|x| m(&x.meta)),
        "ConfigMap" => s.configmaps.get(&k).map(|x| m(&x.meta)),
        "Secret" => s.secrets.get(&k).map(|x| m(&x.meta)),
        "ServiceAccount" => crate::serviceaccount::lookup(s, ns, name).map(|a| a.meta.uid),
        "PersistentVolumeClaim" => s.pvcs.get(&k).map(|x| m(&x.meta)),
        "PersistentVolume" => s.pvs.get(name).map(|x| x.uid.clone()),
        "StorageClass" => s.storage_classes.get(name).map(|x| x.uid.clone()),
        "Lease" => s.leases.get(&k).map(|x| m(&x.meta)),
        "NetworkPolicy" => s.netpols.get(&k).map(|x| m(&x.meta)),
        "Ingress" => s.ingresses.get(&k).map(|x| m(&x.meta)),
        "ResourceQuota" => s.quotas.get(&k).map(|x| m(&x.meta)),
        "LimitRange" => s.limitranges.get(&k).map(|x| m(&x.meta)),
        "Role" | "RoleBinding" | "ClusterRole" | "ClusterRoleBinding" => {
            let ns = if kind.starts_with("Cluster") { "" } else { ns };
            let k = (ns.to_string(), name.to_string());
            if kind.ends_with("Binding") {
                s.bindings.get(&k).map(|x| m(&x.meta))
            } else {
                s.roles.get(&k).map(|x| m(&x.meta))
            }
        }
        "PriorityClass" => crate::priority::get(s, name).map(|c| c.meta.uid),
        "PodDisruptionBudget" => s.pdbs.get(&k).map(|x| m(&x.meta)),
        "CertificateSigningRequest" => s.csrs.get(name).map(|x| m(&x.meta)),
        "Namespace" => crate::k8s_api::namespaces(s)
            .contains(&name.to_string())
            .then(|| namespace(s, name)),
        "Node" => s.nodes.get(name).map(|n| n.user.uid.clone()),
        "CustomResourceDefinition" => s.crds.get(name).map(|c| c.uid.clone()),
        _ => None,
    }?;
    (!u.is_empty()).then_some(u)
}

/// ownerReferences 里属主的 uid：记下的，没有时现查
pub fn owner_of(m: &Meta) -> String {
    if !m.owner_uid.is_empty() {
        return m.owner_uid.clone();
    }
    match &m.owner {
        // 正常不会走到这里（ensure 会填上）；给一个格式正确、和这个属主绑定的值
        Some((k, n)) => derived(&["owner", k, &m.namespace, n]),
        None => String::new(),
    }
}

/// 可写对象的 uid 字段（更新时把旧 uid 搬过去用）；kind 是 API 的 kind，ns 对集群级对象为空。
pub fn slot<'a>(s: &'a mut State, kind: &str, ns: &str, name: &str) -> Option<&'a mut String> {
    let k = (ns.to_string(), name.to_string());
    Some(match kind {
        "Pod" => {
            let id = s.find_pod(ns, name)?;
            &mut s.tasks.get_mut(&id)?.meta.uid
        }
        "Job" => &mut s.jobs.get_mut(&k)?.meta.uid,
        "Deployment" => &mut s.deployments.get_mut(&k)?.meta.uid,
        "ReplicaSet" => &mut s.replicasets.get_mut(&k)?.meta.uid,
        "DaemonSet" => &mut s.daemonsets.get_mut(&k)?.meta.uid,
        "StatefulSet" => &mut s.statefulsets.get_mut(&k)?.meta.uid,
        "CronJob" => &mut s.cronjobs.get_mut(&k)?.meta.uid,
        "Service" => &mut s.services.get_mut(&k)?.meta.uid,
        "ConfigMap" => &mut s.configmaps.get_mut(&k)?.meta.uid,
        "Secret" => &mut s.secrets.get_mut(&k)?.meta.uid,
        "ServiceAccount" => &mut s.serviceaccounts.get_mut(&k)?.meta.uid,
        "PersistentVolumeClaim" => &mut s.pvcs.get_mut(&k)?.meta.uid,
        "PersistentVolume" => &mut s.pvs.get_mut(name)?.uid,
        "StorageClass" => &mut s.storage_classes.get_mut(name)?.uid,
        "Lease" => &mut s.leases.get_mut(&k)?.meta.uid,
        "NetworkPolicy" => &mut s.netpols.get_mut(&k)?.meta.uid,
        "Ingress" => &mut s.ingresses.get_mut(&k)?.meta.uid,
        "ResourceQuota" => &mut s.quotas.get_mut(&k)?.meta.uid,
        "LimitRange" => &mut s.limitranges.get_mut(&k)?.meta.uid,
        "Role" | "ClusterRole" => &mut s.roles.get_mut(&k)?.meta.uid,
        "RoleBinding" | "ClusterRoleBinding" => &mut s.bindings.get_mut(&k)?.meta.uid,
        "PriorityClass" => &mut s.priority_classes.get_mut(name)?.meta.uid,
        "PodDisruptionBudget" => &mut s.pdbs.get_mut(&k)?.meta.uid,
        "CertificateSigningRequest" => &mut s.csrs.get_mut(name)?.meta.uid,
        "Namespace" => &mut s.namespaces.get_mut(name)?.uid,
        "CustomResourceDefinition" => &mut s.crds.get_mut(name)?.uid,
        _ => return None,
    })
}

/// 更新时用：先记下旧 uid（`keep`），换上新对象以后放回去（`restore`）
pub fn keep(s: &mut State, kind: &str, ns: &str, name: &str) -> Option<String> {
    slot(s, kind, ns, name)
        .map(|u| u.clone())
        .filter(|u| !u.is_empty())
}

pub fn restore(s: &mut State, kind: &str, ns: &str, name: &str, uid: Option<String>) {
    let Some(uid) = uid else { return };
    let cur = slot(s, kind, ns, name).map(|u| u.clone());
    if cur.as_deref() != Some(uid.as_str()) {
        if let Some(u) = slot(s, kind, ns, name) {
            *u = uid;
        }
    }
}

/// Tracked 表里 uid 为空的对象：只对它们 get_mut（高可用只复制真的改了的对象）
macro_rules! fill {
    ($t:expr, |$v:ident| $f:expr) => {{
        let keys: Vec<_> = $t
            .iter()
            .filter(|(_, $v)| $f.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            if let Some($v) = $t.get_mut(&k) {
                $f = new();
            }
        }
    }};
}

/// 带 Meta 的表里属主 uid 还空着的对象：按属主现在的 uid 填上
macro_rules! fill_owner {
    ($s:expr, $t:ident) => {{
        let todo: Vec<_> = $s
            .$t
            .iter()
            .filter(|(_, v)| v.meta.owner.is_some() && v.meta.owner_uid.is_empty())
            .filter_map(|(k, v)| {
                let (ok, on) = v.meta.owner.as_ref()?;
                Some((k.clone(), of($s, ok, &v.meta.namespace, on)?))
            })
            .collect();
        for (k, u) in todo {
            if let Some(v) = $s.$t.get_mut(&k) {
                v.meta.owner_uid = u;
            }
        }
    }};
}

/// 带 Meta 的表都过一遍 `$m!`
macro_rules! each_meta_table {
    ($m:ident, $s:expr) => {
        $m!($s, cronjobs);
        $m!($s, jobs);
        $m!($s, deployments);
        $m!($s, replicasets);
        $m!($s, daemonsets);
        $m!($s, statefulsets);
        $m!($s, services);
        $m!($s, tasks);
        $m!($s, configmaps);
        $m!($s, secrets);
        $m!($s, serviceaccounts);
        $m!($s, pvcs);
        $m!($s, leases);
        $m!($s, netpols);
        $m!($s, ingresses);
        $m!($s, quotas);
        $m!($s, limitranges);
        $m!($s, roles);
        $m!($s, bindings);
        $m!($s, priority_classes);
        $m!($s, pdbs);
        $m!($s, csrs);
    };
}

macro_rules! fill_uid {
    ($s:expr, $t:ident) => {
        fill!($s.$t, |v| v.meta.uid)
    };
}

/// 给还没有 uid 的存储对象分配 uid，把属主的 uid 记到 `owner_uid`。高可用的跟随者不分配
/// （uid 随主副本的对象复制过来）。
pub fn ensure(s: &mut State) {
    if !s.is_leader() {
        return;
    }
    // 先给所有对象分配，再填属主（属主可能是这一轮才建的）
    each_meta_table!(fill_uid, s);
    fill!(s.namespaces, |v| v.uid);
    fill!(s.storage_classes, |v| v.uid);
    fill!(s.pvs, |v| v.uid);
    fill!(s.crds, |v| v.uid);
    // 自定义资源：CRD 名 → 一张表
    let crds: Vec<String> = s
        .custom
        .iter()
        .filter(|(_, m)| m.values().any(|o| o.uid.is_empty()))
        .map(|(k, _)| k.clone())
        .collect();
    for c in crds {
        if let Some(m) = s.custom.get_mut(&c) {
            for o in m.values_mut().filter(|o| o.uid.is_empty()) {
                o.uid = new();
            }
        }
    }
    let revs: Vec<_> = s
        .revisions
        .iter()
        .filter(|(_, v)| v.iter().any(|r| r.uid.is_empty()))
        .map(|(k, _)| k.clone())
        .collect();
    for k in revs {
        if let Some(v) = s.revisions.get_mut(&k) {
            for r in v.iter_mut().filter(|r| r.uid.is_empty()) {
                r.uid = new();
            }
        }
    }
    each_meta_table!(fill_owner, s);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let a = new();
        assert!(valid(&a), "{a}");
        assert_eq!(&a[14..15], "4");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(new(), a);
        let d = derived(&["IngressClass", "akd"]);
        assert!(valid(&d), "{d}");
        assert_eq!(&d[14..15], "5");
        assert_eq!(d, derived(&["IngressClass", "akd"]));
        assert_ne!(d, derived(&["IngressClass", "other"]));
        for bad in [
            "",
            "pod-1",
            "deploy-web",
            "6b2c1e0a-935d-4f61-a407-3e9b51c82d7",
            "6b2c1e0a-935d-0f61-a407-3e9b51c82d70",
            "6b2c1e0a-935d-4f61-c407-3e9b51c82d70",
            "6b2c1e0a+935d-4f61-a407-3e9b51c82d70",
        ] {
            assert!(!valid(bad), "{bad}");
        }
        let n = name_suffix();
        assert_eq!(n.len(), 5);
    }

    #[test]
    fn ensure_fills_once_and_resolves_owners() {
        let mut s = State::default();
        let meta = |n: &str, owner: Option<(&str, &str)>| Meta {
            name: n.into(),
            namespace: "default".into(),
            owner: owner.map(|(k, n)| (k.into(), n.into())),
            ..Meta::default()
        };
        s.configmaps.insert(
            ("default".into(), "c".into()),
            crate::k8s::ConfigMap {
                meta: meta("c", None),
                data: vec![],
                created: 0,
            },
        );
        s.create_pod(
            meta("p", Some(("ConfigMap", "c"))),
            crate::state::TaskSpec::default(),
        )
        .unwrap();
        ensure(&mut s);
        let cm = s.configmaps[&("default".into(), "c".into())]
            .meta
            .uid
            .clone();
        let pod = s.tasks.values().next().unwrap().meta.clone();
        assert!(valid(&cm) && valid(&pod.uid) && cm != pod.uid);
        assert_eq!(pod.owner_uid, cm);
        assert_eq!(of(&s, "Pod", "default", "p"), Some(pod.uid.clone()));
        // 再跑一次不变；只改了的对象被记成改过
        s.configmaps.take_dirt();
        ensure(&mut s);
        assert_eq!(s.configmaps[&("default".into(), "c".into())].meta.uid, cm);
        assert!(s.configmaps.is_clean());
        // 更新时把 uid 搬过去
        let old = keep(&mut s, "ConfigMap", "default", "c");
        s.configmaps.insert(
            ("default".into(), "c".into()),
            crate::k8s::ConfigMap {
                meta: meta("c", None),
                data: vec![],
                created: 0,
            },
        );
        restore(&mut s, "ConfigMap", "default", "c", old);
        assert_eq!(s.configmaps[&("default".into(), "c".into())].meta.uid, cm);
        // 删掉再建：新 uid
        s.configmaps
            .remove(&("default".to_string(), "c".to_string()));
        s.configmaps.insert(
            ("default".into(), "c".into()),
            crate::k8s::ConfigMap {
                meta: meta("c", None),
                data: vec![],
                created: 0,
            },
        );
        ensure(&mut s);
        let again = &s.configmaps[&("default".into(), "c".into())].meta.uid;
        assert!(valid(again) && *again != cm);
    }

    fn strip_uids(text: &str) -> String {
        // 老版本的状态文件：没有 "uid":"…" / "owner_uid":"…"（数字的 uid 是 ServiceAccount 的序号，留着）
        let mut out = text.to_string();
        for key in [r#","owner_uid":""#, r#","uid":""#] {
            while let Some(i) = out.find(key) {
                let start = i + key.len();
                let end = start + out[start..].find('"').unwrap();
                out.replace_range(i..=end, "");
            }
        }
        out
    }

    #[test]
    fn uids_survive_persistence_and_old_files_get_them_once() {
        let st = crate::new_state();
        let post = |path: &str, body: &str| {
            let r = crate::k8s_api::route(
                &crate::api::Req {
                    method: "POST".into(),
                    path: path.into(),
                    body: body.into(),
                    ctype: "application/json".into(),
                    ..Default::default()
                },
                &st,
            );
            assert_eq!(r.code, 201, "{}", r.body);
        };
        post(
            "/api/v1/namespaces/default/configmaps",
            r#"{"metadata":{"name":"c"}}"#,
        );
        post("/api/v1/namespaces", r#"{"metadata":{"name":"team"}}"#);
        post(
            "/apis/batch/v1/namespaces/default/jobs",
            r#"{"metadata":{"name":"j"},"spec":{"template":{"spec":{"program":"1 ."}}}}"#,
        );
        crate::k8s::reconcile(&mut st.lock().unwrap());
        let s = st.lock().unwrap();
        let ids = |s: &State| {
            let pod = s.tasks.values().next().unwrap();
            (
                of(s, "ConfigMap", "default", "c").unwrap(),
                of(s, "Namespace", "", "team").unwrap(),
                of(s, "Job", "default", "j").unwrap(),
                pod.meta.uid.clone(),
                pod.meta.owner_uid.clone(),
            )
        };
        let a = ids(&s);
        assert!(valid(&a.0) && valid(&a.1) && valid(&a.2) && valid(&a.3));
        assert_eq!(a.4, a.2, "the job's pod points at the job");
        // 重启：从快照读回来，uid 不变
        let snap = crate::persist::snapshot(&s);
        let mut back = State::default();
        crate::persist::restore(&mut back, &snap).unwrap();
        ensure(&mut back);
        assert_eq!(ids(&back), a);
        // 老的状态文件：读回来补上一次，之后再存再读不变
        let old = strip_uids(&snap);
        assert!(!old.contains(r#""uid":""#));
        let mut mig = State::default();
        crate::persist::restore(&mut mig, &old).unwrap();
        ensure(&mut mig);
        let m = ids(&mig);
        assert!(valid(&m.0) && valid(&m.1) && valid(&m.2) && valid(&m.3));
        assert_ne!(m.0, a.0);
        assert_eq!(m.4, m.2, "owners are filled in too");
        let mut again = State::default();
        crate::persist::restore(&mut again, &crate::persist::snapshot(&mig)).unwrap();
        ensure(&mut again);
        assert_eq!(ids(&again), m);
    }
}
