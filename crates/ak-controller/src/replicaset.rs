//! `apps/v1` ReplicaSet。
//!
//! - Deployment 名下的 ReplicaSet：和 k8s 一样每个模板版本一个，名字是 `<deployment>-<pod-template-hash>`，
//!   当前模板的那个期望副本数等于 Deployment 的 `replicas`，上一个模板的那个是 0（旧 Pod 跑完就没了）。
//!   它们从 Deployment 推出来，只读；`kubectl describe deployment` 的 NewReplicaSet / OldReplicaSets、
//!   `kubectl rollout history` 和 Pod 的 `Controlled By` 都指向它们。
//! - 单独创建的 ReplicaSet：保持 `replicas` 个 Pod，可以扩缩容；改模板只影响之后新建的 Pod（和 k8s 一样）。
use crate::json::Obj;
use crate::k8s::{
    labels_json, meta_json, owned, set_counts, template_json, Deployment, PodTemplate,
};
use crate::state::{Meta, Phase, State};

pub struct RsInfo {
    pub ns: String,
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub desired: u64,
    pub current: u64,
    pub ready: u64,
    pub created: u64,
    /// metadata.uid（Deployment 名下的从 Deployment 的 uid 推出来，单独建的是它自己的）
    pub uid: String,
    pub json: String,
}

fn hash_label(t: &crate::state::Task) -> Option<&str> {
    t.meta
        .labels
        .iter()
        .find(|(k, _)| k == "pod-template-hash")
        .map(|(_, v)| v.as_str())
}

#[allow(clippy::too_many_arguments)]
fn rs_json(
    meta: &Meta,
    created: u64,
    tmpl: &PodTemplate,
    hash: Option<&str>,
    revision: Option<u64>,
    desired: u64,
    current: u64,
    ready: u64,
    stats: (u64, u64),
) -> String {
    let mut sel = tmpl.labels.clone();
    let mut tl = tmpl.labels.clone();
    if let Some(h) = hash {
        sel.push(("pod-template-hash".into(), h.into()));
        tl.push(("pod-template-hash".into(), h.into()));
    }
    let t = PodTemplate {
        labels: tl,
        spec: tmpl.spec.clone(),
        annotations: tmpl.annotations.clone(),
    };
    let mut md = crate::json::Json::parse(&meta_json(meta, created)).unwrap();
    if let Some(r) = revision {
        md.set(
            "annotations",
            crate::json::Json::Obj(vec![(
                "deployment.kubernetes.io/revision".into(),
                crate::json::Json::Str(r.to_string()),
            )]),
        );
    }
    Obj::new()
        .s("apiVersion", "apps/v1")
        .s("kind", "ReplicaSet")
        .raw("metadata", &md.to_string())
        .raw(
            "spec",
            &Obj::new()
                .n("replicas", desired)
                .raw(
                    "selector",
                    &Obj::new().raw("matchLabels", &labels_json(&sel)).finish(),
                )
                .raw("template", &template_json(&t))
                .finish(),
        )
        .raw(
            "status",
            &Obj::new()
                .n("replicas", current)
                .n("fullyLabeledReplicas", current)
                .n("readyReplicas", ready)
                .n("availableReplicas", current)
                .n("observedGeneration", 1)
                .n("completedRuns", stats.0)
                .n("failedRuns", stats.1)
                .finish(),
        )
        .finish()
}

/// Deployment 名下的 ReplicaSet 的 uid：Deployment 的 uid 加上名字（模板哈希）算出来；
/// Deployment 删掉重建了，它名下的 ReplicaSet 的 uid 也不一样。
pub fn derived_uid(deploy_uid: &str, rs_name: &str) -> String {
    crate::uid::derived(&[deploy_uid, "ReplicaSet", rs_name])
}

/// Deployment 名下的 ReplicaSet（当前模板一个；上一个模板一个，如果有）。
fn derived(s: &State, d: &Deployment) -> Vec<RsInfo> {
    let ns = &d.meta.namespace;
    let mut out = Vec::new();
    let mut versions = vec![(d.template.clone(), d.replicas, d.revision)];
    if let Some(p) = &d.previous {
        if p.hash() != d.template.hash() {
            versions.push((p.clone(), 0, d.revision.saturating_sub(1).max(1)));
        }
    }
    for (tmpl, desired, rev) in versions {
        let hash = tmpl.hash();
        let name = format!("{}-{hash}", d.meta.name);
        let mut current = 0;
        let mut ready = 0;
        let (mut ok, mut failed) = (0, 0);
        for t in owned(s, ns, "Deployment", &d.meta.name).filter(|t| hash_label(t) == Some(&hash)) {
            match t.phase {
                Phase::Succeeded => ok += 1,
                Phase::Failed => failed += 1,
                Phase::Running => {
                    current += 1;
                    ready += 1;
                }
                _ => current += 1,
            }
        }
        let mut labels = tmpl.labels.clone();
        labels.push(("pod-template-hash".into(), hash.clone()));
        let meta = Meta {
            name: name.clone(),
            namespace: ns.clone(),
            labels: labels.clone(),
            owner: Some(("Deployment".into(), d.meta.name.clone())),
            uid: derived_uid(&d.meta.uid, &name),
            owner_uid: d.meta.uid.clone(),
        };
        let json = rs_json(
            &meta,
            d.created,
            &tmpl,
            Some(&hash),
            Some(rev),
            desired,
            current,
            ready,
            (ok, failed),
        );
        out.push(RsInfo {
            ns: ns.clone(),
            name,
            labels,
            desired,
            current,
            ready,
            created: d.created,
            uid: meta.uid,
            json,
        });
    }
    out
}

