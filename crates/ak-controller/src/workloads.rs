//! 另外三种工作负载控制器：DaemonSet、StatefulSet、CronJob。
//!
//! 和 Deployment 一样，这里的 Pod 是一次 AgentScript 运行，跑完就结束，所以“保持运行”的意思是
//! 跑完一个就再起一个：
//!
//! - `apps/v1/DaemonSet`：每个满足模板约束（caps、nodeSelector、runtimeClassName……）的 Ready 节点上
//!   始终有一个活跃的 Pod，钉在该节点上（`nodeName`）。适合每台机器都要有的 Agent，比如巡检、日志。
//! - `apps/v1/StatefulSet`：`replicas` 个有稳定身份的 Pod，名字固定为 `<名>-0`、`<名>-1`……，
//!   按序号依次创建（前一个跑起来或跑完过一次，才建下一个），缩容从最大序号开始。
//!   每个序号第一次落到某个节点后就固定在那个节点上，这样它的 `kv` 记忆（节点本地）一直跟着它，
//!   相当于 k8s 里每个副本自己的持久卷。Pod 里可以用 `env@` 读 `POD_NAME`、`POD_ORDINAL`。
//! - `batch/v1/CronJob`：按 `schedule` 定时创建 Job。支持标准 5 段 cron（UTC 或 `spec.timeZone`）、`@hourly`、`@daily`
//!   等别名，以及扩展写法 `@every 30s` / `@every 5m`；`concurrencyPolicy` 支持 Allow / Forbid / Replace，
//!   `suspend`、`successfulJobsHistoryLimit`、`failedJobsHistoryLimit`、`startingDeadlineSeconds`。
use crate::json::{self, Json, Obj};
use crate::k8s::{
    cascade_delete, labels_json, meta_json, owned, template_json, template_of, Job, PodTemplate,
    KEEP_FINISHED,
};
use crate::state::{unix_now, EnvVar, Meta, Phase, State};
use std::collections::BTreeMap;

// ------------------------------------------------------------------ DaemonSet

#[derive(Debug, Clone)]
pub struct DaemonSet {
    pub meta: Meta,
    pub template: PodTemplate,
    pub created: u64,
    pub seq: u64,
    pub desired: u64,
    pub current: u64,
    pub ready: u64,
    pub updated: u64,
    pub gc_succeeded: u64,
    pub gc_failed: u64,
    pub rollout: Rollout,
    pub generation: u64,
    pub observed: u64,
}

fn check_surge(_r: &Rollout, _t: &PodTemplate) -> Result<(), String> {
    // 每个 Pod 有自己的 IP，同一节点上新旧 Pod 可以同时用同一个端口，所以 maxSurge 和端口不冲突
    Ok(())
}

impl DaemonSet {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<DaemonSet, String> {
        let template = template_of(j)?;
        let rollout = Rollout::parse(j)?;
        check_surge(&rollout, &template)?;
        Ok(DaemonSet {
            meta,
            template,
            created: now,
            seq: 0,
            desired: 0,
            current: 0,
            ready: 0,
            updated: 0,
            gc_succeeded: 0,
            gc_failed: 0,
            rollout,
            generation: 1,
            observed: 0,
        })
    }
    pub fn update(&mut self, j: &Json) -> Result<(), String> {
        if j.get("spec").is_some() {
            let t = if j.at(&["spec", "template"]).is_some() {
                template_of(j)?
            } else {
                self.template.clone()
            };
            check_surge(&Rollout::parse(j)?, &t)?;
        }
        let mut changed = false;
        if j.at(&["spec", "template"]).is_some() {
            let t = template_of(j)?;
            changed |= t != self.template;
            self.template = t;
        }
        if j.get("spec").is_some() {
            let r = Rollout::parse(j)?;
            changed |= r != self.rollout;
            self.rollout = r;
        }
        if changed {
            self.generation += 1;
        }
        Ok(())
    }
    pub fn rollout_strategy_json(&self) -> String {
        self.rollout.strategy_json(false)
    }
    pub fn to_json(&self, s: &State) -> String {
        let (ok, failed) = counts(
            s,
            &self.meta,
            "DaemonSet",
            self.gc_succeeded,
            self.gc_failed,
        );
        Obj::new()
            .s("apiVersion", "apps/v1")
            .s("kind", "DaemonSet")
            .raw(
                "metadata",
                &with_generation(meta_json(&self.meta, self.created), self.generation),
            )
            .raw(
                "spec",
                &Obj::new()
                    .raw(
                        "selector",
                        &format!(
                            r#"{{"matchLabels":{}}}"#,
                            labels_json(&self.template.labels)
                        ),
                    )
                    .raw("template", &template_json(&self.template))
                    .raw("updateStrategy", &self.rollout.strategy_json(false))
                    .n("revisionHistoryLimit", self.rollout.history)
                    .finish(),
            )
            .raw(
                "status",
                &Obj::new()
                    .n("observedGeneration", self.observed)
                    .n("desiredNumberScheduled", self.desired)
                    .n("currentNumberScheduled", self.current)
                    .n("numberReady", self.ready)
                    .n("numberAvailable", self.ready)
                    .n("numberUnavailable", self.desired.saturating_sub(self.ready))
                    .n("numberMisscheduled", 0)
                    .n("updatedNumberScheduled", self.updated)
                    .n("completedRuns", ok)
                    .n("failedRuns", failed)
                    .finish(),
            )
            .finish()
    }
}

/// StatefulSet / DaemonSet 共有的更新设置（`updateStrategy`、`revisionHistoryLimit`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Rollout {
    /// `updateStrategy.type: OnDelete`：模板改了也不替换还没开始跑的旧 Pod，等它们自己结束或被删掉
    pub on_delete: bool,
    /// `updateStrategy.rollingUpdate.partition`（只有 StatefulSet）：序号小于它的 Pod 留在旧版本
    pub partition: u64,
    pub history: u64,
    /// `rollingUpdate.maxUnavailable`（整数或百分比，默认 1）：服务型 Pod 一次最多换掉几个
    pub max_unavailable: String,
    /// `rollingUpdate.maxSurge`（只有 DaemonSet，默认 0）：服务型 Pod 换模板时，最多几个节点上
    /// 先起新 Pod、等它跑起来再删旧的（每个 Pod 有自己的 IP，新旧 Pod 在一个节点上不冲突）
    pub max_surge: String,
}

impl Default for Rollout {
    fn default() -> Rollout {
        Rollout {
            on_delete: false,
            partition: 0,
            history: 10,
            max_unavailable: "1".into(),
            max_surge: "0".into(),
        }
    }
}

