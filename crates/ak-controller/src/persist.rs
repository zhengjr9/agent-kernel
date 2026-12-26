//! 状态持久化：`akd --data-dir DIR` 时，控制面状态每秒检查一次，有变化就整体写进 `DIR/state.json`
//! （先写临时文件再改名，崩溃不会留下半个文件；文件权限 0600，因为里面有 Secret）。
//! 启动时读回。
//!
//! 保存的内容：Pod（规格、状态、输出）、Job、Deployment（含 revision 和上一个模板）、ConfigMap、
//! Secret、Service、Role/ClusterRole、RoleBinding/ClusterRoleBinding、AI Agent Hook，以及 id 计数器。
//! 不保存：节点（重启后内核节点会自动重连注册）、事件流、进行中的 Service 调用。
//! 重启时处于 Running 的 Pod 先保持 Running：节点重新注册时报告还在跑就接着用，没报告或宽限期内没回来才重排。
use crate::auth::{Binding, Role};
use crate::json::{self, Json, Obj};
use crate::k8s::{self, ConfigMap, Deployment, Job, PodTemplate, Secret, Service};
use crate::state::{HookReg, Meta, Phase, State, Task};
use crate::Shared;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const VERSION: u64 = 1;

pub fn meta_obj_pub(m: &Meta) -> String {
    meta_obj(m)
}

pub fn meta_from_pub(j: Option<&Json>) -> Result<Meta, String> {
    meta_from(j)
}

fn meta_obj(m: &Meta) -> String {
    let owner = match &m.owner {
        Some((k, n)) => json::str_arr(&[k.clone(), n.clone()]),
        None => "null".into(),
    };
    Obj::new()
        .s("name", &m.name)
        .s("namespace", &m.namespace)
        .raw("labels", &k8s::labels_json(&m.labels))
        .raw("owner", &owner)
        .finish()
}

fn meta_from(j: Option<&Json>) -> Result<Meta, String> {
    let j = j.ok_or("missing meta")?;
    let owner = j
        .get("owner")
        .and_then(Json::arr)
        .and_then(|a| Some((a.first()?.str()?.to_string(), a.get(1)?.str()?.to_string())));
    Ok(Meta {
        name: j.get("name").and_then(Json::str).ok_or("meta.name")?.into(),
        namespace: j.get("namespace").and_then(Json::str).unwrap_or("").into(),
        labels: k8s::labels_of(j.get("labels")),
        owner,
    })
}

fn kv_obj(data: &[(String, String)]) -> String {
    let mut o = Obj::new();
    for (k, v) in data {
        o = o.s(k, v);
    }
    o.finish()
}

fn kv_from(j: Option<&Json>) -> Vec<(String, String)> {
    k8s::labels_of(j)
}

fn u(j: &Json, k: &str) -> u64 {
    j.get(k).and_then(Json::u64).unwrap_or(0)
}

fn opt_u(j: &Json, k: &str) -> Option<u64> {
    j.get(k).and_then(Json::u64)
}

fn opt_num(v: Option<u64>) -> String {
    v.map(|x| x.to_string()).unwrap_or("null".into())
}

fn template_from(j: Option<&Json>) -> Result<PodTemplate, String> {
    k8s::template_from(j.ok_or("missing template")?)
}