/// 单独创建的 ReplicaSet。
pub fn standalone_json(s: &State, r: &Deployment) -> RsInfo {
    let mut current = 0;
    let mut ready = 0;
    for t in owned(s, &r.meta.namespace, "ReplicaSet", &r.meta.name) {
        match t.phase {
            Phase::Running => {
                current += 1;
                ready += 1;
            }
            Phase::Pending => current += 1,
            _ => {}
        }
    }
    let json = rs_json(
        &r.meta,
        r.created,
        &r.template,
        None,
        None,
        r.replicas,
        current,
        ready,
        set_counts(s, "ReplicaSet", r),
    );
    RsInfo {
        ns: r.meta.namespace.clone(),
        name: r.meta.name.clone(),
        labels: r.meta.labels.clone(),
        desired: r.replicas,
        current,
        ready,
        created: r.created,
        uid: r.meta.uid.clone(),
        json,
    }
}

pub fn all(s: &State, ns: Option<&str>) -> Vec<RsInfo> {
    let in_ns = |x: &str| ns.is_none_or(|n| n == x);
    let mut v: Vec<RsInfo> = s
        .replicasets
        .values()
        .filter(|r| in_ns(&r.meta.namespace))
        .map(|r| standalone_json(s, r))
        .collect();
    for d in s.deployments.values().filter(|d| in_ns(&d.meta.namespace)) {
        v.extend(derived(s, d));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Json;

    fn call(st: &crate::Shared, method: &str, path: &str, body: &str) -> (u16, String) {
        let r = crate::k8s_api::route(
            &crate::api::Req {
                method: method.into(),
                path: path.into(),
                body: body.into(),
                ctype: "application/merge-patch+json".into(),
                ..Default::default()
            },
            st,
        );
        (r.code, r.body)
    }

    #[test]
    fn deployment_rollout_has_two_replicasets() {
        let st = crate::new_state();
        let r = call(
            &st,
            "POST",
            "/apis/apps/v1/namespaces/default/deployments",
            r#"{"metadata":{"name":"web"},"spec":{"replicas":2,"template":{"metadata":{"labels":{"app":"web"}},"spec":{"program":"1 ."}}}}"#,
        );
        assert_eq!(r.0, 201, "{}", r.1);
        crate::k8s::reconcile(&mut st.lock().unwrap());
        let v = all(&st.lock().unwrap(), None);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].desired, v[0].current), (2, 2));
        let j = Json::parse(&v[0].json).unwrap();
        assert_eq!(
            j.at(&["metadata", "ownerReferences"])
                .unwrap()
                .arr()
                .unwrap()[0]
                .get("kind")
                .and_then(Json::str),
            Some("Deployment")
        );
        // 改模板：新旧两个 ReplicaSet
        let r = call(
            &st,
            "PUT",
            "/apis/apps/v1/namespaces/default/deployments/web",
            r#"{"metadata":{"name":"web"},"spec":{"replicas":2,"template":{"metadata":{"labels":{"app":"web"}},"spec":{"program":"2 ."}}}}"#,
        );
        assert_eq!(r.0, 200, "{}", r.1);
        crate::k8s::reconcile(&mut st.lock().unwrap());
        let v = all(&st.lock().unwrap(), None);
        assert_eq!(v.len(), 2);
        assert_eq!(v.iter().map(|r| r.desired).sum::<u64>(), 2);
        // Pod 归新的 ReplicaSet 管
        let s = st.lock().unwrap();
        let pod = s.tasks.values().last().unwrap();
        let pj = Json::parse(&crate::k8s::pod_json(pod)).unwrap();
        let owner = &pj
            .at(&["metadata", "ownerReferences"])
            .unwrap()
            .arr()
            .unwrap()[0];
        assert_eq!(owner.get("kind").and_then(Json::str), Some("ReplicaSet"));
        assert!(owner
            .get("name")
            .and_then(Json::str)
            .unwrap()
            .starts_with("web-"));
    }

    #[test]
    fn standalone_replicaset_scales() {
        let st = crate::new_state();
        let r = call(
            &st,
            "POST",
            "/apis/apps/v1/namespaces/default/replicasets",
            r#"{"metadata":{"name":"rs1"},"spec":{"replicas":3,"selector":{"matchLabels":{"a":"b"}},"template":{"metadata":{"labels":{"a":"b"}},"spec":{"program":"1 ."}}}}"#,
        );
        assert_eq!(r.0, 201, "{}", r.1);
        crate::k8s::reconcile(&mut st.lock().unwrap());
        assert_eq!(st.lock().unwrap().tasks.len(), 3);
        let r = call(
            &st,
            "PATCH",
            "/apis/apps/v1/namespaces/default/replicasets/rs1",
            r#"{"spec":{"replicas":1}}"#,
        );
        assert_eq!(r.0, 200, "{}", r.1);
        crate::k8s::reconcile(&mut st.lock().unwrap());
        assert_eq!(st.lock().unwrap().tasks.len(), 1);
        let r = call(
            &st,
            "DELETE",
            "/apis/apps/v1/namespaces/default/replicasets/rs1",
            "",
        );
        assert_eq!(r.0, 200, "{}", r.1);
        assert!(st.lock().unwrap().tasks.is_empty());
    }
}
