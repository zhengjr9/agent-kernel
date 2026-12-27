//! `coordination.k8s.io/v1` Lease。
//!
//! - 节点租约：每个节点在 `kube-node-lease` 命名空间里有一个同名 Lease，持有者是节点自己，
//!   `renewTime` 是它最后一次心跳（`kubectl describe node` 的 Lease 一栏读的就是它）。只读。
//! - 其他命名空间里的 Lease 可以随便建、改、删，语义和 k8s 一样：控制面只存不管，
//!   谁拿到锁由客户端按 `holderIdentity` + `renewTime` + `leaseDurationSeconds` 自己判断，
//!   靠 `resourceVersion` 的乐观并发保证只有一个人改成功。Agent 可以通过 `api` 工具用它做选主。
use crate::json::{Json, Obj};
use crate::k8s::{meta_json, rfc3339};
use crate::state::{unix_now, Meta, State};

pub const NODE_LEASE_NS: &str = "kube-node-lease";
/// 节点租约的时长：节点超过这么久没心跳就算失联（和 `NODE_TIMEOUT` 一致）。
pub const NODE_LEASE_SECONDS: u64 = 40;

#[derive(Debug, Clone)]
pub struct Lease {
    pub meta: Meta,
    pub holder: Option<String>,
    pub duration: Option<u64>,
    pub acquire: Option<String>,
    pub renew: Option<String>,
    pub transitions: u64,
    pub created: u64,
}

fn spec_str(j: &Json, k: &str) -> Option<String> {
    j.at(&["spec", k]).and_then(Json::str).map(String::from)
}

impl Lease {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<Lease, String> {
        if meta.namespace == NODE_LEASE_NS {
            return Err(format!(
                "leases in {NODE_LEASE_NS} are managed by the nodes"
            ));
        }
        let mut l = Lease {
            meta,
            holder: None,
            duration: None,
            acquire: None,
            renew: None,
            transitions: 0,
            created: now,
        };
        l.update(j);
        Ok(l)
    }

    /// PUT / PATCH：spec 整体替换。换了持有者而客户端没写 `leaseTransitions` 时自动加一。
    pub fn update(&mut self, j: &Json) {
        let holder = spec_str(j, "holderIdentity");
        let given = j.at(&["spec", "leaseTransitions"]).and_then(Json::u64);
        let changed = self.holder.is_some() && holder.is_some() && holder != self.holder;
        self.transitions = given.unwrap_or(self.transitions + u64::from(changed));
        self.holder = holder;
        self.duration = j.at(&["spec", "leaseDurationSeconds"]).and_then(Json::u64);
        self.acquire = spec_str(j, "acquireTime");
        self.renew = spec_str(j, "renewTime");
    }
}

fn json(meta: &Meta, created: u64, spec: String) -> String {
    Obj::new()
        .s("apiVersion", "coordination.k8s.io/v1")
        .s("kind", "Lease")
        .raw("metadata", &meta_json(meta, created))
        .raw("spec", &spec)
        .finish()
}

pub fn lease_json(l: &Lease) -> String {
    let mut spec = Obj::new()
        .opt_s("holderIdentity", l.holder.as_deref())
        .opt_s("acquireTime", l.acquire.as_deref())
        .opt_s("renewTime", l.renew.as_deref())
        .n("leaseTransitions", l.transitions);
    if let Some(d) = l.duration {
        spec = spec.n("leaseDurationSeconds", d);
    }
    json(&l.meta, l.created, spec.finish())
}

fn micro(t: u64) -> String {
    rfc3339(t).replace('Z', ".000000Z")
}

/// 所有 Lease：节点租约 + 用户建的。
/// (命名空间, 名字, 标签, JSON)
pub type LeaseView = (String, String, Vec<(String, String)>, String);

pub fn all(s: &State, ns: Option<&str>) -> Vec<LeaseView> {
    let mut out = Vec::new();
    if ns.is_none_or(|n| n == NODE_LEASE_NS) {
        for n in s.nodes.values() {
            let renew = unix_now().saturating_sub(n.last_seen.elapsed().as_secs());
            // 节点租约跟着节点：uid 从节点的 uid 推出来
            let node_uid = crate::k8s::node_uid(n);
            let meta = Meta {
                name: n.name.clone(),
                namespace: NODE_LEASE_NS.into(),
                labels: vec![],
                owner: Some(("Node".into(), n.name.clone())),
                uid: crate::uid::derived(&[&node_uid, "Lease"]),
                owner_uid: node_uid,
            };
            let spec = Obj::new()
                .s("holderIdentity", &n.name)
                .n("leaseDurationSeconds", NODE_LEASE_SECONDS)
                .s("renewTime", &micro(renew))
                .finish();
            out.push((
                NODE_LEASE_NS.to_string(),
                n.name.clone(),
                vec![],
                json(&meta, n.joined, spec),
            ));
        }
    }
    for l in s.leases.values() {
        if ns.is_none_or(|n| n == l.meta.namespace) {
            out.push((
                l.meta.namespace.clone(),
                l.meta.name.clone(),
                l.meta.labels.clone(),
                lease_json(l),
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_count_holder_changes() {
        let meta = Meta {
            name: "lock".into(),
            namespace: "default".into(),
            labels: vec![],
            owner: None,
            ..Default::default()
        };
        let j = |h: &str| {
            Json::parse(&format!(
                r#"{{"spec":{{"holderIdentity":"{h}","leaseDurationSeconds":15}}}}"#
            ))
            .unwrap()
        };
        let mut l = Lease::parse(meta.clone(), &j("a"), 1).unwrap();
        assert_eq!(l.transitions, 0);
        l.update(&j("a"));
        assert_eq!(l.transitions, 0);
        l.update(&j("b"));
        assert_eq!((l.transitions, l.holder.as_deref()), (1, Some("b")));
        assert!(lease_json(&l).contains(r#""leaseDurationSeconds":15"#));
        let mut m = meta;
        m.namespace = NODE_LEASE_NS.into();
        assert!(Lease::parse(m, &j("x"), 1).is_err());
    }
}
