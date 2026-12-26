//! 联邦调度：按 PropagationPolicy 的 `placement` 选成员集群、分副本。
//!
//! 这里全是纯函数（输入集群快照和策略，输出每个集群几个副本），单元测试直接覆盖。规则仿照 Karmada：
//!
//! 1. **clusterAffinity**：`clusterNames`（写了就只在这些里选）、`exclude`、`labelSelector`
//!    （matchLabels / matchExpressions，按 Cluster 的标签；`region` / `zone` 也当标签用）。
//! 2. **只选健康的集群**：Ready 的、不在本次排除名单里的（故障转移把失联超过容忍时间的集群放进排除名单）。
//! 3. **spreadConstraints**：按 `region` / `zone` / `cluster` 或任意标签（`spreadByLabel`）分组，
//!    选 `minGroups`..`maxGroups` 个组：先选已经有副本的组（调度结果稳定），再按容量从大到小，最后按名字；
//!    能用的组少于 `minGroups` 时调度失败。
//! 4. **replicaScheduling**：
//!    - `Duplicated`（默认）：每个选中的集群都是完整的副本数；
//!    - `Divided` + `Weighted`：按静态权重（`staticWeightList`，第一个匹配的规则生效，没匹配到的集群权重 0）
//!      或动态权重（`dynamicWeight: AvailableReplicas`，按集群还能放下的副本数）分；用最大余数法，
//!      余数相同时先给原来副本多的集群（少搬动），再按权重、名字；
//!    - `Divided` + `Aggregated`：尽量少用集群，按可放副本数从大到小装满一个再下一个。
//!
//! 分到 0 个副本的集群不放对象（总副本数是 0 时例外：每个集群都放一份 0 副本的，按请求起 Pod 的
//! Service 后端就是这样）。
use crate::json::Json;
use crate::netpol::Selector;

/// 调度时看到的一个成员集群。
#[derive(Debug, Clone, Default)]
pub struct ClusterInfo {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub region: String,
    pub zone: String,
    /// Ready 并且没有因为故障转移被排除
    pub ready: bool,
    pub ready_nodes: u64,
    /// 可分配的 CPU（毫核）、内存（MiB），和已经被请求掉的部分
    pub alloc_cpu_m: u64,
    pub used_cpu_m: u64,
    pub alloc_mem_mb: u64,
    pub used_mem_mb: u64,
}