impl Rollout {
    fn parse(j: &Json) -> Result<Rollout, String> {
        let mut r = Rollout::default();
        let spec = j.get("spec");
        let us = spec.and_then(|s| s.get("updateStrategy"));
        match us.and_then(|u| u.get("type")).and_then(Json::str) {
            None | Some("RollingUpdate") => {}
            Some("OnDelete") => r.on_delete = true,
            Some(o) => {
                return Err(format!(
                    "spec.updateStrategy.type: Unsupported value: {o:?}: supported values: \"OnDelete\", \"RollingUpdate\""
                ))
            }
        }
        let ios = |k: &str| -> Result<Option<String>, String> {
            match us.and_then(|u| u.at(&["rollingUpdate", k])) {
                None | Some(Json::Null) => Ok(None),
                Some(Json::Str(s)) => Ok(Some(s.clone())),
                Some(v @ Json::Num(_)) => Ok(Some(v.to_string())),
                Some(_) => Err(format!(
                    "spec.updateStrategy.rollingUpdate.{k}: must be an integer or a percentage"
                )),
            }
        };
        if let Some(v) = ios("maxUnavailable")? {
            crate::k8s::int_or_pct(&v, 100, false)
                .map_err(|e| format!("spec.updateStrategy.rollingUpdate.maxUnavailable: {e}"))?;
            r.max_unavailable = v;
        }
        if let Some(v) = ios("maxSurge")? {
            crate::k8s::int_or_pct(&v, 100, true)
                .map_err(|e| format!("spec.updateStrategy.rollingUpdate.maxSurge: {e}"))?;
            r.max_surge = v;
        }
        let zero = |v: &str| crate::k8s::int_or_pct(v, 100, true).unwrap_or(1) == 0;
        if zero(&r.max_unavailable) && zero(&r.max_surge) {
            return Err(
                "spec.updateStrategy.rollingUpdate.maxUnavailable: Invalid value: may not be 0 when maxSurge is 0".into(),
            );
        }
        if let Some(p) = us.and_then(|u| u.at(&["rollingUpdate", "partition"])) {
            r.partition = p
                .u64()
                .ok_or("spec.updateStrategy.rollingUpdate.partition must be a number")?;
        }
        if let Some(h) = spec.and_then(|s| s.get("revisionHistoryLimit")) {
            r.history = h
                .u64()
                .ok_or("spec.revisionHistoryLimit must be a number")?;
        }
        Ok(r)
    }
    fn strategy_json(&self, partition: bool) -> String {
        let v = |x: &str| {
            if x.ends_with('%') {
                crate::json::esc(x)
            } else {
                x.to_string()
            }
        };
        if self.on_delete {
            r#"{"type":"OnDelete"}"#.into()
        } else if partition {
            format!(
                r#"{{"type":"RollingUpdate","rollingUpdate":{{"partition":{},"maxUnavailable":{}}}}}"#,
                self.partition,
                v(&self.max_unavailable)
            )
        } else {
            format!(
                r#"{{"type":"RollingUpdate","rollingUpdate":{{"maxUnavailable":{},"maxSurge":{}}}}}"#,
                v(&self.max_unavailable),
                v(&self.max_surge)
            )
        }
    }

    /// 这一轮最多还能让几个 Pod 不可用（百分比按 `total` 向下取整，算出 0 时按 1，免得卡住）。
    fn unavailable_budget(&self, total: u64) -> u64 {
        crate::k8s::int_or_pct(&self.max_unavailable, total, false)
            .unwrap_or(1)
            .max(1)
    }
}

/// `metadata.generation`：在 meta_json 的输出前面加上。
fn with_generation(meta: String, generation: u64) -> String {
    format!("{{\"generation\":{generation},{}", &meta[1..])
}

fn counts(s: &State, meta: &Meta, kind: &str, gc_ok: u64, gc_failed: u64) -> (u64, u64) {
    let (mut ok, mut failed) = (gc_ok, gc_failed);
    for t in owned(s, &meta.namespace, kind, &meta.name) {
        match t.phase {
            Phase::Succeeded => ok += 1,
            Phase::Failed => failed += 1,
            _ => {}
        }
    }
    (ok, failed)
}

fn label_of<'a>(labels: &'a [(String, String)], k: &str) -> Option<&'a str> {
    labels
        .iter()
        .find(|(kk, _)| kk == k)
        .map(|(_, v)| v.as_str())
}

/// 删除最早的已结束 Pod，只留 `keep` 个；返回被回收的（成功数, 失败数）。
fn gc_finished(s: &mut State, ns: &str, kind: &str, name: &str, keep: usize) -> (u64, u64) {
    let mut finished: Vec<(u64, u64, Phase)> = owned(s, ns, kind, name)
        .filter(|t| t.phase.finished())
        .map(|t| (t.finished.unwrap_or(t.created), t.id, t.phase))
        .collect();
    finished.sort_by_key(|x| (x.0, x.1));
    let (mut ok, mut failed) = (0, 0);
    if finished.len() > keep {
        for (_, id, phase) in finished.iter().take(finished.len() - keep) {
            s.tasks.remove(id);
            if *phase == Phase::Succeeded {
                ok += 1;
            } else {
                failed += 1;
            }
        }
    }
    (ok, failed)
}

fn spawn(
    s: &mut State,
    kind: &str,
    owner: &Meta,
    name: String,
    t: &PodTemplate,
    node: Option<String>,
    extra_labels: &[(String, String)],
    extra_env: &[(String, String)],
) {
    let mut labels = t.labels.clone();
    labels.push((format!("{}-name", kind.to_lowercase()), owner.name.clone()));
    labels.extend_from_slice(extra_labels);
    let mut spec = t.spec.clone();
    if node.is_some() {
        spec.node = node;
    }
    for (k, v) in extra_env {
        spec.env.push(EnvVar::Value {
            name: k.clone(),
            value: v.clone(),
        });
    }
    let meta = Meta {
        name,
        namespace: owner.namespace.clone(),
        labels,
        owner: Some((kind.into(), owner.name.clone())),
        owner_uid: owner.uid.clone(),
        ..Default::default()
    };
    let (ns, pod) = (meta.namespace.clone(), meta.name.clone());
    if s.create_pod(meta, spec).is_ok() {
        crate::k8s::set_template_annotations(s, &ns, &pod, t);
    }
}

fn reconcile_daemonsets(s: &mut State) {
    let keys: Vec<_> = s.daemonsets.keys().cloned().collect();
    for key in keys {
        let (meta, tmpl, rollout) = {
            let d = &s.daemonsets[&key];
            (d.meta.clone(), d.template.clone(), d.rollout.clone())
        };
        let hash = tmpl.hash();
        let rkey = (key.0.clone(), "DaemonSet".to_string(), key.1.clone());
        crate::revision::record(s, &rkey, &tmpl, rollout.history, &[]);
        // DaemonSet 的 Pod 和 k8s 一样自动容忍 cordon（node.kubernetes.io/unschedulable）
        let mut run_tmpl = tmpl.clone();
        run_tmpl
            .spec
            .tolerations
            .push(crate::placement::Toleration {
                key: crate::placement::UNSCHEDULABLE.into(),
                op: "Exists".into(),
                value: String::new(),
                effect: "NoSchedule".into(),
                seconds: None,
            });
        let eligible: Vec<String> = s
            .nodes
            .values()
            .filter(|n| n.ready() && crate::scheduler::fits(n, &run_tmpl.spec))
            .map(|n| n.name.clone())
            .collect();
        // 每个节点上的活跃 Pod
        let active: Vec<(u64, String, Phase, bool)> = owned(s, &key.0, "DaemonSet", &key.1)
            .filter(|t| !t.phase.finished())
            .map(|t| {
                (
                    t.id,
                    t.spec.node.clone().unwrap_or_default(),
                    t.phase,
                    label_of(&t.meta.labels, "pod-template-hash") == Some(hash.as_str()),
                )
            })
            .collect();
        let mut current = 0u64;
        let mut ready = 0u64;
        let mut updated = 0u64;
        for (id, node, phase, fresh) in &active {
            // 节点不再符合（掉线、标签变了）或模板已更新：还没开始跑的 Pod 直接删掉（OnDelete 时旧模板的留着）
            if *phase == Phase::Pending
                && (!eligible.contains(node) || (!fresh && !rollout.on_delete))
            {
                s.delete_pod(*id);
                continue;
            }
            current += 1;
            if *phase == Phase::Running {
                ready += 1;
            }
            if *fresh {
                updated += 1;
            }
        }
        let extra = vec![
            ("pod-template-hash".to_string(), hash.clone()),
            (
                "controller-revision-hash".to_string(),
                crate::revision::name(&meta.name, &hash),
            ),
        ];
        let surge =
            crate::k8s::int_or_pct(&rollout.max_surge, eligible.len() as u64, true).unwrap_or(0);
        // 服务型 Pod 带 maxSurge：先在节点上起新 Pod，新的跑起来再删旧的；同时在起新 Pod 的节点不超过 maxSurge 个
        if !rollout.on_delete && !tmpl.spec.ports.is_empty() && surge > 0 {
            let live: Vec<(u64, String, Phase, bool)> = active
                .iter()
                .filter(|(id, ..)| s.tasks.contains_key(id))
                .cloned()
                .collect();
            let mut surging = 0u64;
            let mut to_start = Vec::new();
            for node in &eligible {
                let here: Vec<&(u64, String, Phase, bool)> =
                    live.iter().filter(|(_, n, ..)| n == node).collect();
                let stale: Vec<u64> = here
                    .iter()
                    .filter(|(_, _, _, fresh)| !fresh)
                    .map(|(id, ..)| *id)
                    .collect();
                if stale.is_empty() {
                    continue;
                }
                match here.iter().find(|(_, _, _, fresh)| *fresh) {
                    // 新 Pod 跑起来了：删掉这个节点上的旧 Pod
                    Some((_, _, Phase::Running, _)) => {
                        for id in stale {
                            s.delete_pod(id);
                            current = current.saturating_sub(1);
                            ready = ready.saturating_sub(1);
                        }
                    }
                    Some(_) => surging += 1,
                    None => to_start.push(node.clone()),
                }
            }
            for node in to_start {
                if surging >= surge {
                    break;
                }
                surging += 1;
                let d = s.daemonsets.get_mut(&key).unwrap();
                d.seq += 1;
                let name = format!("{}-{}-{}", meta.name, node, d.seq);
                spawn(
                    s,
                    "DaemonSet",
                    &meta,
                    name,
                    &run_tmpl,
                    Some(node),
                    &extra,
                    &[],
                );
                current += 1;
                updated += 1;
            }
        }
        // 服务型 Pod：按 maxUnavailable 替换旧模板的（不可用的 = 还没跑起来的和缺的节点）
        if !rollout.on_delete && !tmpl.spec.ports.is_empty() && surge == 0 {
            let live: Vec<&(u64, String, Phase, bool)> = active
                .iter()
                .filter(|(id, ..)| s.tasks.contains_key(id))
                .collect();
            let running = live
                .iter()
                .filter(|(_, _, p, _)| *p == Phase::Running)
                .count() as u64;
            let unavailable = (eligible.len() as u64).saturating_sub(running);
            let budget = rollout
                .unavailable_budget(eligible.len() as u64)
                .saturating_sub(unavailable);
            let stale: Vec<u64> = live
                .iter()
                .filter(|(_, _, p, fresh)| !fresh && *p == Phase::Running)
                .map(|(id, ..)| *id)
                .take(budget as usize)
                .collect();
            for id in stale {
                s.delete_pod(id);
                current = current.saturating_sub(1);
                ready = ready.saturating_sub(1);
            }
        }
        for node in &eligible {
            let has = owned(s, &key.0, "DaemonSet", &key.1)
                .any(|t| !t.phase.finished() && t.spec.node.as_deref() == Some(node.as_str()));
            if has {
                continue;
            }
            let d = s.daemonsets.get_mut(&key).unwrap();
            d.seq += 1;
            let name = format!("{}-{}-{}", meta.name, node, d.seq);
            spawn(
                s,
                "DaemonSet",
                &meta,
                name,
                &run_tmpl,
                Some(node.clone()),
                &extra,
                &[],
            );
            current += 1;
            updated += 1;
        }
        let keep = KEEP_FINISHED * eligible.len().max(1);
        let (ok, failed) = gc_finished(s, &key.0, "DaemonSet", &key.1, keep);
        let d = s.daemonsets.get_mut(&key).unwrap();
        d.gc_succeeded += ok;
        d.gc_failed += failed;
        d.desired = eligible.len() as u64;
        d.current = current;
        d.ready = ready;
        d.updated = updated;
        d.observed = d.generation;
    }
}

