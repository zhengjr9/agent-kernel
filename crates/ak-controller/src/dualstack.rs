//! 双栈（IPv4 + IPv6）：Pod 的 IPv6 地址、节点的 IPv6 网段、Service 的 `ipFamilies` / `ipFamilyPolicy` /
//! `clusterIPs`、集群 DNS 的 AAAA 和 `ip6.arpa` 反查、`addressType: IPv6` 的 EndpointSlice，
//! 以及节点发来的 IPv6 请求（`HTTP ip=<IPv6>`、`RESOLVE type=AAAA`）怎么找到 Service 和 Pod。
//!
//! 地址规划见 `ak_proto::ipv6`：内核节点的 Pod 网络是 `fd00:10:244::/56`（节点 k 一个 /64，Pod
//! `10.244.k.h` 的 IPv6 地址是 `fd00:10:244:k::h`，所以不用另外分配、记录），Service 段是
//! `fd00:10:96::/112`。模拟节点（127.10.0.0/16，宿主机的回环）没有 IPv6：上面的 Pod 只有 IPv4 地址。
//!
//! Service 的语义和 Kubernetes 一样：`ipFamilyPolicy` 默认 `SingleStack`（集群的主地址族是 IPv4），
//! `PreferDualStack` / `RequireDualStack` 两个地址族都分配（集群总是双栈的，两者效果一样）；
//! `ipFamilies` 的第一个是主地址族，`spec.clusterIP` 是主地址族的地址，`spec.clusterIPs` 依次是两个。
//! 只要 IPv6 的 `ipFamilies: [IPv6]` 时 ClusterIP 是 IPv6 的，A 记录为空、AAAA 是这个地址。
use crate::json::{self, Json, Obj};
use crate::state::{State, Task};
use ak_proto::ipv6::{fmt_ipv6, parse_ipv6};

/// 地址族。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub fn name(self) -> &'static str {
        match self {
            Family::V4 => "IPv4",
            Family::V6 => "IPv6",
        }
    }
    fn parse(s: &str) -> Option<Family> {
        match s {
            "IPv4" => Some(Family::V4),
            "IPv6" => Some(Family::V6),
            _ => None,
        }
    }
    fn other(self) -> Family {
        match self {
            Family::V4 => Family::V6,
            Family::V6 => Family::V4,
        }
    }
}

/// 地址的地址族（不是 IP 地址时 None）。
pub fn family_of(ip: &str) -> Option<Family> {
    if ak_proto::dns::parse_ipv4(ip).is_some() {
        Some(Family::V4)
    } else if parse_ipv6(ip).is_some() {
        Some(Family::V6)
    } else {
        None
    }
}

/// Service 的地址族设置（`Service::net`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Families {
    /// `spec.ipFamilies`（第一个是主地址族，`cluster_ip` 是它的地址）；空表示老对象，按 IPv4 单栈
    pub families: Vec<Family>,
    /// `spec.ipFamilyPolicy`：SingleStack / PreferDualStack / RequireDualStack（空是 SingleStack）
    pub policy: String,
    /// 第二个地址族的 ClusterIP（`spec.clusterIPs[1]`）
    pub secondary: Option<String>,
}

impl Families {
    pub fn list(&self) -> Vec<Family> {
        if self.families.is_empty() {
            vec![Family::V4]
        } else {
            self.families.clone()
        }
    }
    pub fn policy(&self) -> &str {
        if self.policy.is_empty() {
            "SingleStack"
        } else {
            &self.policy
        }
    }
    pub fn has(&self, f: Family) -> bool {
        self.list().contains(&f)
    }
}

/// Service 的全部 ClusterIP（主地址族在前）。
pub fn cluster_ips(svc: &crate::k8s::Service) -> Vec<String> {
    svc.cluster_ip
        .iter()
        .chain(svc.net.secondary.iter())
        .cloned()
        .collect()
}