/// 把状态序列化成 JSON 文本。
pub fn snapshot(s: &State) -> String {
    let pods = json::arr(s.tasks.values().map(|t| {
        Obj::new()
            .n("id", t.id)
            .raw("meta", &meta_obj(&t.meta))
            .raw("spec", &k8s::spec_json(&t.spec))
            .s("phase", t.phase.name())
            .opt_s("node", t.node.as_deref())
            .n("attempts", t.attempts)
            .s("output", &t.output)
            .n("fuel_used", t.fuel_used)
            .s("reason", &t.reason)
            .n("created", t.created)
            .raw("finished", &opt_num(t.finished))
            .raw("started", &opt_num(t.started))
            .opt_s("host_ip", t.host_ip.as_deref())
            .opt_s("pod_ip", t.pod_ip.as_deref())
            .n("served", t.served)
            .n("serve_errors", t.serve_errors)
            .n("denied", t.denied)
            .finish()
    }));
    let jobs = json::arr(s.jobs.values().map(|j| {
        Obj::new()
            .raw("meta", &meta_obj(&j.meta))
            .raw("template", &k8s::template_json(&j.template))
            .n("completions", j.completions)
            .n("parallelism", j.parallelism)
            .n("backoff_limit", j.backoff_limit)
            .n("created", j.created)
            .n("seq", j.seq)
            .opt_s("condition", j.condition)
            .raw("completion_time", &opt_num(j.completion_time))
            .finish()
    }));
    let set_json = |d: &Deployment| {
        Obj::new()
            .raw("meta", &meta_obj(&d.meta))
            .raw("template", &k8s::template_json(&d.template))
            .raw(
                "previous",
                &d.previous
                    .as_ref()
                    .map(k8s::template_json)
                    .unwrap_or("null".into()),
            )
            .n("replicas", d.replicas)
            .n("created", d.created)
            .n("seq", d.seq)
            .n("revision", d.revision)
            .n("gc_succeeded", d.gc_succeeded)
            .n("gc_failed", d.gc_failed)
            .raw(
                "spec_strategy",
                &format!(
                    r#"{{"strategy":{},"minReadySeconds":{},"progressDeadlineSeconds":{}}}"#,
                    d.strategy.json(),
                    d.strategy.min_ready,
                    d.strategy.progress_deadline
                ),
            )
            .b("paused", d.paused)
            .raw(
                "pending",
                &d.pending
                    .as_ref()
                    .map(k8s::template_json)
                    .unwrap_or("null".into()),
            )
            .finish()
    };
    let deps = json::arr(s.deployments.values().map(set_json));
    let rss = json::arr(s.replicasets.values().map(set_json));
    let (crds, custom) = crate::crd::persist_json(s);
    let ingresses = json::arr(s.ingresses.values().map(|i| {
        Obj::new()
            .raw("meta", &meta_obj(&i.meta))
            .raw("spec", &i.spec)
            .n("created", i.created)
            .finish()
    }));
    let netpols = json::arr(s.netpols.values().map(|p| {
        Obj::new()
            .raw("meta", &meta_obj(&p.meta))
            .raw("spec", &p.spec)
            .n("created", p.created)
            .finish()
    }));
    let pod_index = {
        let mut o = Obj::new();
        for (k, v) in &s.pod_index {
            o = o.n(k, *v);
        }
        o.finish()
    };
    let leases = json::arr(s.leases.values().map(|l| {
        Obj::new()
            .raw("meta", &meta_obj(&l.meta))
            .opt_s("holder", l.holder.as_deref())
            .opt_s("acquire", l.acquire.as_deref())
            .opt_s("renew", l.renew.as_deref())
            .raw("duration", &opt_num(l.duration))
            .n("transitions", l.transitions)
            .n("created", l.created)
            .finish()
    }));
    let cms = json::arr(s.configmaps.values().map(|c| {
        Obj::new()
            .raw("meta", &meta_obj(&c.meta))
            .raw("data", &kv_obj(&c.data))
            .n("created", c.created)
            .finish()
    }));
    let secrets = json::arr(s.secrets.values().map(|c| {
        // 明文用 base64 存，避免文件里出现可读的密钥（这不是加密，文件本身是 0600）
        let enc: Vec<(String, String)> = c
            .data
            .iter()
            .map(|(k, v)| (k.clone(), json::b64_encode(v.as_bytes())))
            .collect();
        Obj::new()
            .raw("meta", &meta_obj(&c.meta))
            .s("type", &c.kind)
            .raw("data", &kv_obj(&enc))
            .n("created", c.created)
            .finish()
    }));
    let svcs = json::arr(s.services.values().map(|v| {
        Obj::new()
            .raw("meta", &meta_obj(&v.meta))
            .raw("selector", &kv_obj(&v.selector))
            .s("cluster_ip", v.cluster_ip.as_deref().unwrap_or("None"))
            .raw(
                "external_name",
                &v.external_name
                    .as_deref()
                    .map(json::esc)
                    .unwrap_or("null".into()),
            )
            .raw("ports", &crate::k8s::service_ports_json(&v.ports))
            .b("node_port", v.node_port)
            .n("created", v.created)
            .n("seq", v.seq)
            .n("calls_ok", v.calls_ok)
            .n("calls_failed", v.calls_failed)
            .finish()
    }));
    let roles = json::arr(s.roles.values().map(|r| {
        Obj::new()
            .raw("meta", &meta_obj(&r.meta))
            .raw("rules", &crate::auth::rules_json(&r.rules))
            .n("created", r.created)
            .finish()
    }));
    let bindings = json::arr(s.bindings.values().map(|b| {
        Obj::new()
            .raw("meta", &meta_obj(&b.meta))
            .raw(
                "roleRef",
                &Obj::new()
                    .s("kind", &b.role_kind)
                    .s("name", &b.role_name)
                    .finish(),
            )
            .raw(
                "subjects",
                &json::arr(
                    b.subjects
                        .iter()
                        .map(|(k, n)| Obj::new().s("kind", k).s("name", n).finish()),
                ),
            )
            .n("created", b.created)
            .finish()
    }));
    let hooks = json::arr(s.hooks.values().map(|h| {
        Obj::new()
            .n("id", h.id)
            .s("point", &h.point)
            .s("owner", &h.owner)
            .raw("caps", &json::str_arr(&h.caps))
            .s("src", &h.src)
            .finish()
    }));
    let dss = json::arr(s.daemonsets.values().map(|d| {
        Obj::new()
            .raw("meta", &meta_obj(&d.meta))
            .raw("template", &k8s::template_json(&d.template))
            .n("created", d.created)
            .n("seq", d.seq)
            .n("gc_succeeded", d.gc_succeeded)
            .n("gc_failed", d.gc_failed)
            .raw(
                "spec_extra",
                &format!(
                    r#"{{"updateStrategy":{},"revisionHistoryLimit":{}}}"#,
                    d.rollout_strategy_json(),
                    d.rollout.history
                ),
            )
            .n("generation", d.generation)
            .finish()
    }));
    let stss = json::arr(s.statefulsets.values().map(|d| {
        let map = |m: &std::collections::BTreeMap<u64, String>| {
            m.iter()
                .fold(Obj::new(), |o, (k, v)| o.s(&k.to_string(), v))
                .finish()
        };
        let runs = d
            .runs
            .iter()
            .fold(Obj::new(), |o, (k, v)| o.n(&k.to_string(), *v))
            .finish();
        Obj::new()
            .raw("meta", &meta_obj(&d.meta))
            .raw("template", &k8s::template_json(&d.template))
            .raw("claims", &json::arr(d.claims.iter().map(|c| c.to_string())))
            .n("replicas", d.replicas)
            .n("created", d.created)
            .raw("sticky", &map(&d.sticky))
            .raw("runs", &runs)
            .n("gc_succeeded", d.gc_succeeded)
            .n("gc_failed", d.gc_failed)
            .raw("spec_extra", &d.spec_extra_json())
            .n("generation", d.generation)
            .s("current_rev", &d.current_rev)
            .finish()
    }));
    let cjs = json::arr(s.cronjobs.values().map(|c| {
        Obj::new()
            .raw("meta", &meta_obj(&c.meta))
            .raw("spec", &c.spec_json())
            .n("created", c.created)
            .n("seq", c.seq)
            .raw("last_schedule", &opt_num(c.last_schedule))
            .n("skipped", c.skipped)
            .finish()
    }));
    let sas = json::arr(s.serviceaccounts.values().map(|a| {
        Obj::new()
            .raw("meta", &meta_obj(&a.meta))
            .n("created", a.created)
            .n("uid", a.uid)
            .raw(
                "automount",
                match a.automount {
                    Some(true) => "true",
                    Some(false) => "false",
                    None => "null",
                },
            )
            .finish()
    }));
    let classes = json::arr(s.storage_classes.values().map(|c| {
        Obj::new()
            .s("name", &c.name)
            .raw("labels", &kv_obj(&c.labels))
            .s("provisioner", &c.provisioner)
            .s("reclaim", &c.reclaim)
            .b("default", c.default)
            .n("created", c.created)
            .s("binding_mode", &c.binding_mode)
            .finish()
    }));
    let pvs = json::arr(s.pvs.values().map(|p| {
        let files = json::arr(p.files.iter().map(|(k, v)| {
            Obj::new()
                .s("path", k)
                .s("data", &json::b64_encode(v))
                .finish()
        }));
        let mut o = Obj::new()
            .s("name", &p.name)
            .raw("labels", &kv_obj(&p.labels))
            .n("capacity", p.capacity)
            .raw("modes", &json::str_arr(&p.access_modes))
            .s("reclaim", &p.reclaim)
            .s("class", &p.class)
            .s("phase", &p.phase)
            .n("created", p.created)
            .raw("files", &files)
            .opt_s("local", p.local.as_deref())
            .opt_s("node", p.node.as_deref());
        if let Some((ns, n)) = &p.claim {
            o = o.s("claim_ns", ns).s("claim", n);
        }
        o.finish()
    }));
    let pvcs = json::arr(s.pvcs.values().map(|c| {
        Obj::new()
            .raw("meta", &meta_obj(&c.meta))
            .n("request", c.request)
            .raw("modes", &json::str_arr(&c.access_modes))
            .opt_s("class", c.class.as_deref())
            .opt_s("volume", c.volume.as_deref())
            .n("created", c.created)
            .n("uid", c.uid)
            .b("deleting", c.deleting)
            .opt_s("selected_node", c.selected_node.as_deref())
            .finish()
    }));
    let anns = json::arr(s.annotations.iter().map(|((k, ns, n), a)| {
        Obj::new()
            .s("kind", k)
            .s("namespace", ns)
            .s("name", n)
            .raw("annotations", &kv_obj(a))
            .finish()
    }));
    let managed = json::arr(s.managed.iter().map(|((k, ns, n), e)| {
        Obj::new()
            .s("kind", k)
            .s("namespace", ns)
            .s("name", n)
            .raw("fields", &crate::ssa::persist_json(e).to_string())
            .finish()
    }));
    Obj::new()
        .n("version", VERSION)
        .raw("priorityclasses", &crate::priority::persist_json(s))
        .raw("pdbs", &crate::pdb::persist_json(s))
        .raw("csrs", &crate::certs::persist_json(s))
        .raw(
            "nodeusers",
            &crate::json::arr(s.node_users.iter().map(|(n, u)| {
                Obj::new()
                    .s("name", n)
                    .raw("labels", &kv_obj(&u.labels))
                    .raw("taints", &crate::placement::taints_json_full(&u.taints))
                    .b("unschedulable", u.unschedulable)
                    .raw(
                        "extended",
                        &kv_obj(
                            &u.extended
                                .iter()
                                .map(|(k, v)| (k.clone(), v.to_string()))
                                .collect::<Vec<_>>(),
                        ),
                    )
                    .finish()
            })),
        )
        .raw("managed", &managed)
        .n("next_task", s.next_task)
        .n("next_hook", s.next_hook)
        .raw("pods", &pods)
        .raw("jobs", &jobs)
        .raw("deployments", &deps)
        .raw("replicasets", &rss)
        .raw("leases", &leases)
        .raw(
            "namespaces",
            &json::arr(s.namespaces.iter().map(|(n, x)| {
                Obj::new()
                    .s("name", n)
                    .raw("labels", &kv_obj(&x.labels))
                    .n("created", x.created)
                    .finish()
            })),
        )
        .raw("networkpolicies", &netpols)
        .raw("ingresses", &ingresses)
        .raw("crds", &crds)
        .raw("revisions", &crate::revision::persist_json(s))
        .raw("custom", &custom)
        .n("next_custom_uid", s.next_custom_uid)
        .raw("resourcequotas", &crate::quota::quotas_json(s))
        .raw("limitranges", &crate::quota::limitranges_json(s))
        .raw("pod_index", &pod_index)
        .raw("daemonsets", &dss)
        .raw("statefulsets", &stss)
        .raw("cronjobs", &cjs)
        .raw("annotations", &anns)
        .raw("serviceaccounts", &sas)
        .raw("storageclasses", &classes)
        .b("local_class_added", s.local_class_added)
        .raw("persistentvolumes", &pvs)
        .raw("persistentvolumeclaims", &pvcs)
        .n("next_pvc_uid", s.next_pvc_uid)
        .n("next_sa_uid", s.next_sa_uid)
        .s("sa_key", &ak_proto::hex_encode(&s.sa_key))
        .s("sa_jwt_key", &ak_proto::hex_encode(&s.sa_jwt_key))
        .raw("configmaps", &cms)
        .raw("secrets", &secrets)
        .raw("services", &svcs)
        .raw("roles", &roles)
        .raw("bindings", &bindings)
        .raw("hooks", &hooks)
        .finish()
}