// ------------------------------------------------------------------ StatefulSet

#[derive(Debug, Clone)]
pub struct StatefulSet {
    pub meta: Meta,
    pub template: PodTemplate,
    pub replicas: u64,
    pub created: u64,
    /// 序号 → 固定的节点（第一次落到哪个节点就一直用它；kv 记忆按固定的名字存在控制面里）
    pub sticky: BTreeMap<u64, String>,
    /// 序号 → 已经跑完的次数
    pub runs: BTreeMap<u64, u64>,
    pub ready: u64,
    pub current: u64,
    pub gc_succeeded: u64,
    pub gc_failed: u64,
    /// `volumeClaimTemplates`：每个序号一份 PVC（`<模板名>-<名>-<序号>`）
    pub claims: Vec<Json>,
    pub rollout: Rollout,
    /// `podManagementPolicy: Parallel`：不等前一个序号跑起来，所有序号一起建
    pub parallel: bool,
    /// `persistentVolumeClaimRetentionPolicy`：删掉 StatefulSet / 缩容时 PVC 留着（Retain，默认）还是删掉（Delete）
    pub delete_claims_on_delete: bool,
    pub delete_claims_on_scale: bool,
    pub generation: u64,
    pub observed: u64,
    /// status.currentRevision 的模板哈希（所有 Pod 都换到新模板后才变成 updateRevision）
    pub current_rev: String,
    pub updated: u64,
    /// `spec.ordinals.start`：第一个序号（默认 0），Pod 是 `<名>-<start>` … `<名>-<start+replicas-1>`
    pub start: u64,
}

/// `spec.ordinals.start`（非负整数）
fn ordinals_start(j: &Json) -> Result<u64, String> {
    match j.at(&["spec", "ordinals", "start"]) {
        None | Some(Json::Null) => Ok(0),
        Some(Json::Num(n)) if *n >= 0.0 && n.fract() == 0.0 && *n <= 1e9 => Ok(*n as u64),
        Some(v) => Err(format!(
            "spec.ordinals.start: Invalid value: {v}: must be greater than or equal to 0"
        )),
    }
}

fn sts_policies(j: &Json) -> Result<(bool, bool, bool), String> {
    let spec = j.get("spec");
    let parallel = match spec.and_then(|s| s.get("podManagementPolicy")).and_then(Json::str) {
        None | Some("OrderedReady") => false,
        Some("Parallel") => true,
        Some(o) => {
            return Err(format!(
                "spec.podManagementPolicy: Unsupported value: {o:?}: supported values: \"OrderedReady\", \"Parallel\""
            ))
        }
    };
    let pol = spec.and_then(|s| s.get("persistentVolumeClaimRetentionPolicy"));
    let del = |k: &str| -> Result<bool, String> {
        match pol.and_then(|p| p.get(k)).and_then(Json::str) {
            None | Some("Retain") => Ok(false),
            Some("Delete") => Ok(true),
            Some(o) => Err(format!(
                "spec.persistentVolumeClaimRetentionPolicy.{k}: Unsupported value: {o:?}: supported values: \"Retain\", \"Delete\""
            )),
        }
    };
    Ok((parallel, del("whenDeleted")?, del("whenScaled")?))
}

