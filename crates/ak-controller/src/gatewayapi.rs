//! Gateway API（`gateway.networking.k8s.io/v1`）的基本部分：GatewayClass、Gateway、HTTPRoute，
//! 和 akd 自带的网关控制器（`controllerName: ak.agent/gateway-controller`）。
//!
//! 对象像 HPA 一样存在 `State::custom` 里（`extres.rs` 的内置扩展资源），所以 API、表格、server-side
//! apply、dryRun、持久化、高可用复制都和自定义资源一样。控制器线程（[`run`]）每半秒：
//! - 给归它管的 GatewayClass 写 `Accepted` / `SupportedVersion`；
//! - 给用这些类的 Gateway 在地址（`spec.addresses[0].value`，没写时是 `akd --gateway-address`）上为每个
//!   监听器的端口开 TCP 监听（`HTTP` 明文，`HTTPS` 按 `tls.certificateRefs` 指的 Secret 终止 TLS，
//!   按 SNI 选监听器的证书），写 `status.addresses`、`Accepted` / `Programmed` 和每个监听器的
//!   `supportedKinds`、`attachedRoutes`、`Accepted` / `ResolvedRefs` / `Programmed` / `Conflicted`；
//! - 给 HTTPRoute 的每个 `parentRefs` 写 `status.parents[]`（`Accepted`：监听器的 `allowedRoutes`、
//!   `sectionName`、`port`、主机名有交集；`ResolvedRefs`：backendRefs 指的 Service 在不在）。
//!
//! 请求：按连上来的地址和端口找监听器（Host 头精确匹配的监听器主机名优先，再是通配符、再是不写的），
//! 再在挂到这个监听器上的 HTTPRoute 的规则里按 Gateway API 的优先级挑一条：主机名更具体的、
//! `Exact` 路径、更长的 `PathPrefix`、写了 method 的、header 匹配多的、查询参数匹配多的，
//! 一样时创建早的 Route、名字字母序靠前的、规则在前的。路径的 `RegularExpression` 和 header / 查询参数的
//! `RegularExpression` 用 `regex.rs`（整个值要匹配上）。过滤器：`RequestRedirect`（scheme、hostname、
//! port、path、statusCode）、`URLRewrite`（path 的 `ReplaceFullPath` / `ReplacePrefixMatch`）、
//! `ResponseHeaderModifier`（set / add / remove）、`RequestMirror`（复制一份发给另一个 Service，
//! 不等回答）、`RequestHeaderModifier`（接受；AgentScript 的服务型 Pod 拿不到请求头，所以只是写进
//! 转发的请求里，对 Pod 不可见）。`backendRefs` 按 `weight` 做平滑的加权轮询（权重 0 不选），
//! 选中的 Service 不存在时回 500（和规范一样）；转发和 Ingress 一样经 `call_service`。
//!
//! 和规范的区别：只有 HTTPRoute（没有 GRPCRoute、TLSRoute、TCPRoute……）；不跨命名空间引用
//! （backendRefs 和 certificateRefs 指别的命名空间时 `RefNotPermitted`，没有 ReferenceGrant）；
//! TLS 只有 Terminate；不做 `infrastructure`、`parametersRef`、超时和 `sessionPersistence`。
use crate::api::{read_req, Req};
use crate::json::{self, Json, Obj};
use crate::state::State;
use crate::Shared;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const GROUP: &str = "gateway.networking.k8s.io";
pub const CLASS_CRD: &str = "gatewayclasses.gateway.networking.k8s.io";
pub const GATEWAY_CRD: &str = "gateways.gateway.networking.k8s.io";
pub const ROUTE_CRD: &str = "httproutes.gateway.networking.k8s.io";
/// akd 的网关控制器的名字（GatewayClass 的 `spec.controllerName` 写它才归 akd 管）
pub const CONTROLLER: &str = "ak.agent/gateway-controller";

/// `akd --gateway-address`：Gateway 没写地址时用的地址
pub static DEFAULT_ADDRESS: Mutex<Option<String>> = Mutex::new(None);

// ------------------------------------------------------------------ 校验和默认值

fn err(errs: &mut Vec<String>, m: String) {
    errs.push(m);
}

/// 写入前的校验（`extres::check` 调）：必填字段、取值范围和 Gateway API 的默认值。
pub fn check(crd: &str, j: &mut Json) -> Result<Vec<String>, Vec<String>> {
    let mut errs = Vec::new();
    match crd {
        CLASS_CRD => {
            if j.at(&["spec", "controllerName"])
                .and_then(Json::str)
                .is_none_or(str::is_empty)
            {
                err(&mut errs, "spec.controllerName: Required value".into());
            }
        }
        GATEWAY_CRD => gateway_check(j, &mut errs),
        ROUTE_CRD => route_check(j, &mut errs),
        _ => {}
    }
    if errs.is_empty() {
        Ok(vec![])
    } else {
        Err(errs)
    }
}

fn gateway_check(j: &mut Json, errs: &mut Vec<String>) {
    if j.at(&["spec", "gatewayClassName"])
        .and_then(Json::str)
        .is_none_or(str::is_empty)
    {
        err(errs, "spec.gatewayClassName: Required value".into());
    }
    let Some(Json::Arr(ls)) = j.at(&["spec", "listeners"]).cloned() else {
        err(errs, "spec.listeners: Required value".into());
        return;
    };
    if ls.is_empty() || ls.len() > 64 {
        err(
            errs,
            "spec.listeners: Invalid value: must have 1 to 64 items".into(),
        );
    }
    let mut names = Vec::new();
    let mut out = Vec::new();
    for (i, mut l) in ls.into_iter().enumerate() {
        let at = format!("spec.listeners[{i}]");
        match l.get("name").and_then(Json::str) {
            Some(n) if !n.is_empty() => {
                if names.contains(&n.to_string()) {
                    err(errs, format!("{at}.name: Duplicate value: {n:?}"));
                }
                names.push(n.to_string());
            }
            _ => err(errs, format!("{at}.name: Required value")),
        }
        match l.get("port").and_then(Json::u64) {
            Some(p) if (1..=65535).contains(&p) => {}
            _ => err(
                errs,
                format!("{at}.port: Invalid value: must be between 1 and 65535"),
            ),
        }
        let proto = l.get("protocol").and_then(Json::str).unwrap_or("");
        if proto.is_empty() {
            err(errs, format!("{at}.protocol: Required value"));
        }
        if proto == "HTTPS" || proto == "TLS" {
            if l.get("tls").is_none() {
                err(
                    errs,
                    format!("{at}.tls: Required value: tls must be specified for protocols ['HTTPS', 'TLS']"),
                );
            } else if l.at(&["tls", "mode"]).is_none() {
                if let Some(t) = l.get_mut("tls") {
                    t.set("mode", Json::Str("Terminate".into()));
                }
            }
        }
        if l.at(&["allowedRoutes", "namespaces", "from"]).is_none() {
            let mut ar = l.get("allowedRoutes").cloned().unwrap_or(Json::Obj(vec![]));
            let mut ns = ar.get("namespaces").cloned().unwrap_or(Json::Obj(vec![]));
            ns.set("from", Json::Str("Same".into()));
            ar.set("namespaces", ns);
            l.set("allowedRoutes", ar);
        }
        if let Some(h) = l.get("hostname").and_then(Json::str) {
            if !valid_hostname(h) {
                err(errs, format!("{at}.hostname: Invalid value: {h:?}"));
            }
        }
        out.push(l);
    }
    if let Some(spec) = j.get_mut("spec") {
        spec.set("listeners", Json::Arr(out));
    }
}

