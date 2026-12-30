//! 准入 webhook：`admissionregistration.k8s.io/v1` 的 MutatingWebhookConfiguration 和
//! ValidatingWebhookConfiguration。
//!
//! 和 kube-apiserver 一样：写请求（CREATE / UPDATE / DELETE，内置类型和自定义资源都算）先按 `rules`
//! （operations、apiGroups、apiVersions、resources 含子资源、scope）、`matchPolicy`、`namespaceSelector`、
//! `objectSelector`、`matchConditions`（CEL）挑出要调的 webhook，按配置名排序；先依次调修改型的
//! （回答里的 JSONPatch 马上用上，后面的 webhook 看到改过的对象；`reinvocationPolicy: IfNeeded` 的在后面的
//! webhook 又改了对象时再调一次），再并发调校验型的。请求体是 AdmissionReview v1，经 HTTPS 发给
//! `clientConfig.url`，或者 `clientConfig.service` 指的 Service（见 [`Client`]），用 `caBundle` 校验服务端
//! 证书（没写就用系统根证书和 `--egress-ca`）。`failurePolicy`：调不通、超时（`timeoutSeconds`，默认 10 秒）、
//! 回答不对时 `Fail` 拒绝请求，`Ignore` 当没有这个 webhook。拒绝的消息、`warnings`（`Warning` 响应头，
//! kubectl 打印成 `Warning: …`）原样回给客户端。`dryRun` 的请求遇到 `sideEffects` 不是 `None` /
//! `NoneOnDryRun` 的 webhook 时整个请求被拒绝（400），和 Kubernetes 一样。
//!
//! 做法：akd 的状态只有一把锁，而 webhook 是网络调用，不能拿着锁等。所以一个要过 webhook 的写请求分三遍：
//! 1. 在状态的副本上（`dryrun.rs`）照常处理，到了要存的那一刻（[`at_store`]）记下要存的对象和旧对象，停下；
//! 2. 不拿锁调修改型的 webhook，得到改过的对象；有校验型的 webhook 时，在副本上把改过的对象过一遍内置的
//!    校验（配额、schema、PriorityClass、控制面的 admission Hook……），通过了再调校验型的 webhook；
//! 3. 真正处理请求：到了要存的那一刻，算出来的对象和第 1 遍记下的一样（中间没人改过）就换成改过的对象存下去；
//!    不一样就从第 1 遍重来（最多 3 次，之后回 409）。
//!
//! webhook 不管 admissionregistration.k8s.io 自己的对象（和 Kubernetes 一样，免得配错了锁死集群）。
//! 控制器在 akd 里面建的对象（Deployment 的 Pod 等）不经过 API 请求，不过 webhook；见 DESIGN.md。
use crate::api::{Req, Resp};
use crate::json::{self, Json, Obj};
use crate::netpol::Selector;
use crate::state::State;
use crate::Shared;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ 警告

thread_local! {
    static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// 记一条给客户端的警告（这个连接线程写回答时变成 `Warning: 299 - "…"` 响应头）。
pub fn warn(msg: &str) {
    WARNINGS.with(|w| {
        let mut w = w.borrow_mut();
        if !w.iter().any(|x| x == msg) && w.len() < 64 {
            w.push(msg.to_string());
        }
    });
}

/// 拿走这个线程记下的警告。
pub fn take_warnings() -> Vec<String> {
    WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()))
}

/// `Warning` 响应头（RFC 7234 的 299 警告，和 kube-apiserver 一样）。
pub fn warning_headers(list: &[String]) -> String {
    list.iter()
        .map(|w| {
            let clean: String = w
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            format!(
                "Warning: 299 - \"{}\"\r\n",
                clean.replace('\\', "\\\\").replace('"', "\\\"")
            )
        })
        .collect()
}

// ------------------------------------------------------------------ 配置