fn claim_templates(j: &Json) -> Result<Vec<Json>, String> {
    let t = j
        .at(&["spec", "volumeClaimTemplates"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .to_vec();
    for c in &t {
        let name = c
            .at(&["metadata", "name"])
            .and_then(Json::str)
            .ok_or("volumeClaimTemplates[].metadata.name is required")?;
        let meta = Meta {
            name: name.into(),
            namespace: "default".into(),
            labels: vec![],
            owner: None,
            ..Default::default()
        };
        crate::storage::parse_pvc(meta, c, 0, 0)
            .map_err(|e| format!("volumeClaimTemplates[{name}]: {e}"))?;
    }
    Ok(t)
}

/// StatefulSet 的 Pod 模板：volumeMounts 可以引用 volumeClaimTemplates 里的名字
/// （解析时先当作占位卷，解析完再去掉，起 Pod 时换成这个序号自己的 PVC）。
fn sts_template(j: &Json, claims: &[Json]) -> Result<PodTemplate, String> {
    let names: Vec<String> = claims
        .iter()
        .filter_map(|c| {
            c.at(&["metadata", "name"])
                .and_then(Json::str)
                .map(String::from)
        })
        .collect();
    let mut t = j
        .at(&["spec", "template"])
        .cloned()
        .ok_or("spec.template is required")?;
    if !names.is_empty() {
        if let Some(Json::Obj(spec)) = match &mut t {
            Json::Obj(m) => m.iter_mut().find(|(k, _)| k == "spec").map(|(_, v)| v),
            _ => None,
        } {
            let mut vols = match spec.iter().find(|(k, _)| k == "volumes") {
                Some((_, Json::Arr(a))) => a.clone(),
                _ => vec![],
            };
            for n in &names {
                vols.push(Json::Obj(vec![
                    ("name".into(), Json::Str(n.clone())),
                    ("emptyDir".into(), Json::Obj(vec![])),
                ]));
            }
            spec.retain(|(k, _)| k != "volumes");
            spec.push(("volumes".into(), Json::Arr(vols)));
        }
    }
    let mut tmpl = crate::k8s::template_from(&t)?;
    tmpl.spec.volumes.retain(|v| !names.contains(&v.name));
    Ok(tmpl)
}

impl StatefulSet {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<StatefulSet, String> {
        let claims = claim_templates(j)?;
        let (parallel, on_delete, on_scale) = sts_policies(j)?;
        Ok(StatefulSet {
            template: sts_template(j, &claims)?,
            claims,
            meta,
            replicas: replicas_of(j).unwrap_or(1),
            created: now,
            sticky: BTreeMap::new(),
            runs: BTreeMap::new(),
            ready: 0,
            current: 0,
            gc_succeeded: 0,
            gc_failed: 0,
            rollout: Rollout::parse(j)?,
            parallel,
            delete_claims_on_delete: on_delete,
            delete_claims_on_scale: on_scale,
            generation: 1,
            observed: 0,
            current_rev: String::new(),
            updated: 0,
            start: ordinals_start(j)?,
        })
    }
    pub fn update(&mut self, j: &Json) -> Result<(), String> {
        let before = (
            self.start,
            self.replicas,
            self.template.clone(),
            self.rollout.clone(),
            self.delete_claims_on_delete,
            self.delete_claims_on_scale,
        );
        if let Some(r) = replicas_of(j) {
            self.replicas = r;
        }
        if j.at(&["spec", "template"]).is_some() {
            self.template = sts_template(j, &self.claims)?;
        }
        if j.at(&["spec", "volumeClaimTemplates"]).is_some() {
            let c = claim_templates(j)?;
            if c != self.claims {
                return Err("spec.volumeClaimTemplates is immutable".into());
            }
        }
        if j.get("spec").is_some() {
            let (parallel, on_delete, on_scale) = sts_policies(j)?;
            if parallel != self.parallel {
                return Err("spec.podManagementPolicy is immutable".into());
            }
            self.delete_claims_on_delete = on_delete;
            self.delete_claims_on_scale = on_scale;
            self.rollout = Rollout::parse(j)?;
            self.start = ordinals_start(j)?;
        }
        let after = (
            self.start,
            self.replicas,
            self.template.clone(),
            self.rollout.clone(),
            self.delete_claims_on_delete,
            self.delete_claims_on_scale,
        );
        if before != after {
            self.generation += 1;
        }
        Ok(())
    }

    /// 持久化用：spec 里除了模板、副本数、卷模板以外的设置。
    pub fn spec_extra_json(&self) -> String {
        let policy = |d: bool| if d { "Delete" } else { "Retain" };
        Obj::new()
            .s(
                "podManagementPolicy",
                if self.parallel {
                    "Parallel"
                } else {
                    "OrderedReady"
                },
            )
            .raw("updateStrategy", &self.rollout.strategy_json(true))
            .n("revisionHistoryLimit", self.rollout.history)
            .raw(
                "persistentVolumeClaimRetentionPolicy",
                &Obj::new()
                    .s("whenDeleted", policy(self.delete_claims_on_delete))
                    .s("whenScaled", policy(self.delete_claims_on_scale))
                    .finish(),
            )
            .raw_items(self.ordinals_item())
            .finish()
    }

    /// `ordinals`：start 不是 0 时才写
    fn ordinals_item(&self) -> Option<(String, String)> {
        (self.start > 0).then(|| {
            (
                "ordinals".to_string(),
                Obj::new().n("start", self.start).finish(),
            )
        })
    }

    /// 这个序号在不在 [start, start+replicas) 里
    pub fn wanted(&self, ordinal: u64) -> bool {
        ordinal >= self.start && ordinal < self.start + self.replicas
    }

    /// 这个 StatefulSet 的 PVC 名字（`<模板名>-<名>-<序号>`）对应的序号。
    pub fn claim_ordinal(&self, pvc: &str) -> Option<u64> {
        self.claims.iter().find_map(|c| {
            let cname = c.at(&["metadata", "name"]).and_then(Json::str)?;
            pvc.strip_prefix(&format!("{cname}-{}-", self.meta.name))?
                .parse()
                .ok()
        })
    }
    pub fn to_json(&self, s: &State) -> String {
        let (ok, failed) = counts(
            s,
            &self.meta,
            "StatefulSet",
            self.gc_succeeded,
            self.gc_failed,
        );
        let sticky = Obj::new();
        let sticky = self.sticky.iter().fold(sticky, |o, (i, n)| {
            o.s(&format!("{}-{i}", self.meta.name), n)
        });
        let update = crate::revision::name(&self.meta.name, &self.template.hash());
        let current = if self.current_rev.is_empty() {
            update.clone()
        } else {
            crate::revision::name(&self.meta.name, &self.current_rev)
        };
        let policy = |d: bool| if d { "Delete" } else { "Retain" };
        Obj::new()
            .s("apiVersion", "apps/v1")
            .s("kind", "StatefulSet")
            .raw(
                "metadata",
                &with_generation(meta_json(&self.meta, self.created), self.generation),
            )
            .raw(
                "spec",
                &Obj::new()
                    .n("replicas", self.replicas)
                    .raw(
                        "selector",
                        &format!(
                            r#"{{"matchLabels":{}}}"#,
                            labels_json(&self.template.labels)
                        ),
                    )
                    .s(
                        "podManagementPolicy",
                        if self.parallel {
                            "Parallel"
                        } else {
                            "OrderedReady"
                        },
                    )
                    .raw("updateStrategy", &self.rollout.strategy_json(true))
                    .n("revisionHistoryLimit", self.rollout.history)
                    .raw(
                        "persistentVolumeClaimRetentionPolicy",
                        &Obj::new()
                            .s("whenDeleted", policy(self.delete_claims_on_delete))
                            .s("whenScaled", policy(self.delete_claims_on_scale))
                            .finish(),
                    )
                    .raw_items(self.ordinals_item())
                    .raw("template", &template_json(&self.template))
                    .raw(
                        "volumeClaimTemplates",
                        &json::arr(self.claims.iter().map(|c| c.to_string())),
                    )
                    .finish(),
            )
            .raw(
                "status",
                &Obj::new()
                    .n("observedGeneration", self.observed)
                    .n("replicas", self.current)
                    .n("readyReplicas", self.ready)
                    .n("availableReplicas", self.ready)
                    .n("currentReplicas", self.current.saturating_sub(self.updated))
                    .n("updatedReplicas", self.updated)
                    .s("currentRevision", &current)
                    .s("updateRevision", &update)
                    .n("collisionCount", 0)
                    .n("completedRuns", ok)
                    .n("failedRuns", failed)
                    .raw("podNodes", &sticky.finish())
                    .finish(),
            )
            .finish()
    }
}

fn replicas_of(j: &Json) -> Option<u64> {
    j.at(&["spec", "replicas"])
        .and_then(Json::u64)
        .map(|r| r.min(1000))
}

fn reconcile_statefulsets(s: &mut State) {
    let keys: Vec<_> = s.statefulsets.keys().cloned().collect();
    for key in keys {
        let (meta, update_tmpl, replicas, rollout, parallel, mut cur_rev, start) = {
            let d = &s.statefulsets[&key];
            (
                d.meta.clone(),
                d.template.clone(),
                d.replicas,
                d.rollout.clone(),
                d.parallel,
                d.current_rev.clone(),
                d.start,
            )
        };
        let update_hash = update_tmpl.hash();
        if cur_rev.is_empty() {
            cur_rev = update_hash.clone();
        }
        let rkey = (key.0.clone(), "StatefulSet".to_string(), key.1.clone());
        crate::revision::record(s, &rkey, &update_tmpl, rollout.history, &[cur_rev.as_str()]);
        // partition：序号小于它的 Pod 用 currentRevision 的模板
        let cur_tmpl = crate::revision::find(s, &rkey, &cur_rev)
            .map(|r| r.template.clone())
            .unwrap_or_else(|| update_tmpl.clone());
        let name_of = |i: u64| format!("{}-{i}", meta.name);
        // 服务型 Pod 不会自己结束：模板变了时和 k8s 的 RollingUpdate 一样，所有副本都在跑的时候
        // 从最大的序号开始一次替换一个（partition 以下的不动；OnDelete 时不替换）
        if !rollout.on_delete && !update_tmpl.spec.ports.is_empty() {
            let pods: Vec<Option<(u64, Phase, bool)>> = (start..start + replicas)
                .map(|i| {
                    let id = s.find_pod(&key.0, &name_of(i))?;
                    let t = &s.tasks[&id];
                    let want = if i < rollout.partition {
                        &cur_rev
                    } else {
                        &update_hash
                    };
                    Some((
                        id,
                        t.phase,
                        label_of(&t.meta.labels, "pod-template-hash") == Some(want.as_str()),
                    ))
                })
                .collect();
            // maxUnavailable（默认 1）：不可用的（缺的、还没跑起来的）算在里面
            let unavailable = pods
                .iter()
                .filter(|p| !matches!(p, Some((_, Phase::Running, _))))
                .count() as u64;
            let budget = rollout
                .unavailable_budget(replicas)
                .saturating_sub(unavailable);
            let stale: Vec<u64> = pods
                .iter()
                .rev()
                .filter_map(|p| match p {
                    Some((id, Phase::Running, false)) => Some(*id),
                    _ => None,
                })
                .take(budget as usize)
                .collect();
            for id in stale {
                s.delete_pod(id);
            }
        }
        let mut current = 0u64;
        let mut ready = 0u64;
        let mut updated = 0u64;
        let mut prev_ok = true; // OrderedReady：前一个序号跑起来过，才建下一个
                                // ordinals.start 改大以后，比它小的序号的 Pod 不要了
        let below: Vec<u64> = owned(s, &key.0, "StatefulSet", &key.1)
            .filter(|t| {
                t.meta
                    .name
                    .strip_prefix(&format!("{}-", meta.name))
                    .and_then(|x| x.parse::<u64>().ok())
                    .is_some_and(|o| o < start)
            })
            .map(|t| t.id)
            .collect();
        for id in below {
            let serving = !s.tasks[&id].spec.ports.is_empty();
            if s.tasks[&id].phase != Phase::Running || serving {
                s.delete_pod(id);
            }
        }
        let total = {
            // 已有的最大序号（缩容时要处理到它）
            let max_existing = owned(s, &key.0, "StatefulSet", &key.1)
                .filter_map(|t| t.meta.name.rsplit('-').next()?.parse::<u64>().ok())
                .max()
                .map(|m| m + 1)
                .unwrap_or(0);
            max_existing.max(start + replicas)
        };
        for i in start..total {
            let (tmpl, hash) = if i < rollout.partition && !rollout.on_delete {
                (cur_tmpl.clone(), cur_rev.clone())
            } else {
                (update_tmpl.clone(), update_hash.clone())
            };
            let pod = s.find_pod(&key.0, &name_of(i)).map(|id| {
                let t = &s.tasks[&id];
                (
                    id,
                    t.phase,
                    t.node.clone(),
                    label_of(&t.meta.labels, "pod-template-hash") == Some(hash.as_str()),
                )
            });
            if i >= start + replicas {
                // 缩容：没开始跑的和已经跑完的删掉，正在跑的让它跑完（服务型 Pod 不会自己结束，直接停掉）
                if let Some((id, phase, _, _)) = pod {
                    let serving = !s.tasks[&id].spec.ports.is_empty();
                    if phase != Phase::Running || serving {
                        s.delete_pod(id);
                    }
                }
                continue;
            }
            let st = s.statefulsets.get_mut(&key).unwrap();
            let mut need_new = false;
            match pod {
                None => need_new = true,
                Some((id, phase, node, fresh)) => {
                    if let Some(n) = &node {
                        st.sticky.entry(i).or_insert_with(|| n.clone());
                    }
                    match phase {
                        Phase::Succeeded | Phase::Failed => {
                            *st.runs.entry(i).or_insert(0) += 1;
                            if phase == Phase::Succeeded {
                                st.gc_succeeded += 1;
                            } else {
                                st.gc_failed += 1;
                            }
                            s.tasks.remove(&id);
                            need_new = true;
                        }
                        Phase::Pending if !fresh && !rollout.on_delete => {
                            s.delete_pod(id);
                            need_new = true;
                        }
                        Phase::Running => {
                            current += 1;
                            ready += 1;
                            if fresh && hash == update_hash {
                                updated += 1;
                            }
                        }
                        Phase::Pending => {
                            current += 1;
                            if fresh && hash == update_hash {
                                updated += 1;
                            }
                        }
                    }
                }
            }
            if need_new {
                if !prev_ok && !parallel {
                    break;
                }
                let st = &s.statefulsets[&key];
                // 固定节点掉线了就不再钉住，免得一直 Pending
                let node = st
                    .sticky
                    .get(&i)
                    .filter(|n| s.nodes.get(*n).map(|x| x.connected).unwrap_or(false))
                    .cloned();
                let extra = vec![
                    ("pod-template-hash".to_string(), hash.clone()),
                    (
                        "controller-revision-hash".to_string(),
                        crate::revision::name(&meta.name, &hash),
                    ),
                    ("statefulset.kubernetes.io/pod-name".to_string(), name_of(i)),
                    ("apps.kubernetes.io/pod-index".to_string(), i.to_string()),
                ];
                let env = vec![
                    ("POD_NAME".to_string(), name_of(i)),
                    ("POD_ORDINAL".to_string(), i.to_string()),
                ];
                // 每个序号自己的 PVC：没有就建，然后作为同名卷挂进 Pod
                let mut tmpl_i = tmpl.clone();
                for c in s.statefulsets[&key].claims.clone() {
                    let cname = c
                        .at(&["metadata", "name"])
                        .and_then(Json::str)
                        .unwrap_or("data");
                    let claim = format!("{cname}-{}", name_of(i));
                    let ckey = (key.0.clone(), claim.clone());
                    if !s.pvcs.contains_key(&ckey) {
                        s.next_pvc_uid += 1;
                        let uid = s.next_pvc_uid;
                        let mut labels = crate::k8s::labels_of(c.at(&["metadata", "labels"]));
                        labels.extend(tmpl.labels.iter().cloned());
                        let pmeta = Meta {
                            name: claim.clone(),
                            namespace: key.0.clone(),
                            labels,
                            owner: None,
                            ..Default::default()
                        };
                        if let Ok(p) =
                            crate::storage::parse_pvc(pmeta, &c, crate::state::unix_now(), uid)
                                .and_then(|p| {
                                    crate::storage::size_ok(s, p.request, p.class.as_deref())
                                        .map(|_| p)
                                })
                        {
                            s.pvcs.insert(ckey, p);
                        }
                    }
                    tmpl_i.spec.volumes.retain(|v| v.name != cname);
                    tmpl_i.spec.volumes.push(crate::storage::Volume {
                        name: cname.to_string(),
                        source: crate::storage::VolSource::Pvc {
                            claim,
                            read_only: false,
                        },
                    });
                }
                if !s.statefulsets[&key].claims.is_empty() {
                    crate::storage::reconcile(s);
                }
                spawn(
                    s,
                    "StatefulSet",
                    &meta,
                    name_of(i),
                    &tmpl_i,
                    node,
                    &extra,
                    &env,
                );
                current += 1;
                if hash == update_hash {
                    updated += 1;
                }
            }
            // 这个序号跑起来过或跑完过一次，后面的序号才可以创建
            let st = &s.statefulsets[&key];
            let started = st.runs.get(&i).copied().unwrap_or(0) > 0
                || s.find_pod(&key.0, &name_of(i))
                    .map(|id| s.tasks[&id].phase != Phase::Pending)
                    .unwrap_or(false);
            prev_ok = started;
        }
        // whenScaled: Delete：缩容后多出来的序号没有 Pod 了，就删掉它们的 PVC
        if s.statefulsets[&key].delete_claims_on_scale {
            let st = &s.statefulsets[&key];
            let gone: Vec<String> = s
                .pvcs
                .keys()
                .filter(|(ns, _)| *ns == key.0)
                .filter_map(|(_, n)| {
                    let i = st.claim_ordinal(n)?;
                    (!st.wanted(i) && s.find_pod(&key.0, &name_of(i)).is_none()).then(|| n.clone())
                })
                .collect();
            for n in gone {
                crate::storage::delete_pvc(s, &key.0, &n);
            }
        }
        // 所有副本都换到了新模板（partition 是 0 时）：currentRevision 跟上
        if updated >= replicas && rollout.partition == 0 {
            cur_rev = update_hash.clone();
        }
        let st = s.statefulsets.get_mut(&key).unwrap();
        st.sticky
            .retain(|i, _| *i >= start && *i < start + replicas);
        st.current = current;
        st.ready = ready;
        st.updated = updated;
        st.current_rev = cur_rev;
        st.observed = st.generation;
    }
}

// ------------------------------------------------------------------ CronJob

#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    Every(u64),
    Cron {
        min: u64,
        hour: u64,
        dom: u64,
        month: u64,
        dow: u64,
        dom_star: bool,
        dow_star: bool,
    },
}

fn field(f: &str, lo: u64, hi: u64) -> Result<(u64, bool), String> {
    let mut mask = 0u64;
    for part in f.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, st)) => (
                r,
                st.parse::<u64>()
                    .ok()
                    .filter(|x| *x > 0)
                    .ok_or(format!("bad step in {f:?}"))?,
            ),
            None => (part, 1),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (num(a)?, num(b)?)
        } else {
            let a = num(range)?;
            (a, if part.contains('/') { hi } else { a })
        };
        let a = if hi == 7 && a == 7 { 0 } else { a };
        let b = if hi == 7 && b == 7 { 6 } else { b };
        if a < lo || b > hi || a > b {
            return Err(format!("{f:?} out of range {lo}-{hi}"));
        }
        let mut v = a;
        while v <= b {
            mask |= 1 << v;
            v += step;
        }
    }
    Ok((mask, f == "*"))
}

