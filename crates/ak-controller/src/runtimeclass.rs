//! RuntimeClass（`node.k8s.io/v1`）和 Pod 开销（`spec.overhead`）。
//!
//! RuntimeClass 像 HPA、Gateway API 一样存在 `State::custom` 里（`extres.rs` 的内置扩展资源）。字段：
//! `handler`（必填，DNS 标签，不能改）：`l2` 表示 Pod 跑在节点内核的 L2 guest 里（和以前直接写
//! `runtimeClassName: l2` 一样），别的名字照常跑（akd 的节点只有这两种运行方式）；
//! `overhead.podFixed`（cpu / memory）；`scheduling.nodeSelector` 和 `scheduling.tolerations`。
//!
//! 建 Pod 时的准入（Kubernetes 的 RuntimeClass 准入插件，见 [`admit`]）：`runtimeClassName` 要有对应的
//! RuntimeClass（没有这个对象时 `l2` 仍当内置的处理），把它的开销写进 `spec.overhead`（Pod 自己写的
//! 开销和 RuntimeClass 的不一样时拒绝，没有 RuntimeClass 却写了开销也拒绝），把 `scheduling.nodeSelector`
//! 合并进 Pod 的 `nodeSelector`（同一个键值不同时拒绝），把 `scheduling.tolerations` 加进 Pod 的容忍。
//! 准入后 Pod 规格里多一个 akd 自己的字段 `runtimeHandler`（持久化和 GET 再写回时不用再查一次）。
//!
//! 开销的作用（和 Kubernetes 一样）：调度时算进 Pod 的请求（节点放不放得下），ResourceQuota 的
//! `requests.cpu` / `requests.memory`（写了 limits 时还有 `limits.*`）也加上开销。
use crate::json::{Json, Obj};
use crate::state::{State, TaskSpec};

pub const GROUP: &str = "node.k8s.io";
pub const CRD: &str = "runtimeclasses.node.k8s.io";

/// Pod 的开销：毫核、字节
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Overhead {
    pub cpu: u64,
    pub mem: u64,
}

impl Overhead {
    pub fn is_zero(&self) -> bool {
        self.cpu == 0 && self.mem == 0
    }
}

/// `overhead` / `overhead.podFixed` 这样的 `{cpu, memory}`。
pub fn parse_overhead(j: Option<&Json>, at: &str) -> Result<Option<Overhead>, String> {
    let Some(j) = j else { return Ok(None) };
    let Json::Obj(items) = j else {
        return Err(format!("{at}: Invalid value: must be an object"));
    };
    let mut o = Overhead::default();
    for (k, v) in items {
        let q = match v {
            Json::Str(s) => s.clone(),
            Json::Num(n) => n.to_string(),
            _ => return Err(format!("{at}.{k}: Invalid value: must be a quantity")),
        };
        match k.as_str() {
            "cpu" => {
                o.cpu = crate::resources::parse_cpu(&q).map_err(|e| format!("{at}.cpu: {e}"))?
            }
            "memory" => {
                o.mem =
                    crate::storage::parse_quantity(&q).map_err(|e| format!("{at}.memory: {e}"))?
            }
            other => {
                return Err(format!(
                    "{at}.{other}: Unsupported value: only cpu and memory are supported"
                ))
            }
        }
    }
    Ok(Some(o))
}

pub fn overhead_json(o: &Overhead) -> String {
    let mut j = Obj::new();
    if o.cpu > 0 {
        j = j.s("cpu", &crate::resources::format_cpu(o.cpu));
    }
    if o.mem > 0 {
        j = j.s("memory", &crate::storage::format_quantity(o.mem));
    }
    j.finish()
}

/// Pod 调度和配额用的请求：容器的请求加开销。
pub fn requests(spec: &TaskSpec) -> (u64, u64) {
    let o = spec.overhead.unwrap_or_default();
    (
        spec.resources.cpu_req + o.cpu,
        spec.resources.mem_req + o.mem,
    )
}

/// 配额用的 limits：写了 limits 时加上开销（和 Kubernetes 一样，没写的不加）。
pub fn limits(spec: &TaskSpec) -> (u64, u64) {
    let o = spec.overhead.unwrap_or_default();
    let r = &spec.resources;
    (
        if r.cpu_lim > 0 { r.cpu_lim + o.cpu } else { 0 },
        if r.mem_lim > 0 { r.mem_lim + o.mem } else { 0 },
    )
}

fn dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// 写入前的校验（`extres::check` 调）：handler 必填、DNS 标签、不能改；开销和调度字段的格式。
pub fn check(j: &mut Json, old: Option<&Json>) -> Result<Vec<String>, Vec<String>> {
    let mut errs = Vec::new();
    match j.get("handler").and_then(Json::str) {
        None | Some("") => errs.push("handler: Required value".to_string()),
        Some(h) if !dns_label(h) => errs.push(format!(
            "handler: Invalid value: {h:?}: a lowercase RFC 1123 label must consist of lower case alphanumeric characters or '-'"
        )),
        Some(h) => {
            if let Some(oh) = old.and_then(|o| o.get("handler")).and_then(Json::str) {
                if oh != h {
                    errs.push("handler: Invalid value: field is immutable".to_string());
                }
            }
        }
    }
    if let Err(e) = parse_overhead(j.at(&["overhead", "podFixed"]), "overhead.podFixed") {
        errs.push(e);
    }
    if let Some(sel) = j.at(&["scheduling", "nodeSelector"]) {
        match sel {
            Json::Obj(m) if m.iter().all(|(_, v)| v.str().is_some()) => {}
            _ => errs.push(
                "scheduling.nodeSelector: Invalid value: must be a map of strings".to_string(),
            ),
        }
    }
    if let Some(t) = j.at(&["scheduling", "tolerations"]) {
        let wrap = Obj::new().raw("tolerations", &t.to_string()).finish();
        if let Err(e) = crate::placement::parse_tolerations(&Json::parse(&wrap).unwrap()) {
            errs.push(e.replace("spec.tolerations", "scheduling.tolerations"));
        }
    }
    if errs.is_empty() {
        Ok(vec![])
    } else {
        Err(errs)
    }
}

