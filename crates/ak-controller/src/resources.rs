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

fn section(r: Option<&Json>, key: &str) -> Result<(u64, u64), String> {
    let Some(m) = r.and_then(|r| r.get(key)) else {
        return Ok((0, 0));
    };
    let mut cpu = 0;
    let mut mem = 0;
    if let Json::Obj(items) = m {
        for (k, v) in items {
            let q = quantity(v).ok_or_else(|| format!("resources.{key}.{k} must be a quantity"))?;
            match k.as_str() {
                "cpu" => cpu = parse_cpu(&q)?,
                "memory" => mem = crate::storage::parse_quantity(&q)?,
                other => {
                    return Err(format!(
                        "resources.{key}.{other} is not supported (cpu, memory)"
                    ))
                }
            }
        }
    }
    Ok((cpu, mem))
}

/// 从 Pod 规格解析（`spec.resources` 优先，其次 `spec.containers[0].resources`）。
pub fn parse(spec: &Json) -> Result<Resources, String> {
    let r = spec.get("resources").or_else(|| {
        spec.get("containers")
            .and_then(Json::arr)
            .and_then(|c| c.first())
            .and_then(|c| c.get("resources"))
    });
    let (mut cpu_req, mut mem_req) = section(r, "requests")?;
    let (cpu_lim, mem_lim) = section(r, "limits")?;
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
    })
}

fn pair(cpu: u64, mem: u64) -> String {
    let mut o = Obj::new();
    if cpu > 0 {
        o = o.s("cpu", &format_cpu(cpu));
    }
    if mem > 0 {
        o = o.s("memory", &crate::storage::format_quantity(mem));
    }
    o.finish()
}

pub fn json(r: &Resources) -> String {
    let mut o = Obj::new();
    if r.cpu_lim > 0 || r.mem_lim > 0 {
        o = o.raw("limits", &pair(r.cpu_lim, r.mem_lim));
    }
    if r.cpu_req > 0 || r.mem_req > 0 {
        o = o.raw("requests", &pair(r.cpu_req, r.mem_req));
    }
    o.finish()
}

pub fn qos(r: &Resources) -> &'static str {
    if *r == Resources::default() {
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
    if r.cpu_req > u64::from(n.cpus) * 1000 {
        return Err("cpu");
    }
    if r.mem_req > n.free_mb.saturating_mul(1 << 20) {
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
        let bad =
            Json::parse(r#"{"resources":{"requests":{"cpu":"2"},"limits":{"cpu":"1"}}}"#).unwrap();
        assert!(parse(&bad).is_err());
    }
}