fn num(s: &str) -> Result<u64, String> {
    s.parse().map_err(|_| format!("bad number {s:?}"))
}

impl Schedule {
    pub fn parse(s: &str) -> Result<Schedule, String> {
        let s = s.trim();
        let s = match s {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            other => other,
        };
        if let Some(d) = s.strip_prefix("@every ") {
            let d = d.trim();
            let (n, unit) = d.split_at(d.find(|c: char| !c.is_ascii_digit()).unwrap_or(d.len()));
            let n: u64 = n.parse().map_err(|_| format!("bad duration {d:?}"))?;
            let secs = match unit {
                "s" | "" => n,
                "m" => n * 60,
                "h" => n * 3600,
                _ => return Err(format!("bad duration unit in {d:?}")),
            };
            if secs < 1 {
                return Err("@every needs at least 1s".into());
            }
            return Ok(Schedule::Every(secs));
        }
        let f: Vec<&str> = s.split_whitespace().collect();
        if f.len() != 5 {
            return Err(format!(
                "schedule {s:?} needs 5 fields (min hour dom month dow)"
            ));
        }
        let (min, _) = field(f[0], 0, 59)?;
        let (hour, _) = field(f[1], 0, 23)?;
        let (dom, dom_star) = field(f[2], 1, 31)?;
        let (month, _) = field(f[3], 1, 12)?;
        let (dow, dow_star) = field(f[4], 0, 7)?;
        Ok(Schedule::Cron {
            min,
            hour,
            dom,
            month,
            dow,
            dom_star,
            dow_star,
        })
    }