/// 这个 Service 的 IPv6 ClusterIP。
pub fn cluster_ip6(svc: &crate::k8s::Service) -> Option<String> {
    cluster_ips(svc)
        .into_iter()
        .find(|ip| family_of(ip) == Some(Family::V6))
}

/// 地址被哪个 Service 占着（主地址或第二个地址）。
pub fn ip_in_use(s: &State, ip: &str) -> bool {
    s.services
        .values()
        .any(|v| v.cluster_ip.as_deref() == Some(ip) || v.net.secondary.as_deref() == Some(ip))
}

/// 从 fd00:10:96::/112 分一个 IPv6 ClusterIP；`want` 是清单里写的。自动分配从 `::a` 开始。
pub fn allocate_cluster_ip6(s: &State, want: Option<&str>) -> Result<String, String> {
    let base = parse_ipv6(ak_proto::ipv6::SERVICE_CIDR6.split('/').next().unwrap()).unwrap();
    if let Some(w) = want.filter(|w| !w.is_empty()) {
        let a = parse_ipv6(w).ok_or_else(|| {
            format!("spec.clusterIPs: Invalid value: {w:?}: must be a valid IP address")
        })?;
        let host = u16::from_be_bytes([a[14], a[15]]);
        if !ak_proto::ipv6::is_service_ip6(&a) || host == 0 || host == 0xffff {
            return Err(format!(
                "spec.clusterIPs: Invalid value: {w:?}: provided IP is not in the valid range. The range of valid IPs is {}",
                ak_proto::ipv6::SERVICE_CIDR6
            ));
        }
        let c = fmt_ipv6(&a);
        if ip_in_use(s, &c) {
            return Err(format!(
                "spec.clusterIPs: Invalid value: {w:?}: provided IP is already allocated"
            ));
        }
        return Ok(c);
    }
    (10u16..0xffff)
        .map(|i| {
            let mut a = base;
            a[14..].copy_from_slice(&i.to_be_bytes());
            fmt_ipv6(&a)
        })
        .find(|ip| !ip_in_use(s, ip))
        .ok_or_else(|| format!("no free cluster IP in {}", ak_proto::ipv6::SERVICE_CIDR6))
}

fn allocate(s: &State, f: Family, want: Option<&str>) -> Result<String, String> {
    match f {
        Family::V4 => crate::k8s::allocate_cluster_ip(s, want),
        Family::V6 => allocate_cluster_ip6(s, want),
    }
}

fn spec_str<'a>(j: &'a Json, k: &str) -> Option<&'a str> {
    j.at(&["spec", k]).and_then(Json::str)
}

fn parse_policy(j: &Json) -> Result<String, String> {
    match spec_str(j, "ipFamilyPolicy") {
        None => Ok(String::new()),
        Some(p @ ("SingleStack" | "PreferDualStack" | "RequireDualStack")) => Ok(p.to_string()),
        Some(p) => Err(format!(
            "spec.ipFamilyPolicy: Unsupported value: {p:?}: supported values: \"PreferDualStack\", \"RequireDualStack\", \"SingleStack\""
        )),
    }
}