/// Pod 用的 RuntimeClass 名字（`runtimeClassName`）
pub fn class_name(spec: &TaskSpec) -> Option<&str> {
    spec.runtime_class.as_deref().or(spec.runtime.as_deref())
}

/// 建 Pod 时的 RuntimeClass 准入。
pub fn admit(s: &State, spec: &mut TaskSpec) -> Result<(), String> {
    if spec.runtime_handler.is_some() {
        // 已经准入过（GET 出来再写回、持久化恢复）
        return Ok(());
    }
    let Some(name) = class_name(spec).map(String::from) else {
        if spec.overhead.is_some() {
            return Err(
                "pod rejected: Pod Overhead set without corresponding RuntimeClass defined Overhead"
                    .into(),
            );
        }
        return Ok(());
    };
    let rc = s
        .custom
        .get(CRD)
        .and_then(|m| m.get(&(String::new(), name.clone())))
        .map(|o| o.obj.clone());
    let Some(rc) = rc else {
        if name == "l2" && spec.runtime_class.is_none() {
            // 内置的 l2（没有这个名字的 RuntimeClass 对象时）
            if spec.overhead.is_some() {
                return Err("pod rejected: Pod Overhead set without corresponding RuntimeClass defined Overhead".into());
            }
            return Ok(());
        }
        return Err(format!("pod rejected: RuntimeClass {name:?} not found"));
    };
    let handler = rc
        .get("handler")
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    let want = parse_overhead(rc.at(&["overhead", "podFixed"]), "overhead.podFixed")?;
    match (spec.overhead, want) {
        (Some(have), Some(w)) if have != w => {
            return Err(
                "pod rejected: Pod's Overhead doesn't match RuntimeClass's defined Overhead".into(),
            )
        }
        (Some(_), None) => return Err(
            "pod rejected: Pod Overhead set without corresponding RuntimeClass defined Overhead"
                .into(),
        ),
        _ => {}
    }
    spec.overhead = want.filter(|o| !o.is_zero());
    if let Some(Json::Obj(sel)) = rc.at(&["scheduling", "nodeSelector"]) {
        for (k, v) in sel {
            let v = v.str().unwrap_or("").to_string();
            if k == "kubernetes.io/hostname" {
                match &spec.node {
                    Some(n) if *n != v => {
                        return Err(format!(
                            "pod rejected: conflict: runtimeClass.scheduling.nodeSelector[{k}] = {v}; pod.nodeSelector[{k}] = {n}"
                        ))
                    }
                    _ => spec.node = Some(v),
                }
                continue;
            }
            match spec.selector.iter().find(|(pk, _)| pk == k) {
                Some((_, pv)) if *pv != v => {
                    return Err(format!(
                        "pod rejected: conflict: runtimeClass.scheduling.nodeSelector[{k}] = {v}; pod.nodeSelector[{k}] = {pv}"
                    ))
                }
                Some(_) => {}
                None => spec.selector.push((k.clone(), v)),
            }
        }
    }
    if let Some(t) = rc.at(&["scheduling", "tolerations"]) {
        let wrap = Obj::new().raw("tolerations", &t.to_string()).finish();
        for tol in crate::placement::parse_tolerations(&Json::parse(&wrap).unwrap())? {
            if !spec.tolerations.contains(&tol) {
                spec.tolerations.push(tol);
            }
        }
    }
    let l2 = handler == "l2";
    if l2 && !spec.ports.is_empty() {
        return Err("pods with ports (serving pods) cannot use runtimeClassName yet".into());
    }
    if l2 && spec.image.is_some() {
        return Err("container images cannot use runtimeClassName yet".into());
    }
    spec.runtime = l2.then(|| "l2".to_string());
    spec.runtime_class = Some(name);
    spec.runtime_handler = Some(handler);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overhead_and_check() {
        let o = parse_overhead(
            Json::parse(r#"{"cpu":"250m","memory":"64Mi"}"#)
                .ok()
                .as_ref(),
            "overhead",
        )
        .unwrap()
        .unwrap();
        assert_eq!((o.cpu, o.mem), (250, 64 << 20));
        assert_eq!(overhead_json(&o), r#"{"cpu":"250m","memory":"64Mi"}"#);
        assert!(parse_overhead(Json::parse(r#"{"gpu":"1"}"#).ok().as_ref(), "o").is_err());
        let mut j = Json::parse(r#"{"handler":"Bad_Name"}"#).unwrap();
        assert!(check(&mut j, None).is_err());
        let mut j =
            Json::parse(r#"{"handler":"l2","overhead":{"podFixed":{"cpu":"100m"}}}"#).unwrap();
        assert!(check(&mut j, None).is_ok());
        let old = Json::parse(r#"{"handler":"other"}"#).unwrap();
        assert!(check(&mut j, Some(&old)).is_err());
        let mut j =
            Json::parse(r#"{"handler":"x","scheduling":{"tolerations":[{"operator":"Bogus"}]}}"#)
                .unwrap();
        assert!(check(&mut j, None).is_err());
    }
}