#[derive(Debug, Clone, PartialEq)]
pub enum Client {
    Url(String),
    Service {
        ns: String,
        name: String,
        path: String,
        port: u16,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub ops: Vec<String>,
    pub groups: Vec<String>,
    pub versions: Vec<String>,
    pub resources: Vec<String>,
    pub scope: String,
}

#[derive(Debug, Clone)]
pub struct Hook {
    /// 所在的配置
    pub config: String,
    pub name: String,
    pub mutating: bool,
    pub client: Client,
    /// caBundle（PEM）
    pub ca: Option<Vec<u8>>,
    pub rules: Vec<Rule>,
    pub ignore: bool,
    pub exact: bool,
    pub ns_sel: Selector,
    pub obj_sel: Selector,
    pub side_effects: String,
    pub timeout: u64,
    pub reinvoke: bool,
    /// (名字, CEL 表达式)
    pub conditions: Vec<(String, String)>,
}

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

fn qualified(n: &str) -> bool {
    n.split('.').count() >= 3
        && n.len() <= 253
        && n.split('.').all(|p| {
            !p.is_empty()
                && p.len() <= 63
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && !p.starts_with('-')
                && !p.ends_with('-')
        })
}

fn set_default(w: &mut Json, k: &str, v: Json) {
    if w.get(k).is_none_or(|x| *x == Json::Null) {
        w.set(k, v);
    }
}

/// MutatingWebhookConfiguration / ValidatingWebhookConfiguration 的校验和默认值
/// （和 admissionregistration/v1 的一样；sideEffects 的 Some / Unknown 照 v1beta1 接受，给一条警告）。
pub fn validate_config(j: &mut Json, mutating: bool) -> Result<Vec<String>, Vec<String>> {
    let mut errs = Vec::new();
    let mut warns = Vec::new();
    if j.get("webhooks").is_none_or(|w| *w == Json::Null) {
        j.set("webhooks", Json::Arr(vec![]));
    }
    let Some(Json::Arr(list)) = j.get_mut("webhooks") else {
        return Err(vec!["webhooks: Invalid value: must be a list".into()]);
    };
    let mut names: Vec<String> = Vec::new();
    for (i, w) in list.iter_mut().enumerate() {
        let at = format!("webhooks[{i}]");
        if !matches!(w, Json::Obj(_)) {
            errs.push(format!("{at}: Invalid value: must be an object"));
            continue;
        }
        let name = w.get("name").and_then(Json::str).unwrap_or("").to_string();
        if name.is_empty() {
            errs.push(format!("{at}.name: Required value"));
        } else if !qualified(&name) {
            errs.push(format!("{at}.name: Invalid value: {name:?}: should be a domain with at least three segments separated by dots"));
        }
        if names.contains(&name) {
            errs.push(format!("{at}.name: Duplicate value: {name:?}"));
        }
        names.push(name);
        // clientConfig：url 和 service 只能有一个
        let cc = w.get("clientConfig").cloned().unwrap_or(Json::Null);
        let url = cc.get("url").and_then(Json::str);
        let svc = cc.get("service").filter(|s| **s != Json::Null);
        match (url, svc) {
            (Some(_), Some(_)) | (None, None) => errs.push(format!(
                "{at}.clientConfig: Required value: exactly one of url or service is required"
            )),
            (Some(u), None) => {
                if let Err(e) = parse_url(u) {
                    errs.push(format!("{at}.clientConfig.url: Invalid value: {u:?}: {e}"));
                }
            }
            (None, Some(s)) => {
                for k in ["namespace", "name"] {
                    if s.get(k).and_then(Json::str).is_none_or(str::is_empty) {
                        errs.push(format!("{at}.clientConfig.service.{k}: Required value"));
                    }
                }
                if let Some(p) = s.get("path").and_then(Json::str) {
                    if !p.starts_with('/') {
                        errs.push(format!(
                            "{at}.clientConfig.service.path: Invalid value: {p:?}: must start with a '/'"
                        ));
                    }
                }
                if let Some(p) = s.get("port") {
                    if !p.u64().is_some_and(|p| (1..=65535).contains(&p)) {
                        errs.push(format!(
                            "{at}.clientConfig.service.port: Invalid value: {p}: port is not valid: must be between 1 and 65535, inclusive"
                        ));
                    }
                }
            }
        }
        if let Some(ca) = cc.get("caBundle").and_then(Json::str) {
            if json::b64_decode(ca).is_none() {
                errs.push(format!(
                    "{at}.clientConfig.caBundle: Invalid value: must be base64-encoded PEM"
                ));
            }
        }
        // 服务端口默认 443
        if let Some(Json::Obj(c)) = w.get_mut("clientConfig") {
            if let Some((_, s @ Json::Obj(_))) = c.iter_mut().find(|(k, _)| k == "service") {
                set_default(s, "port", Json::Num(443.0));
            }
        }
        for (k, r) in w
            .get("rules")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let ra = format!("{at}.rules[{k}]");
            for f in ["operations", "apiGroups", "apiVersions", "resources"] {
                if strs(r.get(f)).is_empty() {
                    errs.push(format!("{ra}.{f}: Required value"));
                }
            }
            for op in strs(r.get("operations")) {
                if !matches!(
                    op.as_str(),
                    "CREATE" | "UPDATE" | "DELETE" | "CONNECT" | "*"
                ) {
                    errs.push(format!("{ra}.operations: Unsupported value: {op:?}: supported values: \"*\", \"CONNECT\", \"CREATE\", \"DELETE\", \"UPDATE\""));
                }
            }
            if let Some(sc) = r.get("scope").and_then(Json::str) {
                if !matches!(sc, "Cluster" | "Namespaced" | "*") {
                    errs.push(format!("{ra}.scope: Unsupported value: {sc:?}: supported values: \"*\", \"Cluster\", \"Namespaced\""));
                }
            }
        }
        if let Some(Json::Arr(rules)) = w.get_mut("rules") {
            for r in rules.iter_mut() {
                set_default(r, "scope", Json::Str("*".into()));
            }
        }
        set_default(w, "failurePolicy", Json::Str("Fail".into()));
        set_default(w, "matchPolicy", Json::Str("Equivalent".into()));
        set_default(w, "namespaceSelector", Json::Obj(vec![]));
        set_default(w, "objectSelector", Json::Obj(vec![]));
        set_default(w, "timeoutSeconds", Json::Num(10.0));
        if mutating {
            set_default(w, "reinvocationPolicy", Json::Str("Never".into()));
            match w.get("reinvocationPolicy").and_then(Json::str) {
                Some("Never" | "IfNeeded") => {}
                o => errs.push(format!("{at}.reinvocationPolicy: Unsupported value: {o:?}: supported values: \"IfNeeded\", \"Never\"")),
            }
        }
        match w.get("failurePolicy").and_then(Json::str) {
            Some("Fail" | "Ignore") => {}
            o => errs.push(format!("{at}.failurePolicy: Unsupported value: {o:?}: supported values: \"Fail\", \"Ignore\"")),
        }
        match w.get("matchPolicy").and_then(Json::str) {
            Some("Exact" | "Equivalent") => {}
            o => errs.push(format!("{at}.matchPolicy: Unsupported value: {o:?}: supported values: \"Equivalent\", \"Exact\"")),
        }
        match w.get("sideEffects").and_then(Json::str) {
            Some("None" | "NoneOnDryRun") => {}
            Some(se @ ("Some" | "Unknown")) => warns.push(format!(
                "{at}.sideEffects: {se:?} is only accepted for compatibility with admissionregistration.k8s.io/v1beta1; dry-run requests that match this webhook are rejected"
            )),
            Some(o) => errs.push(format!("{at}.sideEffects: Unsupported value: {o:?}: supported values: \"None\", \"NoneOnDryRun\"")),
            None => errs.push(format!("{at}.sideEffects: Required value: must specify one of None, NoneOnDryRun")),
        }
        match w.get("timeoutSeconds").and_then(Json::u64) {
            Some(1..=30) => {}
            _ => errs.push(format!(
                "{at}.timeoutSeconds: Invalid value: {}: the timeout value must be between 1 and 30 seconds",
                w.get("timeoutSeconds").map(|v| v.to_string()).unwrap_or_default()
            )),
        }
        let versions = strs(w.get("admissionReviewVersions"));
        if versions.is_empty() {
            errs.push(format!(
                "{at}.admissionReviewVersions: Required value: must specify one of v1"
            ));
        } else if !versions.iter().any(|v| v == "v1") {
            errs.push(format!(
                "{at}.admissionReviewVersions: Invalid value: {versions:?}: must include at least one of v1 (akd only speaks admission.k8s.io/v1)"
            ));
        }
        for k in ["namespaceSelector", "objectSelector"] {
            if let Err(e) = Selector::parse(w.get(k).unwrap_or(&Json::Null)) {
                errs.push(format!("{at}.{k}: Invalid value: {e}"));
            }
        }
        let conds = w
            .get("matchConditions")
            .and_then(Json::arr)
            .unwrap_or_default();
        if conds.len() > 64 {
            errs.push(format!(
                "{at}.matchConditions: Too many: {}: must have at most 64 items",
                conds.len()
            ));
        }
        let mut cnames = Vec::new();
        for (k, c) in conds.iter().enumerate() {
            let n = c.get("name").and_then(Json::str).unwrap_or("");
            if n.is_empty() {
                errs.push(format!("{at}.matchConditions[{k}].name: Required value"));
            } else if cnames.contains(&n) {
                errs.push(format!(
                    "{at}.matchConditions[{k}].name: Duplicate value: {n:?}"
                ));
            }
            cnames.push(n);
            match c.get("expression").and_then(Json::str) {
                None | Some("") => errs.push(format!(
                    "{at}.matchConditions[{k}].expression: Required value"
                )),
                Some(e) => {
                    if let Err(m) = crate::cel::compile(&cel_rewrite(e)) {
                        errs.push(format!(
                            "{at}.matchConditions[{k}].expression: Invalid value: {e:?}: compilation failed: {m}"
                        ));
                    }
                }
            }
        }
    }
    if errs.is_empty() {
        Ok(warns)
    } else {
        Err(errs)
    }
}

/// `https://host[:port]/path`：只认 https，不许有用户信息、查询串和片段（和 Kubernetes 一样）。
fn parse_url(u: &str) -> Result<(String, u16, String), String> {
    let rest = u
        .strip_prefix("https://")
        .ok_or("'https' is the only allowed URL scheme")?;
    if u.contains('#') || u.contains('?') {
        return Err("fragments and query parameters are not allowed".into());
    }
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if hostport.contains('@') {
        return Err("user information is not permitted in the URL".into());
    }
    if hostport.is_empty() {
        return Err("host must be specified".into());
    }
    // [v6]:port、host:port、host
    let (host, port) = if let Some(r) = hostport.strip_prefix('[') {
        let (h, p) = r.split_once(']').ok_or("bad IPv6 address")?;
        (
            h.to_string(),
            p.strip_prefix(':').unwrap_or("443").to_string(),
        )
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.to_string()),
            None => (hostport.to_string(), "443".to_string()),
        }
    };
    let port: u16 = port.parse().map_err(|_| "bad port".to_string())?;
    Ok((host, port, path))
}