fn route_check(j: &mut Json, errs: &mut Vec<String>) {
    for (i, h) in j
        .at(&["spec", "hostnames"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        if !h.str().is_some_and(valid_hostname) {
            err(errs, format!("spec.hostnames[{i}]: Invalid value: {h}"));
        }
    }
    // 规范的默认值：不写 rules 是一条匹配所有的规则；不写 matches 是 PathPrefix "/"；weight 默认 1
    let rules = match j.at(&["spec", "rules"]).cloned() {
        Some(Json::Arr(r)) => r,
        _ => vec![Json::Obj(vec![])],
    };
    let mut out = Vec::new();
    for (i, mut r) in rules.into_iter().enumerate() {
        let at = format!("spec.rules[{i}]");
        let matches = match r.get("matches").cloned() {
            Some(Json::Arr(m)) if !m.is_empty() => m,
            _ => vec![Json::Obj(vec![])],
        };
        let mut ms = Vec::new();
        for (k, mut m) in matches.into_iter().enumerate() {
            let mut p = m.get("path").cloned().unwrap_or(Json::Obj(vec![]));
            if p.get("type").is_none() {
                p.set("type", Json::Str("PathPrefix".into()));
            }
            if p.get("value").is_none() {
                p.set("value", Json::Str("/".into()));
            }
            let ty = p.get("type").and_then(Json::str).unwrap_or("").to_string();
            let v = p.get("value").and_then(Json::str).unwrap_or("").to_string();
            match ty.as_str() {
                "Exact" | "PathPrefix" if !v.starts_with('/') => err(
                    errs,
                    format!("{at}.matches[{k}].path.value: Invalid value: {v:?}: must be an absolute path"),
                ),
                "Exact" | "PathPrefix" => {}
                "RegularExpression" => {
                    if let Err(e) = crate::regex::Regex::new(&v) {
                        err(errs, format!("{at}.matches[{k}].path.value: {e}"));
                    }
                }
                o => err(
                    errs,
                    format!("{at}.matches[{k}].path.type: Unsupported value: {o:?}: supported values: \"Exact\", \"PathPrefix\", \"RegularExpression\""),
                ),
            }
            m.set("path", p);
            for key in ["headers", "queryParams"] {
                if let Some(Json::Arr(hs)) = m.get(key).cloned() {
                    let mut fixed = Vec::new();
                    for mut h in hs {
                        if h.get("type").is_none() {
                            h.set("type", Json::Str("Exact".into()));
                        }
                        if h.get("name").and_then(Json::str).is_none() {
                            err(
                                errs,
                                format!("{at}.matches[{k}].{key}[].name: Required value"),
                            );
                        }
                        if h.get("type").and_then(Json::str) == Some("RegularExpression") {
                            if let Err(e) = crate::regex::Regex::new(
                                h.get("value").and_then(Json::str).unwrap_or(""),
                            ) {
                                err(errs, format!("{at}.matches[{k}].{key}[].value: {e}"));
                            }
                        }
                        fixed.push(h);
                    }
                    m.set(key, Json::Arr(fixed));
                }
            }
            ms.push(m);
        }
        r.set("matches", Json::Arr(ms));
        if let Some(Json::Arr(bs)) = r.get("backendRefs").cloned() {
            let mut fixed = Vec::new();
            for mut b in bs {
                if b.get("weight").is_none() {
                    b.set("weight", Json::Num(1.0));
                }
                if b.get("name").and_then(Json::str).is_none() {
                    err(errs, format!("{at}.backendRefs[].name: Required value"));
                }
                let svc = b.get("kind").and_then(Json::str).unwrap_or("Service") == "Service"
                    && b.get("group").and_then(Json::str).unwrap_or("").is_empty();
                if svc && b.get("port").is_none() {
                    err(
                        errs,
                        format!("{at}.backendRefs[]: Invalid value: port is required when kind is Service"),
                    );
                }
                fixed.push(b);
            }
            r.set("backendRefs", Json::Arr(fixed));
        }
        for (k, f) in r
            .get("filters")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .enumerate()
        {
            let ty = f.get("type").and_then(Json::str).unwrap_or("");
            if !matches!(
                ty,
                "RequestHeaderModifier"
                    | "ResponseHeaderModifier"
                    | "RequestRedirect"
                    | "URLRewrite"
                    | "RequestMirror"
            ) {
                err(
                    errs,
                    format!("{at}.filters[{k}].type: Unsupported value: {ty:?}"),
                );
            }
        }
        out.push(r);
    }
    if let Some(spec) = j.get_mut("spec") {
        spec.set("rules", Json::Arr(out));
    } else {
        j.set(
            "spec",
            Json::parse(&format!(r#"{{"rules":{}}}"#, Json::Arr(out))).unwrap_or(Json::Null),
        );
    }
}

fn valid_hostname(h: &str) -> bool {
    let h = h.strip_prefix("*.").unwrap_or(h);
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

// ------------------------------------------------------------------ 解析出来的配置

#[derive(Debug, Clone, PartialEq)]
enum AllowedNs {
    Same,
    All,
    Selector(crate::netpol::Selector),
}

#[derive(Debug, Clone)]
struct Listener {
    name: String,
    hostname: Option<String>,
    port: u16,
    protocol: String,
    /// TLS 终止用的 Secret（同一命名空间）
    certs: Vec<String>,
    /// 引用不对（别的命名空间、不是 Secret）
    bad_cert_ref: Option<&'static str>,
    tls_mode: String,
    allowed: AllowedNs,
    /// allowedRoutes.kinds 里有 HTTPRoute（不写就有）
    http_kind: bool,
}

#[derive(Debug, Clone)]
struct Gateway {
    ns: String,
    name: String,
    created: u64,
    generation: u64,
    class: String,
    address: Option<String>,
    listeners: Vec<Listener>,
}

#[derive(Debug, Clone, PartialEq)]
struct ParentRef {
    ns: String,
    name: String,
    section: Option<String>,
    port: Option<u16>,
    /// 原样的 parentRef（status 里照抄）
    raw: Json,
    is_gateway: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum PathKind {
    Exact,
    Prefix,
    Regex,
}

#[derive(Debug, Clone)]
struct Match {
    path_kind: PathKind,
    path: String,
    /// (名字（小写）, 是正则, 值)
    headers: Vec<(String, bool, String)>,
    query: Vec<(String, bool, String)>,
    method: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct HeaderMods {
    set: Vec<(String, String)>,
    add: Vec<(String, String)>,
    remove: Vec<String>,
}

#[derive(Debug, Clone)]
enum PathMod {
    Full(String),
    Prefix(String),
}

#[derive(Debug, Clone)]
struct Backend {
    ns: String,
    name: String,
    port: Option<u16>,
    weight: u64,
    /// 不是 Service（别的 kind / group）
    bad_kind: bool,
}

#[derive(Debug, Clone)]
enum Filter {
    ReqHeaders(HeaderMods),
    RespHeaders(HeaderMods),
    Redirect {
        scheme: Option<String>,
        hostname: Option<String>,
        port: Option<u16>,
        path: Option<PathMod>,
        code: u16,
    },
    Rewrite {
        path: Option<PathMod>,
    },
    Mirror(Backend),
}

#[derive(Debug, Clone)]
struct RouteRule {
    matches: Vec<Match>,
    filters: Vec<Filter>,
    backends: Vec<Backend>,
}

#[derive(Debug, Clone)]
struct Route {
    ns: String,
    name: String,
    created: u64,
    generation: u64,
    hostnames: Vec<String>,
    parents: Vec<ParentRef>,
    rules: Vec<RouteRule>,
}

fn s_of(j: &Json, k: &str) -> Option<String> {
    j.get(k).and_then(Json::str).map(String::from)
}

fn mods(j: &Json) -> HeaderMods {
    let pairs = |k: &str| -> Vec<(String, String)> {
        j.get(k)
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|h| Some((s_of(h, "name")?, s_of(h, "value").unwrap_or_default())))
            .collect()
    };
    HeaderMods {
        set: pairs("set"),
        add: pairs("add"),
        remove: j
            .get("remove")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|v| v.str().map(String::from))
            .collect(),
    }
}

fn path_mod(j: Option<&Json>) -> Option<PathMod> {
    let j = j?;
    match j.get("type").and_then(Json::str)? {
        "ReplaceFullPath" => Some(PathMod::Full(s_of(j, "replaceFullPath")?)),
        "ReplacePrefixMatch" => Some(PathMod::Prefix(s_of(j, "replacePrefixMatch")?)),
        _ => None,
    }
}

fn backend_of(j: &Json, ns: &str) -> Backend {
    let kind = j.get("kind").and_then(Json::str).unwrap_or("Service");
    let group = j.get("group").and_then(Json::str).unwrap_or("");
    Backend {
        ns: s_of(j, "namespace").unwrap_or_else(|| ns.to_string()),
        name: s_of(j, "name").unwrap_or_default(),
        port: j.get("port").and_then(Json::u64).map(|p| p as u16),
        weight: j.get("weight").and_then(Json::u64).unwrap_or(1),
        bad_kind: kind != "Service" || !group.is_empty(),
    }
}

fn parse_route(ns: &str, name: &str, o: &crate::crd::CustomObj) -> Route {
    let j = &o.obj;
    let spec = j.get("spec").cloned().unwrap_or(Json::Obj(vec![]));
    let parents = spec
        .get("parentRefs")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .map(|p| ParentRef {
            ns: s_of(p, "namespace").unwrap_or_else(|| ns.to_string()),
            name: s_of(p, "name").unwrap_or_default(),
            section: s_of(p, "sectionName"),
            port: p.get("port").and_then(Json::u64).map(|x| x as u16),
            raw: p.clone(),
            is_gateway: p.get("kind").and_then(Json::str).unwrap_or("Gateway") == "Gateway"
                && p.get("group").and_then(Json::str).unwrap_or(GROUP) == GROUP,
        })
        .collect();
    let mut rules = Vec::new();
    for r in spec.get("rules").and_then(Json::arr).unwrap_or(&[]) {
        let mut matches = Vec::new();
        for m in r.get("matches").and_then(Json::arr).unwrap_or(&[]) {
            let p = m.get("path");
            let kind = match p.and_then(|p| p.get("type")).and_then(Json::str) {
                Some("Exact") => PathKind::Exact,
                Some("RegularExpression") => PathKind::Regex,
                _ => PathKind::Prefix,
            };
            let kv = |k: &str, lower: bool| -> Vec<(String, bool, String)> {
                m.get(k)
                    .and_then(Json::arr)
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|h| {
                        let n = s_of(h, "name")?;
                        Some((
                            if lower { n.to_ascii_lowercase() } else { n },
                            h.get("type").and_then(Json::str) == Some("RegularExpression"),
                            s_of(h, "value").unwrap_or_default(),
                        ))
                    })
                    .collect()
            };
            matches.push(Match {
                path_kind: kind,
                path: p
                    .and_then(|p| p.get("value"))
                    .and_then(Json::str)
                    .unwrap_or("/")
                    .to_string(),
                headers: kv("headers", true),
                query: kv("queryParams", false),
                method: s_of(m, "method"),
            });
        }
        if matches.is_empty() {
            matches.push(Match {
                path_kind: PathKind::Prefix,
                path: "/".into(),
                headers: vec![],
                query: vec![],
                method: None,
            });
        }
        let mut filters = Vec::new();
        for f in r.get("filters").and_then(Json::arr).unwrap_or(&[]) {
            match f.get("type").and_then(Json::str).unwrap_or("") {
                "RequestHeaderModifier" => filters.push(Filter::ReqHeaders(mods(
                    f.get("requestHeaderModifier").unwrap_or(&Json::Null),
                ))),
                "ResponseHeaderModifier" => filters.push(Filter::RespHeaders(mods(
                    f.get("responseHeaderModifier").unwrap_or(&Json::Null),
                ))),
                "RequestRedirect" => {
                    let x = f.get("requestRedirect").cloned().unwrap_or(Json::Null);
                    filters.push(Filter::Redirect {
                        scheme: s_of(&x, "scheme"),
                        hostname: s_of(&x, "hostname"),
                        port: x.get("port").and_then(Json::u64).map(|p| p as u16),
                        path: path_mod(x.get("path")),
                        code: x.get("statusCode").and_then(Json::u64).unwrap_or(302) as u16,
                    })
                }
                "URLRewrite" => filters.push(Filter::Rewrite {
                    path: path_mod(f.at(&["urlRewrite", "path"])),
                }),
                "RequestMirror" => {
                    if let Some(b) = f.at(&["requestMirror", "backendRef"]) {
                        filters.push(Filter::Mirror(backend_of(b, ns)));
                    }
                }
                _ => {}
            }
        }
        rules.push(RouteRule {
            matches,
            filters,
            backends: r
                .get("backendRefs")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .map(|b| backend_of(b, ns))
                .collect(),
        });
    }
    Route {
        ns: ns.to_string(),
        name: name.to_string(),
        created: o.created,
        generation: o.generation,
        hostnames: spec
            .get("hostnames")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|h| h.str().map(|s| s.to_ascii_lowercase()))
            .collect(),
        parents,
        rules,
    }
}

fn parse_gateway(ns: &str, name: &str, o: &crate::crd::CustomObj) -> Gateway {
    let spec = o.obj.get("spec").cloned().unwrap_or(Json::Obj(vec![]));
    let address = spec
        .get("addresses")
        .and_then(Json::arr)
        .and_then(|a| a.first())
        .and_then(|a| s_of(a, "value"))
        .or_else(|| DEFAULT_ADDRESS.lock().unwrap().clone());
    let mut listeners = Vec::new();
    for l in spec.get("listeners").and_then(Json::arr).unwrap_or(&[]) {
        let from = l
            .at(&["allowedRoutes", "namespaces", "from"])
            .and_then(Json::str)
            .unwrap_or("Same");
        let allowed = match from {
            "All" => AllowedNs::All,
            "Selector" => l
                .at(&["allowedRoutes", "namespaces", "selector"])
                .and_then(|s| crate::netpol::Selector::parse(s).ok())
                .map(AllowedNs::Selector)
                .unwrap_or(AllowedNs::Same),
            _ => AllowedNs::Same,
        };
        let http_kind = match l.at(&["allowedRoutes", "kinds"]).and_then(Json::arr) {
            None => true,
            Some(k) if k.is_empty() => true,
            Some(k) => k
                .iter()
                .any(|x| x.get("kind").and_then(Json::str) == Some("HTTPRoute")),
        };
        let mut certs = Vec::new();
        let mut bad = None;
        for c in l
            .at(&["tls", "certificateRefs"])
            .and_then(Json::arr)
            .unwrap_or(&[])
        {
            let kind = c.get("kind").and_then(Json::str).unwrap_or("Secret");
            let group = c.get("group").and_then(Json::str).unwrap_or("");
            let cns = c.get("namespace").and_then(Json::str).unwrap_or(ns);
            if kind != "Secret" || !group.is_empty() {
                bad = Some("InvalidCertificateRef");
            } else if cns != ns {
                bad = Some("RefNotPermitted");
            } else if let Some(n) = s_of(c, "name") {
                certs.push(n);
            }
        }
        listeners.push(Listener {
            name: s_of(l, "name").unwrap_or_default(),
            hostname: s_of(l, "hostname").map(|h| h.to_ascii_lowercase()),
            port: l.get("port").and_then(Json::u64).unwrap_or(0) as u16,
            protocol: s_of(l, "protocol").unwrap_or_default(),
            certs,
            bad_cert_ref: bad,
            tls_mode: l
                .at(&["tls", "mode"])
                .and_then(Json::str)
                .unwrap_or("Terminate")
                .to_string(),
            allowed,
            http_kind,
        });
    }
    Gateway {
        ns: ns.to_string(),
        name: name.to_string(),
        created: o.created,
        generation: o.generation,
        class: spec
            .get("gatewayClassName")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string(),
        address,
        listeners,
    }
}

/// 一个监听器能不能工作（在算冲突之前）：Err 是 (条件类型, 原因, 说明)。
fn listener_problem(
    s: &State,
    g: &Gateway,
    l: &Listener,
) -> Option<(&'static str, &'static str, String)> {
    match l.protocol.as_str() {
        "HTTP" => None,
        "HTTPS" => {
            if l.tls_mode != "Terminate" {
                return Some((
                    "Accepted",
                    "UnsupportedProtocol",
                    format!("TLS mode {} is not supported (only Terminate)", l.tls_mode),
                ));
            }
            if let Some(r) = l.bad_cert_ref {
                return Some((
                    "ResolvedRefs",
                    r,
                    "certificateRefs must be Secrets in the Gateway's namespace".into(),
                ));
            }
            if l.certs.is_empty() {
                return Some((
                    "ResolvedRefs",
                    "InvalidCertificateRef",
                    "an HTTPS listener needs tls.certificateRefs".into(),
                ));
            }
            for c in &l.certs {
                if secret_pem(s, &g.ns, c).is_none() {
                    return Some((
                        "ResolvedRefs",
                        "InvalidCertificateRef",
                        format!(
                            "secret {}/{c} does not exist or has no tls.crt / tls.key",
                            g.ns
                        ),
                    ));
                }
            }
            None
        }
        o => Some((
            "Accepted",
            "UnsupportedProtocol",
            format!("protocol {o} is not supported (HTTP and HTTPS are)"),
        )),
    }
}

fn secret_pem(s: &State, ns: &str, name: &str) -> Option<(String, String)> {
    let sec = s.secrets.get(&(ns.to_string(), name.to_string()))?;
    let get = |k: &str| {
        sec.data
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    Some((get("tls.crt")?, get("tls.key")?))
}

/// 整份配置：归 akd 管的 Gateway 和所有 HTTPRoute。
#[derive(Debug, Clone, Default)]
struct Config {
    /// 归 akd 管的类：名字 → generation
    classes: BTreeMap<String, u64>,
    gateways: Vec<Gateway>,
    routes: Vec<Route>,
}

fn snapshot(s: &State) -> Config {
    let mut c = Config::default();
    if let Some(m) = s.custom.get(CLASS_CRD) {
        for ((_, name), o) in m.iter() {
            if o.obj.at(&["spec", "controllerName"]).and_then(Json::str) == Some(CONTROLLER) {
                c.classes.insert(name.clone(), o.generation);
            }
        }
    }
    if let Some(m) = s.custom.get(GATEWAY_CRD) {
        for ((ns, name), o) in m.iter() {
            let g = parse_gateway(ns, name, o);
            if c.classes.contains_key(&g.class) {
                c.gateways.push(g);
            }
        }
    }
    c.gateways
        .sort_by(|a, b| (a.created, &a.ns, &a.name).cmp(&(b.created, &b.ns, &b.name)));
    if let Some(m) = s.custom.get(ROUTE_CRD) {
        for ((ns, name), o) in m.iter() {
            c.routes.push(parse_route(ns, name, o));
        }
    }
    c.routes
        .sort_by(|a, b| (a.created, &a.ns, &a.name).cmp(&(b.created, &b.ns, &b.name)));
    c
}

/// 一个监听器的结果
#[derive(Debug, Clone, Default)]
struct ListenerState {
    /// (类型, 原因, 说明)：Accepted / ResolvedRefs 的问题
    problem: Option<(&'static str, &'static str, String)>,
    /// 冲突的原因（ProtocolConflict / HostnameConflict）
    conflict: Option<&'static str>,
    /// 端口开不起来
    bind_error: Option<String>,
    attached: u64,
}

impl ListenerState {
    fn ok(&self) -> bool {
        self.problem.is_none() && self.conflict.is_none() && self.bind_error.is_none()
    }
}

/// 算出来的整体状态（控制器写状态和入口转发都用它）。
#[derive(Debug, Clone, Default)]
struct Resolved {
    cfg: Config,
    /// (Gateway 下标, 监听器下标) → 状态
    listeners: HashMap<(usize, usize), ListenerState>,
    /// 每个 Route 的每个 parentRef：挂上的监听器 (Gateway 下标, 监听器下标) 和状态
    attach: HashMap<(usize, usize), (Vec<(usize, usize)>, &'static str, String)>,
}

fn ns_allowed(s: &State, a: &AllowedNs, gw_ns: &str, route_ns: &str) -> bool {
    match a {
        AllowedNs::Same => gw_ns == route_ns,
        AllowedNs::All => true,
        AllowedNs::Selector(sel) => sel.matches(&crate::k8s_api::ns_labels(s, route_ns)),
    }
}

/// 主机名 `pat`（可以是 `*.x`）匹配 `host` 吗？通配符匹配一级或多级。
fn host_match(pat: &str, host: &str) -> bool {
    match pat.strip_prefix("*.") {
        Some(suffix) => host.len() > suffix.len() + 1 && host.ends_with(&format!(".{suffix}")),
        None => pat == host,
    }
}

/// 两个主机名（都可能是通配符）有没有交集
fn hosts_intersect(a: &str, b: &str) -> bool {
    a == b || host_match(a, b) || host_match(b, a) || {
        match (a.strip_prefix("*."), b.strip_prefix("*.")) {
            (Some(x), Some(y)) => x.ends_with(&format!(".{y}")) || y.ends_with(&format!(".{x}")),
            _ => false,
        }
    }
}

fn route_fits_listener(r: &Route, l: &Listener) -> bool {
    match &l.hostname {
        None => true,
        Some(lh) => r.hostnames.is_empty() || r.hostnames.iter().any(|h| hosts_intersect(h, lh)),
    }
}

fn resolve(s: &State, cfg: Config) -> Resolved {
    let mut out = Resolved {
        cfg,
        ..Default::default()
    };
    let binds = BIND_ERRORS.lock().unwrap().clone();
    // 每个 (地址, 端口) 上第一个占用的协议
    let mut socket_proto: HashMap<(String, u16), String> = HashMap::new();
    for (gi, g) in out.cfg.gateways.iter().enumerate() {
        let mut seen: Vec<(u16, Option<String>)> = Vec::new();
        for (li, l) in g.listeners.iter().enumerate() {
            let mut st = ListenerState {
                problem: listener_problem(s, g, l),
                ..Default::default()
            };
            if let Some(addr) = &g.address {
                let key = (addr.clone(), l.port);
                match socket_proto.get(&key) {
                    Some(p) if *p != l.protocol => st.conflict = Some("ProtocolConflict"),
                    Some(_) => {}
                    None if st.problem.is_none() => {
                        socket_proto.insert(key.clone(), l.protocol.clone());
                    }
                    None => {}
                }
                if let Some(e) = binds.get(&key) {
                    st.bind_error = Some(e.clone());
                }
            }
            if seen.contains(&(l.port, l.hostname.clone())) {
                st.conflict = Some("HostnameConflict");
            }
            seen.push((l.port, l.hostname.clone()));
            out.listeners.insert((gi, li), st);
        }
    }
    for (ri, r) in out.cfg.routes.iter().enumerate() {
        for (pi, p) in r.parents.iter().enumerate() {
            let gi = out
                .cfg
                .gateways
                .iter()
                .position(|g| p.is_gateway && g.ns == p.ns && g.name == p.name);
            let Some(gi) = gi else {
                // 不是 akd 管的 Gateway：不写这个 parent 的状态
                continue;
            };
            let g = &out.cfg.gateways[gi];
            let mut hit = Vec::new();
            let mut reason = "NoMatchingParent";
            for (li, l) in g.listeners.iter().enumerate() {
                if p.section.as_ref().is_some_and(|sn| *sn != l.name) {
                    continue;
                }
                if p.port.is_some_and(|pp| pp != l.port) {
                    continue;
                }
                if !l.http_kind || !ns_allowed(s, &l.allowed, &g.ns, &r.ns) {
                    reason = "NotAllowedByListeners";
                    continue;
                }
                if !route_fits_listener(r, l) {
                    if reason == "NoMatchingParent" {
                        reason = "NoMatchingListenerHostname";
                    }
                    continue;
                }
                hit.push((gi, li));
            }
            let msg = match (hit.is_empty(), reason) {
                (false, _) => "Route is accepted".to_string(),
                (true, "NotAllowedByListeners") => {
                    "no listener allows routes from this namespace".to_string()
                }
                (true, "NoMatchingListenerHostname") => {
                    "no listener hostname intersects the route's hostnames".to_string()
                }
                _ => "no listener matches the parentRef's sectionName / port".to_string(),
            };
            for h in &hit {
                if let Some(ls) = out.listeners.get_mut(h) {
                    ls.attached += 1;
                }
            }
            let reason = if hit.is_empty() { reason } else { "Accepted" };
            out.attach.insert((ri, pi), (hit, reason, msg));
        }
    }
    out
}

/// backendRefs 能不能解析：(原因, 说明)
fn backends_resolved(s: &State, r: &Route) -> (&'static str, String) {
    for rule in &r.rules {
        let mirrors = rule.filters.iter().filter_map(|f| match f {
            Filter::Mirror(b) => Some(b),
            _ => None,
        });
        for b in rule.backends.iter().chain(mirrors) {
            if b.bad_kind {
                return (
                    "InvalidKind",
                    format!("backendRef {} is not a Service", b.name),
                );
            }
            if b.ns != r.ns {
                return (
                    "RefNotPermitted",
                    format!(
                        "backendRef {}/{} is in another namespace (ReferenceGrant is not supported)",
                        b.ns, b.name
                    ),
                );
            }
            if !s.services.contains_key(&(b.ns.clone(), b.name.clone())) {
                return (
                    "BackendNotFound",
                    format!("service {}/{} not found", b.ns, b.name),
                );
            }
        }
    }
    ("ResolvedRefs", "all backendRefs are resolved".into())
}

// ------------------------------------------------------------------ 状态

fn cond(ty: &str, ok: bool, reason: &str, msg: &str, generation: u64) -> Json {
    Json::parse(
        &Obj::new()
            .s("type", ty)
            .s("status", if ok { "True" } else { "False" })
            .s("reason", reason)
            .s("message", msg)
            .n("observedGeneration", generation)
            .s(
                "lastTransitionTime",
                &crate::k8s::rfc3339(crate::state::unix_now()),
            )
            .finish(),
    )
    .unwrap_or(Json::Null)
}

/// 新状态里和旧状态里同类型、同 status 的条件沿用旧的 lastTransitionTime（递归地处理 listeners、parents）
fn keep_times(new: &mut Json, old: &Json) {
    match (new, old) {
        (Json::Obj(n), Json::Obj(o)) => {
            for (k, v) in n.iter_mut() {
                if let Some((_, ov)) = o.iter().find(|(ok, _)| ok == k) {
                    keep_times(v, ov);
                }
            }
        }
        (Json::Arr(n), Json::Arr(o)) => {
            for (i, v) in n.iter_mut().enumerate() {
                // 条件按 type 配对，别的列表按位置
                let ov = match v.get("type").and_then(Json::str) {
                    Some(t) if v.get("lastTransitionTime").is_some() => o
                        .iter()
                        .find(|x| x.get("type").and_then(Json::str) == Some(t)),
                    _ => o.get(i),
                };
                if let Some(ov) = ov {
                    if v.get("lastTransitionTime").is_some() && v.get("status") == ov.get("status")
                    {
                        if let Some(t) = ov.get("lastTransitionTime") {
                            v.set("lastTransitionTime", t.clone());
                        }
                    } else {
                        keep_times(v, ov);
                    }
                }
            }
        }
        _ => {}
    }
}

fn gateway_status(res: &Resolved, gi: usize) -> Json {
    let g = &res.cfg.gateways[gi];
    let mut listeners = Vec::new();
    let mut all_ok = true;
    for (li, l) in g.listeners.iter().enumerate() {
        let st = res.listeners.get(&(gi, li)).cloned().unwrap_or_default();
        all_ok &= st.ok();
        let accepted = match &st.problem {
            Some(("Accepted", r, m)) => cond("Accepted", false, r, m, g.generation),
            _ => cond(
                "Accepted",
                true,
                "Accepted",
                "Listener is accepted",
                g.generation,
            ),
        };
        let refs = match &st.problem {
            Some(("ResolvedRefs", r, m)) => cond("ResolvedRefs", false, r, m, g.generation),
            _ => cond(
                "ResolvedRefs",
                true,
                "ResolvedRefs",
                "All references are resolved",
                g.generation,
            ),
        };
        let conflicted = match st.conflict {
            Some(r) => cond(
                "Conflicted",
                true,
                r,
                "another listener uses this port with a different protocol or the same hostname",
                g.generation,
            ),
            None => cond(
                "Conflicted",
                false,
                "NoConflicts",
                "No conflicts",
                g.generation,
            ),
        };
        let programmed = if g.address.is_none() {
            cond(
                "Programmed",
                false,
                "Invalid",
                "the Gateway has no address (set spec.addresses or akd --gateway-address)",
                g.generation,
            )
        } else if let Some(e) = &st.bind_error {
            cond("Programmed", false, "Invalid", e, g.generation)
        } else if !st.ok() {
            cond(
                "Programmed",
                false,
                "Invalid",
                "Listener is invalid",
                g.generation,
            )
        } else {
            cond(
                "Programmed",
                true,
                "Programmed",
                "Listener is serving",
                g.generation,
            )
        };
        let kinds = if l.http_kind {
            format!(r#"[{{"group":"{GROUP}","kind":"HTTPRoute"}}]"#)
        } else {
            "[]".into()
        };
        listeners.push(
            Json::parse(
                &Obj::new()
                    .s("name", &l.name)
                    .raw("supportedKinds", &kinds)
                    .n("attachedRoutes", st.attached)
                    .raw(
                        "conditions",
                        &Json::Arr(vec![accepted, refs, programmed, conflicted]).to_string(),
                    )
                    .finish(),
            )
            .unwrap_or(Json::Null),
        );
    }
    let mut o = Obj::new();
    if let Some(a) = &g.address {
        o = o.raw(
            "addresses",
            &format!(r#"[{{"type":"IPAddress","value":{}}}]"#, json::esc(a)),
        );
    }
    let programmed = match (&g.address, all_ok) {
        (None, _) => cond(
            "Programmed",
            false,
            "AddressNotAssigned",
            "no address: set spec.addresses or start akd with --gateway-address",
            g.generation,
        ),
        (Some(_), true) => cond(
            "Programmed",
            true,
            "Programmed",
            "Gateway is serving",
            g.generation,
        ),
        (Some(_), false) => cond(
            "Programmed",
            false,
            "Invalid",
            "one or more listeners are not serving",
            g.generation,
        ),
    };
    let conds = Json::Arr(vec![
        cond(
            "Accepted",
            true,
            "Accepted",
            "Gateway is accepted",
            g.generation,
        ),
        programmed,
    ]);
    Json::parse(
        &o.raw("conditions", &conds.to_string())
            .raw("listeners", &Json::Arr(listeners).to_string())
            .finish(),
    )
    .unwrap_or(Json::Null)
}

/// HTTPRoute 的 `status.parents`：akd 管的 parent 换成新算的，别的控制器写的留着。
fn route_status(s: &State, res: &Resolved, ri: usize, old: &Json) -> Option<Json> {
    let r = &res.cfg.routes[ri];
    let (refs_reason, refs_msg) = backends_resolved(s, r);
    let mut parents: Vec<Json> = old
        .get("parents")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter(|p| p.get("controllerName").and_then(Json::str) != Some(CONTROLLER))
        .cloned()
        .collect();
    let mut ours = 0;
    for (pi, p) in r.parents.iter().enumerate() {
        let Some((_, reason, msg)) = res.attach.get(&(ri, pi)) else {
            continue;
        };
        ours += 1;
        let conds = Json::Arr(vec![
            cond("Accepted", *reason == "Accepted", reason, msg, r.generation),
            cond(
                "ResolvedRefs",
                refs_reason == "ResolvedRefs",
                refs_reason,
                &refs_msg,
                r.generation,
            ),
        ]);
        parents.push(
            Json::parse(
                &Obj::new()
                    .raw("parentRef", &p.raw.to_string())
                    .s("controllerName", CONTROLLER)
                    .raw("conditions", &conds.to_string())
                    .finish(),
            )
            .unwrap_or(Json::Null),
        );
    }
    if ours == 0 && old.get("parents").is_none() {
        return None;
    }
    Some(
        Json::parse(
            &Obj::new()
                .raw("parents", &Json::Arr(parents).to_string())
                .finish(),
        )
        .unwrap_or(Json::Null),
    )
}

fn ctl_user() -> crate::auth::User {
    crate::auth::User {
        name: "system:serviceaccount:kube-system:gateway-controller".into(),
        groups: vec!["system:masters".into(), "system:authenticated".into()],
    }
}

fn patch_status(st: &Shared, path: &str, old: &Json, mut new: Json) {
    keep_times(&mut new, old);
    if &new == old {
        return;
    }
    let body = Obj::new().raw("status", &new.to_string()).finish();
    let mut query = HashMap::new();
    query.insert("fieldManager".to_string(), "gateway-controller".to_string());
    let req = Req {
        method: "PATCH".into(),
        path: path.into(),
        query,
        body: body.clone(),
        raw: body.into_bytes(),
        ctype: "application/merge-patch+json".into(),
        target: path.into(),
        ..Default::default()
    };
    let r = crate::api::call_as(st, ctl_user(), req);
    if r.0 >= 300 {
        eprintln!(
            "[gateway-api] {path}: status update failed: {} {}",
            r.0, r.1
        );
    }
}

fn old_status(s: &State, crd: &str, ns: &str, name: &str) -> Json {
    s.custom
        .get(crd)
        .and_then(|m| m.get(&(ns.to_string(), name.to_string())))
        .and_then(|o| o.obj.get("status").cloned())
        .unwrap_or(Json::Obj(vec![]))
}

/// 一轮：开关监听、写状态。
fn step(st: &Shared) {
    let (res, leader, writes) = {
        let s = st.lock().unwrap();
        sync_certs(&s);
        let res = resolve(&s, snapshot(&s));
        let leader = s.is_leader();
        let mut writes: Vec<(String, Json, Json)> = Vec::new();
        if leader {
            for (name, generation) in &res.cfg.classes {
                let conds = Json::Arr(vec![
                    cond("Accepted", true, "Accepted", "Handled by akd", *generation),
                    cond(
                        "SupportedVersion",
                        true,
                        "SupportedVersion",
                        "gateway.networking.k8s.io/v1",
                        *generation,
                    ),
                ]);
                let new =
                    Json::parse(&format!(r#"{{"conditions":{conds}}}"#)).unwrap_or(Json::Null);
                writes.push((
                    format!("/apis/{GROUP}/v1/gatewayclasses/{name}/status"),
                    old_status(&s, CLASS_CRD, "", name),
                    new,
                ));
            }
            for (gi, g) in res.cfg.gateways.iter().enumerate() {
                writes.push((
                    format!(
                        "/apis/{GROUP}/v1/namespaces/{}/gateways/{}/status",
                        g.ns, g.name
                    ),
                    old_status(&s, GATEWAY_CRD, &g.ns, &g.name),
                    gateway_status(&res, gi),
                ));
            }
            for (ri, r) in res.cfg.routes.iter().enumerate() {
                let old = old_status(&s, ROUTE_CRD, &r.ns, &r.name);
                if let Some(new) = route_status(&s, &res, ri, &old) {
                    writes.push((
                        format!(
                            "/apis/{GROUP}/v1/namespaces/{}/httproutes/{}/status",
                            r.ns, r.name
                        ),
                        old,
                        new,
                    ));
                }
            }
        }
        (res, leader, writes)
    };
    sync_listeners(st, &res);
    *CURRENT.lock().unwrap() = Some(Arc::new(res));
    if leader {
        for (path, old, new) in writes {
            patch_status(st, &path, &old, new);
        }
    }
}

/// 控制器线程。
pub fn run(st: Shared) {
    loop {
        step(&st);
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ------------------------------------------------------------------ 监听

/// 最近一轮算出来的配置（入口线程读它，不拿状态的锁）
static CURRENT: Mutex<Option<Arc<Resolved>>> = Mutex::new(None);
/// 开着的监听：(地址, 端口) → (是不是 TLS, 停止标志)
#[allow(clippy::type_complexity)]
static OPEN: Mutex<BTreeMap<(String, u16), (bool, Arc<AtomicBool>)>> = Mutex::new(BTreeMap::new());
/// 开不起来的监听：(地址, 端口) → 错误
static BIND_ERRORS: Mutex<BTreeMap<(String, u16), String>> = Mutex::new(BTreeMap::new());

fn sync_listeners(st: &Shared, res: &Resolved) {
    // 要开的：每个能用的监听器的 (地址, 端口, TLS)
    let mut want: BTreeMap<(String, u16), bool> = BTreeMap::new();
    for (gi, g) in res.cfg.gateways.iter().enumerate() {
        let Some(addr) = &g.address else { continue };
        for (li, l) in g.listeners.iter().enumerate() {
            let ok = res
                .listeners
                .get(&(gi, li))
                .is_some_and(|x| x.problem.is_none() && x.conflict.is_none());
            if ok {
                want.entry((addr.clone(), l.port))
                    .or_insert(l.protocol == "HTTPS");
            }
        }
    }
    let mut open = OPEN.lock().unwrap();
    let mut errs = BIND_ERRORS.lock().unwrap();
    // 不要了的、TLS 换了的关掉
    let stale: Vec<(String, u16)> = open
        .iter()
        .filter(|(k, (tls, _))| want.get(*k) != Some(tls))
        .map(|(k, _)| k.clone())
        .collect();
    for k in stale {
        if let Some((_, stop)) = open.remove(&k) {
            stop.store(true, Ordering::Relaxed);
        }
    }
    errs.retain(|k, _| want.contains_key(k));
    for (k, tls) in want {
        if open.contains_key(&k) {
            continue;
        }
        match TcpListener::bind((k.0.as_str(), k.1)) {
            Ok(l) => {
                errs.remove(&k);
                let stop = Arc::new(AtomicBool::new(false));
                open.insert(k.clone(), (tls, stop.clone()));
                eprintln!(
                    "[gateway-api] listening on {}://{}:{}",
                    if tls { "https" } else { "http" },
                    k.0,
                    k.1
                );
                let st = st.clone();
                std::thread::spawn(move || accept_loop(l, st, k, tls, stop));
            }
            Err(e) => {
                errs.insert(k.clone(), format!("cannot listen on {}:{}: {e}", k.0, k.1));
            }
        }
    }
}

fn accept_loop(l: TcpListener, st: Shared, key: (String, u16), tls: bool, stop: Arc<AtomicBool>) {
    let _ = l.set_nonblocking(true);
    let cfg = if tls { tls_config(key.clone()) } else { None };
    while !stop.load(Ordering::Relaxed) {
        match l.accept() {
            Ok((tcp, _)) => {
                let _ = tcp.set_nonblocking(false);
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
                let st = st.clone();
                let key = key.clone();
                let cfg = cfg.clone();
                std::thread::spawn(move || match cfg {
                    Some(cfg) => {
                        let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                            return;
                        };
                        let mut s = rustls::StreamOwned::new(conn, tcp);
                        let _ = handle(&mut s, &st, &key, true);
                        s.conn.send_close_notify();
                        let _ = s.flush();
                    }
                    None => {
                        let mut s = tcp;
                        let _ = handle(&mut s, &st, &key, false);
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// 一个 (地址, 端口) 上按 SNI 选 HTTPS 监听器的证书
struct ListenerCerts {
    key: (String, u16),
    cache: Mutex<HashMap<u64, Arc<rustls::sign::CertifiedKey>>>,
}

impl std::fmt::Debug for ListenerCerts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ListenerCerts")
    }
}

fn cert_for(key: &(String, u16), sni: Option<&str>) -> Option<(String, String)> {
    let res = CURRENT.lock().unwrap().clone()?;
    let sni = sni.map(str::to_ascii_lowercase);
    let cands = listeners_at(&res, key);
    let l = pick_listener(&res, &cands, sni.as_deref())?;
    let g = &res.cfg.gateways[l.0];
    let lis = &g.listeners[l.1];
    let pems = CERTS.lock().unwrap();
    lis.certs
        .iter()
        .find_map(|c| pems.get(&(g.ns.clone(), c.clone())).cloned())
}

/// 证书的 PEM（控制器每轮从 Secret 里拷一份，握手时不拿状态的锁）
static CERTS: Mutex<BTreeMap<(String, String), (String, String)>> = Mutex::new(BTreeMap::new());

impl rustls::server::ResolvesServerCert for ListenerCerts {
    fn resolve(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        let (crt, key) = cert_for(&self.key, hello.server_name())?;
        let id = crate::json::fnv(&format!("{crt}\n{key}"));
        if let Some(c) = self.cache.lock().unwrap().get(&id) {
            return Some(c.clone());
        }
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(crt.as_bytes())
            .collect::<Result<_, _>>()
            .ok()?;
        let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).ok()?;
        let signer = rustls::crypto::ring::sign::any_supported_type(&key).ok()?;
        let ck = Arc::new(rustls::sign::CertifiedKey::new(certs, signer));
        let mut cache = self.cache.lock().unwrap();
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(id, ck.clone());
        Some(ck)
    }
}

fn tls_config(key: (String, u16)) -> Option<Arc<rustls::ServerConfig>> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(ListenerCerts {
            key,
            cache: Mutex::new(HashMap::new()),
        }));
    Some(Arc::new(cfg))
}

/// 这个 (地址, 端口) 上的能用的监听器
fn listeners_at(res: &Resolved, key: &(String, u16)) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (gi, g) in res.cfg.gateways.iter().enumerate() {
        if g.address.as_deref() != Some(key.0.as_str()) {
            continue;
        }
        for (li, l) in g.listeners.iter().enumerate() {
            if l.port == key.1
                && res
                    .listeners
                    .get(&(gi, li))
                    .is_some_and(|x| x.problem.is_none() && x.conflict.is_none())
            {
                out.push((gi, li));
            }
        }
    }
    out
}

/// 按主机名选监听器：精确的主机名、通配符（后缀长的优先）、不写主机名的
fn pick_listener(
    res: &Resolved,
    cands: &[(usize, usize)],
    host: Option<&str>,
) -> Option<(usize, usize)> {
    let mut best: Option<((u8, usize), (usize, usize))> = None;
    for c in cands {
        let l = &res.cfg.gateways[c.0].listeners[c.1];
        let score = match (&l.hostname, host) {
            (None, _) => (1, 0),
            (Some(h), Some(x)) if h == x => (3, h.len()),
            (Some(h), Some(x)) if host_match(h, x) => (2, h.len()),
            _ => continue,
        };
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, *c));
        }
    }
    best.map(|(_, c)| c)
}

// ------------------------------------------------------------------ 路由

/// 匹配上的一条规则的优先级（大的优先）
type Rank = (
    usize,
    usize,
    u8,
    usize,
    u8,
    usize,
    usize,
    std::cmp::Reverse<(u64, String, String, usize)>,
);

fn split_query(target: &str) -> (String, Vec<(String, String)>) {
    let (p, q) = target.split_once('?').unwrap_or((target, ""));
    let q = q
        .split('&')
        .filter(|x| !x.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (crate::api::url_decode(k), crate::api::url_decode(v))
        })
        .collect();
    (p.to_string(), q)
}

fn value_match(re: bool, want: &str, got: &str) -> bool {
    if re {
        crate::regex::Regex::new(&format!("^(?:{want})$"))
            .ok()
            .and_then(|r| r.is_match(got).ok())
            .unwrap_or(false)
    } else {
        want == got
    }
}

fn path_prefix_match(prefix: &str, path: &str) -> bool {
    let p = prefix.trim_end_matches('/');
    p.is_empty() || path == p || path.starts_with(&format!("{p}/"))
}

fn match_ok(m: &Match, path: &str, req: &Req, query: &[(String, String)]) -> bool {
    let p_ok = match m.path_kind {
        PathKind::Exact => path == m.path,
        PathKind::Prefix => path_prefix_match(&m.path, path),
        PathKind::Regex => value_match(true, &m.path, path),
    };
    p_ok && m.method.as_ref().is_none_or(|x| *x == req.method)
        && m.headers.iter().all(|(n, re, v)| {
            req.headers
                .iter()
                .filter(|(k, _)| k == n)
                .any(|(_, got)| value_match(*re, v, got))
                || (n == "content-type" && value_match(*re, v, &req.ctype))
                || (n == "accept" && value_match(*re, v, &req.accept))
        })
        && m.query.iter().all(|(n, re, v)| {
            query
                .iter()
                .find(|(k, _)| k == n)
                .is_some_and(|(_, got)| value_match(*re, v, got))
        })
}

/// 选中的规则：(Route 下标, 规则下标, 匹配下标)
fn select(
    res: &Resolved,
    listener: (usize, usize),
    host: &str,
    req: &Req,
) -> Option<(usize, usize, usize)> {
    let (path, query) = split_query(&req.target);
    let mut best: Option<(Rank, (usize, usize, usize))> = None;
    for (ri, r) in res.cfg.routes.iter().enumerate() {
        let attached = r.parents.iter().enumerate().any(|(pi, _)| {
            res.attach
                .get(&(ri, pi))
                .is_some_and(|(hit, _, _)| hit.contains(&listener))
        });
        if !attached {
            continue;
        }
        // 主机名：route 不写时匹配所有（监听器已经按主机名选过）
        let host_rank = if r.hostnames.is_empty() {
            Some((0, 0))
        } else {
            r.hostnames
                .iter()
                .filter(|h| host_match(h, host) || *h == host)
                .map(|h| {
                    if h.starts_with("*.") {
                        (0, h.len())
                    } else {
                        (h.len(), h.len())
                    }
                })
                .max()
        };
        let Some((exact_host, any_host)) = host_rank else {
            continue;
        };
        for (ki, rule) in r.rules.iter().enumerate() {
            for (mi, m) in rule.matches.iter().enumerate() {
                if !match_ok(m, &path, req, &query) {
                    continue;
                }
                let rank: Rank = (
                    exact_host,
                    any_host,
                    u8::from(m.path_kind == PathKind::Exact),
                    if m.path_kind == PathKind::Prefix {
                        m.path.trim_end_matches('/').len()
                    } else {
                        m.path.len()
                    },
                    u8::from(m.method.is_some()),
                    m.headers.len(),
                    m.query.len(),
                    std::cmp::Reverse((r.created, r.ns.clone(), r.name.clone(), ki)),
                );
                if best.as_ref().is_none_or(|(b, _)| rank > *b) {
                    best = Some((rank, (ri, ki, mi)));
                }
            }
        }
    }
    best.map(|(_, x)| x)
}

/// 平滑加权轮询（nginx 的算法）：每个规则一份当前权重
static WRR: Mutex<BTreeMap<(String, String, usize), Vec<i64>>> = Mutex::new(BTreeMap::new());

fn pick_backend(r: &Route, ki: usize) -> Option<Backend> {
    let rule = &r.rules[ki];
    let total: i64 = rule.backends.iter().map(|b| b.weight as i64).sum();
    if total == 0 {
        return None;
    }
    let mut g = WRR.lock().unwrap();
    let cur = g
        .entry((r.ns.clone(), r.name.clone(), ki))
        .or_insert_with(|| vec![0; rule.backends.len()]);
    if cur.len() != rule.backends.len() {
        *cur = vec![0; rule.backends.len()];
    }
    let mut best = 0;
    for (i, b) in rule.backends.iter().enumerate() {
        cur[i] += b.weight as i64;
        if cur[i] > cur[best] {
            best = i;
        }
    }
    cur[best] -= total;
    Some(rule.backends[best].clone())
}

/// 网关回答：状态码、额外的响应头、内容类型、响应体
struct Answer {
    code: u16,
    headers: Vec<(String, String)>,
    ctype: String,
    body: String,
}

fn text(code: u16, body: &str) -> Answer {
    Answer {
        code,
        headers: vec![],
        ctype: "text/plain; charset=utf-8".into(),
        body: body.into(),
    }
}

fn apply_mods(h: &mut Vec<(String, String)>, m: &HeaderMods) {
    for (k, v) in &m.set {
        h.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
        h.push((k.clone(), v.clone()));
    }
    for (k, v) in &m.add {
        if let Some(e) = h.iter_mut().find(|(x, _)| x.eq_ignore_ascii_case(k)) {
            e.1 = format!("{},{v}", e.1);
        } else {
            h.push((k.clone(), v.clone()));
        }
    }
    for k in &m.remove {
        h.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
    }
}

fn rewrite_path(m: &PathMod, matched: &Match, path: &str) -> String {
    match m {
        PathMod::Full(p) => p.clone(),
        PathMod::Prefix(rep) => {
            let pre = matched.path.trim_end_matches('/');
            let rest = path.strip_prefix(pre).unwrap_or(path);
            let rep = rep.trim_end_matches('/');
            let out = format!("{rep}{rest}");
            if out.is_empty() {
                "/".into()
            } else if !out.starts_with('/') {
                format!("/{out}")
            } else {
                out
            }
        }
    }
}

fn answer(st: &Shared, key: &(String, u16), tls: bool, req: &Req) -> Answer {
    if req.method == "TOOBIG" {
        return text(413, "request body too large\n");
    }
    if !st.lock().unwrap().is_leader() {
        return text(503, "this replica is not the leader\n");
    }
    let Some(res) = CURRENT.lock().unwrap().clone() else {
        return text(404, "no route\n");
    };
    let raw_host = req.header("host").unwrap_or("").to_ascii_lowercase();
    let host = raw_host
        .rsplit_once(':')
        .filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit()))
        .map(|(h, _)| h.to_string())
        .unwrap_or(raw_host.clone());
    let cands = listeners_at(&res, key);
    let Some(listener) = pick_listener(&res, &cands, Some(&host)) else {
        return text(404, "no listener matches this host\n");
    };
    let Some((ri, ki, mi)) = select(&res, listener, &host, req) else {
        return text(404, "no matching HTTPRoute rule\n");
    };
    let route = &res.cfg.routes[ri];
    let rule = &route.rules[ki];
    let matched = &rule.matches[mi];
    let (path, _) = split_query(&req.target);
    let query = req.target.split_once('?').map(|(_, q)| q.to_string());
    let mut target_path = path.clone();
    let mut resp_mods: Vec<&HeaderMods> = Vec::new();
    let mut req_headers = req.headers.clone();
    for f in &rule.filters {
        match f {
            Filter::Redirect {
                scheme,
                hostname,
                port,
                path: pm,
                code,
            } => {
                let scheme = scheme
                    .clone()
                    .unwrap_or_else(|| if tls { "https" } else { "http" }.into());
                let h = hostname.clone().unwrap_or_else(|| host.clone());
                // 端口：写了用写的；只换了 scheme 时用它的默认端口；都没写时用监听器的端口
                let port = port.or(
                    if hostname.is_none() && scheme == if tls { "https" } else { "http" } {
                        Some(key.1)
                    } else {
                        None
                    },
                );
                let port = port.filter(|p| {
                    !((scheme == "http" && *p == 80) || (scheme == "https" && *p == 443))
                });
                let p = pm
                    .as_ref()
                    .map(|m| rewrite_path(m, matched, &path))
                    .unwrap_or_else(|| path.clone());
                let q = query.as_ref().map(|q| format!("?{q}")).unwrap_or_default();
                let loc = match port {
                    Some(n) => format!("{scheme}://{h}:{n}{p}{q}"),
                    None => format!("{scheme}://{h}{p}{q}"),
                };
                let mut a = text(*code, "");
                a.headers.push(("Location".into(), loc));
                return a;
            }
            Filter::Rewrite { path: Some(m) } => target_path = rewrite_path(m, matched, &path),
            Filter::Rewrite { path: None } => {}
            Filter::RespHeaders(m) => resp_mods.push(m),
            Filter::ReqHeaders(m) => apply_mods(&mut req_headers, m),
            Filter::Mirror(_) => {}
        }
    }
    let target = match &query {
        Some(q) => format!("{target_path}?{q}"),
        None => target_path.clone(),
    };
    // 镜像：复制一份请求发出去，不等回答
    for f in &rule.filters {
        if let Filter::Mirror(b) = f {
            if b.bad_kind || b.ns != route.ns {
                continue;
            }
            let (st, b, m, t, body) = (
                st.clone(),
                b.clone(),
                req.method.clone(),
                target.clone(),
                req.body.clone(),
            );
            let gw = res.cfg.gateways[listener.0].name.clone();
            std::thread::spawn(move || {
                let _ = crate::k8s_api::call_service(
                    &st,
                    &b.ns,
                    &b.name,
                    b.port,
                    &m,
                    &t,
                    &body,
                    &format!("gateway-mirror:{gw}"),
                );
            });
        }
    }
    let Some(b) = pick_backend(route, ki) else {
        return text(500, "no backendRefs with a non-zero weight\n");
    };
    if b.bad_kind || b.ns != route.ns {
        return text(500, "backendRef is not resolvable\n");
    }
    if !st
        .lock()
        .unwrap()
        .services
        .contains_key(&(b.ns.clone(), b.name.clone()))
    {
        return text(500, &format!("service {}/{} not found\n", b.ns, b.name));
    }
    let gw = &res.cfg.gateways[listener.0];
    let r = crate::k8s_api::call_service(
        st,
        &b.ns,
        &b.name,
        b.port,
        &req.method,
        &target,
        &req.body,
        &format!("gateway:{}/{}", gw.ns, gw.name),
    );
    let mut headers = Vec::new();
    for m in resp_mods {
        apply_mods(&mut headers, m);
    }
    Answer {
        code: r.code,
        headers,
        ctype: r.ctype.to_string(),
        body: r.body,
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        404 => "Not Found",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn handle<S: std::io::Read + Write>(
    stream: &mut S,
    st: &Shared,
    key: &(String, u16),
    tls: bool,
) -> std::io::Result<()> {
    let Some(req) = read_req(stream)? else {
        return Ok(());
    };
    let a = answer(st, key, tls, &req);
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
        a.code,
        reason(a.code),
        a.ctype,
        a.body.len()
    );
    for (k, v) in &a.headers {
        if !k.contains(['\r', '\n']) && !v.contains(['\r', '\n']) {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(a.body.as_bytes())?;
    stream.flush()
}

/// 控制器每轮把 HTTPS 监听器用到的 Secret 拷一份（握手时用）
pub fn sync_certs(s: &State) {
    let cfg = snapshot(s);
    let mut m = BTreeMap::new();
    for g in &cfg.gateways {
        for l in &g.listeners {
            for c in &l.certs {
                if let Some(p) = secret_pem(s, &g.ns, c) {
                    m.insert((g.ns.clone(), c.clone()), p);
                }
            }
        }
    }
    *CERTS.lock().unwrap() = m;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(j: &str, created: u64) -> crate::crd::CustomObj {
        crate::crd::CustomObj {
            obj: Json::parse(j).unwrap(),
            created,
            uid: String::new(),
            generation: 1,
            managed: vec![],
        }
    }

    fn req(method: &str, target: &str, headers: &[(&str, &str)]) -> Req {
        Req {
            method: method.into(),
            path: target.split('?').next().unwrap().into(),
            target: target.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn hostnames() {
        assert!(host_match("*.example.com", "a.example.com"));
        assert!(host_match("*.example.com", "a.b.example.com"));
        assert!(!host_match("*.example.com", "example.com"));
        assert!(hosts_intersect("*.example.com", "foo.example.com"));
        assert!(hosts_intersect("*.example.com", "*.a.example.com"));
        assert!(!hosts_intersect("a.org", "b.org"));
        assert!(path_prefix_match("/foo", "/foo/bar"));
        assert!(path_prefix_match("/foo/", "/foo"));
        assert!(!path_prefix_match("/foo", "/foobar"));
        assert!(path_prefix_match("/", "/anything"));
    }

    #[test]
    fn defaults_and_validation() {
        let mut r = Json::parse(r#"{"spec":{"parentRefs":[{"name":"gw"}],"rules":[{"backendRefs":[{"name":"a","port":80}]}]}}"#).unwrap();
        check(ROUTE_CRD, &mut r).unwrap();
        assert_eq!(
            r.at(&["spec", "rules"]).unwrap().to_string(),
            r#"[{"backendRefs":[{"name":"a","port":80,"weight":1}],"matches":[{"path":{"type":"PathPrefix","value":"/"}}]}]"#
        );
        let mut bad =
            Json::parse(r#"{"spec":{"rules":[{"backendRefs":[{"name":"a"}]}]}}"#).unwrap();
        assert!(check(ROUTE_CRD, &mut bad).is_err());
        let mut g = Json::parse(r#"{"spec":{"gatewayClassName":"c","listeners":[{"name":"h","port":80,"protocol":"HTTP"},{"name":"h","port":81,"protocol":"HTTP"}]}}"#).unwrap();
        assert!(check(GATEWAY_CRD, &mut g).unwrap_err()[0].contains("Duplicate"));
        let mut g = Json::parse(r#"{"spec":{"gatewayClassName":"c","listeners":[{"name":"h","port":80,"protocol":"HTTP"}]}}"#).unwrap();
        check(GATEWAY_CRD, &mut g).unwrap();
        assert_eq!(
            g.at(&["spec", "listeners"]).unwrap().to_string(),
            r#"[{"name":"h","port":80,"protocol":"HTTP","allowedRoutes":{"namespaces":{"from":"Same"}}}]"#
        );
    }

    #[test]
    fn precedence_and_weights() {
        let mut s = State::default();
        let class = obj(
            r#"{"spec":{"controllerName":"ak.agent/gateway-controller"}}"#,
            1,
        );
        let gw = obj(
            r#"{"spec":{"gatewayClassName":"ak","addresses":[{"value":"127.0.0.9"}],"listeners":[{"name":"web","port":80,"protocol":"HTTP","allowedRoutes":{"namespaces":{"from":"Same"}}}]}}"#,
            2,
        );
        let mut r1 = Json::parse(r#"{"spec":{"parentRefs":[{"name":"gw"}],"rules":[
            {"matches":[{"path":{"type":"PathPrefix","value":"/api"}}],"backendRefs":[{"name":"a","port":80,"weight":3},{"name":"b","port":80,"weight":1}]},
            {"matches":[{"path":{"type":"Exact","value":"/api/v1"}}],"backendRefs":[{"name":"exact","port":80}]},
            {"matches":[{"path":{"type":"PathPrefix","value":"/api"},"headers":[{"name":"X-Canary","value":"yes"}]}],"backendRefs":[{"name":"canary","port":80}]}]}}"#).unwrap();
        check(ROUTE_CRD, &mut r1).unwrap();
        let r1 = crate::crd::CustomObj {
            obj: r1,
            created: 3,
            uid: String::new(),
            generation: 1,
            managed: vec![],
        };
        let other = obj(
            r#"{"spec":{"parentRefs":[{"name":"gw","namespace":"default"}],"hostnames":["*.example.com"],"rules":[{"matches":[{"path":{"type":"PathPrefix","value":"/"}}],"backendRefs":[{"name":"wild","port":80}]}]}}"#,
            4,
        );
        let mut add = |crd: &str, ns: &str, n: &str, o| {
            s.custom
                .entry(crd.to_string())
                .or_default()
                .insert((ns.to_string(), n.to_string()), o);
        };
        add(CLASS_CRD, "", "ak", class);
        add(GATEWAY_CRD, "default", "gw", gw);
        add(ROUTE_CRD, "default", "r1", r1);
        add(ROUTE_CRD, "default", "wild", other);
        let res = resolve(&s, snapshot(&s));
        let key = ("127.0.0.9".to_string(), 80u16);
        let l = pick_listener(&res, &listeners_at(&res, &key), Some("x.example.com")).unwrap();
        let name = |host: &str, r: Req| {
            let (ri, ki, _) = select(&res, l, host, &r).unwrap();
            let route = &res.cfg.routes[ri];
            route.rules[ki].backends[0].name.clone()
        };
        assert_eq!(name("other.org", req("GET", "/api/v1", &[])), "exact");
        assert_eq!(
            name("other.org", req("GET", "/api/x", &[("x-canary", "yes")])),
            "canary"
        );
        // 主机名更具体的 Route 优先
        assert_eq!(name("x.example.com", req("GET", "/api/x", &[])), "wild");
        assert!(select(&res, l, "other.org", &req("GET", "/other", &[])).is_none());
        // 3:1 的权重
        let route = res.cfg.routes.iter().find(|r| r.name == "r1").unwrap();
        let picks: Vec<String> = (0..8)
            .map(|_| pick_backend(route, 0).unwrap().name)
            .collect();
        assert_eq!(picks.iter().filter(|n| *n == "a").count(), 6);
        // 状态：两个 Route 都挂上了
        assert_eq!(res.listeners[&(0, 0)].attached, 2);
        let st = gateway_status(&res, 0);
        assert_eq!(
            st.at(&["listeners"]).and_then(Json::arr).unwrap()[0].get("attachedRoutes"),
            Some(&Json::Num(2.0))
        );
    }

    #[test]
    fn rewrites() {
        let m = Match {
            path_kind: PathKind::Prefix,
            path: "/old".into(),
            headers: vec![],
            query: vec![],
            method: None,
        };
        assert_eq!(
            rewrite_path(&PathMod::Prefix("/new".into()), &m, "/old/x"),
            "/new/x"
        );
        assert_eq!(
            rewrite_path(&PathMod::Prefix("/".into()), &m, "/old/x"),
            "/x"
        );
        assert_eq!(rewrite_path(&PathMod::Prefix("/".into()), &m, "/old"), "/");
        assert_eq!(
            rewrite_path(&PathMod::Full("/f".into()), &m, "/old/x"),
            "/f"
        );
        let mut h = vec![("a".to_string(), "1".to_string())];
        apply_mods(
            &mut h,
            &HeaderMods {
                set: vec![("A".into(), "2".into())],
                add: vec![("b".into(), "3".into())],
                remove: vec![],
            },
        );
        assert_eq!(
            h,
            vec![
                ("A".to_string(), "2".to_string()),
                ("b".to_string(), "3".to_string())
            ]
        );
    }
}
