//! 调度器：和 kube-scheduler 一样分两步 —— 过滤（filter）不满足条件的节点，再给剩下的打分（score）。
//!
//! 过滤条件：节点 Ready、有空的任务槽（节点在 HELLO 里报 `slots=`：内核节点默认每个 CPU 一个，
//! 老节点和默认的模拟节点是一个）、支持任务所需的全部 caps、
//! `require_vmx` 时节点必须已开启硬件虚拟化（VT-x 或 AMD-V）、指定了节点名时只能选它、
//! `nodeSelector` 的其余键值必须和节点标签（`virt`、`l2`、`nested` 等）完全一致。
//! 打分：空闲内存越多越好，历史分配越少越好（把任务摊开）。
use crate::state::{Node, Phase, State, Task, TaskSpec};
use crate::Shared;
use ak_proto::Line;
use std::collections::BTreeMap;
use std::thread;
use std::time::Duration;

pub fn feasible(n: &Node, t: &Task) -> bool {
    n.ready()
        && (n.running.len() < n.slots.max(1) as usize || !t.spec.ports.is_empty())
        // 服务型 Pod 只能去有 Pod 网络的节点，不占任务槽；自己监听端口的镜像容器也要 Pod 网络（占任务槽）
        && (t.spec.ports.is_empty() || n.pod_ip.is_some())
        && (!crate::netsvc::image_server(t) || n.pod_ip.is_some())
        && t.spec.node.as_ref().map_or(true, |want| *want == n.name)
        && fits(n, &t.spec)
        && crate::resources::fits_with(n, &t.spec.resources, t.spec.overhead).is_ok()
}

/// 节点本身满足 Pod 规格的约束（不看节点忙不忙、也不看 nodeName）。DaemonSet 用它挑节点。
pub fn fits(n: &Node, spec: &TaskSpec) -> bool {
    fits_labels(n, spec) && untolerated(n, spec).is_none()
}

/// 节点上不被 Pod 容忍的 NoSchedule / NoExecute 污点。
pub fn untolerated(n: &Node, spec: &TaskSpec) -> Option<crate::placement::Taint> {
    crate::placement::blocking_taint(&n.user.effective_taints(), &spec.tolerations).cloned()
}

/// 拓扑分布按这些节点算域（nodeAffinityPolicy: Honor）。
pub fn fits_labels_pub(n: &Node, spec: &TaskSpec) -> bool {
    fits_labels(n, spec)
}

/// 不看污点的部分：caps、vmx、runtimeClass、nodeSelector、nodeAffinity。
fn fits_labels(n: &Node, spec: &TaskSpec) -> bool {
    let labels = crate::k8s::node_labels(n);
    crate::placement::required_ok(&spec.affinity, &n.name, &labels) && fits_basic(n, spec)
}

fn fits_basic(n: &Node, spec: &TaskSpec) -> bool {
    spec.caps.iter().all(|c| n.caps.contains(c))
        && (!spec.require_vmx || n.vmx == "on")
        // runtimeClassName: l2 只能落到 L2 自检通过的节点
        && (spec.runtime.as_deref() != Some("l2") || n.l2 == "pass")
        // 节点自己报告内存紧张时不再往上放（相当于 kubelet 的 memory-pressure 污点）
        && !n.mem_pressure
        // 用户态程序（binary）只能落到内核支持 ring 3 进程的节点
        && (spec.binary.is_none() || n.features.iter().any(|f| f == "usermode"))
        // OCI 镜像只能落到内核有 Linux 系统调用 ABI 的节点（HELLO 的 feat=oci）
        && (spec.image.is_none() || n.features.iter().any(|f| f == "oci"))
        && (spec.selector.is_empty() || {
            let labels = crate::k8s::node_labels(n);
            spec.selector
                .iter()
                .all(|(k, v)| labels.iter().any(|(lk, lv)| lk == k && lv == v))
        })
}

/// 节点上 CPU 调度的优先级（RUN 的 `prio=`，1 最高、3 最低；0 留给节点内核自己的线程）。
/// k8s 只按 QoS 给 cgroup 分 CPU 份额，这里把 PriorityClass 的值也算进来：
/// - 值 ≥ 1000（用户定义的高优先级、系统级的 `system-*-critical`），或者 QoS 是 Guaranteed：1；
/// - 值小于 0，或者值是 0（默认）且 QoS 是 BestEffort（什么资源都没写）：3；
/// - 其余（值在 1–999 之间、Burstable）：2。
pub fn cpu_priority(spec: &TaskSpec) -> u8 {
    let qos = crate::resources::qos(&spec.resources);
    if spec.priority >= 1000 || qos == "Guaranteed" {
        1
    } else if spec.priority < 0 || (spec.priority == 0 && qos == "BestEffort") {
        3
    } else {
        2
    }
}

pub fn score(n: &Node) -> i64 {
    n.free_mb as i64 - (n.assigned as i64) * 4
}