fn items<'a>(j: &'a Json, k: &str) -> &'a [Json] {
    j.get(k).and_then(Json::arr).unwrap_or(&[])
}

fn phase(s: &str) -> Phase {
    match s {
        "Succeeded" => Phase::Succeeded,
        "Failed" => Phase::Failed,
        // Running 的 Pod 先保持 Running：节点重新注册时报告它还在跑就接着用，没报告或者宽限期内
        // 节点没回来才重排（见 State::adopt_running），免得同一个 Pod 两处在跑
        "Running" => Phase::Running,
        _ => Phase::Pending,
    }
}

/// 从 JSON 文本恢复状态（覆盖现有对象，节点和事件保持不变）。
pub fn restore(s: &mut State, text: &str) -> Result<(), String> {
    let j = Json::parse(text)?;
    if j.get("version").and_then(Json::u64) != Some(VERSION) {
        return Err("unsupported state file version".into());
    }
    s.next_task = u(&j, "next_task");
    s.next_hook = u(&j, "next_hook");
    for p in items(&j, "pods") {
        let id = u(p, "id");
        let ph = phase(p.get("phase").and_then(Json::str).unwrap_or(""));
        s.tasks.insert(
            id,
            Task {
                id,
                meta: meta_from(p.get("meta"))?,
                spec: k8s::parse_pod_spec(p.get("spec").ok_or("pod spec")?)?,
                phase: ph,
                node: if ph.finished() || ph == Phase::Running {
                    p.get("node").and_then(Json::str).map(String::from)
                } else {
                    None
                },
                attempts: u(p, "attempts") as u32,
                output: p.get("output").and_then(Json::str).unwrap_or("").into(),
                fuel_used: u(p, "fuel_used"),
                reason: p.get("reason").and_then(Json::str).unwrap_or("").into(),
                created: u(p, "created"),
                finished: opt_u(p, "finished"),
                started: opt_u(p, "started"),
                host_ip: p.get("host_ip").and_then(Json::str).map(String::from),
                pod_ip: p.get("pod_ip").and_then(Json::str).map(String::from),
                served: u(p, "served"),
                serve_errors: u(p, "serve_errors"),
                denied: u(p, "denied"),
                policy_sent: None,
                adopt_by: (ph == Phase::Running)
                    .then(|| std::time::Instant::now() + crate::state::ADOPT_GRACE),
                sched_event_at: None,
                nominated: None,
            },
        );
        s.next_task = s.next_task.max(id);
    }
    for x in items(&j, "jobs") {
        let meta = meta_from(x.get("meta"))?;
        let cond = match x.get("condition").and_then(Json::str) {
            Some("Complete") => Some("Complete"),
            Some("Failed") => Some("Failed"),
            _ => None,
        };
        let key = (meta.namespace.clone(), meta.name.clone());
        s.jobs.insert(
            key,
            Job {
                meta,
                template: template_from(x.get("template"))?,
                completions: u(x, "completions").max(1),
                parallelism: u(x, "parallelism").max(1),
                backoff_limit: u(x, "backoff_limit"),
                created: u(x, "created"),
                seq: u(x, "seq"),
                succeeded: 0,
                failed: 0,
                active: 0,
                condition: cond,
                completion_time: opt_u(x, "completion_time"),
            },
        );
    }
    for (list, rs) in [("deployments", false), ("replicasets", true)] {
        for x in items(&j, list) {
            let meta = meta_from(x.get("meta"))?;
            let previous = match x.get("previous") {
                Some(Json::Null) | None => None,
                Some(p) => Some(k8s::template_from(p)?),
            };
            let key = (meta.namespace.clone(), meta.name.clone());
            let map = if rs {
                &mut s.replicasets
            } else {
                &mut s.deployments
            };
            map.insert(
                key,
                Deployment {
                    meta,
                    template: template_from(x.get("template"))?,
                    replicas: u(x, "replicas"),
                    created: u(x, "created"),
                    seq: u(x, "seq"),
                    revision: u(x, "revision").max(1),
                    previous,
                    active: 0,
                    running: 0,
                    updated: 0,
                    gc_succeeded: u(x, "gc_succeeded"),
                    gc_failed: u(x, "gc_failed"),
                    strategy: crate::k8s::Strategy::parse(x.get("spec_strategy"))
                        .unwrap_or_default(),
                    available: 0,
                    observed: 0,
                    paused: x.get("paused").and_then(Json::bool).unwrap_or(false),
                    pending: match x.get("pending") {
                        Some(Json::Null) | None => None,
                        p => Some(template_from(p)?),
                    },
                    progress: (0, 0, 0, 0),
                    deadline_exceeded: false,
                },
            );
        }
    }
    for x in items(&j, "networkpolicies") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let wrapped = Json::Obj(vec![(
            "spec".into(),
            x.get("spec").cloned().unwrap_or(Json::Null),
        )]);
        s.netpols.insert(
            key,
            crate::netpol::NetworkPolicy::parse(meta, &wrapped, u(x, "created"))?,
        );
    }
    crate::crd::restore(s, &j)?;
    crate::revision::restore(s, &j)?;
    for x in items(&j, "ingresses") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let wrapped = Json::Obj(vec![(
            "spec".into(),
            x.get("spec").cloned().unwrap_or(Json::Null),
        )]);
        s.ingresses.insert(
            key,
            crate::ingress::Ingress::parse(meta, &wrapped, u(x, "created"))?,
        );
    }
    if let Some(Json::Obj(m)) = j.get("pod_index") {
        for (k, v) in m {
            if let Some(n) = v.u64() {
                s.pod_index.insert(k.clone(), n as u32);
            }
        }
    }
    for x in items(&j, "resourcequotas") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let body = Obj::new()
            .raw(
                "spec",
                &match x.get("spec") {
                    Some(sp) => sp.to_string(),
                    None => Obj::new()
                        .raw(
                            "hard",
                            &x.get("hard").map(|h| h.to_string()).unwrap_or("{}".into()),
                        )
                        .finish(),
                },
            )
            .finish();
        let q = crate::quota::ResourceQuota::parse(meta, &Json::parse(&body)?, u(x, "created"))?;
        s.quotas.insert(key, q);
    }
    for x in items(&j, "limitranges") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let body = Obj::new()
            .raw(
                "spec",
                &x.get("spec").map(|h| h.to_string()).unwrap_or("{}".into()),
            )
            .finish();
        let l = crate::quota::LimitRange::parse(meta, &Json::parse(&body)?, u(x, "created"))?;
        s.limitranges.insert(key, l);
    }
    for x in items(&j, "namespaces") {
        if let Some(n) = x.get("name").and_then(Json::str) {
            s.namespaces.insert(
                n.to_string(),
                crate::state::NamespaceObj {
                    labels: kv_from(x.get("labels")),
                    created: u(x, "created"),
                },
            );
        }
    }
    crate::netpol::sync_ns_labels(s);
    for x in items(&j, "leases") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let st = |k: &str| x.get(k).and_then(Json::str).map(String::from);
        s.leases.insert(
            key,
            crate::lease::Lease {
                meta,
                holder: st("holder"),
                acquire: st("acquire"),
                renew: st("renew"),
                duration: opt_u(x, "duration"),
                transitions: u(x, "transitions"),
                created: u(x, "created"),
            },
        );
    }
    for x in items(&j, "configmaps") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        s.configmaps.insert(
            key,
            ConfigMap {
                meta,
                data: kv_from(x.get("data")),
                created: u(x, "created"),
            },
        );
    }
    for x in items(&j, "secrets") {
        let meta = meta_from(x.get("meta"))?;
        let mut data = Vec::new();
        for (k, v) in kv_from(x.get("data")) {
            let raw = json::b64_decode(&v).ok_or("secret data")?;
            data.push((k, String::from_utf8(raw).map_err(|_| "secret utf-8")?));
        }
        let key = (meta.namespace.clone(), meta.name.clone());
        s.secrets.insert(
            key,
            Secret {
                meta,
                kind: x.get("type").and_then(Json::str).unwrap_or("Opaque").into(),
                data,
                created: u(x, "created"),
            },
        );
    }
    for x in items(&j, "daemonsets") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let mut spec = vec![(
            "template".into(),
            x.get("template").cloned().ok_or("missing template")?,
        )];
        if let Some(Json::Obj(extra)) = x.get("spec_extra") {
            spec.extend(extra.iter().cloned());
        }
        let manifest = Json::Obj(vec![("spec".into(), Json::Obj(spec))]);
        let mut d = crate::workloads::DaemonSet::parse(meta, &manifest, u(x, "created"))?;
        d.generation = u(x, "generation").max(1);
        d.seq = u(x, "seq");
        d.gc_succeeded = u(x, "gc_succeeded");
        d.gc_failed = u(x, "gc_failed");
        s.daemonsets.insert(key, d);
    }
    for x in items(&j, "statefulsets") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let manifest = Json::Obj(vec![(
            "spec".into(),
            Json::Obj(
                vec![
                    (
                        "template".into(),
                        x.get("template").cloned().ok_or("missing template")?,
                    ),
                    ("replicas".into(), Json::Num(u(x, "replicas") as f64)),
                    (
                        "volumeClaimTemplates".into(),
                        x.get("claims").cloned().unwrap_or(Json::Arr(vec![])),
                    ),
                ]
                .into_iter()
                .chain(match x.get("spec_extra") {
                    Some(Json::Obj(extra)) => extra.clone(),
                    _ => vec![],
                })
                .collect(),
            ),
        )]);
        let mut d = crate::workloads::StatefulSet::parse(meta, &manifest, u(x, "created"))?;
        d.generation = u(x, "generation").max(1);
        d.current_rev = x
            .get("current_rev")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string();
        if let Some(Json::Obj(m)) = x.get("sticky") {
            for (k, v) in m {
                if let (Ok(i), Some(n)) = (k.parse::<u64>(), v.str()) {
                    d.sticky.insert(i, n.into());
                }
            }
        }
        if let Some(Json::Obj(m)) = x.get("runs") {
            for (k, v) in m {
                if let (Ok(i), Some(n)) = (k.parse::<u64>(), v.u64()) {
                    d.runs.insert(i, n);
                }
            }
        }
        d.gc_succeeded = u(x, "gc_succeeded");
        d.gc_failed = u(x, "gc_failed");
        s.statefulsets.insert(key, d);
    }
    for x in items(&j, "cronjobs") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        let manifest = Json::Obj(vec![(
            "spec".into(),
            x.get("spec").cloned().ok_or("missing spec")?,
        )]);
        let mut c = crate::workloads::CronJob::parse(meta, &manifest, u(x, "created"))?;
        c.seq = u(x, "seq");
        c.last_schedule = opt_u(x, "last_schedule");
        c.skipped = u(x, "skipped");
        s.cronjobs.insert(key, c);
    }
    let strs = |x: &Json, k: &str| -> Vec<String> {
        x.get(k)
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|v| v.str().map(String::from))
            .collect()
    };
    let st = |x: &Json, k: &str| x.get(k).and_then(Json::str).unwrap_or("").to_string();
    for x in items(&j, "storageclasses") {
        let c = crate::storage::StorageClass {
            name: st(x, "name"),
            labels: kv_from(x.get("labels")),
            provisioner: st(x, "provisioner"),
            reclaim: st(x, "reclaim"),
            default: x.get("default").and_then(Json::bool).unwrap_or(false),
            created: u(x, "created"),
            binding_mode: x
                .get("binding_mode")
                .and_then(Json::str)
                .unwrap_or("Immediate")
                .into(),
        };
        s.storage_classes.insert(c.name.clone(), c);
    }
    for x in items(&j, "persistentvolumes") {
        let mut files = std::collections::BTreeMap::new();
        for f in items(x, "files") {
            files.insert(
                st(f, "path"),
                json::b64_decode(&st(f, "data")).ok_or("bad volume data")?,
            );
        }
        let claim = x
            .get("claim")
            .and_then(Json::str)
            .map(|c| (st(x, "claim_ns"), c.to_string()));
        let p = crate::storage::Pv {
            name: st(x, "name"),
            labels: kv_from(x.get("labels")),
            capacity: u(x, "capacity"),
            access_modes: strs(x, "modes"),
            reclaim: st(x, "reclaim"),
            class: st(x, "class"),
            claim,
            phase: st(x, "phase"),
            created: u(x, "created"),
            files,
            local: x.get("local").and_then(Json::str).map(String::from),
            node: x.get("node").and_then(Json::str).map(String::from),
        };
        s.pvs.insert(p.name.clone(), p);
    }
    for x in items(&j, "persistentvolumeclaims") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        s.pvcs.insert(
            key,
            crate::storage::Pvc {
                meta,
                request: u(x, "request"),
                access_modes: strs(x, "modes"),
                class: x.get("class").and_then(Json::str).map(String::from),
                volume: x.get("volume").and_then(Json::str).map(String::from),
                created: u(x, "created"),
                uid: u(x, "uid"),
                deleting: x.get("deleting").and_then(Json::bool).unwrap_or(false),
                selected_node: x.get("selected_node").and_then(Json::str).map(String::from),
            },
        );
    }
    s.next_pvc_uid = u(&j, "next_pvc_uid");
    s.local_class_added = j
        .get("local_class_added")
        .and_then(Json::bool)
        .unwrap_or(false);
    for x in items(&j, "serviceaccounts") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        s.serviceaccounts.insert(
            key,
            crate::serviceaccount::ServiceAccount {
                meta,
                created: u(x, "created"),
                uid: u(x, "uid"),
                automount: x.get("automount").and_then(Json::bool),
            },
        );
    }
    s.next_sa_uid = u(&j, "next_sa_uid");
    s.sa_jwt_key = j
        .get("sa_jwt_key")
        .and_then(Json::str)
        .and_then(ak_proto::hex_decode)
        .unwrap_or_default();
    s.sa_key = j
        .get("sa_key")
        .and_then(Json::str)
        .and_then(ak_proto::hex_decode)
        .unwrap_or_default();
    crate::priority::restore(s, &j)?;
    crate::pdb::restore(s, &j)?;
    crate::certs::restore(s, &j)?;
    for x in items(&j, "nodeusers") {
        let name = x.get("name").and_then(Json::str).unwrap_or("").to_string();
        let taints = crate::placement::parse_taints(x.get("taints"), &[], 0)?
            .into_iter()
            .zip(x.get("taints").and_then(Json::arr).unwrap_or(&[]))
            .map(|(mut t, j)| {
                t.added = j.get("added").and_then(Json::u64).unwrap_or(0);
                t
            })
            .collect();
        let u = crate::placement::NodeUser {
            labels: kv_from(x.get("labels")),
            annotations: Vec::new(),
            taints,
            unschedulable: x.get("unschedulable").and_then(Json::bool).unwrap_or(false),
            extended: kv_from(x.get("extended"))
                .into_iter()
                .filter_map(|(k, v)| Some((k, v.parse().ok()?)))
                .collect(),
        };
        if let Some(n) = s.nodes.get_mut(&name) {
            n.user = u.clone();
        }
        s.node_users.insert(name, u);
    }
    for x in items(&j, "managed") {
        let g = |k: &str| x.get(k).and_then(Json::str).unwrap_or("").to_string();
        let e = crate::ssa::entries_from(x.get("fields"));
        if !e.is_empty() {
            s.managed.insert((g("kind"), g("namespace"), g("name")), e);
        }
    }
    for x in items(&j, "annotations") {
        let g = |k: &str| x.get(k).and_then(Json::str).unwrap_or("").to_string();
        s.annotations.insert(
            (g("kind"), g("namespace"), g("name")),
            kv_from(x.get("annotations")),
        );
    }
    for x in items(&j, "services") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        s.services.insert(
            key,
            Service {
                meta,
                selector: kv_from(x.get("selector")),
                external_name: x.get("external_name").and_then(Json::str).map(String::from),
                cluster_ip: match x.get("cluster_ip").and_then(Json::str) {
                    Some("None") => None,
                    _ if x.get("external_name").and_then(Json::str).is_some() => None,
                    Some(ip) => Some(ip.to_string()),
                    // 早期的快照没有 ClusterIP：读进来时补分配
                    None => Some(crate::k8s::allocate_cluster_ip(&s, None)?),
                },
                ports: crate::k8s::parse_service_ports(&Json::Obj(vec![(
                    "spec".into(),
                    Json::Obj(vec![(
                        "ports".into(),
                        x.get("ports").cloned().unwrap_or(Json::Arr(vec![])),
                    )]),
                )]))?,
                node_port: x.get("node_port").and_then(Json::bool).unwrap_or(false),
                created: u(x, "created"),
                seq: u(x, "seq"),
                calls_ok: u(x, "calls_ok"),
                calls_failed: u(x, "calls_failed"),
            },
        );
    }
    for x in items(&j, "roles") {
        let meta = meta_from(x.get("meta"))?;
        let key = (meta.namespace.clone(), meta.name.clone());
        s.roles.insert(
            key,
            Role {
                meta,
                rules: crate::auth::parse_rules(x)?,
                created: u(x, "created"),
            },
        );
    }
    for x in items(&j, "bindings") {
        let meta = meta_from(x.get("meta"))?;
        let rr = x.get("roleRef").ok_or("roleRef")?;
        let subjects = items(x, "subjects")
            .iter()
            .filter_map(|sj| {
                Some((
                    sj.get("kind")?.str()?.to_string(),
                    sj.get("name")?.str()?.to_string(),
                ))
            })
            .collect();
        let key = (meta.namespace.clone(), meta.name.clone());
        s.bindings.insert(
            key,
            Binding {
                meta,
                role_kind: rr
                    .get("kind")
                    .and_then(Json::str)
                    .unwrap_or("ClusterRole")
                    .into(),
                role_name: rr.get("name").and_then(Json::str).unwrap_or("").into(),
                subjects,
                created: u(x, "created"),
            },
        );
    }
    for h in items(&j, "hooks") {
        let id = u(h, "id");
        s.hooks.insert(
            id,
            HookReg {
                id,
                point: h.get("point").and_then(Json::str).unwrap_or("").into(),
                owner: h.get("owner").and_then(Json::str).unwrap_or("").into(),
                caps: h
                    .get("caps")
                    .and_then(Json::arr)
                    .map(|a| a.iter().filter_map(|c| c.str().map(String::from)).collect())
                    .unwrap_or_default(),
                src: h.get("src").and_then(Json::str).unwrap_or("").into(),
                installed: BTreeMap::new(),
            },
        );
        s.next_hook = s.next_hook.max(id);
    }
    Ok(())
}