fn parse_hook(config: &str, w: &Json, mutating: bool) -> Option<Hook> {
    let g = |k: &str| w.get(k).and_then(Json::str).unwrap_or("").to_string();
    let cc = w.get("clientConfig")?;
    let client = match (cc.get("url").and_then(Json::str), cc.get("service")) {
        (Some(u), _) => Client::Url(u.to_string()),
        (None, Some(s)) => Client::Service {
            ns: s.get("namespace")?.str()?.to_string(),
            name: s.get("name")?.str()?.to_string(),
            path: s.get("path").and_then(Json::str).unwrap_or("/").to_string(),
            port: s.get("port").and_then(Json::u64).unwrap_or(443) as u16,
        },
        _ => return None,
    };
    let rules = w
        .get("rules")
        .and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .map(|r| Rule {
            ops: strs(r.get("operations")),
            groups: strs(r.get("apiGroups")),
            versions: strs(r.get("apiVersions")),
            resources: strs(r.get("resources")),
            scope: r
                .get("scope")
                .and_then(Json::str)
                .unwrap_or("*")
                .to_string(),
        })
        .collect();
    Some(Hook {
        config: config.to_string(),
        name: g("name"),
        mutating,
        client,
        ca: cc
            .get("caBundle")
            .and_then(Json::str)
            .and_then(json::b64_decode)
            .filter(|c| !c.is_empty()),
        rules,
        ignore: g("failurePolicy") == "Ignore",
        exact: g("matchPolicy") == "Exact",
        ns_sel: Selector::parse(w.get("namespaceSelector").unwrap_or(&Json::Null))
            .unwrap_or_default(),
        obj_sel: Selector::parse(w.get("objectSelector").unwrap_or(&Json::Null))
            .unwrap_or_default(),
        side_effects: g("sideEffects"),
        timeout: w
            .get("timeoutSeconds")
            .and_then(Json::u64)
            .unwrap_or(10)
            .clamp(1, 30),
        reinvoke: g("reinvocationPolicy") == "IfNeeded",
        conditions: w
            .get("matchConditions")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .map(|c| {
                (
                    c.get("name").and_then(Json::str).unwrap_or("").to_string(),
                    c.get("expression")
                        .and_then(Json::str)
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect(),
    })
}

/// 所有配置好的 webhook：修改型的在前，各自按配置名、配置里的顺序排。
pub fn hooks(s: &State) -> Vec<Hook> {
    let mut out = Vec::new();
    for (crd, mutating) in [
        (crate::extres::MUTATING, true),
        (crate::extres::VALIDATING, false),
    ] {
        let Some(m) = s.custom.get(crd) else { continue };
        let mut cfgs: Vec<(&String, &Json)> = m.iter().map(|((_, n), o)| (n, &o.obj)).collect();
        cfgs.sort_by(|a, b| a.0.cmp(b.0));
        for (name, obj) in cfgs {
            for w in obj.get("webhooks").and_then(Json::arr).unwrap_or_default() {
                if let Some(h) = parse_hook(name, w, mutating) {
                    out.push(h);
                }
            }
        }
    }
    out
}

fn any_configured(s: &State) -> bool {
    [crate::extres::MUTATING, crate::extres::VALIDATING]
        .iter()
        .any(|c| s.custom.get(*c).is_some_and(|m| !m.is_empty()))
        || crate::vap::any(s)
}

// ------------------------------------------------------------------ 匹配

/// 一次写操作的属性（AdmissionReview 的 request 里的那些）。
#[derive(Debug, Clone, PartialEq)]
pub struct Attrs {
    pub group: String,
    pub version: String,
    /// 资源的复数名
    pub resource: String,
    pub sub: String,
    pub kind: String,
    pub namespaced: bool,
    pub ns: String,
    pub name: String,
    /// CREATE / UPDATE / DELETE
    pub op: &'static str,
    /// 这个资源所有在服务的版本（matchPolicy: Equivalent 用）
    pub versions: Vec<String>,
    /// 子资源的对象不是资源自己的类型时（`deployments/scale` 是 autoscaling/v1 的 Scale）：(组, 版本)
    pub kind_gv: Option<(String, String)>,
}

impl Attrs {
    /// 内置类型
    pub fn builtin(kind: crate::k8s_api::Kind, ns: &str, name: &str, op: &'static str) -> Attrs {
        let api = kind.api();
        let version = api.rsplit('/').next().unwrap_or("v1").to_string();
        Attrs {
            group: kind.group().to_string(),
            version: version.clone(),
            resource: kind.plural().to_string(),
            sub: String::new(),
            kind: kind.name().to_string(),
            namespaced: kind.namespaced(),
            ns: if kind.namespaced() {
                ns.to_string()
            } else {
                String::new()
            },
            name: name.to_string(),
            op,
            versions: vec![version],
            kind_gv: None,
        }
    }

    /// 内置类型的 scale 子资源：对象是 autoscaling/v1 的 Scale
    pub fn scale(kind: crate::k8s_api::Kind, ns: &str, name: &str) -> Attrs {
        let mut a = Attrs::builtin(kind, ns, name, "UPDATE");
        a.sub = "scale".into();
        a.kind = "Scale".into();
        a.kind_gv = Some(("autoscaling".into(), "v1".into()));
        a
    }

    /// 自定义资源（和内置的扩展资源）
    pub fn custom(
        crd: &crate::crd::Crd,
        version: &str,
        sub: Option<&str>,
        ns: &str,
        name: &str,
        op: &'static str,
    ) -> Attrs {
        Attrs {
            group: crd.group.clone(),
            version: version.to_string(),
            resource: crd.plural.clone(),
            sub: sub.unwrap_or("").to_string(),
            kind: crd.kind.clone(),
            namespaced: crd.namespaced,
            ns: if crd.namespaced {
                ns.to_string()
            } else {
                String::new()
            },
            name: name.to_string(),
            op,
            versions: crd
                .versions
                .iter()
                .filter(|v| v.served)
                .map(|v| v.name.clone())
                .collect(),
            kind_gv: None,
        }
    }
}

fn has(list: &[String], v: &str) -> bool {
    list.iter().any(|x| x == "*" || x == v)
}

/// `resources` 里的一项：`pods`、`pods/status`、`pods/*`、`*`、`*/*`、`*/status`。
fn resource_matches(pat: &str, res: &str, sub: &str) -> bool {
    match pat.split_once('/') {
        None => sub.is_empty() && (pat == "*" || pat == res),
        Some((r, s)) => {
            (r == "*" || r == res)
                && (s == "*" || s == sub)
                && (!sub.is_empty() || s == "*" && r == "*")
        }
    }
}

impl Rule {
    /// 规则匹配：返回匹配上的版本（Equivalent 时可能是这个资源的另一个版本）。
    pub fn matches(&self, a: &Attrs, exact: bool) -> bool {
        if !has(&self.ops, a.op) || !has(&self.groups, &a.group) {
            return false;
        }
        if !self
            .resources
            .iter()
            .any(|p| resource_matches(p, &a.resource, &a.sub))
        {
            return false;
        }
        let scope_ok = match self.scope.as_str() {
            "Cluster" => !a.namespaced,
            "Namespaced" => a.namespaced,
            _ => true,
        };
        if !scope_ok {
            return false;
        }
        has(&self.versions, &a.version)
            || (!exact && a.versions.iter().any(|v| has(&self.versions, v)))
    }
}

fn labels(j: Option<&Json>) -> Vec<(String, String)> {
    crate::k8s::labels_of(j.and_then(|o| o.at(&["metadata", "labels"])))
}

impl Hook {
    /// 规则、命名空间选择器、对象选择器都满足（matchConditions 另外算，见 [`conditions_match`]）。
    fn selects(
        &self,
        a: &Attrs,
        ns_labels: &[(String, String)],
        obj: Option<&Json>,
        old: Option<&Json>,
    ) -> bool {
        if !self.rules.iter().any(|r| r.matches(a, self.exact)) {
            return false;
        }
        // namespaceSelector：带命名空间的对象看它的命名空间的标签；Namespace 自己看自己的标签；
        // 别的集群级对象不看
        let ns_ok = if a.group.is_empty() && a.resource == "namespaces" {
            self.ns_sel.matches(&labels(obj.or(old)))
        } else if a.namespaced {
            self.ns_sel.matches(ns_labels)
        } else {
            true
        };
        if !ns_ok {
            return false;
        }
        // objectSelector：新对象或旧对象有一个匹配就算
        let empty = self.obj_sel == Selector::default();
        empty
            || obj.is_some_and(|o| self.obj_sel.matches(&labels(Some(o))))
            || old.is_some_and(|o| self.obj_sel.matches(&labels(Some(o))))
    }
}

// ------------------------------------------------------------------ matchConditions（CEL）

/// 把 `object`、`oldObject`、`request` 这几个变量改写成 `self.object` 这样，用 `cel.rs`（它只有 `self`）求值。
pub fn cel_rewrite(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut last_sig: Option<char> = None;
    while i < b.len() {
        let c = b[i];
        if c == '"' || c == '\'' {
            // 字符串原样抄（含转义）
            let q = c;
            out.push(c);
            i += 1;
            while i < b.len() {
                out.push(b[i]);
                if b[i] == '\\' && i + 1 < b.len() {
                    out.push(b[i + 1]);
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            last_sig = Some(q);
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == '_') {
                i += 1;
            }
            let word: String = b[start..i].iter().collect();
            if matches!(word.as_str(), "object" | "oldObject" | "request") && last_sig != Some('.')
            {
                out.push_str("self.");
            }
            out.push_str(&word);
            last_sig = Some('a');
            continue;
        }
        out.push(c);
        if !c.is_whitespace() {
            last_sig = Some(c);
        }
        i += 1;
    }
    out
}

/// matchConditions 都为真才调。表达式出错时返回 Err（按 failurePolicy 处理）。
fn conditions_match(h: &Hook, vars: &Json) -> Result<bool, String> {
    for (name, expr) in &h.conditions {
        let p = crate::cel::compile(&cel_rewrite(expr))
            .map_err(|e| format!("matchCondition {name:?}: {e}"))?;
        match crate::cel::eval(&p, vars, None) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) => return Err(format!("matchCondition {name:?}: {e}")),
        }
    }
    Ok(true)
}

// ------------------------------------------------------------------ 三遍处理

#[derive(Debug, Clone)]
struct Captured {
    attrs: Attrs,
    obj: Option<Json>,
    old: Option<Json>,
    /// 对象所在命名空间的标签（namespaceSelector 用）
    ns_labels: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
enum Pass {
    /// 不在 webhook 的处理里（[`intercept`] 决定要不要分三遍）
    #[default]
    Off,
    /// 不用 webhook，照常处理
    Bypass,
    /// 第 1 遍：记下要存的对象，停下
    Capture(Option<Box<Captured>>),
    /// 第 2、3 遍：要存的对象和 expect 一样就换成 with
    Replace {
        expect: Option<Json>,
        with: Option<Json>,
        mismatch: bool,
    },
}

thread_local! {
    static PASS: RefCell<Pass> = RefCell::new(Pass::Off);
}

/// 进入某一遍，离开时恢复，返回这一遍结束时的状态。
fn with_pass<T>(p: Pass, f: impl FnOnce() -> T) -> (T, Pass) {
    let prev = PASS.with(|x| x.replace(p));
    struct G(Option<Pass>);
    impl Drop for G {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                PASS.with(|x| *x.borrow_mut() = p);
            }
        }
    }
    let mut g = G(Some(prev));
    let r = f();
    let end = PASS.with(|x| x.replace(g.0.take().unwrap()));
    (r, end)
}

/// 第 1 遍里停下来用的回答（不会回给客户端）
fn captured_stop() -> Resp {
    crate::k8s_api::status_err(500, "InternalError", "admission capture")
}

/// 写请求要存对象的那一刻（各个处理函数在调 create / update / delete 之前调它）：
/// `obj` 是要存的对象（DELETE 时为 None），`old` 是现在的对象（CREATE 时为 None）。
/// 第 1 遍记下来并停下（返回 Err），第 3 遍把对象换成 webhook 改过的。
pub fn at_store(a: Attrs, obj: Option<&mut Json>, old: Option<&Json>) -> Result<(), Resp> {
    if a.group == crate::extres::ADMISSION {
        return Ok(());
    }
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        match &mut *p {
            Pass::Off | Pass::Bypass => Ok(()),
            Pass::Capture(slot) => {
                if slot.is_none() {
                    *slot = Some(Box::new(Captured {
                        attrs: a,
                        obj: obj.map(|o| o.clone()),
                        old: old.cloned(),
                        ns_labels: vec![],
                    }));
                }
                Err(captured_stop())
            }
            Pass::Replace {
                expect,
                with,
                mismatch,
            } => {
                // 主资源的写入不看 status（节点和控制器一直在改它，比如 Pod 的状态）：
                // 比较时去掉，换成改过的对象时留下这一遍的 status
                let main = a.sub.is_empty();
                let strip = |j: &Json| {
                    let mut j = strip_volatile(j);
                    if main {
                        j.remove("status");
                    }
                    j
                };
                match obj {
                    None => {
                        // DELETE：旧对象没变就照常删
                        if old.map(strip) != expect.as_ref().map(strip) {
                            *mismatch = true;
                            return Err(conflict());
                        }
                    }
                    Some(o) => {
                        let generated = o
                            .at(&["metadata", "generateName"])
                            .and_then(Json::str)
                            .is_some_and(|g| !g.is_empty());
                        let norm = |j: &Json| {
                            let mut j = strip(j);
                            if generated {
                                if let Some(m) = j.get_mut("metadata") {
                                    m.remove("name");
                                }
                            }
                            j
                        };
                        if expect.as_ref().map(norm) != Some(norm(o)) {
                            *mismatch = true;
                            return Err(conflict());
                        }
                        if let Some(mut w) = with.clone() {
                            let name = o.at(&["metadata", "name"]).cloned();
                            if main {
                                match o.get("status").cloned() {
                                    Some(st) => w.set("status", st),
                                    None => {
                                        w.remove("status");
                                    }
                                }
                            }
                            *o = w;
                            // 生成的名字以这一遍的为准
                            if let (true, Some(n), Some(m)) =
                                (generated, name, o.get_mut("metadata"))
                            {
                                m.set("name", n);
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    })
}

/// 比较时不看的字段（每次读都可能不同）
fn strip_volatile(j: &Json) -> Json {
    let mut j = j.clone();
    if let Some(m) = j.get_mut("metadata") {
        m.remove("managedFields");
        m.remove("resourceVersion");
    }
    j
}

fn conflict() -> Resp {
    crate::k8s_api::status_err(
        409,
        "Conflict",
        "Operation cannot be fulfilled: the object has been modified while admission webhooks ran; please apply your changes to the latest version and try again",
    )
}

/// k8s_api::route 的开头调用：有 webhook 配置的写请求分三遍处理（见模块说明），返回最后的回答；
/// 不需要时返回 None，照常处理。
pub fn intercept(req: &Req, st: &Shared) -> Option<Resp> {
    if !matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
        return None;
    }
    if !PASS.with(|p| matches!(*p.borrow(), Pass::Off)) {
        return None;
    }
    if req
        .path
        .starts_with(&format!("/apis/{}/", crate::extres::ADMISSION))
        || crate::k8s_api::parse_proxy(&req.path).is_some()
    {
        return None;
    }
    let dry = crate::dryrun::requested(req).ok()?;
    let route = crate::k8s_api::route;
    {
        let s = st.lock().unwrap();
        if !any_configured(&s) {
            return None;
        }
    }
    for _ in 0..3 {
        // 第 1 遍：在副本上走到要存的那一刻
        let (resp_a, end) = with_pass(Pass::Capture(None), || crate::dryrun::run(req, st, route));
        let mut cap = match end {
            Pass::Capture(Some(c)) => *c,
            // 没走到要存的地方（出错了，或者这种请求不经过 webhook）
            _ => {
                return Some(if dry {
                    resp_a
                } else {
                    with_pass(Pass::Bypass, || route(req, st)).0
                })
            }
        };
        let (hooks, vap_on) = {
            let s = st.lock().unwrap();
            cap.ns_labels = crate::k8s_api::ns_labels(&s, &cap.attrs.ns);
            (hooks(&s), crate::vap::any(&s))
        };
        // 先只按规则挑；选择器在调的时候按当时的对象看（前面的 webhook 可能改了标签）
        let selected: Vec<Hook> = hooks
            .into_iter()
            .filter(|h| h.rules.iter().any(|r| r.matches(&cap.attrs, h.exact)))
            .collect();
        if selected.is_empty() && !vap_on {
            return Some(with_pass(Pass::Bypass, || route(req, st)).0);
        }
        let mut obj = cap.obj.clone();
        if let Err(r) = mutate(req, st, &cap, &selected, &mut obj, dry) {
            return Some(r);
        }
        let validating: Vec<&Hook> = selected.iter().filter(|h| !h.mutating).collect();
        let replace = || Pass::Replace {
            expect: if cap.attrs.op == "DELETE" {
                cap.old.clone()
            } else {
                cap.obj.clone()
            },
            with: obj.clone(),
            mismatch: false,
        };
        if !validating.is_empty() || vap_on {
            // 第 2 遍：改过的对象先过内置的校验，再给校验型的 webhook 和 ValidatingAdmissionPolicy 看
            let (rb, end) = with_pass(replace(), || crate::dryrun::run(req, st, route));
            if matches!(end, Pass::Replace { mismatch: true, .. }) {
                continue;
            }
            if rb.code >= 300 {
                return Some(rb);
            }
            if !validating.is_empty() {
                if let Err(r) = validate(req, st, &cap, &validating, obj.as_ref(), dry) {
                    return Some(r);
                }
            }
            if vap_on {
                let rj = request_json(req, &cap, obj.as_ref(), dry, &crate::uid::new());
                let s = st.lock().unwrap();
                if let Err(r) = crate::vap::admit(req, &s, &cap.attrs, &rj) {
                    return Some(r);
                }
            }
        }
        // 第 3 遍：真正处理（dryRun 的请求在 route 里照样走副本）
        let (rc, end) = with_pass(replace(), || route(req, st));
        if matches!(end, Pass::Replace { mismatch: true, .. }) {
            continue;
        }
        return Some(rc);
    }
    Some(conflict())
}

fn request_json(req: &Req, cap: &Captured, obj: Option<&Json>, dry: bool, uid: &str) -> String {
    let a = &cap.attrs;
    let (kg, kv) = a
        .kind_gv
        .clone()
        .unwrap_or_else(|| (a.group.clone(), a.version.clone()));
    let gvk = Obj::new()
        .s("group", &kg)
        .s("version", &kv)
        .s("kind", &a.kind)
        .finish();
    let gvr = Obj::new()
        .s("group", &a.group)
        .s("version", &a.version)
        .s("resource", &a.resource)
        .finish();
    let user = req.user.clone().unwrap_or_else(crate::auth::User::admin);
    let opts_kind = match a.op {
        "CREATE" => "CreateOptions",
        "UPDATE" => "UpdateOptions",
        _ => "DeleteOptions",
    };
    let mut opts = Obj::new()
        .s("apiVersion", "meta.k8s.io/v1")
        .s("kind", opts_kind);
    if dry {
        opts = opts.raw("dryRun", r#"["All"]"#);
    }
    if a.op != "DELETE" {
        if let Some(m) = req.query.get("fieldManager") {
            opts = opts.s("fieldManager", m);
        }
    }
    let with_ns = |o: Option<&Json>| -> String {
        match o {
            None => "null".into(),
            Some(o) => {
                let mut o = o.clone();
                if a.namespaced {
                    if let Some(m) = o.get_mut("metadata") {
                        if m.get("namespace").is_none() {
                            m.set("namespace", Json::Str(a.ns.clone()));
                        }
                    }
                }
                o.to_string()
            }
        }
    };
    let mut r = Obj::new()
        .s("uid", uid)
        .raw("kind", &gvk)
        .raw("resource", &gvr)
        .raw("requestKind", &gvk)
        .raw("requestResource", &gvr)
        .s("name", &a.name);
    if !a.sub.is_empty() {
        r = r.s("subResource", &a.sub).s("requestSubResource", &a.sub);
    }
    if a.namespaced {
        r = r.s("namespace", &a.ns);
    }
    r.s("operation", a.op)
        .raw(
            "userInfo",
            &Obj::new()
                .s("username", &user.name)
                .raw("groups", &json::str_arr(&user.groups))
                .finish(),
        )
        .raw("object", &with_ns(obj))
        .raw("oldObject", &with_ns(cap.old.as_ref()))
        .b("dryRun", dry)
        .raw("options", &opts.finish())
        .finish()
}

/// matchConditions 的变量：object、oldObject、request
fn cel_vars(req_json: &str) -> Json {
    let r = Json::parse(req_json).unwrap_or(Json::Null);
    Json::Obj(vec![
        (
            "object".into(),
            r.get("object").cloned().unwrap_or(Json::Null),
        ),
        (
            "oldObject".into(),
            r.get("oldObject").cloned().unwrap_or(Json::Null),
        ),
        ("request".into(), r),
    ])
}

/// 调一个 webhook 的结果
enum Outcome {
    Allowed {
        patch: Option<Json>,
        warnings: Vec<String>,
    },
    /// 拒绝的回答和 webhook 给的警告（校验型的在别的线程里调，警告由调用方记）
    Denied(Resp, Vec<String>),
}

/// 调用失败（调不通、超时、回答不对）
fn call_error(h: &Hook, e: &str) -> Resp {
    crate::k8s_api::status_err(
        500,
        "InternalError",
        &format!(
            "Internal error occurred: failed calling webhook {:?}: {e}",
            h.name
        ),
    )
}

/// 调一个 webhook：matchConditions 不满足时返回 Ok(None)。
fn invoke(
    req: &Req,
    st: &Shared,
    cap: &Captured,
    h: &Hook,
    obj: Option<&Json>,
    dry: bool,
) -> Result<Option<Outcome>, String> {
    if !h.selects(&cap.attrs, &cap.ns_labels, obj, cap.old.as_ref()) {
        return Ok(None);
    }
    // dry run 的请求不能调有副作用的 webhook：整个请求被拒绝（不看 failurePolicy）
    if dry && !matches!(h.side_effects.as_str(), "None" | "NoneOnDryRun") {
        return Ok(Some(Outcome::Denied(
            crate::k8s_api::status_err(
                400,
                "BadRequest",
                &format!("admission webhook {:?} does not support dry run", h.name),
            ),
            vec![],
        )));
    }
    let uid = crate::uid::new();
    let rj = request_json(req, cap, obj, dry, &uid);
    if !h.conditions.is_empty() && !conditions_match(h, &cel_vars(&rj))? {
        return Ok(None);
    }
    let review = Obj::new()
        .s("apiVersion", "admission.k8s.io/v1")
        .s("kind", "AdmissionReview")
        .raw("request", &rj)
        .finish();
    let body = transport(st, h, &review)?;
    let j = Json::parse(&body).map_err(|e| format!("received invalid webhook response: {e}"))?;
    let r = j
        .get("response")
        .ok_or("received invalid webhook response: response is missing")?;
    let got = r.get("uid").and_then(Json::str).unwrap_or("");
    if got != uid {
        return Err(format!(
            "received invalid webhook response: expected response.uid={uid:?}, got {got:?}"
        ));
    }
    let warnings = strs(r.get("warnings"));
    let allowed = r
        .get("allowed")
        .and_then(Json::bool)
        .ok_or("received invalid webhook response: response.allowed is missing")?;
    if !allowed {
        let st = r.get("status");
        let code = st
            .and_then(|x| x.get("code"))
            .and_then(Json::u64)
            .filter(|c| *c >= 400 && *c < 600)
            .unwrap_or(400) as u16;
        let reason = st
            .and_then(|x| x.get("reason"))
            .and_then(Json::str)
            .unwrap_or("");
        let msg = st
            .and_then(|x| x.get("message"))
            .and_then(Json::str)
            .unwrap_or("");
        let denied = format!("admission webhook {:?} denied the request", h.name);
        let text = if !msg.is_empty() {
            format!("{denied}: {msg}")
        } else if !reason.is_empty() {
            format!("{denied}: {reason}")
        } else {
            format!("{denied} without explanation")
        };
        return Ok(Some(Outcome::Denied(
            crate::k8s_api::status_err(code, reason, &text),
            warnings,
        )));
    }
    let patch = match r.get("patch").and_then(Json::str) {
        Some(p) if !p.is_empty() && h.mutating => {
            match r.get("patchType").and_then(Json::str) {
                Some("JSONPatch") => {}
                t => {
                    return Err(format!(
                        "received invalid webhook response: unsupported patch type {t:?}"
                    ))
                }
            }
            let raw = json::b64_decode(p)
                .ok_or("received invalid webhook response: patch is not base64")?;
            Some(
                Json::parse(&String::from_utf8_lossy(&raw))
                    .map_err(|e| format!("received invalid webhook response: patch: {e}"))?,
            )
        }
        _ => None,
    };
    Ok(Some(Outcome::Allowed { patch, warnings }))
}

/// 修改型的 webhook：依次调，补丁马上用上；IfNeeded 的在后面又改了对象时再调一次。
fn mutate(
    req: &Req,
    st: &Shared,
    cap: &Captured,
    hooks: &[Hook],
    obj: &mut Option<Json>,
    dry: bool,
) -> Result<(), Resp> {
    let mutating: Vec<&Hook> = hooks.iter().filter(|h| h.mutating).collect();
    // (第几个 webhook, 调完时的对象)
    let mut ran: Vec<(usize, Option<Json>)> = Vec::new();
    for i in 0..mutating.len() {
        if let Some(after) = mutate_one(req, st, cap, mutating[i], obj, dry)? {
            ran.push((i, after));
        }
    }
    // reinvocationPolicy: IfNeeded：调过以后对象又被别的 webhook 改了的，再调一次（只一次）
    let again: Vec<usize> = ran
        .iter()
        .filter(|(i, after)| mutating[*i].reinvoke && after != obj)
        .map(|(i, _)| *i)
        .collect();
    for i in again {
        mutate_one(req, st, cap, mutating[i], obj, dry)?;
    }
    Ok(())
}

/// 调一个修改型的 webhook，用上它的补丁；真的调了时返回调完时的对象。
fn mutate_one(
    req: &Req,
    st: &Shared,
    cap: &Captured,
    h: &Hook,
    obj: &mut Option<Json>,
    dry: bool,
) -> Result<Option<Option<Json>>, Resp> {
    match invoke(req, st, cap, h, obj.as_ref(), dry) {
        Err(e) if h.ignore => {
            eprintln!("[webhook] {} ignored (failurePolicy: Ignore): {e}", h.name);
            Ok(None)
        }
        Err(e) => Err(call_error(h, &e)),
        Ok(None) => Ok(None),
        Ok(Some(Outcome::Denied(r, warnings))) => {
            warnings.iter().for_each(|w| warn(w));
            Err(r)
        }
        Ok(Some(Outcome::Allowed { patch, warnings })) => {
            for w in &warnings {
                warn(w);
            }
            if let (Some(p), Some(o)) = (patch, obj.as_mut()) {
                apply_patch(o, &p).map_err(|e| {
                    crate::k8s_api::status_err(
                        500,
                        "InternalError",
                        &format!(
                            "Internal error occurred: admission webhook {:?} returned a JSON patch that could not be applied: {e}",
                            h.name
                        ),
                    )
                })?;
            }
            Ok(Some(obj.clone()))
        }
    }
}

/// 校验型的 webhook：并发调，有一个拒绝就拒绝（按配置顺序取第一个）。
fn validate(
    req: &Req,
    st: &Shared,
    cap: &Captured,
    hooks: &[&Hook],
    obj: Option<&Json>,
    dry: bool,
) -> Result<(), Resp> {
    let results: Vec<Result<Option<Outcome>, String>> = std::thread::scope(|sc| {
        let hs: Vec<_> = hooks
            .iter()
            .map(|h| sc.spawn(move || invoke(req, st, cap, h, obj, dry)))
            .collect();
        hs.into_iter()
            .map(|t| {
                t.join()
                    .unwrap_or_else(|_| Err("webhook call panicked".into()))
            })
            .collect()
    });
    let mut deny = None;
    for (h, r) in hooks.iter().zip(results) {
        match r {
            Err(e) if h.ignore => {
                eprintln!("[webhook] {} ignored (failurePolicy: Ignore): {e}", h.name)
            }
            Err(e) => {
                deny.get_or_insert(call_error(h, &e));
            }
            Ok(None) => {}
            Ok(Some(Outcome::Denied(r, warnings))) => {
                warnings.iter().for_each(|w| warn(w));
                deny.get_or_insert(r);
            }
            Ok(Some(Outcome::Allowed { warnings, .. })) => {
                for w in &warnings {
                    warn(w);
                }
            }
        }
    }
    match deny {
        Some(r) => Err(r),
        None => Ok(()),
    }
}

/// JSONPatch（RFC 6902），在 k8s_api 的 add / remove / replace / test 上加了 move 和 copy。
pub fn apply_patch(doc: &mut Json, ops: &Json) -> Result<(), String> {
    let ops = ops.arr().ok_or("json patch must be an array")?;
    for op in ops {
        let kind = op.get("op").and_then(Json::str).unwrap_or("");
        if kind == "move" || kind == "copy" {
            let from = op
                .get("from")
                .and_then(Json::str)
                .ok_or("from is required")?;
            let path = op
                .get("path")
                .and_then(Json::str)
                .ok_or("path is required")?;
            let v = pointer(doc, from)
                .cloned()
                .ok_or(format!("path {from} not found"))?;
            if kind == "move" {
                crate::k8s_api::json_patch(
                    doc,
                    &Json::Arr(vec![Json::Obj(vec![
                        ("op".into(), Json::Str("remove".into())),
                        ("path".into(), Json::Str(from.into())),
                    ])]),
                )?;
            }
            crate::k8s_api::json_patch(
                doc,
                &Json::Arr(vec![Json::Obj(vec![
                    ("op".into(), Json::Str("add".into())),
                    ("path".into(), Json::Str(path.into())),
                    ("value".into(), v),
                ])]),
            )?;
        } else {
            crate::k8s_api::json_patch(doc, &Json::Arr(vec![op.clone()]))?;
        }
    }
    Ok(())
}

fn pointer<'a>(j: &'a Json, p: &str) -> Option<&'a Json> {
    let mut cur = j;
    for t in p.split('/').skip(1) {
        let t = t.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Json::Obj(_) => cur.get(&t)?,
            Json::Arr(a) => a.get(t.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

// ------------------------------------------------------------------ 调用

/// 单元测试：不走网络，由测试给出回答
#[cfg(test)]
type TestTransport = Box<dyn Fn(&Hook, &str) -> Result<String, String> + Send>;
#[cfg(test)]
static TEST: std::sync::Mutex<Option<TestTransport>> = std::sync::Mutex::new(None);

/// 发一个 AdmissionReview，返回回答的 JSON。
fn transport(st: &Shared, h: &Hook, review: &str) -> Result<String, String> {
    #[cfg(test)]
    {
        if let Some(r) = TEST.lock().unwrap().as_ref().map(|f| f(h, review)) {
            return r;
        }
    }
    let secs = h.timeout;
    let deadline = Instant::now() + Duration::from_secs(secs);
    match &h.client {
        Client::Url(u) => {
            let (host, port, path) = parse_url(u)?;
            let shown = format!("{u}?timeout={secs}s");
            post(
                &host,
                port,
                &host,
                &format!("{path}?timeout={secs}s"),
                h,
                review,
                deadline,
            )
            .map_err(|e| format!("failed to call webhook: Post {shown:?}: {e}"))
        }
        Client::Service {
            ns,
            name,
            path,
            port,
        } => {
            let shown = format!("https://{name}.{ns}.svc:{port}{path}?timeout={secs}s");
            let ext = {
                let s = st.lock().unwrap();
                match s.services.get(&(ns.clone(), name.clone())) {
                    None => {
                        return Err(format!(
                            "failed to call webhook: Post {shown:?}: service \"{name}\" not found"
                        ))
                    }
                    Some(sv) => sv.external_name.clone(),
                }
            };
            match ext {
                // ExternalName：连到它指的主机，证书按 <服务>.<命名空间>.svc 校验（和 Kubernetes 一样）
                Some(host) => post(
                    &host,
                    *port,
                    &format!("{name}.{ns}.svc"),
                    &format!("{path}?timeout={secs}s"),
                    h,
                    review,
                    deadline,
                )
                .map_err(|e| format!("failed to call webhook: Post {shown:?}: {e}")),
                // 后端是 Pod：经 Pod 所在节点的链路发过去（和 services/proxy 一样，不经 TLS）
                None => {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (st2, ns2, name2, p2, body) = (
                        st.clone(),
                        ns.clone(),
                        name.clone(),
                        path.clone(),
                        review.to_string(),
                    );
                    let port = *port;
                    std::thread::spawn(move || {
                        let r = crate::k8s_api::call_service(
                            &st2,
                            &ns2,
                            &name2,
                            Some(port),
                            "POST",
                            &p2,
                            &body,
                            "admission-webhook",
                        );
                        let _ = tx.send(r);
                    });
                    match rx.recv_timeout(Duration::from_secs(secs)) {
                        Ok(r) if r.code < 300 => Ok(r.body),
                        Ok(r) => Err(format!(
                            "failed to call webhook: Post {shown:?}: the server responded with status code {}: {}",
                            r.code,
                            r.body.chars().take(200).collect::<String>()
                        )),
                        Err(_) => Err(format!(
                            "failed to call webhook: Post {shown:?}: context deadline exceeded"
                        )),
                    }
                }
            }
        }
    }
}

/// 别的模块（CRD 的 conversion webhook，见 `conversion.rs`）按同样的传输 POST 一个 review
pub(crate) fn post_review(
    st: &Shared,
    client: &Client,
    ca: Option<&[u8]>,
    timeout: u64,
    review: &str,
) -> Result<String, String> {
    let h = Hook {
        config: String::new(),
        name: "conversion".into(),
        mutating: false,
        client: client.clone(),
        ca: ca.map(<[u8]>::to_vec),
        rules: vec![],
        ignore: false,
        exact: false,
        ns_sel: Selector::default(),
        obj_sel: Selector::default(),
        side_effects: "None".into(),
        timeout,
        reinvoke: false,
        conditions: vec![],
    };
    transport(st, &h, review)
}

pub(crate) fn tls_config(
    ca: Option<&[u8]>,
) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    let Some(pem) = ca else {
        return Ok(crate::netsvc::tls_config());
    };
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(pem) {
        let c = c.map_err(|e| format!("caBundle: {e}"))?;
        roots.add(c).map_err(|e| format!("caBundle: {e}"))?;
    }
    if roots.is_empty() {
        return Err("caBundle has no certificates".into());
    }
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    Ok(std::sync::Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

fn left(deadline: Instant) -> Result<Duration, String> {
    let d = deadline.saturating_duration_since(Instant::now());
    if d.is_zero() {
        Err("context deadline exceeded".into())
    } else {
        Ok(d)
    }
}

/// HTTPS POST，整个请求（连接、握手、读回答）不超过 deadline。
fn post(
    host: &str,
    port: u16,
    server_name: &str,
    path: &str,
    h: &Hook,
    body: &str,
    deadline: Instant,
) -> Result<String, String> {
    use std::net::ToSocketAddrs;
    let cfg = tls_config(h.ca.as_deref())?;
    let sn = rustls::pki_types::ServerName::try_from(server_name.to_string())
        .map_err(|_| format!("invalid server name {server_name}"))?;
    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("dial tcp: lookup {host}: {e}"))?
        .collect();
    let mut tcp = None;
    let mut last = format!("dial tcp: lookup {host}: no such host");
    for a in &addrs {
        match std::net::TcpStream::connect_timeout(a, left(deadline)?) {
            Ok(t) => {
                tcp = Some(t);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                return Err("context deadline exceeded".into())
            }
            Err(e) => last = format!("dial tcp {a}: connect: {e}"),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    let _ = tcp.set_nodelay(true);
    let mut conn = rustls::ClientConnection::new(cfg, sn).map_err(|e| format!("tls: {e}"))?;
    let timeout_err = |e: std::io::Error| -> String {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            "context deadline exceeded".into()
        } else {
            format!("tls: {e}")
        }
    };
    tcp.set_write_timeout(Some(left(deadline)?)).ok();
    tcp.set_read_timeout(Some(left(deadline)?)).ok();
    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {server_name}:{port}\r\nUser-Agent: akd-admission\r\nContent-Type: application/json\r\nAccept: application/json, */*\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    tls.write_all(head.as_bytes()).map_err(timeout_err)?;
    tls.write_all(body.as_bytes()).map_err(timeout_err)?;
    tls.flush().map_err(timeout_err)?;
    let mut resp = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        let d = left(deadline)?;
        tls.sock.set_read_timeout(Some(d)).ok();
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if resp.len() > 3 << 20 {
                    return Err("response is too large".into());
                }
                if complete(&resp) {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(timeout_err(e)),
        }
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&resp[..split]).to_string();
    let code: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    let raw = &resp[split + 4..];
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body = if chunked { dechunk(raw) } else { raw.to_vec() };
    let body = String::from_utf8_lossy(&body).into_owned();
    if code != 200 {
        return Err(format!(
            "the server responded with status code {code}: {}",
            body.chars().take(200).collect::<String>()
        ));
    }
    Ok(body)
}

/// 回答收全了没有（有 Content-Length 的按长度）
fn complete(resp: &[u8]) -> bool {
    let Some(split) = resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&resp[..split]).to_ascii_lowercase();
    head.lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .is_some_and(|n| resp.len() >= split + 4 + n)
}

pub(crate) fn dechunk(mut s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = s.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&s[..i]).unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(size.split(';').next().unwrap_or(""), 16) else {
            break;
        };
        if n == 0 || s.len() < i + 2 + n {
            break;
        }
        out.extend_from_slice(&s[i + 2..i + 2 + n]);
        s = &s[(i + 4 + n).min(s.len())..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(mutating: bool, hooks: &str) -> String {
        let kind = if mutating {
            "MutatingWebhookConfiguration"
        } else {
            "ValidatingWebhookConfiguration"
        };
        format!(
            r#"{{"apiVersion":"admissionregistration.k8s.io/v1","kind":"{kind}","metadata":{{"name":"{}"}},"webhooks":{hooks}}}"#,
            if mutating { "m" } else { "v" }
        )
    }

    const RULE: &str = r#"[{"operations":["CREATE","UPDATE"],"apiGroups":[""],"apiVersions":["v1"],"resources":["configmaps"]}]"#;

    fn hook_json(name: &str, extra: &str) -> String {
        format!(
            r#"{{"name":"{name}","clientConfig":{{"url":"https://127.0.0.1:1/x"}},"rules":{RULE},"sideEffects":"None","admissionReviewVersions":["v1"]{extra}}}"#
        )
    }

    #[test]
    fn config_defaults_and_errors() {
        let mut j = Json::parse(&cfg(true, &format!("[{}]", hook_json("a.b.c", "")))).unwrap();
        assert!(validate_config(&mut j, true).unwrap().is_empty());
        let w = &j.get("webhooks").unwrap().arr().unwrap()[0];
        assert_eq!(w.get("failurePolicy").and_then(Json::str), Some("Fail"));
        assert_eq!(w.get("matchPolicy").and_then(Json::str), Some("Equivalent"));
        assert_eq!(w.get("timeoutSeconds").and_then(Json::u64), Some(10));
        assert_eq!(
            w.get("reinvocationPolicy").and_then(Json::str),
            Some("Never")
        );
        assert_eq!(
            w.at(&["rules"]).unwrap().arr().unwrap()[0]
                .get("scope")
                .and_then(Json::str),
            Some("*")
        );
        // 错误：名字太短、http、超时、没有 v1
        let bad = r#"[{"name":"short","clientConfig":{"url":"http://x/y"},"sideEffects":"Bad","timeoutSeconds":31,"admissionReviewVersions":["v1beta1"]}]"#;
        let mut j = Json::parse(&cfg(false, bad)).unwrap();
        let errs = validate_config(&mut j, false).unwrap_err().join("\n");
        for want in [
            "three segments",
            "'https' is the only",
            "sideEffects: Unsupported",
            "between 1 and 30",
            "admission.k8s.io/v1",
        ] {
            assert!(errs.contains(want), "{want}: {errs}");
        }
        // Some 照 v1beta1 接受，带警告
        let mut j = Json::parse(&cfg(
            false,
            &format!(
                "[{}]",
                hook_json("a.b.c", "").replace("\"None\"", "\"Some\"")
            ),
        ))
        .unwrap();
        assert_eq!(validate_config(&mut j, false).unwrap().len(), 1);
        // matchConditions 要能编译
        let mut j = Json::parse(&cfg(
            false,
            &format!(
                "[{}]",
                hook_json(
                    "a.b.c",
                    r#","matchConditions":[{"name":"x","expression":"object.metadata.name =="}]"#
                )
            ),
        ))
        .unwrap();
        assert!(validate_config(&mut j, false).unwrap_err()[0].contains("compilation failed"));
    }

    #[test]
    fn rules_and_selectors() {
        let r = Rule {
            ops: vec!["CREATE".into()],
            groups: vec!["apps".into()],
            versions: vec!["v1".into()],
            resources: vec!["deployments".into(), "deployments/scale".into()],
            scope: "*".into(),
        };
        let mut a = Attrs::builtin(crate::k8s_api::Kind::Deployment, "ns", "d", "CREATE");
        assert!(r.matches(&a, true));
        a.sub = "status".into();
        assert!(!r.matches(&a, true));
        a.sub = "scale".into();
        assert!(r.matches(&a, true));
        a.op = "DELETE";
        assert!(!r.matches(&a, true));
        assert!(resource_matches("*/*", "pods", ""));
        assert!(resource_matches("*/*", "pods", "status"));
        assert!(resource_matches("pods/*", "pods", "status"));
        assert!(!resource_matches("pods/*", "pods", ""));
        assert!(!resource_matches("pods", "pods", "status"));
        // Equivalent：同一个资源的另一个版本也算
        let r2 = Rule {
            versions: vec!["v1beta1".into()],
            ..r.clone()
        };
        let mut b = Attrs::builtin(crate::k8s_api::Kind::Deployment, "ns", "d", "CREATE");
        b.versions = vec!["v1".into(), "v1beta1".into()];
        assert!(!r2.matches(&b, true) && r2.matches(&b, false));
        // scope
        let r3 = Rule {
            scope: "Cluster".into(),
            ..r
        };
        assert!(!r3.matches(
            &Attrs::builtin(crate::k8s_api::Kind::Deployment, "ns", "d", "CREATE"),
            true
        ));
    }

    #[test]
    fn cel_and_patches() {
        assert_eq!(
            cel_rewrite(
                r#"object.metadata.name != "object" && request.operation == 'CREATE' && has(oldObject.x)"#
            ),
            r#"self.object.metadata.name != "object" && self.request.operation == 'CREATE' && has(self.oldObject.x)"#
        );
        assert_eq!(cel_rewrite("self.object.request"), "self.object.request");
        let mut d = Json::parse(r#"{"a":{"b":1},"c":[1,2]}"#).unwrap();
        apply_patch(&mut d, &Json::parse(r#"[{"op":"move","from":"/a/b","path":"/x"},{"op":"copy","from":"/c","path":"/d"},{"op":"add","path":"/c/-","value":3}]"#).unwrap()).unwrap();
        assert_eq!(d.to_string(), r#"{"a":{},"c":[1,2,3],"x":1,"d":[1,2]}"#);
        assert!(warning_headers(&["a \"q\"\nb".into()]).contains(r#"Warning: 299 - "a \"q\" b""#));
    }

    fn call(st: &Shared, method: &str, path: &str, q: &[(&str, &str)], body: &str) -> Resp {
        let r = Req {
            method: method.into(),
            path: path.into(),
            query: q
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.into(),
            raw: body.as_bytes().to_vec(),
            ctype: if method == "PATCH" {
                "application/merge-patch+json".into()
            } else {
                "application/json".into()
            },
            ..Req::default()
        };
        crate::api::route(&r, st)
    }

    #[test]
    fn three_passes_mutate_validate_and_fail_policy() {
        let st = crate::new_state();
        let p = "/apis/admissionregistration.k8s.io/v1/mutatingwebhookconfigurations";
        let mh = hook_json(
            "add-label.example.com",
            r#","reinvocationPolicy":"IfNeeded""#,
        );
        let mh2 = hook_json(
            "second.example.com",
            r#","objectSelector":{"matchLabels":{"mutated":"yes"}}"#,
        );
        assert_eq!(
            call(&st, "POST", p, &[], &cfg(true, &format!("[{mh},{mh2}]"))).code,
            201
        );
        let p = "/apis/admissionregistration.k8s.io/v1/validatingwebhookconfigurations";
        let vh = hook_json(
            "deny.example.com",
            r#","failurePolicy":"Ignore","namespaceSelector":{"matchExpressions":[{"key":"skip","operator":"DoesNotExist"}]}"#,
        );
        assert_eq!(
            call(&st, "POST", p, &[], &cfg(false, &format!("[{vh}]"))).code,
            201
        );
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let c2 = calls.clone();
        {
            *TEST.lock().unwrap() = Some(Box::new(move |h: &Hook, review: &str| {
                let r = Json::parse(review).unwrap();
                let uid = r
                    .at(&["request", "uid"])
                    .and_then(Json::str)
                    .unwrap()
                    .to_string();
                let obj = r.at(&["request", "object"]).cloned().unwrap_or(Json::Null);
                c2.lock().unwrap().push(h.name.clone());
                let name = obj
                    .at(&["metadata", "name"])
                    .and_then(Json::str)
                    .unwrap_or("");
                let resp = match h.name.as_str() {
                    "add-label.example.com" => {
                        let patch = if obj.at(&["metadata", "labels"]).is_none() {
                            r#"[{"op":"add","path":"/metadata/labels","value":{"mutated":"yes"}}]"#
                        } else {
                            r#"[{"op":"add","path":"/metadata/labels/mutated","value":"yes"}]"#
                        };
                        format!(
                            r#"{{"uid":"{uid}","allowed":true,"patchType":"JSONPatch","patch":"{}","warnings":["labelled"]}}"#,
                            json::b64_encode(patch.as_bytes())
                        )
                    }
                    "second.example.com" => {
                        let patch = r#"[{"op":"add","path":"/metadata/annotations","value":{"second":"1"}}]"#;
                        format!(
                            r#"{{"uid":"{uid}","allowed":true,"patchType":"JSONPatch","patch":"{}"}}"#,
                            json::b64_encode(patch.as_bytes())
                        )
                    }
                    _ if name.starts_with("down") => {
                        return Err("dial tcp: connection refused".into())
                    }
                    _ if name.starts_with("bad") => format!(
                        r#"{{"uid":"{uid}","allowed":false,"status":{{"code":403,"reason":"Forbidden","message":"name starts with bad"}}}}"#
                    ),
                    // 校验型的 webhook 要看到改过的对象
                    _ => format!(
                        r#"{{"uid":"{uid}","allowed":{}}}"#,
                        obj.at(&["metadata", "labels", "mutated"]).is_some()
                            && obj.at(&["metadata", "annotations", "second"]).is_some()
                    ),
                };
                Ok(format!(
                    r#"{{"apiVersion":"admission.k8s.io/v1","kind":"AdmissionReview","response":{resp}}}"#
                ))
            }));
        }
        let cm = "/api/v1/namespaces/default/configmaps";
        let r = call(
            &st,
            "POST",
            cm,
            &[],
            r#"{"metadata":{"name":"ok"},"data":{"a":"1"}}"#,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        assert!(
            r.body.contains(r#""mutated":"yes""#) && r.body.contains(r#""second":"1""#),
            "{}",
            r.body
        );
        assert_eq!(take_warnings(), vec!["labelled".to_string()]);
        // add-label 是 IfNeeded：second 改了对象，它被再调一次
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|n| n.starts_with("add-label"))
                .count(),
            2,
            "{:?}",
            calls.lock().unwrap()
        );
        // 拒绝
        let r = call(&st, "POST", cm, &[], r#"{"metadata":{"name":"bad1"}}"#);
        assert_eq!(r.code, 403);
        assert!(
            r.body.contains(
                r#"admission webhook \"deny.example.com\" denied the request: name starts with bad"#
            ),
            "{}",
            r.body
        );
        assert!(st
            .lock()
            .unwrap()
            .configmaps
            .get(&("default".into(), "bad1".into()))
            .is_none());
        // 调不通：failurePolicy Ignore 放行
        let r = call(&st, "POST", cm, &[], r#"{"metadata":{"name":"down"}}"#);
        assert_eq!(r.code, 201, "{}", r.body);
        // dry run：sideEffects None 照跑，什么都不存
        let r = call(
            &st,
            "POST",
            cm,
            &[("dryRun", "All")],
            r#"{"metadata":{"name":"dry"}}"#,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        assert!(r.body.contains(r#""mutated":"yes""#));
        assert!(st
            .lock()
            .unwrap()
            .configmaps
            .get(&("default".into(), "dry".into()))
            .is_none());
        // UPDATE（merge patch）也经过 webhook
        let r = call(
            &st,
            "PATCH",
            &format!("{cm}/ok"),
            &[],
            r#"{"data":{"b":"2"}}"#,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        // 命名空间不匹配：校验型的不调
        let n = calls.lock().unwrap().len();
        call(
            &st,
            "POST",
            "/api/v1/namespaces",
            &[],
            r#"{"metadata":{"name":"quiet","labels":{"skip":"1"}}}"#,
        );
        let r = call(
            &st,
            "POST",
            "/api/v1/namespaces/quiet/configmaps",
            &[],
            r#"{"metadata":{"name":"bad2"}}"#,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        assert!(!calls.lock().unwrap()[n..]
            .iter()
            .any(|c| c.starts_with("deny")));
        // Fail 策略：把校验型的改成 Fail
        let p = "/apis/admissionregistration.k8s.io/v1/validatingwebhookconfigurations/v";
        let r = call(
            &st,
            "PATCH",
            p,
            &[],
            &format!(r#"{{"webhooks":[{}]}}"#, hook_json("deny.example.com", "")),
        );
        assert_eq!(r.code, 200, "{}", r.body);
        let r = call(&st, "POST", cm, &[], r#"{"metadata":{"name":"down2"}}"#);
        assert!(
            r.code == 500
                && r.body.contains("failed calling webhook")
                && r.body.contains("connection refused"),
            "{} {}",
            r.code,
            r.body
        );
        // sideEffects Some：dry run 被拒绝
        let r = call(
            &st,
            "PATCH",
            p,
            &[],
            &format!(
                r#"{{"webhooks":[{}]}}"#,
                hook_json("deny.example.com", "").replace("\"None\"", "\"Some\"")
            ),
        );
        assert_eq!(r.code, 200, "{}", r.body);
        take_warnings();
        let r = call(
            &st,
            "POST",
            cm,
            &[("dryRun", "All")],
            r#"{"metadata":{"name":"dry2"}}"#,
        );
        assert!(
            r.code == 400 && r.body.contains("does not support dry run"),
            "{}",
            r.body
        );
        *TEST.lock().unwrap() = None;
    }
}
