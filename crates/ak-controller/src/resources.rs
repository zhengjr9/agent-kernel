//! Pod 的资源请求和限制（`resources.requests` / `resources.limits`，写在 `spec` 或 `containers[0]` 下）。
//!
//! - `requests.cpu` / `requests.memory`：调度用。节点的容量是它上报的核数（每核 1000m）和内存；
//!   内存请求要放得进节点当前的空闲内存。没有节点放得下时 Pod 保持 Pending，原因是
//!   `Insufficient cpu` / `Insufficient memory`。
//! - `limits.memory`：在节点上强制执行。AgentScript 虚拟机按栈上的值（整数 16 字节、字符串 24+长度）
//!   加上已输出的内容计内存，超过就终止，Pod 失败，原因是 `OOMKilled`。
//! - `limits.cpu`：Agent 的运行用燃料（指令数）计量，`limits.cpu` 按每核（1000m）一百万条指令
//!   封顶这次运行的燃料，用完就是 `out of fuel`。
//! - 只写 limits 不写 requests 时，requests 等于 limits（和 k8s 一样）。
//! - 扩展资源（`example.com/gpu` 这样带域名的名字）：只能是整数，必须写在 limits 里，requests 要么不写
//!   要么和 limits 相等（和 k8s 一样不能超卖）。节点的数量由 `PATCH nodes/{name}/status` 写进
//!   `status.capacity`；调度器按节点上正在跑的 Pod 已经占用的数量算剩余，放不下时是 `Insufficient <名字>`。
//! - `ephemeral-storage`（requests / limits）：Pod 的临时存储就是它的 emptyDir 卷，数据由控制面保管，
//!   不在节点磁盘上，所以调度不按它挑节点；`limits.ephemeral-storage` 限制这个 Pod 所有 emptyDir 加起来的
//!   大小，超出的写入失败（`no space left on device`，k8s 是驱逐 Pod）。ResourceQuota 按它计数。
//! - QoS 等级照 k8s 的规则算：requests 和 limits 都写全且相等是 Guaranteed，什么都没写是
//!   BestEffort，其余是 Burstable。
use crate::json::{Json, Obj};

/// 每核（1000m）`limits.cpu` 允许的燃料。
pub const FUEL_PER_CORE: u64 = 1_000_000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resources {
    /// 毫核
    pub cpu_req: u64,
    /// 字节
    pub mem_req: u64,
    pub cpu_lim: u64,
    pub mem_lim: u64,
    /// 扩展资源（名字, 数量），requests 等于 limits
    pub extended: Vec<(String, u64)>,
    /// ephemeral-storage（字节）
    pub eph_req: u64,
    pub eph_lim: u64,
}

/// 扩展资源的名字：带域名前缀（`example.com/gpu`），不在 kubernetes.io 下。
pub fn is_extended(name: &str) -> bool {
    match name.split_once('/') {
        Some((domain, rest)) => {
            !rest.is_empty()
                && domain.contains('.')
                && !domain.ends_with("kubernetes.io")
                && !domain.ends_with("k8s.io")
        }
        None => false,
    }
}

fn count(name: &str, q: &str) -> Result<u64, String> {
    q.trim()
        .parse::<u64>()
        .map_err(|_| format!("resources: {name} must be a whole number, got {q:?}"))
}

/// `500m`、`1`、`0.25` → 毫核
pub fn parse_cpu(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let bad = || format!("invalid cpu quantity {s:?}");
    if let Some(m) = s.strip_suffix('m') {
        return m.parse::<u64>().map_err(|_| bad());
    }
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty() && frac.is_empty() || frac.len() > 3 {
        return Err(bad());
    }
    let i: u64 = if int.is_empty() {
        0
    } else {
        int.parse().map_err(|_| bad())?
    };
    let mut f = 0u64;
    if !frac.is_empty() {
        f = frac.parse().map_err(|_| bad())?;
        f *= 10u64.pow(3 - frac.len() as u32);
    }
    Ok(i * 1000 + f)
}

pub fn format_cpu(m: u64) -> String {
    if m.is_multiple_of(1000) {
        (m / 1000).to_string()
    } else {
        format!("{m}m")
    }
}

fn quantity(v: &Json) -> Option<String> {
    match v {
        Json::Str(s) => Some(s.clone()),
        Json::Num(n) => Some(n.to_string()),
        _ => None,
    }
}

type Section = (u64, u64, Vec<(String, u64)>, u64);