fn parse_families(j: &Json) -> Result<Vec<Family>, String> {
    let mut out = Vec::new();
    for (i, f) in j
        .at(&["spec", "ipFamilies"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let name = f.str().unwrap_or("");
        let fam = Family::parse(name).ok_or_else(|| {
            format!("spec.ipFamilies[{i}]: Unsupported value: {name:?}: supported values: \"IPv4\", \"IPv6\"")
        })?;
        if out.contains(&fam) {
            return Err(format!(
                "spec.ipFamilies[{i}]: Duplicate value: {:?}",
                fam.name()
            ));
        }
        out.push(fam);
    }
    if out.len() > 2 {
        return Err(
            "spec.ipFamilies: Invalid value: may specify no more than two IP families".into(),
        );
    }
    Ok(out)
}

fn want_ips(j: &Json) -> Vec<String> {
    j.at(&["spec", "clusterIPs"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .filter(|x| !x.is_empty())
        .collect()
}

/// 新建 Service（不是 ExternalName）：按清单的 `clusterIP` / `clusterIPs` / `ipFamilies` / `ipFamilyPolicy`
/// 定地址族并分配地址。返回 (主地址族的 ClusterIP，无头服务是 None；地址族设置)。
pub fn assign_new(s: &State, j: &Json) -> Result<(Option<String>, Families), String> {
    let policy = parse_policy(j)?;
    let given = parse_families(j)?;
    let want = spec_str(j, "clusterIP").filter(|w| !w.is_empty());
    let wants = want_ips(j);
    if let (Some(w), Some(first)) = (want, wants.first()) {
        if w != first.as_str() {
            return Err(format!(
                "spec.clusterIPs[0]: Invalid value: {first:?}: must be the same as spec.clusterIP ({w:?})"
            ));
        }
    }
    let first = want.map(String::from).or_else(|| wants.first().cloned());
    let headless = first.as_deref() == Some("None");
    // 地址族：写了就用；没写就按写的地址推；都没有是 IPv4
    let mut fams = if !given.is_empty() {
        given.clone()
    } else if !headless && !wants.is_empty() {
        wants
            .iter()
            .map(|ip| {
                family_of(ip).ok_or_else(|| {
                    format!("spec.clusterIPs: Invalid value: {ip:?}: must be a valid IP address")
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    } else if let Some(f) = first.as_deref().filter(|_| !headless).and_then(family_of) {
        vec![f]
    } else {
        vec![Family::V4]
    };
    if fams.len() == 2 && fams[0] == fams[1] {
        return Err(
            "spec.clusterIPs: Invalid value: may not contain two addresses of the same IP family"
                .into(),
        );
    }
    match policy.as_str() {
        "" | "SingleStack" if fams.len() > 1 => {
            return Err(format!(
                "spec.ipFamilyPolicy: Invalid value: \"SingleStack\": must be 'RequireDualStack' or 'PreferDualStack' when multiple IP families are specified ({})",
                fams.iter().map(|f| f.name()).collect::<Vec<_>>().join(",")
            ));
        }
        "PreferDualStack" | "RequireDualStack" if fams.len() == 1 => fams.push(fams[0].other()),
        _ => {}
    }
    let mut f = Families {
        families: if given.is_empty() && fams == [Family::V4] && policy.is_empty() {
            // 什么都没写的 Service 和以前一样（输出时补上 IPv4 / SingleStack）
            Vec::new()
        } else {
            fams.clone()
        },
        policy,
        secondary: None,
    };
    if headless {
        return Ok((None, f));
    }
    let first = first.filter(|x| !x.is_empty());
    if let Some(ip) = first.as_deref() {
        if family_of(ip) != Some(fams[0]) {
            return Err(format!(
                "spec.clusterIPs[0]: Invalid value: {ip:?}: expected an {} address (spec.ipFamilies[0])",
                fams[0].name()
            ));
        }
    }
    let primary = allocate(s, fams[0], first.as_deref())?;
    if fams.len() > 1 {
        let want2 = wants.get(1).map(String::as_str);
        if let Some(ip) = want2 {
            if family_of(ip) != Some(fams[1]) {
                return Err(format!(
                    "spec.clusterIPs[1]: Invalid value: {ip:?}: expected an {} address",
                    fams[1].name()
                ));
            }
        }
        f.secondary = Some(allocate(s, fams[1], want2)?);
    }
    Ok((Some(primary), f))
}

/// 改 Service（PUT / PATCH）：主地址族和 ClusterIP 不能改；`ipFamilyPolicy` 从 SingleStack 改成双栈时
/// 补分配第二个地址族的地址，改回 SingleStack 时去掉它（和 Kubernetes 的升级 / 降级一样）。
pub fn update(s: &State, key: &(String, String), j: &Json) -> Result<Families, String> {
    let Some(sv) = s.services.get(key) else {
        return Err("service not found".into());
    };
    let old = sv.net.clone();
    if sv.external_name.is_some() {
        return Ok(Families::default());
    }
    let policy = parse_policy(j)?;
    let given = parse_families(j)?;
    let primary = old.list()[0];
    if let Some(f) = given.first() {
        if *f != primary {
            return Err(format!(
                "spec.ipFamilies[0]: Invalid value: {:?}: may not change once set",
                f.name()
            ));
        }
    }
    let dual = matches!(policy.as_str(), "PreferDualStack" | "RequireDualStack")
        || (policy.is_empty() && old.families.len() > 1 && given.len() != 1);
    let mut f = Families {
        families: if dual {
            vec![primary, primary.other()]
        } else if old.families.is_empty() && given.is_empty() && policy.is_empty() {
            Vec::new()
        } else {
            vec![primary]
        },
        policy: if policy.is_empty() && dual {
            old.policy.clone()
        } else {
            policy
        },
        secondary: None,
    };
    if dual && sv.cluster_ip.is_some() {
        f.secondary = match &old.secondary {
            Some(x) => Some(x.clone()),
            None => {
                let want = want_ips(j).get(1).cloned();
                Some(allocate(s, primary.other(), want.as_deref())?)
            }
        };
    }
    Ok(f)
}

/// Service 的 JSON 里的 `ipFamilies`、`ipFamilyPolicy`、`clusterIPs`（ExternalName 没有）。
pub fn spec_fields(o: Obj, svc: &crate::k8s::Service) -> Obj {
    if svc.external_name.is_some() {
        return o;
    }
    o.raw(
        "ipFamilies",
        &json::str_arr(
            &svc.net
                .list()
                .iter()
                .map(|f| f.name().to_string())
                .collect::<Vec<_>>(),
        ),
    )
    .s("ipFamilyPolicy", svc.net.policy())
}

/// 持久化：地址族设置写成一个对象。
pub fn persist_json(f: &Families) -> String {
    Obj::new()
        .raw(
            "families",
            &json::str_arr(
                &f.families
                    .iter()
                    .map(|x| x.name().to_string())
                    .collect::<Vec<_>>(),
            ),
        )
        .s("policy", &f.policy)
        .opt_s("secondary", f.secondary.as_deref())
        .finish()
}

pub fn persist_from(j: Option<&Json>) -> Families {
    let Some(j) = j else {
        return Families::default();
    };
    Families {
        families: j
            .get("families")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|x| x.str().and_then(Family::parse))
            .collect(),
        policy: j.get("policy").and_then(Json::str).unwrap_or("").into(),
        secondary: j.get("secondary").and_then(Json::str).map(String::from),
    }
}

// ------------------------------------------------------------------ Pod 和节点

/// Pod 的 IPv6 地址（内核节点上的 Pod；模拟节点上的没有）。
pub fn pod_ip6(t: &Task) -> Option<String> {
    t.pod_ip.as_deref().and_then(ak_proto::ipv6::pod6_text)
}

/// `status.podIPs`：IPv4 在前，有 IPv6 地址时再加一个。
pub fn pod_ips_json(t: &Task) -> String {
    let v4 = t.pod_ip.as_ref().or(t.host_ip.as_ref());
    let v6 = pod_ip6(t);
    json::arr(
        v4.into_iter()
            .cloned()
            .chain(v6)
            .map(|ip| Obj::new().s("ip", &ip).finish()),
    )
}

/// 节点的 IPv6 Pod 网段（`fd00:10:244:k::/64`；模拟节点没有）。
pub fn node_cidr6(node_ip: &str) -> Option<String> {
    let a = ak_proto::ipv6::pod6_of_v4(ak_proto::dns::parse_ipv4(node_ip)?)?;
    let mut net = a;
    net[8..].fill(0);
    Some(format!("{}/64", fmt_ipv6(&net)))
}

/// IPv6 的 Pod 地址对应的 IPv4 地址（按 IPv4 地址找 Pod）；不是 IPv6 的 Pod 地址时 None。
pub fn v4_of(ip: &str) -> Option<String> {
    let a = parse_ipv6(ip)?;
    ak_proto::ipv6::v4_of_pod6(&a).map(|o| format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]))
}

// ------------------------------------------------------------------ DNS

fn running_selected<'a>(
    s: &'a State,
    ns: &'a str,
    sv: &'a crate::k8s::Service,
) -> impl Iterator<Item = &'a Task> + 'a {
    s.tasks.values().filter(move |t| {
        t.meta.namespace == ns
            && t.phase == crate::state::Phase::Running
            && crate::netsvc::selected(sv, t)
    })
}

/// AAAA：集群名字的 IPv6 地址。None：不是集群名字，或者这个名字没有 IPv6 地址（调用方回空答案或 NXDOMAIN）。
pub fn aaaa_lookup(s: &State, name: &str) -> Option<Vec<[u8; 16]>> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    if let Some(rest) = n.strip_suffix(".pod.cluster.local") {
        // `fd00-10-244-3--7.<ns>.pod.cluster.local`（IPv6 的冒号写成横线）
        let (ip, ns) = rest.split_once('.')?;
        let a = parse_ipv6(&ip.replace('-', ":"))?;
        let v4 = ak_proto::ipv6::v4_of_pod6(&a)?;
        let v4t = format!("{}.{}.{}.{}", v4[0], v4[1], v4[2], v4[3]);
        let ok = s.tasks.values().any(|t| {
            t.meta.namespace == ns
                && t.phase == crate::state::Phase::Running
                && t.pod_ip.as_deref() == Some(v4t.as_str())
        });
        return ok.then(|| vec![a]);
    }
    let rest = n.strip_suffix(".svc.cluster.local")?;
    let parts: Vec<&str> = rest.split('.').collect();
    let v6 = |ip: &str| parse_ipv6(ip);
    let out: Vec<[u8; 16]> = match parts.as_slice() {
        [svc, ns] => {
            let sv = s.services.get(&(ns.to_string(), svc.to_string()))?;
            if sv.external_name.is_some() {
                return None;
            }
            if sv.cluster_ip.is_some() {
                cluster_ips(sv).iter().filter_map(|x| v6(x)).collect()
            } else if sv.net.has(Family::V6) {
                // 无头服务：后端里正在运行的 Pod 的 IPv6 地址
                running_selected(s, ns, sv)
                    .filter_map(pod_ip6)
                    .filter_map(|x| v6(&x))
                    .collect()
            } else {
                Vec::new()
            }
        }
        [pod, svc, ns] if s.services.contains_key(&(ns.to_string(), svc.to_string())) => s
            .find_pod(ns, pod)
            .and_then(|id| s.tasks.get(&id))
            .and_then(pod_ip6)
            .and_then(|x| v6(&x))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    (!out.is_empty()).then_some(out)
}

/// `ip6.arpa` 反查：IPv6 ClusterIP → Service 名字，Pod 的 IPv6 地址 → `fd00-10-244-3--7.<ns>.pod.cluster.local`。
/// None 是不归集群管的地址。
pub fn ptr6_lookup(s: &State, name: &str) -> Option<Vec<ak_proto::dns::Record>> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rev = n.strip_suffix(".ip6.arpa")?;
    let nibbles: Vec<&str> = rev.split('.').collect();
    if nibbles.len() != 32 {
        return None;
    }
    let mut a = [0u8; 16];
    for (i, x) in nibbles.iter().rev().enumerate() {
        let v = u8::from_str_radix(x, 16).ok()?;
        if i % 2 == 0 {
            a[i / 2] = v << 4;
        } else {
            a[i / 2] |= v;
        }
    }
    let text = fmt_ipv6(&a);
    if ak_proto::ipv6::is_service_ip6(&a) {
        return Some(
            s.services
                .values()
                .filter(|sv| cluster_ips(sv).contains(&text))
                .map(|sv| {
                    ak_proto::dns::Record::Ptr(format!(
                        "{}.{}.svc.cluster.local",
                        sv.meta.name, sv.meta.namespace
                    ))
                })
                .collect(),
        );
    }
    let v4 = ak_proto::ipv6::v4_of_pod6(&a)?;
    let v4t = format!("{}.{}.{}.{}", v4[0], v4[1], v4[2], v4[3]);
    let mut nss: Vec<String> = s
        .tasks
        .values()
        .filter(|t| {
            t.phase == crate::state::Phase::Running && t.pod_ip.as_deref() == Some(v4t.as_str())
        })
        .map(|t| t.meta.namespace.clone())
        .collect();
    nss.sort();
    nss.dedup();
    let dashed = text.replace(':', "-");
    Some(
        nss.into_iter()
            .map(|ns| ak_proto::dns::Record::Ptr(format!("{dashed}.{ns}.pod.cluster.local")))
            .collect(),
    )
}

/// 节点经控制面解析 AAAA（`RESOLVE type=AAAA`，只有 Pod 网卡的节点）。
pub fn resolve6_for_node(s: &State, name: &str, ns: &str) -> Result<String, String> {
    if let Some(a) = parse_ipv6(name) {
        return Ok(fmt_ipv6(&a));
    }
    for c in ak_proto::dns::candidates(name, ns) {
        if let Some(v) = aaaa_lookup(s, &c) {
            return Ok(fmt_ipv6(&v[0]));
        }
    }
    use std::net::ToSocketAddrs;
    (name, 0)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| {
            it.find_map(|a| match a.ip() {
                std::net::IpAddr::V6(v) => Some(fmt_ipv6(&v.octets())),
                _ => None,
            })
        })
        .ok_or_else(|| format!("{name}: no IPv6 address"))
}

// ------------------------------------------------------------------ EndpointSlice

/// 一个 Service 的 EndpointSlice：主地址族是 IPv4 时 `<svc>-ak`（addressType IPv4），有 IPv6 时再加
/// `<svc>-ak6`（addressType IPv6，端点是 Pod 的 IPv6 地址；没有 IPv6 地址的 Pod 不在里面）。
/// 返回 (名字, 地址族)。
pub fn slices(svc: &crate::k8s::Service) -> Vec<(String, Family)> {
    let base = crate::netsvc::endpointslice_name(&svc.meta.name);
    let mut v = Vec::new();
    if svc.external_name.is_some() || svc.net.has(Family::V4) {
        v.push((base.clone(), Family::V4));
    }
    if svc.external_name.is_none() && svc.net.has(Family::V6) {
        v.push((format!("{base}6"), Family::V6));
    }
    v
}

/// 按名字找 EndpointSlice 属于哪个 Service、哪个地址族。
pub fn slice_owner(name: &str) -> Option<(&str, Family)> {
    if let Some(n) = name.strip_suffix("-ak6") {
        return Some((n, Family::V6));
    }
    name.strip_suffix("-ak").map(|n| (n, Family::V4))
}

/// IPv6 的 EndpointSlice。
pub fn endpointslice6_json(s: &State, svc: &crate::k8s::Service) -> String {
    let ns = &svc.meta.namespace;
    let eps = crate::netsvc::endpoints(s, ns, svc);
    let with6: Vec<_> = eps
        .iter()
        .filter_map(|e| Some((e, ak_proto::ipv6::pod6_text(&e.2)?)))
        .collect();
    let items = json::arr(with6.iter().map(|((id, node, _, _), ip6)| {
        let (name, uid) = s
            .tasks
            .get(id)
            .map(|t| (t.meta.name.clone(), t.meta.uid.clone()))
            .unwrap_or_default();
        Obj::new()
            .raw("addresses", &json::str_arr(&[ip6.clone()]))
            .raw(
                "conditions",
                r#"{"ready":true,"serving":true,"terminating":false}"#,
            )
            .s("nodeName", node)
            .raw(
                "targetRef",
                &Obj::new()
                    .s("kind", "Pod")
                    .s("namespace", ns)
                    .s("name", &name)
                    .s("uid", &uid)
                    .finish(),
            )
            .finish()
    }));
    let ports = match (with6.first(), svc.ports.first()) {
        (Some((e, _)), Some(p)) => {
            let mut o = Obj::new();
            if !p.name.is_empty() {
                o = o.s("name", &p.name);
            }
            format!("[{}]", o.n("port", e.3).s("protocol", "TCP").finish())
        }
        _ => "[]".into(),
    };
    let mut meta = svc.meta.clone();
    meta.name = format!("{}6", crate::netsvc::endpointslice_name(&svc.meta.name));
    meta.labels = vec![
        ("kubernetes.io/service-name".into(), svc.meta.name.clone()),
        (
            "endpointslice.kubernetes.io/managed-by".into(),
            "endpointslice-controller.k8s.io".into(),
        ),
    ];
    meta.owner = Some(("Service".into(), svc.meta.name.clone()));
    meta.owner_uid = svc.meta.uid.clone();
    meta.uid = crate::uid::derived(&[&svc.meta.uid, "EndpointSlice6"]);
    Obj::new()
        .s("apiVersion", "discovery.k8s.io/v1")
        .s("kind", "EndpointSlice")
        .raw("metadata", &crate::k8s::meta_json(&meta, svc.created))
        .s("addressType", "IPv6")
        .raw("endpoints", &items)
        .raw("ports", &ports)
        .finish()
}

/// 一个地址族的 EndpointSlice 的 JSON。
pub fn slice_json(s: &State, svc: &crate::k8s::Service, f: Family) -> String {
    match f {
        Family::V4 => crate::netsvc::endpointslice_json(s, svc),
        Family::V6 => endpointslice6_json(s, svc),
    }
}

/// `kubectl get endpointslices` 的一行用的端点地址（这个地址族的）。
pub fn slice_ips(s: &State, svc: &crate::k8s::Service, f: Family) -> Vec<String> {
    let eps = crate::netsvc::endpoints(s, &svc.meta.namespace, svc);
    match f {
        Family::V4 => eps.into_iter().map(|e| e.2).collect(),
        Family::V6 => eps
            .iter()
            .filter_map(|e| ak_proto::ipv6::pod6_text(&e.2))
            .collect(),
    }
}

// ------------------------------------------------------------------ 节点发来的 IPv6 请求

/// 控制面选好的端点写成节点直连用的 `地址:端口`：请求是发往 IPv6 ClusterIP 的就给端点的 IPv6 地址
/// （`[地址]:端口`）；端点没有 IPv6 地址时 None（控制面转过去）。
pub fn endpoint_text(req_ip: &str, ep_ip: &str, port: u16) -> Option<String> {
    if family_of(req_ip) == Some(Family::V6) {
        return ak_proto::ipv6::pod6_text(ep_ip).map(|x| format!("[{x}]:{port}"));
    }
    Some(format!("{ep_ip}:{port}"))
}

/// 节点发来的地址规整一下：IPv6 写成规范形式，Pod 的 IPv6 地址换成对应的 IPv4（按它找 Pod）。
pub fn normalize(ip: &str) -> String {
    ak_proto::ipv6::canonical(ip).unwrap_or_else(|| ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svc_json(spec: &str) -> Json {
        Json::parse(&format!(r#"{{"spec":{spec}}}"#)).unwrap()
    }

    #[test]
    fn families_and_allocation() {
        let s = State::default();
        // 什么都不写：IPv4 单栈，和以前一样
        let (ip, f) = assign_new(&s, &svc_json(r#"{"selector":{"a":"b"}}"#)).unwrap();
        assert!(ip.unwrap().starts_with("10.96."));
        assert_eq!(f, Families::default());
        assert_eq!(f.list(), [Family::V4]);
        // 只要 IPv6
        let (ip, f) = assign_new(&s, &svc_json(r#"{"ipFamilies":["IPv6"]}"#)).unwrap();
        assert_eq!(ip.as_deref(), Some("fd00:10:96::a"));
        assert_eq!(f.families, [Family::V6]);
        assert!(f.secondary.is_none());
        // 双栈：IPv4 在前，再分一个 IPv6
        let (ip, f) = assign_new(&s, &svc_json(r#"{"ipFamilyPolicy":"PreferDualStack"}"#)).unwrap();
        assert!(ip.unwrap().starts_with("10.96."));
        assert_eq!(f.families, [Family::V4, Family::V6]);
        assert_eq!(f.secondary.as_deref(), Some("fd00:10:96::a"));
        // IPv6 在前的双栈
        let (ip, f) = assign_new(
            &s,
            &svc_json(r#"{"ipFamilyPolicy":"RequireDualStack","ipFamilies":["IPv6","IPv4"]}"#),
        )
        .unwrap();
        assert!(ip.unwrap().starts_with("fd00:10:96::"));
        assert!(f.secondary.unwrap().starts_with("10.96."));
        // 指定地址
        let (ip, f) = assign_new(
            &s,
            &svc_json(r#"{"ipFamilyPolicy":"PreferDualStack","clusterIPs":["10.96.5.5","fd00:10:96::55"]}"#),
        )
        .unwrap();
        assert_eq!(ip.as_deref(), Some("10.96.5.5"));
        assert_eq!(f.secondary.as_deref(), Some("fd00:10:96::55"));
        // 错误
        assert!(
            assign_new(&s, &svc_json(r#"{"ipFamilies":["IPv4","IPv6"]}"#))
                .unwrap_err()
                .contains("SingleStack")
        );
        assert!(assign_new(&s, &svc_json(r#"{"ipFamilies":["IPv5"]}"#)).is_err());
        assert!(assign_new(&s, &svc_json(r#"{"ipFamilyPolicy":"Maybe"}"#)).is_err());
        assert!(assign_new(
            &s,
            &svc_json(r#"{"ipFamilies":["IPv6"],"clusterIP":"10.96.1.1"}"#)
        )
        .unwrap_err()
        .contains("IPv6"));
        assert!(
            assign_new(&s, &svc_json(r#"{"clusterIP":"fd00:10:244::5"}"#))
                .unwrap_err()
                .contains("valid range")
        );
        // 无头服务：没有地址，地址族照记
        let (ip, f) = assign_new(
            &s,
            &svc_json(r#"{"clusterIP":"None","ipFamilyPolicy":"PreferDualStack"}"#),
        )
        .unwrap();
        assert!(ip.is_none());
        assert!(f.has(Family::V6));
    }

    #[test]
    fn pod_addresses_and_dns_names() {
        assert_eq!(
            node_cidr6("10.244.3.1").as_deref(),
            Some("fd00:10:244:3::/64")
        );
        assert!(node_cidr6("127.10.3.1").is_none());
        assert_eq!(v4_of("fd00:10:244:3::7").as_deref(), Some("10.244.3.7"));
        assert!(v4_of("fd00:10:96::a").is_none());
        assert_eq!(
            endpoint_text("fd00:10:96::a", "10.244.3.7", 8080).as_deref(),
            Some("[fd00:10:244:3::7]:8080")
        );
        assert!(endpoint_text("fd00:10:96::a", "127.10.3.7", 8080).is_none());
        assert_eq!(
            endpoint_text("10.96.0.10", "10.244.3.7", 80).as_deref(),
            Some("10.244.3.7:80")
        );
        assert_eq!(slice_owner("web-ak6"), Some(("web", Family::V6)));
        assert_eq!(slice_owner("web-ak"), Some(("web", Family::V4)));
        let s = State::default();
        // ip6.arpa：不是集群的地址返回 None
        let rev = |a: &str| {
            let b = parse_ipv6(a).unwrap();
            let mut v: Vec<String> = Vec::new();
            for x in b.iter().rev() {
                v.push(format!("{:x}", x & 0xf));
                v.push(format!("{:x}", x >> 4));
            }
            format!("{}.ip6.arpa", v.join("."))
        };
        assert!(ptr6_lookup(&s, &rev("2001:db8::1")).is_none());
        assert_eq!(ptr6_lookup(&s, &rev("fd00:10:96::a")), Some(vec![]));
    }
}