    /// 这一分钟（UTC 的 unix 秒，取整到分）是否该运行。
    fn matches_minute(&self, t: u64) -> bool {
        let Schedule::Cron {
            min,
            hour,
            dom,
            month,
            dow,
            dom_star,
            dow_star,
        } = self
        else {
            return false;
        };
        let (_, mo, d, h, mi, wd) = civil(t);
        let bit = |m: &u64, v: u64| m & (1 << v) != 0;
        let day = if *dom_star || *dow_star {
            bit(dom, d) && bit(dow, wd)
        } else {
            // 标准 cron：日和星期都限定时，满足其一即可
            bit(dom, d) || bit(dow, wd)
        };
        bit(min, mi) && bit(hour, h) && bit(month, mo) && day
    }

    /// 上次运行（或创建）在 `last`，现在是 `now`：返回该运行的计划时间（UTC）。
    pub fn due(&self, last: u64, now: u64) -> Option<u64> {
        self.due_in(last, now, &crate::tz::Zone::utc("UTC"))
    }

    /// 同上，cron 的字段按 `zone` 的当地时间算（`spec.timeZone`）。夏令时开始时跳过的那段当地时间不会触发，
    /// 结束时重复的那一小时会触发两次（和 Kubernetes 一样）。
    pub fn due_in(&self, last: u64, now: u64, zone: &crate::tz::Zone) -> Option<u64> {
        match self {
            Schedule::Every(n) => (now >= last + n).then_some(now),
            Schedule::Cron { .. } => {
                let first = (last / 60 + 1).max((now / 60).saturating_sub(1440));
                (first..=now / 60)
                    .rev()
                    .find(|m| {
                        let t = (m * 60) as i64;
                        let local = t + zone.offset(t) as i64;
                        local >= 0 && self.matches_minute(local as u64)
                    })
                    .map(|m| m * 60)
            }
        }
    }
}