fn section(r: Option<&Json>, key: &str) -> Result<Section, String> {
    let Some(m) = r.and_then(|r| r.get(key)) else {
        return Ok((0, 0, vec![], 0));
    };
    let mut cpu = 0;
    let mut mem = 0;
    let mut ext = Vec::new();
    let mut eph = 0;
    if let Json::Obj(items) = m {
        for (k, v) in items {
            let q = quantity(v).ok_or_else(|| format!("resources.{key}.{k} must be a quantity"))?;
            match k.as_str() {
                "cpu" => cpu = parse_cpu(&q)?,
                "memory" => mem = crate::storage::parse_quantity(&q)?,
                "ephemeral-storage" => eph = crate::storage::parse_quantity(&q)?,
                other if is_extended(other) => ext.push((other.to_string(), count(other, &q)?)),
                other => {
                    return Err(format!(
                        "resources.{key}.{other} is not supported (cpu, memory, ephemeral-storage, or an extended resource like example.com/gpu)"
                    ))
                }
            }
        }
    }
    Ok((cpu, mem, ext, eph))
}

/// 从 Pod 规格解析（`spec.resources` 优先，其次 `spec.containers[0].resources`）。
pub fn parse(spec: &Json) -> Result<Resources, String> {
    let r = spec.get("resources").or_else(|| {
        spec.get("containers")
            .and_then(Json::arr)
            .and_then(|c| c.first())
            .and_then(|c| c.get("resources"))
    });
    let (mut cpu_req, mut mem_req, ext_req, mut eph_req) = section(r, "requests")?;
    let (cpu_lim, mem_lim, extended, eph_lim) = section(r, "limits")?;
    if eph_req == 0 {
        eph_req = eph_lim;
    }
    if eph_lim > 0 && eph_req > eph_lim {
        return Err(
            "resources.requests.ephemeral-storage must not exceed limits.ephemeral-storage".into(),
        );
    }
    // 扩展资源不能超卖：requests 只能不写或者等于 limits
    for (k, v) in &ext_req {
        match extended.iter().find(|(x, _)| x == k) {
            None => {
                return Err(format!(
                    "resources.limits: Required value: Limit must be set for non overcommitable resources ({k})"
                ))
            }
            Some((_, l)) if l != v => {
                return Err(format!(
                    "resources.requests: Invalid value: {v}: must be equal to {k} limit of {l}"
                ))
            }
            _ => {}
        }
    }
    if cpu_req == 0 {
        cpu_req = cpu_lim;
    }
    if mem_req == 0 {
        mem_req = mem_lim;
    }
    if cpu_lim > 0 && cpu_req > cpu_lim {
        return Err("resources.requests.cpu must not exceed limits.cpu".into());
    }
    if mem_lim > 0 && mem_req > mem_lim {
        return Err("resources.requests.memory must not exceed limits.memory".into());
    }
    Ok(Resources {
        cpu_req,
        mem_req,
        cpu_lim,
        mem_lim,
        extended,
        eph_req,
        eph_lim,
    })
}

fn pair(cpu: u64, mem: u64, ext: &[(String, u64)], eph: u64) -> String {
    let mut o = Obj::new();
    if cpu > 0 {
        o = o.s("cpu", &format_cpu(cpu));
    }
    if eph > 0 {
        o = o.s("ephemeral-storage", &crate::storage::format_quantity(eph));
    }
    for (k, v) in ext {
        o = o.s(k, &v.to_string());
    }
    if mem > 0 {
        o = o.s("memory", &crate::storage::format_quantity(mem));
    }
    o.finish()
}

pub fn json(r: &Resources) -> String {
    let mut o = Obj::new();
    if r.cpu_lim > 0 || r.mem_lim > 0 || !r.extended.is_empty() || r.eph_lim > 0 {
        o = o.raw(
            "limits",
            &pair(r.cpu_lim, r.mem_lim, &r.extended, r.eph_lim),
        );
    }
    if r.cpu_req > 0 || r.mem_req > 0 || !r.extended.is_empty() || r.eph_req > 0 {
        o = o.raw(
            "requests",
            &pair(r.cpu_req, r.mem_req, &r.extended, r.eph_req),
        );
    }
    o.finish()
}

