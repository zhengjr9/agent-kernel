//! 按 Pod 的内存压力：节点记下每个在跑的 Pod 用了多少内存、离 `limits.memory` 多远、换出了多少、
//! 回收了多少，心跳时按它触发 `memory.pressure` Hook（除了原来的节点级的那次）。
//!
//! 数从哪里来：任务的宿主（[`ak_vm::Host::mem_usage`]）。AgentScript 的任务是虚拟机自己的记账（栈、命名值、
//! 容器和输出，和 `limits.memory` 比的那个数；每 4096 条指令和每次工具调用前报一次）；Linux 程序的 Pod 是
//! 内核 Linux 层的按 Pod 记账（驻留页、页表、页缓存，交换区里的槽，被回收的页；每个时间片报一次）。
//! 模拟节点上跑的都是 AgentScript，所以就是虚拟机的记账。L2 沙箱里的任务的内存在 guest 里，节点看不到
//! （只有上限，用量是 0）；服务型 Pod 每个请求跑一次，不在这里。
//!
//! 什么时候算“这个 Pod 有压力”：有上限、离上限不到四分之一（和节点级的“空闲不到四分之一”一个标准），
//! 或者上次心跳以来它的页被回收过（Linux 程序的 Pod 在自己的上限或节点的内存上被换出、丢掉文件页）。
//! 压力持续时每个 Pod 每分钟最多触发一次，压力消失后重新算。
//!
//! Hook 看到的：初始栈和节点级的一样（节点空闲 MiB、总 MiB，老的 Hook 照常工作），`event` 多了
//! `scope`（`node` / `pod`）；`pod` 的那次有 Pod 的 `task`、`namespace`、`pod`（所以带命名空间的 Hook 也能
//! 收到自己命名空间的 Pod 的压力），和 `used`、`limit`、`headroom`、`percent`、`swap`、`reclaimed`、
//! `reclaimRate`（上次心跳以来回收的字节数）、`reason`（`limit` / `reclaim`）；节点级的那次多了 `pods`：
//! 每个在跑的 Pod 一项，字段同上。两种都有 `free`、`total`（节点的 MiB）。
use super::*;

/// 一个在跑的 Pod 的内存
#[derive(Debug, Clone, Default)]
pub(crate) struct PodMem {
    pub ns: String,
    pub pod: String,
    /// `limits.memory`（字节，0 不限）
    pub limit: u64,
    pub used: u64,
    pub swap: u64,
    /// 累计被回收的字节数
    pub reclaimed: u64,
    /// 上次心跳时的 `reclaimed`（算回收的速率）
    pub reclaimed_hb: u64,
    /// 上次为这个 Pod 触发的时间（压力持续时每分钟最多一次）
    pub fired_at: Option<u64>,
}

impl PodMem {
    fn headroom(&self) -> u64 {
        self.limit.saturating_sub(self.used)
    }
    fn percent(&self) -> u64 {
        if self.limit == 0 {
            0
        } else {
            self.used.saturating_mul(100) / self.limit
        }
    }
    /// 离上限不到四分之一
    fn near_limit(&self) -> bool {
        self.limit > 0 && self.headroom().saturating_mul(4) < self.limit
    }
    fn fields(&self, task: u64, rate: u64) -> Vec<(&'static str, Value)> {
        let i = |n: u64| Value::Int(n.min(i64::MAX as u64) as i64);
        vec![
            ("used", i(self.used)),
            ("limit", i(self.limit)),
            ("headroom", i(self.headroom())),
            ("percent", i(self.percent())),
            ("swap", i(self.swap)),
            ("reclaimed", i(self.reclaimed)),
            ("reclaimRate", i(rate)),
            ("task", i(task)),
            ("namespace", Value::str(&self.ns)),
            ("pod", Value::str(&self.pod)),
        ]
    }
}