/// unix 秒 → (年, 月, 日, 时, 分, 星期几 0=周日)，UTC。
pub fn civil(t: u64) -> (u64, u64, u64, u64, u64, u64) {
    let days = (t / 86400) as i64;
    let secs = t % 86400;
    let wd = ((days + 4) % 7) as u64; // 1970-01-01 是周四
                                      // Howard Hinnant 的 civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u64;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as u64;
    (y, m, d, secs / 3600, secs % 3600 / 60, wd)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Concurrency {
    Allow,
    Forbid,
    Replace,
}

#[derive(Debug, Clone)]
pub struct CronJob {
    pub meta: Meta,
    pub schedule_src: String,
    pub schedule: Schedule,
    pub template: PodTemplate,
    pub job_labels: Vec<(String, String)>,
    pub completions: u64,
    pub parallelism: u64,
    pub backoff_limit: u64,
    pub concurrency: Concurrency,
    pub suspend: bool,
    pub success_limit: u64,
    pub failed_limit: u64,
    pub created: u64,
    pub seq: u64,
    pub last_schedule: Option<u64>,
    pub skipped: u64,
    /// `spec.timeZone`（None 即 UTC）
    pub time_zone: Option<String>,
    pub zone: crate::tz::Zone,
    /// `spec.startingDeadlineSeconds`：错过计划时间超过这么久就不补跑了
    pub starting_deadline: Option<u64>,
    /// 最近一次因为超过 startingDeadlineSeconds 而放弃的计划时间（只记一次事件）
    pub missed: Option<u64>,
    /// jobTemplate.spec 里 Job 控制器的其余字段（suspend、completionMode、podFailurePolicy……，见 jobx.rs）
    pub job_ext: crate::jobx::JobExt,
    /// status.lastSuccessfulTime：最近一个成功的 Job 的结束时间
    pub last_success: Option<u64>,
}

impl CronJob {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<CronJob, String> {
        let spec = j.get("spec").ok_or("spec is required")?;
        let sched = spec
            .get("schedule")
            .and_then(Json::str)
            .ok_or("spec.schedule is required")?;
        let jt = spec
            .get("jobTemplate")
            .ok_or("spec.jobTemplate is required")?;
        let jspec = jt.get("spec").ok_or("spec.jobTemplate.spec is required")?;
        let template = crate::k8s::template_from(
            jspec
                .get("template")
                .ok_or("spec.jobTemplate.spec.template is required")?,
        )?;
        let u = |k: &str, d: u64| jspec.get(k).and_then(Json::u64).unwrap_or(d);
        let completions = u("completions", 1).clamp(1, 10_000);
        let job_ext =
            crate::jobx::JobExt::parse(jspec, jspec.get("completions").is_some(), completions)
                .map_err(|e| format!("spec.jobTemplate.{e}"))?;
        let default_backoff = if job_ext.per_index.is_some() {
            2_147_483_647
        } else {
            6
        };
        if sched.contains("TZ=") {
            return Err(
                "spec.schedule: CRON_TZ or TZ is not supported, use spec.timeZone instead".into(),
            );
        }
        let time_zone = spec
            .get("timeZone")
            .and_then(Json::str)
            .filter(|z| !z.is_empty())
            .map(String::from);
        let zone = match &time_zone {
            Some(z) => crate::tz::load(z).map_err(|e| format!("spec.timeZone: {e}"))?,
            None => crate::tz::Zone::utc("UTC"),
        };
        let starting_deadline = match spec.get("startingDeadlineSeconds") {
            None | Some(Json::Null) => None,
            Some(v) => Some(
                v.u64()
                    .ok_or("spec.startingDeadlineSeconds must be a non-negative integer")?,
            ),
        };
        Ok(CronJob {
            meta,
            time_zone,
            zone,
            starting_deadline,
            missed: None,
            schedule_src: sched.into(),
            schedule: Schedule::parse(sched)?,
            template,
            job_labels: crate::k8s::labels_of(jt.at(&["metadata", "labels"])),
            completions,
            parallelism: u("parallelism", 1).clamp(1, 1000),
            backoff_limit: u("backoffLimit", default_backoff),
            job_ext,
            last_success: None,
            concurrency: concurrency_of(spec)?,
            suspend: spec.get("suspend").and_then(Json::bool).unwrap_or(false),
            success_limit: spec
                .get("successfulJobsHistoryLimit")
                .and_then(Json::u64)
                .unwrap_or(3),
            failed_limit: spec
                .get("failedJobsHistoryLimit")
                .and_then(Json::u64)
                .unwrap_or(1),
            created: now,
            seq: 0,
            last_schedule: None,
            skipped: 0,
        })
    }

    pub fn update(&mut self, j: &Json) -> Result<(), String> {
        let mut new = CronJob::parse(self.meta.clone(), j, self.created)?;
        new.seq = self.seq;
        new.last_schedule = self.last_schedule;
        new.skipped = self.skipped;
        new.missed = self.missed;
        new.last_success = self.last_success;
        *self = new;
        Ok(())
    }

    pub fn spec_json(&self) -> String {
        let mut o = Obj::new().s("schedule", &self.schedule_src);
        if let Some(z) = &self.time_zone {
            o = o.s("timeZone", z);
        }
        if let Some(d) = self.starting_deadline {
            o = o.n("startingDeadlineSeconds", d);
        }
        o.s(
            "concurrencyPolicy",
            match self.concurrency {
                Concurrency::Allow => "Allow",
                Concurrency::Forbid => "Forbid",
                Concurrency::Replace => "Replace",
            },
        )
        .b("suspend", self.suspend)
        .n("successfulJobsHistoryLimit", self.success_limit)
        .n("failedJobsHistoryLimit", self.failed_limit)
        .raw(
            "jobTemplate",
            &Obj::new()
                .raw(
                    "metadata",
                    &Obj::new()
                        .raw("labels", &labels_json(&self.job_labels))
                        .finish(),
                )
                .raw(
                    "spec",
                    &self
                        .job_ext
                        .spec_fields(
                            Obj::new()
                                .n("completions", self.completions)
                                .n("parallelism", self.parallelism)
                                .n("backoffLimit", self.backoff_limit),
                        )
                        .raw("template", &template_json(&self.template))
                        .finish(),
                )
                .finish(),
        )
        .finish()
    }

    pub fn to_json(&self, s: &State) -> String {
        let active: Vec<String> = cron_jobs(s, &self.meta)
            .into_iter()
            .filter(|(_, _, c, _)| c.is_none())
            .map(|(n, _, _, _)| Obj::new().s("kind", "Job").s("name", &n).finish())
            .collect();
        Obj::new()
            .s("apiVersion", "batch/v1")
            .s("kind", "CronJob")
            .raw("metadata", &meta_json(&self.meta, self.created))
            .raw("spec", &self.spec_json())
            .raw(
                "status",
                &Obj::new()
                    .raw("active", &json::arr(active))
                    .raw(
                        "lastScheduleTime",
                        &self
                            .last_schedule
                            .map(|t| json::esc(&crate::k8s::rfc3339(t)))
                            .unwrap_or("null".into()),
                    )
                    .raw(
                        "lastSuccessfulTime",
                        &self
                            .last_success
                            .map(|t| json::esc(&crate::k8s::rfc3339(t)))
                            .unwrap_or("null".into()),
                    )
                    .n("skippedRuns", self.skipped)
                    .finish(),
            )
            .finish()
    }
}

fn concurrency_of(spec: &Json) -> Result<Concurrency, String> {
    Ok(
        match spec
            .get("concurrencyPolicy")
            .and_then(Json::str)
            .unwrap_or("Allow")
        {
            "Allow" => Concurrency::Allow,
            "Forbid" => Concurrency::Forbid,
            "Replace" => Concurrency::Replace,
            other => return Err(format!("concurrencyPolicy {other:?} not supported")),
        },
    )
}

/// CronJob 建出来的 Job：(名字, 创建时间, 结束状态, 序号)
fn cron_jobs(s: &State, meta: &Meta) -> Vec<(String, u64, Option<&'static str>, u64)> {
    let mut v: Vec<_> = s
        .jobs
        .values()
        .filter(|j| {
            j.meta.namespace == meta.namespace
                && j.meta.owner.as_ref() == Some(&("CronJob".to_string(), meta.name.clone()))
                // 按 uid 认：删掉重建的同名 CronJob 不认旧的 Job
                && (meta.uid.is_empty() || j.meta.owner_uid.is_empty() || j.meta.owner_uid == meta.uid)
        })
        .map(|j| (j.meta.name.clone(), j.created, j.condition, j.seq))
        .collect();
    v.sort_by_key(|x| x.1);
    v
}

fn reconcile_cronjobs(s: &mut State, now: u64) {
    let keys: Vec<_> = s.cronjobs.keys().cloned().collect();
    for key in keys {
        let (ns, name) = (&key.0, &key.1);
        let meta = s.cronjobs[&key].meta.clone();
        // 历史清理：成功、失败各留最近几个
        let jobs = cron_jobs(s, &meta);
        // status.lastSuccessfulTime：成功的 Job 里最晚的结束时间
        let latest = s
            .jobs
            .values()
            .filter(|j| {
                j.meta.namespace == *ns
                    && j.meta.owner.as_ref() == Some(&("CronJob".to_string(), name.clone()))
                    && j.condition == Some("Complete")
            })
            .filter_map(|j| j.completion_time)
            .max();
        if let Some(t) = latest {
            let c = s.cronjobs.get_mut(&key).unwrap();
            if c.last_success.is_none_or(|x| x < t) {
                c.last_success = Some(t);
            }
        }
        let (sl, fl) = {
            let c = &s.cronjobs[&key];
            (c.success_limit as usize, c.failed_limit as usize)
        };
        for (cond, limit) in [("Complete", sl), ("Failed", fl)] {
            let done: Vec<&String> = jobs
                .iter()
                .filter(|j| j.2 == Some(cond))
                .map(|j| &j.0)
                .collect();
            if done.len() > limit {
                for jn in done.iter().take(done.len() - limit) {
                    s.jobs.remove(&(ns.clone(), (*jn).clone()));
                    cascade_delete(s, ns, "Job", jn);
                }
            }
        }
        let c = &s.cronjobs[&key];
        if c.suspend {
            continue;
        }
        let Some(at) = c
            .schedule
            .due_in(c.last_schedule.unwrap_or(c.created), now, &c.zone)
        else {
            continue;
        };
        // 错过太久（控制面停机、挂起后恢复等）：不补跑，等下一个计划时间
        if let Some(d) = c.starting_deadline {
            if now.saturating_sub(at) > d {
                if c.missed != Some(at) {
                    let c = s.cronjobs.get_mut(&key).unwrap();
                    c.missed = Some(at);
                    let msg = format!(
                        "{ns}/{name}: missed the scheduled time {} by more than startingDeadlineSeconds ({d}s), not starting",
                        crate::k8s::rfc3339(at)
                    );
                    let obj = Some(crate::state::ObjRef::of(s, "CronJob", ns, name));
                    s.event_for(
                        obj,
                        "control-plane",
                        "cronjob-controller",
                        "cronjob.missed",
                        &msg,
                    );
                }
                continue;
            }
        }
        let active: Vec<String> = cron_jobs(s, &meta)
            .into_iter()
            .filter(|j| j.2.is_none())
            .map(|j| j.0)
            .collect();
        let c = s.cronjobs.get_mut(&key).unwrap();
        c.last_schedule = Some(at);
        if !active.is_empty() {
            match c.concurrency {
                Concurrency::Allow => {}
                Concurrency::Forbid => {
                    c.skipped += 1;
                    let msg = format!("{ns}/{name}: skipped, previous run still active");
                    let obj = Some(crate::state::ObjRef::of(s, "CronJob", ns, name));
                    s.event_for(
                        obj,
                        "control-plane",
                        "cronjob-controller",
                        "cronjob.skip",
                        &msg,
                    );
                    continue;
                }
                Concurrency::Replace => {
                    for jn in &active {
                        s.jobs.remove(&(ns.clone(), jn.clone()));
                        cascade_delete(s, ns, "Job", jn);
                    }
                }
            }
        }
        let c = s.cronjobs.get_mut(&key).unwrap();
        c.seq += 1;
        let job_name = format!("{name}-{}", c.seq);
        let mut labels = c.job_labels.clone();
        labels.push(("cronjob-name".into(), name.clone()));
        let job = Job {
            meta: Meta {
                name: job_name.clone(),
                namespace: ns.clone(),
                labels,
                owner: Some(("CronJob".into(), name.clone())),
                owner_uid: c.meta.uid.clone(),
                ..Default::default()
            },
            template: c.template.clone(),
            completions: c.completions,
            parallelism: c.parallelism,
            backoff_limit: c.backoff_limit,
            created: now,
            seq: 0,
            succeeded: 0,
            failed: 0,
            active: 0,
            condition: None,
            completion_time: None,
            ext: c.job_ext.clone(),
        };
        s.jobs.insert((ns.clone(), job_name.clone()), job);
        let msg = format!("{ns}/{name} -> job {job_name}");
        let obj = Some(crate::state::ObjRef::of(s, "CronJob", ns, name));
        s.event_for(
            obj,
            "control-plane",
            "cronjob-controller",
            "cronjob.run",
            &msg,
        );
    }
}

/// CronJob 删掉时连同它建的 Job 和 Pod 一起删。
pub fn delete_cronjob_jobs(s: &mut State, ns: &str, name: &str) {
    let meta = Meta {
        name: name.into(),
        namespace: ns.into(),
        labels: vec![],
        owner: None,
        ..Default::default()
    };
    for (jn, _, _, _) in cron_jobs(s, &meta) {
        s.jobs.remove(&(ns.to_string(), jn.clone()));
        cascade_delete(s, ns, "Job", &jn);
    }
}

pub fn reconcile(s: &mut State) {
    reconcile_cronjobs(s, unix_now());
    reconcile_daemonsets(s);
    reconcile_statefulsets(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        // 2026-12-25 00:00:00 UTC，周五
        let t = 1_798_156_800;
        assert_eq!(civil(t), (2026, 12, 25, 0, 0, 5));
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 4));
        assert_eq!(civil(951_782_400), (2000, 2, 29, 0, 0, 2));
    }

    #[test]
    fn cron_schedules() {
        let t = 1_798_156_800; // 周五 00:00
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(s.due(t, t + 14 * 60), None);
        assert_eq!(s.due(t, t + 15 * 60 + 30), Some(t + 15 * 60));
        let s = Schedule::parse("30 9 * * 1-5").unwrap(); // 工作日 9:30
        assert_eq!(s.due(t, t + 9 * 3600 + 29 * 60), None);
        assert_eq!(
            s.due(t, t + 9 * 3600 + 31 * 60),
            Some(t + 9 * 3600 + 30 * 60)
        );
        let sat = t + 86400;
        assert_eq!(s.due(sat, sat + 10 * 3600), None);
        let s = Schedule::parse("@daily").unwrap();
        assert_eq!(s.due(t, t + 86400 + 5), Some(t + 86400));
        // 日和星期都限定：满足其一
        let s = Schedule::parse("0 0 1 * 5").unwrap();
        assert_eq!(s.due(t - 60, t + 1), Some(t));
        assert_eq!(Schedule::parse("@every 30s"), Ok(Schedule::Every(30)));
        assert_eq!(Schedule::parse("@every 2m"), Ok(Schedule::Every(120)));
        assert!(Schedule::parse("61 * * * *").is_err());
        assert!(Schedule::parse("* * *").is_err());
        assert_eq!(
            Schedule::Every(10).due(100, 105),
            None,
            "not due before the interval"
        );
        assert_eq!(Schedule::Every(10).due(100, 111), Some(111));
    }

    #[test]
    fn cron_starting_deadline() {
        let st = crate::new_state();
        let mut s = st.lock().unwrap();
        let j = Json::parse(
            r#"{"spec":{"schedule":"* * * * *","startingDeadlineSeconds":10,"jobTemplate":{"spec":{"template":{"spec":{"program":"1 ."}}}}}}"#,
        )
        .unwrap();
        let meta = Meta {
            name: "c".into(),
            namespace: "default".into(),
            ..Meta::default()
        };
        let t0 = 1_798_156_800;
        s.cronjobs.insert(
            ("default".into(), "c".into()),
            CronJob::parse(meta, &j, t0).unwrap(),
        );
        // 30 秒后才轮到：超过 10 秒的期限，不跑
        reconcile_cronjobs(&mut s, t0 + 60 + 30);
        assert!(s.jobs.is_empty());
        assert_eq!(s.cronjobs.values().next().unwrap().missed, Some(t0 + 60));
        // 下一分钟及时轮到：跑
        reconcile_cronjobs(&mut s, t0 + 120 + 2);
        assert_eq!(s.jobs.len(), 1);
        assert!(CronJob::parse(Meta::default(), &Json::parse(r#"{"spec":{"schedule":"CRON_TZ=UTC * * * * *","jobTemplate":{"spec":{"template":{"spec":{"program":"1 ."}}}}}}"#).unwrap(), 0).is_err());
    }

    #[test]
    fn cron_time_zones() {
        use crate::tz::Zone;
        let t = 1_798_156_800; // 2026-12-25 周五 00:00 UTC
        let tokyo = Zone::from_posix("Asia/Tokyo", "JST-9").unwrap();
        let s = Schedule::parse("0 9 * * *").unwrap();
        // 东京 9:00 = UTC 0:00
        assert_eq!(s.due_in(t - 120, t + 30, &tokyo), Some(t));
        assert_eq!(s.due_in(t - 120, t + 30, &Zone::utc("UTC")), None);
        // 纽约：7 月是 EDT（UTC-4），1 月是 EST（UTC-5）
        let ny = Zone::from_posix("America/New_York", "EST5EDT,M3.2.0,M11.1.0").unwrap();
        let jul1 = 1_782_864_000; // 2026-07-01 00:00 UTC
        assert_eq!(
            s.due_in(jul1, jul1 + 14 * 3600, &ny),
            Some(jul1 + 13 * 3600)
        );
        let jan15 = 1_800_000_000 - 1_800_000_000 % 86400; // 2027-01-15 00:00 UTC
        assert_eq!(
            s.due_in(jan15, jan15 + 15 * 3600, &ny),
            Some(jan15 + 14 * 3600)
        );
        // 夏令时开始那天（2026-03-08）2:30 不存在，不触发
        let s = Schedule::parse("30 2 * * *").unwrap();
        let mar8 = 1_772_928_000; // 2026-03-08 00:00 UTC
        assert_eq!(s.due_in(mar8, mar8 + 86400 - 60, &ny), None);
    }
}