/// 节点上还剩多少个这种扩展资源：容量减去正在跑的 Pod 占用的。
pub fn extended_free(s: &crate::state::State, node: &str, name: &str) -> u64 {
    let cap = s
        .nodes
        .get(node)
        .and_then(|n| n.user.extended.iter().find(|(k, _)| k == name))
        .map(|(_, v)| *v)
        .unwrap_or(0);
    let used: u64 = s
        .tasks
        .values()
        .filter(|t| t.phase == crate::state::Phase::Running && t.node.as_deref() == Some(node))
        .flat_map(|t| t.spec.resources.extended.iter())
        .filter(|(k, _)| k == name)
        .map(|(_, v)| *v)
        .sum();
    cap.saturating_sub(used)
}

/// 节点上放不下的第一种扩展资源。
pub fn extended_short(s: &crate::state::State, node: &str, r: &Resources) -> Option<String> {
    r.extended
        .iter()
        .find(|(k, v)| extended_free(s, node, k) < *v)
        .map(|(k, _)| k.clone())
}

pub fn qos(r: &Resources) -> &'static str {
    // QoS 只看 cpu 和内存（和 k8s 一样）
    if r.cpu_req == 0 && r.mem_req == 0 && r.cpu_lim == 0 && r.mem_lim == 0 {
        "BestEffort"
    } else if r.cpu_lim > 0 && r.mem_lim > 0 && r.cpu_req == r.cpu_lim && r.mem_req == r.mem_lim {
        "Guaranteed"
    } else {
        "Burstable"
    }
}

/// 这次运行实际给的燃料：`limits.cpu` 封顶。
pub fn effective_fuel(fuel: u64, r: &Resources) -> u64 {
    if r.cpu_lim > 0 {
        fuel.min(r.cpu_lim * FUEL_PER_CORE / 1000)
    } else {
        fuel
    }
}

/// 节点放得下这个请求吗；放不下时返回缺的那种资源。
pub fn fits(n: &crate::state::Node, r: &Resources) -> Result<(), &'static str> {
    fits_with(n, r, None)
}

/// 同上，加上 Pod 的开销（`spec.overhead`，见 `runtimeclass.rs`）。
pub fn fits_with(
    n: &crate::state::Node,
    r: &Resources,
    o: Option<crate::runtimeclass::Overhead>,
) -> Result<(), &'static str> {
    let o = o.unwrap_or_default();
    if r.cpu_req + o.cpu > u64::from(n.cpus) * 1000 {
        return Err("cpu");
    }
    if r.mem_req + o.mem > n.free_mb.saturating_mul(1 << 20) {
        return Err("memory");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_classifies() {
        assert_eq!(parse_cpu("500m").unwrap(), 500);
        assert_eq!(parse_cpu("1").unwrap(), 1000);
        assert_eq!(parse_cpu("0.25").unwrap(), 250);
        assert!(parse_cpu("abc").is_err());
        let spec = Json::parse(
            r#"{"containers":[{"name":"agent","resources":{"limits":{"cpu":"200m","memory":"64Ki"}}}]}"#,
        )
        .unwrap();
        let r = parse(&spec).unwrap();
        assert_eq!(
            (r.cpu_req, r.mem_req, r.cpu_lim, r.mem_lim),
            (200, 65536, 200, 65536)
        );
        assert_eq!(qos(&r), "Guaranteed");
        assert_eq!(effective_fuel(1_000_000, &r), 200_000);
        assert_eq!(
            json(&r),
            r#"{"limits":{"cpu":"200m","memory":"64Ki"},"requests":{"cpu":"200m","memory":"64Ki"}}"#
        );
        let spec = Json::parse(r#"{"resources":{"requests":{"cpu":1}}}"#).unwrap();
        assert_eq!(qos(&parse(&spec).unwrap()), "Burstable");
        assert_eq!(qos(&Resources::default()), "BestEffort");
        let spec = Json::parse(r#"{"resources":{"limits":{"ephemeral-storage":"1Ki"}}}"#).unwrap();
        let r = parse(&spec).unwrap();
        assert_eq!((r.eph_req, r.eph_lim), (1024, 1024));
        assert_eq!(qos(&r), "BestEffort");
        assert!(json(&r).contains(r#""ephemeral-storage":"1Ki""#));
        let bad = Json::parse(r#"{"resources":{"requests":{"ephemeral-storage":"2Ki"},"limits":{"ephemeral-storage":"1Ki"}}}"#).unwrap();
        assert!(parse(&bad).is_err());
        let bad =
            Json::parse(r#"{"resources":{"requests":{"cpu":"2"},"limits":{"cpu":"1"}}}"#).unwrap();
        assert!(parse(&bad).is_err());
    }
}