/// 心跳里的 `podmem=`：`任务:用量:上限:交换:回收,…`（字节），控制面的 PodMetrics 用
pub(crate) fn podmem_field(pods: &BTreeMap<u64, PodMem>) -> String {
    pods.iter()
        .map(|(t, p)| format!("{t}:{}:{}:{}:{}", p.used, p.limit, p.swap, p.reclaimed))
        .collect::<Vec<_>>()
        .join(",")
}

impl Io {
    /// 任务开始：登记（拿着大锁）
    pub(crate) fn pod_mem_begin(&mut self, task: u64, env: &BTreeMap<String, String>, limit: u64) {
        let sc = scope_of(task, env);
        self.pods.insert(
            task,
            PodMem {
                ns: sc.ns,
                pod: sc.pod,
                limit,
                ..PodMem::default()
            },
        );
    }
    /// 宿主报来的用量（拿着大锁）
    pub(crate) fn pod_mem_usage(&mut self, task: u64, u: ak_vm::MemUsage) {
        if let Some(p) = self.pods.get_mut(&task) {
            // 一个任务只有一个报数的（虚拟机或者 Linux 层）；回收是累计的，不往回退
            p.used = u.used;
            p.swap = u.swap;
            p.reclaimed = p.reclaimed.max(u.reclaimed);
        }
    }
}

impl Agent {
    /// 心跳时：按 Pod 看内存压力，触发 `memory.pressure`；返回节点级那次要加的 `pods` 列表
    pub(crate) fn pod_mem_check(
        &mut self,
        now: u64,
        free: u64,
        total: u64,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> Value {
        let node_ctx = || vec![Value::Int(free as i64), Value::Int(total as i64)];
        let mut all = Vec::new();
        let mut fire = Vec::new();
        for (&task, p) in self.io.pods.iter_mut() {
            let rate = p.reclaimed.saturating_sub(p.reclaimed_hb);
            p.reclaimed_hb = p.reclaimed;
            all.push(Value::map_of(&p.fields(task, rate)));
            let reason = if p.near_limit() {
                Some("limit")
            } else if rate > 0 {
                Some("reclaim")
            } else {
                None
            };
            match reason {
                Some(r) if p.fired_at.is_none_or(|t| now >= t + 60) => {
                    p.fired_at = Some(now);
                    let mut f = p.fields(task, rate);
                    f.push(("reason", Value::str(r)));
                    fire.push((
                        Scope {
                            task,
                            ns: p.ns.clone(),
                            pod: p.pod.clone(),
                        },
                        f,
                    ));
                }
                Some(_) => {}
                None => p.fired_at = None,
            }
        }
        if self
            .hooks
            .iter()
            .any(|h| h.point == HookPoint::MemoryPressure)
        {
            for (sc, mut f) in fire {
                f.push(("scope", Value::str("pod")));
                f.push(("free", Value::Int(free as i64)));
                f.push(("total", Value::Int(total as i64)));
                let ctx = node_ctx();
                let ev = with(
                    event_of(HookPoint::MemoryPressure, &self.info.name, Some(&sc), &ctx),
                    &f,
                );
                self.fire_in(HookPoint::MemoryPressure, ctx, ev, Some(&sc), link, plat);
            }
        }
        Value::list(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_by_limit_and_by_reclaim() {
        let mut p = PodMem {
            limit: 100,
            used: 70,
            ..Default::default()
        };
        assert!(!p.near_limit(), "30% headroom is fine");
        p.used = 80;
        assert!(p.near_limit(), "20% headroom is pressure");
        assert_eq!((p.headroom(), p.percent()), (20, 80));
        p.limit = 0;
        assert!(!p.near_limit(), "no limit, no pressure by limit");
        let mut pods = BTreeMap::new();
        pods.insert(
            3,
            PodMem {
                used: 5,
                limit: 9,
                swap: 2,
                reclaimed: 1,
                ..Default::default()
            },
        );
        assert_eq!(podmem_field(&pods), "3:5:9:2:1");
    }
}