/// 一轮调度；返回本轮绑定的任务数。
pub fn tick(s: &mut State) -> usize {
    // 健康检查：失联节点上的任务重排
    let stale: Vec<String> = s
        .nodes
        .values()
        .filter(|n| {
            n.connected
                && !n.ready()
                && (!n.running.is_empty()
                    || s.tasks.values().any(|t| {
                        !t.spec.ports.is_empty()
                            && t.phase == Phase::Running
                            && t.node.as_deref() == Some(n.name.as_str())
                    }))
        })
        .map(|n| n.name.clone())
        .collect();
    for n in stale {
        s.node_lost(&n, "not ready (heartbeat timeout)");
    }
    // NoExecute 污点：不容忍的 Pod 驱逐掉（容忍里写了 tolerationSeconds 的到时间再驱逐）
    let now = crate::state::unix_now();
    let evict: Vec<(u64, String)> = s
        .tasks
        .values()
        .filter(|t| t.phase == Phase::Running)
        .filter_map(|t| {
            let n = s.nodes.get(t.node.as_deref()?)?;
            let at = crate::placement::evict_at(&n.user.effective_taints(), &t.spec.tolerations)?;
            (at <= now).then(|| (t.id, n.name.clone()))
        })
        .collect();
    for (id, node) in evict {
        let obj = s.tasks.get(&id).map(crate::state::ObjRef::pod);
        let who = s
            .tasks
            .get(&id)
            .map(|t| format!("{}/{}", t.meta.namespace, t.meta.name))
            .unwrap_or_default();
        s.event_for(
            obj,
            "control-plane",
            "taint-eviction-controller",
            "TaintManagerEviction",
            &format!("Marking for deletion Pod {who} (NoExecute taint on node {node})"),
        );
        s.disrupted.insert(id);
        crate::lifecycle::delete(s, id, None);
    }
    s.expire_adoptions();
    crate::governance::expire(s);

    // 优先级高的先调度，同优先级按创建顺序（PriorityClass）
    let mut pending: Vec<(i64, u64)> = s
        .tasks
        .values()
        .filter(|t| t.phase == Phase::Pending)
        // 有调度门的 Pod 不进调度队列（Kubernetes 的 SchedulingGated）
        .filter(|t| t.spec.gates.is_empty())
        .map(|t| (t.spec.priority, t.id))
        .collect();
    pending.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let pending: Vec<u64> = pending.into_iter().map(|(_, id)| id).collect();
    let mut bound = 0;
    for &id in &pending {
        let t = &s.tasks[&id];
        // 卷：PVC 要已绑定；ReadWriteOnce 的卷正在某个节点上用着时只能去那个节点
        let pin = match crate::storage::schedule_check(s, t) {
            Ok(p) => p,
            Err(why) => {
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = format!("Unschedulable: {why}");
                continue;
            }
        };
        // 每个 Pod 有自己的 IP，同一节点上的 Pod 端口不冲突；节点的 Pod 网段用完了才放不下
        // 落在节点磁盘上的卷（hostPath、local）：只能去有磁盘的节点
        let disk = crate::storage::needs_disk(s, t);
        // schedule Hook：每个节点跑一遍（否决、打分、输出）
        let hooked: BTreeMap<String, crate::governance::SchedVerdict> =
            if crate::governance::has_schedule_hooks(s) {
                s.nodes
                    .keys()
                    .map(|n| (n.clone(), crate::governance::schedule_eval(s, t, n)))
                    .collect()
            } else {
                BTreeMap::new()
            };
        let hook_ok = |n: &str| hooked.get(n).is_none_or(|v| v.veto.is_none());
        let candidates: Vec<&crate::state::Node> = s
            .nodes
            .values()
            .filter(|n| {
                feasible(n, t)
                    && crate::netsvc::has_free_pod_ip(s, &n.name)
                    && pin.as_ref().is_none_or(|p| *p == n.name)
                    && (!disk || n.disk_mb > 0)
                    && crate::topology::check(s, t, n).is_ok()
                    && crate::resources::extended_short(s, &n.name, &t.spec.resources).is_none()
                    && hook_ok(&n.name)
            })
            .collect();
        // schedule Hook 的分数在候选节点之间归一化到 0..=MAX_HOOK_SCORE（和 Kubernetes 打分插件的 NormalizeScore
        // 一样）：几个 Hook 加起来、分数写得多大都不会压过亲和性的偏好分以外的东西太多，节点之间的先后不变
        let raw: Vec<i64> = candidates
            .iter()
            .map(|n| hooked.get(&n.name).map_or(0, |v| v.score))
            .collect();
        let norm = crate::governance::normalize_scores(&raw);
        let hook_score = |name: &str| {
            candidates
                .iter()
                .position(|n| n.name == name)
                .map_or(0, |i| norm[i])
        };
        let best = candidates
            .iter()
            .copied()
            .max_by_key(|n| {
                // 要 http 工具的 Pod 优先去有上联网卡的节点（只接了 Pod 网络的节点只能访问集群里的地址）
                let uplink =
                    t.spec.caps.iter().any(|c| c == "http" || c == "tcp") && n.ip.is_some();
                // 偏好的节点亲和性加分，没容忍的 PreferNoSchedule 污点减分
                let labels = crate::k8s::node_labels(n);
                let pref = crate::placement::preferred_score(&t.spec.affinity, &n.name, &labels)
                    - 100
                        * crate::placement::soft_taints(
                            &n.user.effective_taints(),
                            &t.spec.tolerations,
                        ) as i64
                    + crate::topology::score(s, t, n)
                    + hook_score(&n.name);
                (pref, uplink, score(n), std::cmp::Reverse(n.name.clone()))
            })
            .map(|n| n.name.clone());
        let Some(name) = best else {
            // schedule Hook 否决了所有放得下的节点
            let vetoed: Vec<u64> = s
                .nodes
                .values()
                .filter(|n| feasible(n, t) && crate::netsvc::has_free_pod_ip(s, &n.name))
                .filter_map(|n| hooked.get(&n.name).and_then(|v| v.veto))
                .collect();
            // 否决时 Hook 的输出进事件流（理由一变才记，和下面的审计一样）
            let notes: Vec<(String, u64, String)> = hooked
                .iter()
                .filter(|(_, v)| v.veto.is_some())
                .flat_map(|(n, v)| v.notes.iter().map(|(id, t)| (n.clone(), *id, t.clone())))
                .collect();
            if !vetoed.is_empty() {
                let hook = vetoed[0];
                let why = format!(
                    "Unschedulable: denied by schedule hook #{hook} on {} node(s)",
                    vetoed.len()
                );
                let t = s.tasks.get_mut(&id).unwrap();
                if t.reason != why {
                    t.reason = why.clone();
                    let pod = format!("{}/{}", t.meta.namespace, t.meta.name);
                    let user = s
                        .hooks
                        .get(&hook)
                        .map(|h| h.user.clone())
                        .unwrap_or_default();
                    crate::governance::audit(s, "schedule.deny", &user, hook, &pod, "", "", &why);
                    for (node, id, text) in notes {
                        s.event(
                            "control-plane",
                            &format!("hook:{id}"),
                            "schedule",
                            &format!("{pod} on {node}: {}", text.trim()),
                        );
                    }
                }
                continue;
            }
            // 抢占：只因为更低优先级的 Pod 占着任务槽或端口而放不下时，让出位置
            if let Some(msg) = preempt(s, id, pin.as_deref(), disk) {
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = msg;
                continue;
            }
            let t = &s.tasks[&id];
            let ready: Vec<&Node> = s.nodes.values().filter(|n| n.ready()).collect();
            if disk && !ready.is_empty() && ready.iter().all(|n| n.disk_mb == 0) {
                let total = s.nodes.len();
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = format!(
                    "Unschedulable: 0/{total} nodes are available: {total} node(s) have no local disk"
                );
                continue;
            }
            // 服务型 Pod 要节点在 Pod 网络里（内核节点要接 akd --pod-net，模拟节点自带）
            if !t.spec.ports.is_empty()
                && !ready.is_empty()
                && ready.iter().all(|n| n.pod_ip.is_none())
            {
                let total = s.nodes.len();
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = format!(
                    "Unschedulable: 0/{total} nodes are available: {total} node(s) are not on the pod network"
                );
                continue;
            }
            // Pod 网段：只看在别的方面都放得下的节点（都放不下时下面按原因说明）
            let cand: Vec<&&Node> = ready
                .iter()
                .filter(|n| fits(n, &t.spec) && crate::topology::check(s, t, n).is_ok())
                .collect();
            if !cand.is_empty()
                && cand
                    .iter()
                    .all(|n| !crate::netsvc::has_free_pod_ip(s, &n.name))
            {
                let total = s.nodes.len();
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = format!(
                    "Unschedulable: 0/{total} nodes are available: node(s) have no free pod IP in their podCIDR"
                );
                continue;
            }
            // 没有一个就绪节点满足 nodeSelector / caps / runtimeClass 这些约束
            if !ready.is_empty()
                && !ready.iter().any(|n| {
                    fits(n, &t.spec)
                        && crate::topology::check(s, t, n).is_ok()
                        // nodeName / kubernetes.io/hostname 指定的节点
                        && t.spec.node.as_ref().is_none_or(|w| *w == n.name)
                })
            {
                let total = s.nodes.len();
                // 和 kube-scheduler 一样按原因分组计数
                let mut counts: Vec<(String, usize)> = Vec::new();
                for n in &ready {
                    let labels = crate::k8s::node_labels(n);
                    let sel_ok = t
                        .spec
                        .selector
                        .iter()
                        .all(|(k, v)| labels.iter().any(|(lk, lv)| lk == k && lv == v))
                        && crate::placement::required_ok(&t.spec.affinity, &n.name, &labels)
                        && t.spec.node.as_ref().is_none_or(|w| *w == n.name);
                    let r = if !sel_ok {
                        "didn't match Pod's node affinity/selector".to_string()
                    } else if let Some(tn) = untolerated(n, &t.spec) {
                        if tn.key == crate::placement::UNSCHEDULABLE {
                            "were unschedulable".to_string()
                        } else if tn.value.is_empty() {
                            format!("had untolerated taint {{{}: }}", tn.key)
                        } else {
                            format!("had untolerated taint {{{}: {}}}", tn.key, tn.value)
                        }
                    } else if t.spec.image.is_some() && !n.features.iter().any(|f| f == "oci") {
                        // OCI 镜像要内核的 Linux 系统调用 ABI（模拟节点、老内核没有）
                        "cannot run container images (no feat.oci)".to_string()
                    } else if !fits(n, &t.spec) {
                        "don't have what the pod needs (caps, vmx or runtimeClass)".to_string()
                    } else if let Err(r) = crate::topology::check(s, t, n) {
                        r.to_string()
                    } else {
                        "don't have what the pod needs (caps, vmx or runtimeClass)".to_string()
                    };
                    match counts.iter_mut().find(|(x, _)| *x == r) {
                        Some(c) => c.1 += 1,
                        None => counts.push((r, 1)),
                    }
                }
                let why = counts
                    .iter()
                    .map(|(r, c)| format!("{c} node(s) {r}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = format!("Unschedulable: 0/{total} nodes are available: {why}");
                continue;
            }
            // 没有节点放得下请求的资源（不看忙不忙）时，和 kube-scheduler 一样说明缺什么
            let short: Vec<String> = ready
                .iter()
                .filter(|n| fits(n, &t.spec))
                .filter_map(|n| {
                    crate::resources::fits_with(n, &t.spec.resources, t.spec.overhead)
                        .err()
                        .map(String::from)
                        .or_else(|| crate::resources::extended_short(s, &n.name, &t.spec.resources))
                })
                .collect();
            if !ready.is_empty()
                && !short.is_empty()
                && short.len() == ready.iter().filter(|n| fits(n, &t.spec)).count()
            {
                let mut kinds: Vec<String> = short.clone();
                kinds.sort();
                kinds.dedup();
                let why = kinds
                    .iter()
                    .map(|k| {
                        format!(
                            "{} Insufficient {k}",
                            short.iter().filter(|x| x == &k).count()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let total = s.nodes.len();
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = format!("Unschedulable: 0/{total} nodes are available: {why}");
            }
            continue;
        };
        // OCI 镜像：节点选好了、绑定之前先拉好（kubelet 在节点上拉，这里由控制面拉，见 oci.rs）
        let img_run = match crate::oci::prepare(s, id) {
            Ok(r) => r,
            Err(why) => {
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = why;
                continue;
            }
        };
        // WaitForFirstConsumer 的 PVC：节点选好了，在这个节点上建卷并绑定
        if let Err(why) = crate::storage::select_node_for_claims(s, id, &name) {
            let t = s.tasks.get_mut(&id).unwrap();
            t.reason = format!("Unschedulable: {why}");
            continue;
        }
        // 外部 CSI 驱动的卷：先在这个节点上 attach、NodeStage、NodePublish（csi/ 的后台线程不拿锁调驱动），
        // 好了才发 RUN
        if let Err(why) = crate::csi::node_ready(s, id, &name) {
            let t = s.tasks.get_mut(&id).unwrap();
            t.reason = why;
            continue;
        }
        // 这一次运行的实时输出从头开始
        crate::stdio::reset(s, id);
        let t = &s.tasks[&id];
        // 绑定前解析 env（ConfigMap / Secret 取当时的最新值）
        let env = match crate::k8s::resolve_env(s, &t.meta.namespace, &t.spec.env) {
            Ok(mut e) => {
                // 和 downward API 一样，Pod 总能读到自己的名字和命名空间（http 工具按它补全短域名）
                for (k, v) in [
                    ("POD_NAMESPACE", &t.meta.namespace),
                    ("POD_NAME", &t.meta.name),
                ] {
                    if !e.iter().any(|(x, _)| x == k) {
                        e.insert(0, (k.to_string(), v.clone()));
                    }
                }
                // 镜像容器：镜像配置里的环境变量在前（Pod 的同名变量盖过它们），HOSTNAME 是 Pod 名
                if let Some(r) = &img_run {
                    let mut pre: Vec<(String, String)> = Vec::new();
                    for (k, v) in r.env.iter().chain(std::iter::once(&(
                        "HOSTNAME".to_string(),
                        t.meta.name.clone(),
                    ))) {
                        if !e.iter().any(|(x, _)| x == k) && !pre.iter().any(|(x, _)| x == k) {
                            pre.push((k.clone(), v.clone()));
                        }
                    }
                    pre.append(&mut e);
                    e = pre;
                }
                e
            }
            Err(why) => {
                let t = s.tasks.get_mut(&id).unwrap();
                t.reason = format!("CreateContainerConfigError: {why}");
                continue;
            }
        };
        let caps = if t.spec.caps.is_empty() {
            "-".to_string()
        } else {
            t.spec.caps.join(",")
        };
        let mut line = Line::new("RUN")
            .num("task", id)
            .num(
                "fuel",
                crate::resources::effective_fuel(t.spec.fuel, &t.spec.resources),
            )
            .kv("caps", &caps)
            .num("prio", u64::from(cpu_priority(&t.spec)));
        if t.spec.resources.mem_lim > 0 {
            line = line.num("mem", t.spec.resources.mem_lim);
        }
        // 节点上按时间分 CPU：requests.cpu 是权重，limits.cpu 是带宽上限（毫核）
        if t.spec.resources.cpu_req > 0 {
            line = line.num("cpu", t.spec.resources.cpu_req);
        }
        if t.spec.resources.cpu_lim > 0 {
            line = line.num("cpulim", t.spec.resources.cpu_lim);
        }
        if let Some(r) = &t.spec.runtime {
            line = line.kv("iso", r);
        }
        // 用户态程序：Pod 里的路径和参数（一行一个）
        if let Some(b) = &t.spec.binary {
            line = line.text("bin", b);
            if !t.spec.args.is_empty() {
                line = line.text("args", &t.spec.args.join("\n"));
            }
        }
        // 镜像容器：命令和参数（按 Kubernetes 的规则合好的 argv）、镜像的参数
        if let Some(r) = &img_run {
            line = line.text("bin", &r.argv[0]);
            if r.argv.len() > 1 {
                line = line.text("args", &r.argv[1..].join("\n"));
            }
            // 节点的交换区和 OOM：Pod 的 requests.memory 和 QoS 类（LimitedSwap、oom_score_adj）
            line = line.text(
                "img",
                &format!(
                    "{}\nmemreq {}\nqos {}",
                    r.wire,
                    t.spec.resources.mem_req,
                    crate::resources::qos(&t.spec.resources)
                ),
            );
            // 多容器 Pod 的其余容器
            if let Some(c) = &r.ctrs {
                line = line.text("ctrs", c);
            }
        }
        if let Some((uid, gid)) = t
            .spec
            .run_as
            .or_else(|| img_run.as_ref().and_then(|r| r.run_as))
        {
            line = line.num("uid", uid as u64).num("gid", gid as u64);
        }
        if !env.is_empty() {
            line = line.text("env", &crate::k8s::env_wire(&env));
        }
        // 落在节点磁盘上的挂载：节点直接读写
        let local = crate::storage::local_mounts(s, t);
        if !local.is_empty() {
            line = line.text("local", &local.join("\n"));
        }
        // NetworkPolicy：直连 IP 时的出站白名单；服务型 Pod 允许的来源
        if let Some(list) = crate::netpol::egress_list(s, t) {
            line = line.text("egress", &list.join(","));
        }
        // exec、attach、logs -f 要实时看输出，或者 Pod 要读 stdin：节点把输出实时送上来
        if crate::stdio::run_streams(s, id) {
            line = line.kv("stream", "1");
        }
        let serving = t.spec.ports.first().copied();
        // 这个 Pod 自己的 IP（节点在 Pod 网络里时）
        let own_ip = crate::netsvc::alloc_pod_ip(s, &name);
        // 每个 Pod 一个网络命名空间（内核节点）：不管是不是服务型 Pod 都带上它自己的地址，
        // 它发起的连接用这个源地址；内核二层 Pod 网络上的 Pod 还有 IPv6 地址（双栈）
        if let Some(ip) = &own_ip {
            line = line.kv("podip", ip);
            if let Some(v6) = ak_proto::ipv6::pod6_text(ip) {
                line = line.kv("podip6", &v6);
            }
        }
        let mut allow_sent = None;
        if let Some(port) = serving {
            line = line.num("serve", u64::from(port));
            match t.spec.port_proto(port) {
                "http" => {}
                p => line = line.kv("proto", p),
            }
            let allow = crate::netpol::allow_list(s, t);
            if let Some(a) = &allow {
                line = line.text("allow", &a.join(","));
            }
            // 节点上并发处理请求的设置（Pod 的注解，见 ak-agent 的 svcpar.rs）
            for (k, v) in serve_limits(s, t) {
                line = line.num(k, v);
            }
            allow_sent = Some(allow.map(|a| a.join(",")).unwrap_or_else(|| "-".into()));
        }
        // spec.agent：预算、要批准的工具、字符串上限；开了检查点时带上最新的检查点
        let line = crate::governance::run_fields(t, line);
        let line = crate::checkpoint::run_fields(s, t, line);
        let line = line
            .num("run", u64::from(t.attempts + 1))
            .text("prog", &t.spec.src)
            .finish();
        // NetworkPolicy 按对端地址认人：新 Pod 的地址先下发给放行它的服务型 Pod（POLICY 在 RUN 之前发出），
        // 免得它一开始就发起的连接因为白名单里还没有它的地址被拒绝
        if own_ip.is_some() && !s.netpols.is_empty() {
            let old = s.tasks.get(&id).and_then(|t| t.pod_ip.clone());
            s.tasks.get_mut(&id).unwrap().pod_ip = own_ip.clone();
            crate::netpol::refresh(s);
            s.tasks.get_mut(&id).unwrap().pod_ip = old;
        }
        // 高可用：绑定结果先复制给多数副本再发 RUN（ha::run 里发），主副本这时挂了，新主副本
        // 知道这个 Pod 绑在哪个节点上，节点重新注册时没报告它就重排，不会两处都跑
        let ha = s.ha.is_some();
        let node = s.nodes.get_mut(&name).unwrap();
        if !node.connected || node.tx.is_none() {
            continue;
        }
        if ha {
            s.held_runs.push((name.clone(), line));
        } else if !node.send(line) {
            continue;
        }
        let node = s.nodes.get_mut(&name).unwrap();
        if serving.is_none() && !node.running.contains(&id) {
            node.running.push(id);
        }
        node.assigned += 1;
        let s_ip = node.ip.clone();
        let p_ip = own_ip.or_else(|| node.pod_ip.clone());
        let t = s.tasks.get_mut(&id).unwrap();
        t.phase = Phase::Running;
        t.nominated = None;
        t.node = Some(name.clone());
        t.attempts += 1;
        t.reason.clear();
        t.pod_ip = p_ip;
        t.policy_sent = allow_sent;
        if serving.is_some() {
            // 节点回 SERVING 之后才算就绪（Endpoints 才会列出它）
            t.reason = "Starting".into();
        }
        t.started = Some(crate::state::unix_now());
        t.host_ip = s_ip.clone();
        let msg = format!(
            "Successfully assigned {}/{} to {name}",
            t.meta.namespace, t.meta.name
        );
        let obj = Some(crate::state::ObjRef::pod(t));
        s.event_for(obj, &name, "scheduler", "task.bind", &msg);
        bound += 1;
    }
    scheduling_events(s, &pending);
    bound
}

/// 给放不下的 Pod `id` 找一个能靠抢占腾出来的节点：挡着它的（非服务型 Pod 占的任务槽；服务型 Pod
/// 冲突的端口）全是优先级更低的 Pod。选要删的 Pod 里最高优先级最低、个数最少的节点，删掉它们
/// （事件 `Preempted`），记下 nominatedNodeName。返回给 Pod 的状态说明；不能抢占时返回 None。
fn preempt(s: &mut State, id: u64, pin: Option<&str>, disk: bool) -> Option<String> {
    let t = s.tasks.get(&id)?;
    if t.spec.preempt_never {
        return None;
    }
    let prio = t.spec.priority;
    // 已经抢占过、被删的 Pod 还在节点上收尾：等着，不再删别的
    if let Some(n) = t.nominated.clone() {
        if let Some(node) = s.nodes.get(&n) {
            let freeing = node.running.iter().any(|r| !s.tasks.contains_key(r));
            if freeing && node.ready() {
                return Some(format!(
                    "Unschedulable: waiting for preempted pods on {n} to finish"
                ));
            }
        }
    }
    let serving = !t.spec.ports.is_empty();
    let mut best: Option<(usize, i64, usize, String, Vec<u64>)> = None;
    for n in s.nodes.values() {
        let base = n.ready()
            && (!serving || n.pod_ip.is_some())
            && t.spec.node.as_ref().is_none_or(|w| *w == n.name)
            && fits(n, &t.spec)
            && crate::resources::fits_with(n, &t.spec.resources, t.spec.overhead).is_ok()
            && pin.is_none_or(|p| p == n.name)
            && (!disk || n.disk_mb > 0);
        if !base {
            continue;
        }
        // Pod 间亲和 / 反亲和、拓扑分布：被这个节点上更低优先级的 Pod 挡住时，它们里面碍事的是受害者
        let mut victims: Vec<u64> = Vec::new();
        if crate::topology::check(s, t, n).is_err() {
            let mut lower: Vec<u64> = s
                .tasks
                .values()
                .filter(|o| {
                    o.id != id
                        && o.phase == Phase::Running
                        && o.node.as_deref() == Some(n.name.as_str())
                        && o.spec.priority < prio
                })
                .map(|o| o.id)
                .collect();
            if crate::topology::check_without(s, t, n, &lower).is_err() {
                continue;
            }
            // 按优先级从高到低试着放回去，放回去还能放下的就不删
            let mut order = lower.clone();
            order.sort_by_key(|v| (std::cmp::Reverse(s.tasks[v].spec.priority), *v));
            for v in order {
                let without: Vec<u64> = lower.iter().copied().filter(|x| *x != v).collect();
                if crate::topology::check_without(s, t, n, &without).is_ok() {
                    lower = without;
                }
            }
            victims = lower;
        }
        // 受害者：任务槽都满了时占着槽的优先级最低的那个（普通 Pod 要槽），和占着不够用的扩展资源的低优先级 Pod
        let busy = n.running.iter().filter(|r| !victims.contains(r)).count();
        if !serving && busy >= n.slots.max(1) as usize {
            if let Some(v) = n
                .running
                .iter()
                .copied()
                .filter(|r| s.tasks.contains_key(r) && !victims.contains(r))
                .min_by_key(|r| (s.tasks[r].spec.priority, std::cmp::Reverse(*r)))
                .or_else(|| n.running.first().copied())
            {
                if !victims.contains(&v) {
                    victims.push(v);
                }
            }
        }
        let mut enough = true;
        for (k, want) in &t.spec.resources.extended {
            let mut free = crate::resources::extended_free(s, &n.name, k);
            if free >= *want {
                continue;
            }
            let mut holders: Vec<&Task> = s
                .tasks
                .values()
                .filter(|o| {
                    o.id != id
                        && o.phase == Phase::Running
                        && o.node.as_deref() == Some(n.name.as_str())
                        && o.spec.priority < prio
                        && o.spec.resources.extended.iter().any(|(x, _)| x == k)
                })
                .collect();
            holders.sort_by_key(|o| (o.spec.priority, std::cmp::Reverse(o.id)));
            for o in holders {
                if free >= *want {
                    break;
                }
                if !victims.contains(&o.id) {
                    victims.push(o.id);
                    free += o
                        .spec
                        .resources
                        .extended
                        .iter()
                        .filter(|(x, _)| x == k)
                        .map(|(_, v)| *v)
                        .sum::<u64>();
                }
            }
            if free < *want {
                enough = false;
            }
        }
        if !enough || victims.is_empty() || victims.iter().any(|v| !s.tasks.contains_key(v)) {
            continue;
        }
        let top = victims
            .iter()
            .map(|v| s.tasks[v].spec.priority)
            .max()
            .unwrap_or(i64::MIN);
        if top >= prio {
            continue;
        }
        // 和 kube-scheduler 一样：先选违反 PDB 最少的，再选受害者优先级最低、个数最少的
        let viol = crate::pdb::violations(s, &victims);
        let cand = (viol, top, victims.len(), n.name.clone(), victims);
        if best
            .as_ref()
            .is_none_or(|b| (cand.0, cand.1, cand.2, &cand.3) < (b.0, b.1, b.2, &b.3))
        {
            best = Some(cand);
        }
    }
    let (_, _, _, node, victims) = best?;
    let (pns, pname) = (t.meta.namespace.clone(), t.meta.name.clone());
    for v in &victims {
        let obj = s.tasks.get(v).map(crate::state::ObjRef::pod);
        let msg = format!("Preempted by pod {pns}/{pname} on node {node}");
        s.event_for(obj, "scheduler", "default-scheduler", "Preempted", &msg);
        s.disrupted.insert(*v);
        s.delete_pod(*v);
    }
    let obj = s.tasks.get(&id).map(crate::state::ObjRef::pod);
    s.event_for(
        obj,
        "scheduler",
        "default-scheduler",
        "Preempting",
        &format!(
            "preempting {} lower-priority pod(s) on node {node}",
            victims.len()
        ),
    );
    if let Some(t) = s.tasks.get_mut(&id) {
        t.nominated = Some(node.clone());
    }
    Some(format!(
        "Unschedulable: preempting {} lower-priority pod(s) on {node}",
        victims.len()
    ))
}

/// 和 kube-scheduler 一样，放不下的 Pod 有 FailedScheduling 事件（取不到 ConfigMap / Secret 的是 Failed）。
/// 每个 Pod 每 10 秒最多发一次，内容一样的事件由 `State::event_for` 合成一条并计数。
fn scheduling_events(s: &mut State, pending: &[u64]) {
    let now = std::time::Instant::now();
    let mut out = Vec::new();
    for id in pending {
        let Some(t) = s.tasks.get_mut(id) else {
            continue;
        };
        if t.phase != Phase::Pending {
            continue;
        }
        let (point, msg) = if let Some(m) = t.reason.strip_prefix("Unschedulable: ") {
            ("pod.unschedulable", m.to_string())
        } else if let Some(m) = t.reason.strip_prefix("CreateContainerConfigError: ") {
            ("pod.config_error", format!("Error: {m}"))
        } else {
            continue;
        };
        if t.sched_event_at
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(10))
        {
            continue;
        }
        t.sched_event_at = Some(now);
        out.push((crate::state::ObjRef::pod(&*t), point, msg));
    }
    for (obj, point, msg) in out {
        s.event_for(Some(obj), "control-plane", "default-scheduler", point, &msg);
    }
}

pub fn run(st: Shared) {
    loop {
        {
            let mut s = st.lock().unwrap();
            // 高可用：只有主副本跑控制器和调度器
            if s.is_leader() {
                crate::k8s::reconcile(&mut s);
                crate::k8s_api::observe_watched(&s);
                tick(&mut s);
                crate::oci::forget_gone(&s);
                crate::egress::reap(&s);
                crate::uid::ensure(&mut s);
                crate::k8s_api::observe_watched(&s);
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TaskSpec;
    use std::sync::mpsc;
    use std::time::Instant;

    fn node(name: &str, vmx: &str, free: u64) -> (Node, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        (
            Node {
                name: name.into(),
                cpus: 1,
                mem_mb: 256,
                vmx: vmx.into(),
                virt: if vmx == "on" {
                    "svm".into()
                } else {
                    "none".into()
                },
                l2: if vmx == "on" {
                    "pass".into()
                } else {
                    "skip".into()
                },
                nested: false,
                ip: None,
                podnet: None,
                pod_ip: None,
                user: Default::default(),
                disk_mb: 0,
                devices: Vec::new(),
                features: Vec::new(),
                mem_pressure: false,
                caps: vec!["kv".into(), "ask".into()],
                version: "0.1".into(),
                free_mb: free,
                done: 0,
                hooks: 0,
                conn: 1,
                connected: true,
                last_seen: Instant::now(),
                running: Vec::new(),
                slots: 1,
                tx: Some(tx),
                assigned: 0,
                joined: crate::state::unix_now(),
            },
            rx,
        )
    }

    fn spec(src: &str) -> TaskSpec {
        TaskSpec {
            src: src.into(),
            fuel: 1000,
            ..TaskSpec::default()
        }
    }

    #[test]
    fn filters_and_scores() {
        let mut s = State::default();
        let (a, ra) = node("a", "unsupported", 10);
        let (b, rb) = node("b", "on", 20);
        s.nodes.insert("a".into(), a);
        s.nodes.insert("b".into(), b);
        let t1 = s.submit(TaskSpec {
            require_vmx: true,
            ..spec("1 .")
        });
        let t2 = s.submit(spec("2 ."));
        let t3 = s.submit(TaskSpec {
            caps: vec!["notify".into()],
            ..spec("3 .")
        });
        assert_eq!(tick(&mut s), 2);
        assert_eq!(s.tasks[&t1].node.as_deref(), Some("b")); // 只有 b 开了 VMX
        assert_eq!(s.tasks[&t2].node.as_deref(), Some("a")); // b 已忙
        assert_eq!(s.tasks[&t3].phase, Phase::Pending); // 没有节点支持 notify
        assert!(rb.try_recv().unwrap().starts_with("RUN task=1"));
        assert!(ra.try_recv().unwrap().starts_with("RUN task=2"));
        s.finish_task("b", t1, true, "1 ".into(), 3);
        assert_eq!(s.tasks[&t1].phase, Phase::Succeeded);
        assert!(s.nodes["b"].running.is_empty());
    }

    #[test]
    fn task_slots_bound_concurrent_pods() {
        let mut s = State::default();
        let (mut a, ra) = node("a", "unsupported", 10);
        a.slots = 2;
        a.cpus = 2;
        s.nodes.insert("a".into(), a);
        let t1 = s.submit(spec("1 ."));
        let t2 = s.submit(spec("2 ."));
        let t3 = s.submit(spec("3 ."));
        // 两个槽：前两个 Pod 同时绑到 a 上，第三个等
        assert_eq!(tick(&mut s), 2);
        assert_eq!(s.nodes["a"].running, vec![t1, t2]);
        assert_eq!(s.tasks[&t3].phase, Phase::Pending);
        assert_eq!(s.nodes["a"].status(), "Busy");
        let r1 = ra.try_recv().unwrap();
        assert!(r1.starts_with("RUN task=1"), "{r1}");
        // 没写资源、没有 PriorityClass 的 Pod 是 BestEffort：节点上的 CPU 优先级 3
        assert!(r1.contains(" prio=3"), "{r1}");
        s.finish_task("a", t1, true, "1 ".into(), 3);
        assert_eq!(s.nodes["a"].status(), "Ready");
        assert_eq!(tick(&mut s), 1);
        assert_eq!(s.nodes["a"].running, vec![t2, t3]);
    }

    #[test]
    fn cpu_priority_from_priority_class_and_qos() {
        let mut t = spec("1 .");
        assert_eq!(cpu_priority(&t), 3);
        t.priority = 1000;
        assert_eq!(cpu_priority(&t), 1);
        t.priority = 10;
        assert_eq!(cpu_priority(&t), 2);
        t.priority = -5;
        assert_eq!(cpu_priority(&t), 3);
        t.priority = 0;
        t.resources.cpu_req = 100;
        assert_eq!(cpu_priority(&t), 2);
        t.resources.cpu_lim = 100;
        t.resources.mem_req = 1 << 20;
        t.resources.mem_lim = 1 << 20;
        assert_eq!(cpu_priority(&t), 1);
    }

    #[test]
    fn node_selector_matches_labels() {
        let mut s = State::default();
        let (a, _ra) = node("a", "unsupported", 50);
        let (b, _rb) = node("b", "on", 10);
        s.nodes.insert("a".into(), a);
        s.nodes.insert("b".into(), b);
        // 只能落在 AMD-V 且 L2 自检通过的节点上，尽管 a 的空闲内存更多
        let t = s.submit(TaskSpec {
            selector: vec![("virt".into(), "svm".into()), ("l2".into(), "pass".into())],
            ..spec("1 .")
        });
        let none = s.submit(TaskSpec {
            selector: vec![("virt".into(), "vmx".into())],
            ..spec("2 .")
        });
        tick(&mut s);
        assert_eq!(s.tasks[&t].node.as_deref(), Some("b"));
        assert_eq!(s.tasks[&none].phase, Phase::Pending);
    }

    #[test]
    fn l2_runtime_needs_l2_node_and_is_sent_to_it() {
        let mut s = State::default();
        let (a, _ra) = node("a", "unsupported", 50);
        let (b, rb) = node("b", "on", 10);
        s.nodes.insert("a".into(), a);
        s.nodes.insert("b".into(), b);
        let t = s.submit(TaskSpec {
            runtime: Some("l2".into()),
            ..spec("1 .")
        });
        tick(&mut s);
        assert_eq!(s.tasks[&t].node.as_deref(), Some("b"));
        assert!(rb.try_recv().unwrap().contains(" iso=l2 "));
    }

    #[test]
    fn adopts_reported_pods_after_restart() {
        let mut s = State::default();
        let (a, ra) = node("a", "off", 10);
        s.nodes.insert("a".into(), a);
        let t1 = s.submit(spec("1 ."));
        tick(&mut s);
        let t2 = s.submit(spec("2 ."));
        // 控制面"重启"：两个任务都记成在 a 上 Running、等节点报告
        for id in [t1, t2] {
            let t = s.tasks.get_mut(&id).unwrap();
            t.phase = Phase::Running;
            t.node = Some("a".into());
            t.attempts = 1;
            t.adopt_by = Some(Instant::now() + crate::state::ADOPT_GRACE);
        }
        s.nodes.get_mut("a").unwrap().running = Vec::new();
        // 节点回来，报告 t1 还在跑：t1 接着用，t2 重排
        assert!(s.adopt_on_register("a", &[t1], &[], &[]).is_empty());
        assert_eq!(s.tasks[&t1].phase, Phase::Running);
        assert!(s.tasks[&t1].adopt_by.is_none());
        assert_eq!(s.nodes["a"].running, vec![t1]);
        assert_eq!(s.tasks[&t2].phase, Phase::Pending);
        // 节点报告了控制面不认的服务型 Pod：要停掉
        assert_eq!(s.adopt_on_register("a", &[t1], &[99], &[]), vec![99]);
        // 断线后过了宽限期没回来：重排
        s.node_disconnected("a");
        assert!(s.tasks[&t1].adopt_by.is_some());
        s.tasks.get_mut(&t1).unwrap().adopt_by = Some(Instant::now());
        s.expire_adoptions();
        assert_eq!(s.tasks[&t1].phase, Phase::Pending);
        drop(ra);
    }

    #[test]
    fn requeues_on_node_loss() {
        let mut s = State::default();
        let (a, _ra) = node("a", "off", 10);
        s.nodes.insert("a".into(), a);
        let t = s.submit(spec("1 ."));
        for _ in 0..crate::state::MAX_ATTEMPTS {
            tick(&mut s);
            assert_eq!(s.tasks[&t].phase, Phase::Running);
            s.node_lost("a", "disconnected");
        }
        assert_eq!(s.tasks[&t].phase, Phase::Failed);
    }
}

/// 服务型 Pod 在节点上并发处理请求的设置，来自 Pod 的注解（没写或写错的用节点的默认值）：
/// `ak.agent/max-concurrent-requests`（同时几个，RUN 的 `svcconc=`）、`ak.agent/max-queued-requests`
/// （最多排队几个，`svcq=`）、`ak.agent/request-timeout`（每个请求最多多久：秒，或者带 `s` / `ms` / `m`，
/// 0 不限；`svcto=` 是毫秒）
pub fn serve_limits(s: &State, t: &Task) -> Vec<(&'static str, u64)> {
    let Some(ann) = s.annotations.get(&(
        "Pod".to_string(),
        t.meta.namespace.clone(),
        t.meta.name.clone(),
    )) else {
        return Vec::new();
    };
    let get = |k: &str| {
        ann.iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.trim().to_string())
    };
    let mut out = Vec::new();
    if let Some(n) = get("ak.agent/max-concurrent-requests").and_then(|v| v.parse::<u64>().ok()) {
        if n >= 1 {
            out.push(("svcconc", n));
        }
    }
    if let Some(n) = get("ak.agent/max-queued-requests").and_then(|v| v.parse::<u64>().ok()) {
        out.push(("svcq", n));
    }
    if let Some(ms) = get("ak.agent/request-timeout").and_then(|v| duration_ms(&v)) {
        out.push(("svcto", ms));
    }
    out
}

/// `30` / `30s` / `500ms` / `2m` → 毫秒
fn duration_ms(v: &str) -> Option<u64> {
    let (num, mul) = if let Some(n) = v.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = v.strip_suffix('s') {
        (n, 1000)
    } else if let Some(n) = v.strip_suffix('m') {
        (n, 60_000)
    } else {
        (v, 1000)
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mul)
}

#[cfg(test)]
mod serve_limit_tests {
    #[test]
    fn durations() {
        assert_eq!(super::duration_ms("30"), Some(30_000));
        assert_eq!(super::duration_ms("30s"), Some(30_000));
        assert_eq!(super::duration_ms("250ms"), Some(250));
        assert_eq!(super::duration_ms("2m"), Some(120_000));
        assert_eq!(super::duration_ms("0"), Some(0));
        assert_eq!(super::duration_ms("x"), None);
    }
}