impl ClusterInfo {
    /// 还能放几个这样的副本；副本没写 requests 时没有上限（None）。
    pub fn capacity(&self, cpu_m: u64, mem_mb: u64) -> Option<u64> {
        if cpu_m == 0 && mem_mb == 0 {
            return None;
        }
        let by = |alloc: u64, used: u64, per: u64| {
            if per == 0 {
                u64::MAX
            } else {
                alloc.saturating_sub(used) / per
            }
        };
        Some(by(self.alloc_cpu_m, self.used_cpu_m, cpu_m).min(by(
            self.alloc_mem_mb,
            self.used_mem_mb,
            mem_mb,
        )))
    }
    /// 标签加上 region / zone（选择器和分组都能用）
    fn all_labels(&self) -> Vec<(String, String)> {
        let mut l = self.labels.clone();
        for (k, v) in [("region", &self.region), ("zone", &self.zone)] {
            if !v.is_empty() && !l.iter().any(|(x, _)| x == k) {
                l.push((k.to_string(), v.clone()));
            }
        }
        l
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Target {
    pub names: Vec<String>,
    pub selector: Option<Selector>,
}

impl Target {
    pub fn parse(j: &Json) -> Result<Target, String> {
        Ok(Target {
            names: strs(j.get("clusterNames")),
            selector: j.get("labelSelector").map(Selector::parse).transpose()?,
        })
    }
    pub fn matches(&self, c: &ClusterInfo) -> bool {
        (self.names.is_empty() || self.names.iter().any(|n| *n == c.name))
            && self
                .selector
                .as_ref()
                .is_none_or(|s| s.matches(&c.all_labels()))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SpreadBy {
    Cluster,
    Region,
    Zone,
    Label(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Spread {
    pub by: SpreadBy,
    pub min: u64,
    /// 0：不限
    pub max: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Placement {
    pub affinity: Target,
    pub exclude: Vec<String>,
    pub spread: Vec<Spread>,
    pub divided: bool,
    pub aggregated: bool,
    pub static_weights: Vec<(Target, u64)>,
    pub dynamic: bool,
}

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

impl Placement {
    pub fn parse(p: Option<&Json>) -> Result<Placement, String> {
        let Some(p) = p else {
            return Ok(Placement::default());
        };
        let mut out = Placement::default();
        if let Some(a) = p.get("clusterAffinity") {
            out.affinity = Target::parse(a)?;
            out.exclude = strs(a.get("exclude"));
        }
        for (i, s) in p
            .get("spreadConstraints")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .enumerate()
        {
            let by = match (
                s.get("spreadByField").and_then(Json::str),
                s.get("spreadByLabel").and_then(Json::str),
            ) {
                (Some("cluster"), None) => SpreadBy::Cluster,
                (Some("region"), None) => SpreadBy::Region,
                (Some("zone"), None) => SpreadBy::Zone,
                (None, Some(l)) if !l.is_empty() => SpreadBy::Label(l.to_string()),
                (Some(f), None) => {
                    return Err(format!(
                        "placement.spreadConstraints[{i}].spreadByField: Unsupported value: {f:?}: supported values: \"cluster\", \"region\", \"zone\""
                    ))
                }
                _ => {
                    return Err(format!(
                        "placement.spreadConstraints[{i}]: exactly one of spreadByField and spreadByLabel is required"
                    ))
                }
            };
            let min = s.get("minGroups").and_then(Json::u64).unwrap_or(1);
            let max = s.get("maxGroups").and_then(Json::u64).unwrap_or(0);
            if max != 0 && max < min {
                return Err(format!(
                    "placement.spreadConstraints[{i}]: maxGroups ({max}) is less than minGroups ({min})"
                ));
            }
            out.spread.push(Spread { by, min, max });
        }
        if let Some(r) = p.get("replicaScheduling") {
            match r.get("replicaSchedulingType").and_then(Json::str) {
                None | Some("Duplicated") => {}
                Some("Divided") => out.divided = true,
                Some(o) => {
                    return Err(format!(
                        "placement.replicaScheduling.replicaSchedulingType: Unsupported value: {o:?}: supported values: \"Duplicated\", \"Divided\""
                    ))
                }
            }
            match r.get("replicaDivisionPreference").and_then(Json::str) {
                None | Some("Weighted") => {}
                Some("Aggregated") => out.aggregated = true,
                Some(o) => {
                    return Err(format!(
                        "placement.replicaScheduling.replicaDivisionPreference: Unsupported value: {o:?}: supported values: \"Aggregated\", \"Weighted\""
                    ))
                }
            }
            if let Some(w) = r.get("weightPreference") {
                for x in w.get("staticWeightList").and_then(Json::arr).unwrap_or(&[]) {
                    let t = Target::parse(x.get("targetCluster").unwrap_or(&Json::Null))?;
                    let weight = x.get("weight").and_then(Json::u64).ok_or(
                        "placement.replicaScheduling.weightPreference.staticWeightList[].weight is required",
                    )?;
                    out.static_weights.push((t, weight));
                }
                match w.get("dynamicWeight").and_then(Json::str) {
                    None => {}
                    Some("AvailableReplicas") => out.dynamic = true,
                    Some(o) => {
                        return Err(format!(
                            "placement.replicaScheduling.weightPreference.dynamicWeight: Unsupported value: {o:?}: supported values: \"AvailableReplicas\""
                        ))
                    }
                }
                if out.dynamic && !out.static_weights.is_empty() {
                    return Err("placement.replicaScheduling.weightPreference: staticWeightList and dynamicWeight are mutually exclusive".into());
                }
            }
        }
        Ok(out)
    }
}

/// 一个副本的资源请求（毫核 CPU、MiB 内存），从 Pod 模板算（和 akd 调度器一样的规则：只写 limits 时按 limits）。
pub fn per_replica(obj: &Json) -> (u64, u64) {
    let Some(spec) = obj.at(&["spec", "template", "spec"]) else {
        return (0, 0);
    };
    match crate::resources::parse(spec) {
        Ok(r) => (r.cpu_req, r.mem_req / (1024 * 1024)),
        Err(_) => (0, 0),
    }
}

fn group_of(c: &ClusterInfo, by: &SpreadBy) -> Option<String> {
    let v = match by {
        SpreadBy::Cluster => c.name.clone(),
        SpreadBy::Region => c.region.clone(),
        SpreadBy::Zone => c.zone.clone(),
        SpreadBy::Label(k) => c
            .labels
            .iter()
            .find(|(x, _)| x == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default(),
    };
    (!v.is_empty()).then_some(v)
}

fn by_name(by: &SpreadBy) -> String {
    match by {
        SpreadBy::Cluster => "cluster".into(),
        SpreadBy::Region => "region".into(),
        SpreadBy::Zone => "zone".into(),
        SpreadBy::Label(k) => format!("label {k}"),
    }
}

/// 选集群（不分副本）：亲和性、健康、分组约束。`prev` 是现在的调度结果（让结果稳定）。
pub fn select<'a>(
    p: &Placement,
    clusters: &'a [ClusterInfo],
    prev: &[(String, u64)],
    per: (u64, u64),
) -> Result<Vec<&'a ClusterInfo>, String> {
    let mut cand: Vec<&ClusterInfo> = clusters
        .iter()
        .filter(|c| c.ready && p.affinity.matches(c) && !p.exclude.contains(&c.name))
        .collect();
    if cand.is_empty() {
        let fit = clusters
            .iter()
            .filter(|c| p.affinity.matches(c) && !p.exclude.contains(&c.name))
            .count();
        return Err(if fit == 0 {
            "no member cluster matches the placement".into()
        } else {
            format!("none of the {fit} matching member cluster(s) is ready")
        });
    }
    let had = |c: &ClusterInfo| prev.iter().any(|(n, _)| *n == c.name);
    let cap = |c: &ClusterInfo| c.capacity(per.0, per.1).unwrap_or(u64::MAX / 4);
    let mut prev_groups: Vec<Vec<&ClusterInfo>> = Vec::new();
    for sp in &p.spread {
        // 组 → (有没有原来的副本, 总容量, 组里的集群)
        let mut groups: Vec<(String, bool, u64, Vec<&ClusterInfo>)> = Vec::new();
        for c in &cand {
            let Some(g) = group_of(c, &sp.by) else {
                continue;
            };
            match groups.iter_mut().find(|x| x.0 == g) {
                Some(x) => {
                    x.1 |= had(c);
                    x.2 = x.2.saturating_add(cap(c));
                    x.3.push(c);
                }
                None => groups.push((g, had(c), cap(c), vec![c])),
            }
        }
        if (groups.len() as u64) < sp.min {
            return Err(format!(
                "spread constraint needs at least {} {} group(s), only {} available",
                sp.min,
                by_name(&sp.by),
                groups.len()
            ));
        }
        groups.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
        if sp.by == SpreadBy::Cluster {
            // 按集群限个数时，在前面的约束选出的组之间轮流挑（region 都要有，不能只从一个 region 里挑满）
            let rank = |a: &&ClusterInfo, b: &&ClusterInfo| {
                had(b)
                    .cmp(&had(a))
                    .then(cap(b).cmp(&cap(a)))
                    .then(a.name.cmp(&b.name))
            };
            let mut buckets = prev_groups.clone();
            if buckets.is_empty() {
                buckets = vec![cand.clone()];
            }
            for bk in buckets.iter_mut() {
                bk.retain(|c| cand.iter().any(|x| x.name == c.name));
                bk.sort_by(rank);
            }
            let mut order = Vec::new();
            let mut i = 0;
            while buckets.iter().any(|b| i < b.len()) {
                for b in &buckets {
                    if let Some(c) = b.get(i) {
                        order.push(*c);
                    }
                }
                i += 1;
            }
            if sp.max > 0 {
                order.truncate(sp.max as usize);
            }
            cand = order;
        } else {
            if sp.max > 0 {
                groups.truncate(sp.max as usize);
            }
            prev_groups = groups.iter().map(|g| g.3.clone()).collect();
            cand = groups.into_iter().flat_map(|g| g.3).collect();
        }
        cand.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Ok(cand)
}

/// 调度：返回 (集群, 副本数)。`replicas` 是 None 时对象没有副本数（ConfigMap 这类），每个选中的集群一份。
pub fn schedule(
    p: &Placement,
    clusters: &[ClusterInfo],
    replicas: Option<u64>,
    per: (u64, u64),
    prev: &[(String, u64)],
) -> Result<Vec<(String, u64)>, String> {
    let cand = select(p, clusters, prev, per)?;
    let Some(total) = replicas else {
        return Ok(cand.iter().map(|c| (c.name.clone(), 0)).collect());
    };
    if !p.divided {
        return Ok(cand.iter().map(|c| (c.name.clone(), total)).collect());
    }
    if total == 0 {
        return Ok(cand.iter().map(|c| (c.name.clone(), 0)).collect());
    }
    let prev_of = |n: &str| {
        prev.iter()
            .find(|(x, _)| x == n)
            .map(|(_, r)| *r)
            .unwrap_or(0)
    };
    let out = if p.aggregated {
        aggregated(&cand, total, per, &prev_of)
    } else {
        let weights: Vec<u64> = if !p.static_weights.is_empty() {
            cand.iter()
                .map(|c| {
                    p.static_weights
                        .iter()
                        .find(|(t, _)| t.matches(c))
                        .map(|(_, w)| *w)
                        .unwrap_or(0)
                })
                .collect()
        } else if p.dynamic {
            let caps: Vec<u64> = cand
                .iter()
                .map(|c| c.capacity(per.0, per.1).unwrap_or(c.ready_nodes))
                .collect();
            if caps.iter().all(|c| *c == 0) {
                vec![1; cand.len()]
            } else {
                caps
            }
        } else {
            vec![1; cand.len()]
        };
        if weights.iter().all(|w| *w == 0) {
            return Err("every selected cluster has weight 0".into());
        }
        divide(&cand, &weights, total, &prev_of)
    };
    Ok(out.into_iter().filter(|(_, r)| *r > 0).collect())
}

/// 最大余数法：每个集群先拿 total*w/W 的整数部分，剩下的按小数部分从大到小一个一个给。
fn divide(
    cand: &[&ClusterInfo],
    weights: &[u64],
    total: u64,
    prev_of: &dyn Fn(&str) -> u64,
) -> Vec<(String, u64)> {
    let sum: u128 = weights.iter().map(|w| *w as u128).sum();
    let mut out: Vec<(String, u64, u128, u64)> = cand
        .iter()
        .zip(weights)
        .map(|(c, w)| {
            let exact = total as u128 * *w as u128;
            (c.name.clone(), (exact / sum) as u64, exact % sum, *w)
        })
        .collect();
    let mut left = total - out.iter().map(|x| x.1).sum::<u64>();
    let mut order: Vec<usize> = (0..out.len()).filter(|i| out[*i].3 > 0).collect();
    order.sort_by(|&a, &b| {
        out[b]
            .2
            .cmp(&out[a].2)
            .then(prev_of(&out[b].0).cmp(&prev_of(&out[a].0)))
            .then(out[b].3.cmp(&out[a].3))
            .then(out[a].0.cmp(&out[b].0))
    });
    for i in order.iter().cycle() {
        if left == 0 {
            break;
        }
        out[*i].1 += 1;
        left -= 1;
    }
    out.into_iter().map(|x| (x.0, x.1)).collect()
}

/// 尽量少用集群：原来有副本的先装，其次可放副本多的；都装满了还有剩下的，给容量最大的那个。
fn aggregated(
    cand: &[&ClusterInfo],
    total: u64,
    per: (u64, u64),
    prev_of: &dyn Fn(&str) -> u64,
) -> Vec<(String, u64)> {
    let mut order: Vec<&ClusterInfo> = cand.to_vec();
    let cap = |c: &ClusterInfo| c.capacity(per.0, per.1).unwrap_or(u64::MAX);
    order.sort_by(|a, b| {
        (prev_of(&b.name) > 0)
            .cmp(&(prev_of(&a.name) > 0))
            .then(cap(b).cmp(&cap(a)))
            .then(a.name.cmp(&b.name))
    });
    let mut left = total;
    let mut out: Vec<(String, u64)> = Vec::new();
    for c in &order {
        if left == 0 {
            break;
        }
        let n = cap(c).min(left);
        if n > 0 {
            out.push((c.name.clone(), n));
            left -= n;
        }
    }
    if left > 0 {
        let first = order[0].name.clone();
        match out.iter_mut().find(|(n, _)| *n == first) {
            Some(x) => x.1 += left,
            None => out.push((first, left)),
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, region: &str, zone: &str) -> ClusterInfo {
        ClusterInfo {
            name: name.into(),
            region: region.into(),
            zone: zone.into(),
            ready: true,
            ready_nodes: 2,
            alloc_cpu_m: 4000,
            alloc_mem_mb: 4096,
            ..Default::default()
        }
    }
    fn three() -> Vec<ClusterInfo> {
        vec![
            c("m1", "ap", "ap-a"),
            c("m2", "ap", "ap-b"),
            c("m3", "eu", "eu-a"),
        ]
    }
    fn pol(y: &str) -> Placement {
        Placement::parse(Some(&Json::parse(y).unwrap())).unwrap()
    }
    fn names(v: &[(String, u64)]) -> String {
        v.iter()
            .map(|(n, r)| format!("{n}={r}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn duplicated_and_affinity() {
        let cl = three();
        let p = Placement::default();
        assert_eq!(
            names(&schedule(&p, &cl, Some(3), (0, 0), &[]).unwrap()),
            "m1=3,m2=3,m3=3"
        );
        let p = pol(r#"{"clusterAffinity":{"clusterNames":["m1","m3"]}}"#);
        assert_eq!(
            names(&schedule(&p, &cl, None, (0, 0), &[]).unwrap()),
            "m1=0,m3=0"
        );
        let p = pol(
            r#"{"clusterAffinity":{"labelSelector":{"matchLabels":{"region":"ap"}},"exclude":["m2"]}}"#,
        );
        assert_eq!(
            names(&schedule(&p, &cl, Some(2), (0, 0), &[]).unwrap()),
            "m1=2"
        );
        let p = pol(r#"{"clusterAffinity":{"clusterNames":["nope"]}}"#);
        assert!(schedule(&p, &cl, Some(2), (0, 0), &[])
            .unwrap_err()
            .contains("no member cluster"));
    }

    #[test]
    fn divided_by_static_weight_uses_largest_remainder() {
        let cl = three();
        let p = pol(
            r#"{"replicaScheduling":{"replicaSchedulingType":"Divided","weightPreference":{"staticWeightList":[
            {"targetCluster":{"clusterNames":["m1"]},"weight":2},
            {"targetCluster":{"labelSelector":{"matchExpressions":[{"key":"zone","operator":"In","values":["ap-b","eu-a"]}]}},"weight":1}]}}}"#,
        );
        assert_eq!(
            names(&schedule(&p, &cl, Some(8), (0, 0), &[]).unwrap()),
            "m1=4,m2=2,m3=2"
        );
        // 7*2/4=3.5, 7/4=1.75, 1.75：整数部分 3,1,1，余下两个给小数部分大的 m2、m3
        assert_eq!(
            names(&schedule(&p, &cl, Some(7), (0, 0), &[]).unwrap()),
            "m1=3,m2=2,m3=2"
        );
        // 余数一样时先给原来副本多的（少搬动）
        let eq = pol(r#"{"replicaScheduling":{"replicaSchedulingType":"Divided"}}"#);
        assert_eq!(
            names(&schedule(&eq, &cl, Some(1), (0, 0), &[("m3".into(), 1)]).unwrap()),
            "m3=1"
        );
        // 不在名单里的集群权重 0、不放对象
        let p = pol(
            r#"{"replicaScheduling":{"replicaSchedulingType":"Divided","weightPreference":{"staticWeightList":[{"targetCluster":{"clusterNames":["m2"]},"weight":1}]}}}"#,
        );
        assert_eq!(
            names(&schedule(&p, &cl, Some(5), (0, 0), &[]).unwrap()),
            "m2=5"
        );
    }

    #[test]
    fn failover_moves_replicas_to_the_rest() {
        let mut cl = three();
        let p = pol(
            r#"{"replicaScheduling":{"replicaSchedulingType":"Divided","weightPreference":{"staticWeightList":[
            {"targetCluster":{"clusterNames":["m1"]},"weight":2},
            {"targetCluster":{"clusterNames":["m2","m3"]},"weight":1}]}}}"#,
        );
        let before = schedule(&p, &cl, Some(8), (0, 0), &[]).unwrap();
        assert_eq!(names(&before), "m1=4,m2=2,m3=2");
        cl[1].ready = false;
        let after = schedule(&p, &cl, Some(8), (0, 0), &before).unwrap();
        // 8*2/3=5.33, 8/3=2.67：5+2，余一个给小数部分大的 m3
        assert_eq!(names(&after), "m1=5,m3=3");
        cl[1].ready = true;
        assert_eq!(
            names(&schedule(&p, &cl, Some(8), (0, 0), &after).unwrap()),
            "m1=4,m2=2,m3=2"
        );
        for x in cl.iter_mut() {
            x.ready = false;
        }
        assert!(schedule(&p, &cl, Some(8), (0, 0), &after)
            .unwrap_err()
            .contains("is ready"));
    }

    #[test]
    fn spread_constraints_pick_groups() {
        let cl = three();
        let p = pol(
            r#"{"spreadConstraints":[{"spreadByField":"region","minGroups":2,"maxGroups":2},{"spreadByField":"cluster","maxGroups":2}]}"#,
        );
        let r = schedule(&p, &cl, Some(1), (0, 0), &[]).unwrap();
        // 两个 region 都要有：选了 ap 和 eu；再按集群最多 2 个
        assert_eq!(r.len(), 2);
        assert!(r.iter().any(|(n, _)| n == "m3"), "{r:?}");
        let p = pol(r#"{"spreadConstraints":[{"spreadByField":"region","maxGroups":1}]}"#);
        let r = schedule(&p, &cl, None, (0, 0), &[("m3".into(), 0)]).unwrap();
        assert_eq!(
            names(&r),
            "m3=0",
            "keeps the group that already has the object"
        );
        let p = pol(r#"{"spreadConstraints":[{"spreadByField":"region","minGroups":3}]}"#);
        assert!(schedule(&p, &cl, None, (0, 0), &[])
            .unwrap_err()
            .contains("at least 3 region"));
        let p = pol(r#"{"spreadConstraints":[{"spreadByLabel":"tier","minGroups":1}]}"#);
        assert!(schedule(&p, &cl, None, (0, 0), &[]).is_err());
        assert!(Placement::parse(Some(
            &Json::parse(r#"{"spreadConstraints":[{"spreadByField":"rack"}]}"#).unwrap()
        ))
        .is_err());
    }

    #[test]
    fn dynamic_weight_and_aggregated_follow_capacity() {
        let mut cl = three();
        cl[0].alloc_cpu_m = 1000; // 1000/250 = 4 个
        cl[1].alloc_cpu_m = 3000; // 12 个
        cl[2].alloc_cpu_m = 0;
        let per = (250, 0);
        let p = pol(
            r#"{"replicaScheduling":{"replicaSchedulingType":"Divided","weightPreference":{"dynamicWeight":"AvailableReplicas"}}}"#,
        );
        assert_eq!(
            names(&schedule(&p, &cl, Some(8), per, &[]).unwrap()),
            "m1=2,m2=6"
        );
        let p = pol(
            r#"{"replicaScheduling":{"replicaSchedulingType":"Divided","replicaDivisionPreference":"Aggregated"}}"#,
        );
        assert_eq!(
            names(&schedule(&p, &cl, Some(8), per, &[]).unwrap()),
            "m2=8"
        );
        assert_eq!(
            names(&schedule(&p, &cl, Some(14), per, &[]).unwrap()),
            "m1=2,m2=12"
        );
        // 装不下：多出来的给容量最大的
        assert_eq!(
            names(&schedule(&p, &cl, Some(20), per, &[]).unwrap()),
            "m1=4,m2=16"
        );
        // 没写 requests：动态权重按 Ready 节点数，平分
        assert_eq!(
            names(&schedule(&pol(r#"{"replicaScheduling":{"replicaSchedulingType":"Divided","weightPreference":{"dynamicWeight":"AvailableReplicas"}}}"#), &three(), Some(6), (0, 0), &[]).unwrap()),
            "m1=2,m2=2,m3=2"
        );
        let j = Json::parse(r#"{"spec":{"template":{"spec":{"containers":[{"resources":{"requests":{"cpu":"250m","memory":"64Mi"}}}]}}}}"#).unwrap();
        assert_eq!(per_replica(&j), (250, 64));
    }

    #[test]
    fn zero_replicas_keep_an_object_everywhere() {
        let p = pol(r#"{"replicaScheduling":{"replicaSchedulingType":"Divided"}}"#);
        assert_eq!(
            names(&schedule(&p, &three(), Some(0), (0, 0), &[]).unwrap()),
            "m1=0,m2=0,m3=0"
        );
        assert_eq!(
            names(&schedule(&p, &three(), Some(2), (0, 0), &[]).unwrap()),
            "m1=1,m2=1"
        );
    }
}