pub fn state_file(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

/// 启动时调用：有状态文件就读回来。
pub fn load(st: &Shared, dir: &Path) -> Result<bool, String> {
    let f = state_file(dir);
    if !f.exists() {
        return Ok(false);
    }
    let text = std::fs::read_to_string(&f).map_err(|e| format!("read {}: {e}", f.display()))?;
    restore(&mut st.lock().unwrap(), &text)?;
    Ok(true)
}

fn write_atomic(dir: &Path, text: &str) -> std::io::Result<()> {
    let tmp = dir.join("state.json.tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, state_file(dir))
}

/// 后台线程：每秒检查一次，有变化就写盘。
pub fn run(st: Shared, dir: PathBuf) {
    let mut last = String::new();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let snap = snapshot(&st.lock().unwrap());
        if snap != last {
            match write_atomic(&dir, &snap) {
                Ok(()) => last = snap,
                Err(e) => eprintln!("[persist] write {}: {e}", state_file(&dir).display()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Req;
    use std::collections::HashMap;

    fn post(st: &Shared, path: &str, body: &str) {
        let r = crate::k8s_api::route(
            &Req {
                method: "POST".into(),
                path: path.into(),
                query: HashMap::new(),
                body: body.into(),
                auth: None,
                user: None,
                ..Default::default()
            },
            st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
    }

    #[test]
    fn roundtrip() {
        let st = crate::new_state();
        post(
            &st,
            "/api/v1/namespaces/default/configmaps",
            r#"{"metadata":{"name":"c"},"data":{"a":"1"}}"#,
        );
        post(
            &st,
            "/api/v1/namespaces/default/secrets",
            r#"{"metadata":{"name":"s"},"stringData":{"k":"v"}}"#,
        );
        post(
            &st,
            "/api/v1/namespaces/default/services",
            r#"{"metadata":{"name":"svc"},"spec":{"selector":{"app":"x"}}}"#,
        );
        post(
            &st,
            "/apis/apps/v1/namespaces/default/deployments",
            r#"{"metadata":{"name":"d"},"spec":{"replicas":2,"template":{"metadata":{"labels":{"app":"x"}},"spec":{"program":"1 .","env":[{"name":"A","value":"b"}]}}}}"#,
        );
        post(
            &st,
            "/apis/batch/v1/namespaces/default/jobs",
            r#"{"metadata":{"name":"j"},"spec":{"completions":2,"template":{"spec":{"program":"2 ."}}}}"#,
        );
        post(
            &st,
            "/apis/apps/v1/namespaces/default/statefulsets",
            r#"{"metadata":{"name":"ss"},"spec":{"replicas":2,"template":{"spec":{"program":"3 .","volumeMounts":[{"name":"data","mountPath":"/data"}]}},"volumeClaimTemplates":[{"metadata":{"name":"data"},"spec":{"resources":{"requests":{"storage":"1Mi"}}}}]}}"#,
        );
        post(
            &st,
            "/apis/apps/v1/namespaces/default/daemonsets",
            r#"{"metadata":{"name":"ds"},"spec":{"template":{"spec":{"program":"4 ."}}}}"#,
        );
        post(
            &st,
            "/apis/batch/v1/namespaces/default/cronjobs",
            r#"{"metadata":{"name":"cj"},"spec":{"schedule":"*/5 * * * *","concurrencyPolicy":"Forbid","jobTemplate":{"spec":{"template":{"spec":{"program":"5 ."}}}}}}"#,
        );
        post(
            &st,
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings",
            r#"{"metadata":{"name":"b"},"roleRef":{"kind":"ClusterRole","name":"view"},"subjects":[{"kind":"User","name":"bob"}]}"#,
        );
        {
            let mut s = st.lock().unwrap();
            crate::auth::bootstrap(&mut s);
            s.add_hook("task.exit", "audit", vec![], "drop drop drop".into());
            k8s::reconcile(&mut s);
        }
        let r = crate::k8s_api::route(
            &Req {
                method: "PATCH".into(),
                path: "/apis/batch/v1/namespaces/default/cronjobs/cj".into(),
                body: r#"{"spec":{"suspend":true}}"#.into(),
                ..Default::default()
            },
            &st,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        {
            // 卷里的文件要跟着状态一起保存
            let mut s = st.lock().unwrap();
            let id = s.find_pod("default", "ss-0").unwrap();
            crate::storage::file_op(&mut s, id, "write", "/data/x", "kept").unwrap();
        }
        let snap = snapshot(&st.lock().unwrap());
        let st2 = crate::new_state();
        restore(&mut st2.lock().unwrap(), &snap).unwrap();
        // 再序列化一次应当完全一致
        assert_eq!(snapshot(&st2.lock().unwrap()), snap);
        let s2 = st2.lock().unwrap();
        assert_eq!(s2.secrets[&("default".into(), "s".into())].data[0].1, "v");
        assert_eq!(s2.deployments[&("default".into(), "d".into())].replicas, 2);
        assert!(s2
            .roles
            .contains_key(&(String::new(), "cluster-admin".into())));
        assert_eq!(s2.hooks.len(), 1);
        assert_eq!(
            s2.statefulsets[&("default".into(), "ss".into())].replicas,
            2
        );
        assert!(s2.daemonsets.contains_key(&("default".into(), "ds".into())));
        let cj = &s2.cronjobs[&("default".into(), "cj".into())];
        assert_eq!(cj.schedule_src, "*/5 * * * *");
        assert_eq!(cj.concurrency, crate::workloads::Concurrency::Forbid);
        assert!(cj.suspend);
        // 2 个 Deployment Pod + 1 个 Job Pod + StatefulSet 的 ss-0（没有节点，ss-1 要等 ss-0 跑起来）
        assert_eq!(s2.tasks.len(), 4);
        let c = &s2.pvcs[&("default".into(), "data-ss-0".into())];
        let pv = &s2.pvs[c.volume.as_ref().unwrap()];
        assert_eq!(pv.files["x"], b"kept");
        assert!(s2.storage_classes.contains_key("standard"));
    }
}
