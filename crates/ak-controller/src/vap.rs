//! ValidatingAdmissionPolicy（`admissionregistration.k8s.io/v1`）：用 CEL 写的准入校验，不用 webhook。
//!
//! 和 kube-apiserver 一样：ValidatingAdmissionPolicyBinding 把一个策略（`policyName`）绑到一组资源上。
//! 写请求先按策略的 `matchConstraints`（`resourceRules` 含 `resourceNames`、`excludeResourceRules`、
//! `namespaceSelector`、`objectSelector`、`matchPolicy`）和绑定的 `matchResources`（写了时两边都要匹配）挑出
//! 绑定；策略写了 `paramKind` 时按绑定的 `paramRef` 找参数对象（`name` 一个，或者 `selector` 选中的每一个，
//! `namespace` 不写时取请求的命名空间；一个都没有时按 `parameterNotFoundAction`：`Deny` 拒绝、`Allow` 跳过），
//! 每个参数各算一次：`matchConditions` 都为真才校验，`variables` 按顺序算好放进 `variables.<名字>`，
//! 再算每条 `validations[].expression`（变量 `object`、`oldObject`、`request`、`params`、`namespaceObject`、
//! `authorizer`、`variables`）。不通过时按绑定的 `validationActions`：`Deny` 拒绝请求（消息是 `message`、
//! `messageExpression` 的结果或者 `failed expression: …`，状态码按 `reason`：Invalid 422、Forbidden 403、
//! Unauthorized 401、RequestEntityTooLarge 413），`Warn` 回 `Warning` 响应头，`Audit` 记进审计事件的注解
//! `validation.policy.admission.k8s.io/validation_failure`。`auditAnnotations` 的值记成审计注解
//! `<策略名>/<键>`。表达式出错（或者参数找不到、配置不对）时按策略的 `failurePolicy`：`Fail`（默认）拒绝，
//! `Ignore` 当没有这个绑定。`authorizer` 按 akd 的 RBAC 查（`authorizer.serviceAccount(ns, name)` 替那个
//! ServiceAccount 查），非资源路径的检查只有 `system:masters` 通过。
//!
//! 在准入流程里的位置和校验型 webhook 一样：修改型的 webhook 之后，对象过了内置的校验之后（见 `webhook.rs`
//! 的三遍处理）。不支持：MutatingAdmissionPolicy、`status.typeChecking`（类型错误在求值时才报，按
//! failurePolicy 处理）。
use crate::api::{Req, Resp};
use crate::cel::{self, Val};
use crate::json::{self, Json};
use crate::netpol::Selector;
use crate::state::State;
use crate::webhook::{Attrs, Rule};

pub const POLICY: &str = "validatingadmissionpolicies.admissionregistration.k8s.io";
pub const BINDING: &str = "validatingadmissionpolicybindings.admissionregistration.k8s.io";

/// 表达式里能用的变量
const VARS: &[&str] = &[
    "object",
    "oldObject",
    "request",
    "params",
    "namespaceObject",
    "authorizer",
    "variables",
];

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

/// 有没有绑定（没有的话准入不用管策略）
pub fn any(s: &State) -> bool {
    s.custom.get(BINDING).is_some_and(|m| !m.is_empty())
}

// ------------------------------------------------------------------ 匹配

struct ResRule {
    rule: Rule,
    names: Vec<String>,
}

fn res_rules(j: Option<&Json>) -> Vec<ResRule> {
    j.and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .map(|r| ResRule {
            rule: Rule {
                ops: strs(r.get("operations")),
                groups: strs(r.get("apiGroups")),
                versions: strs(r.get("apiVersions")),
                resources: strs(r.get("resources")),
                scope: r
                    .get("scope")
                    .and_then(Json::str)
                    .unwrap_or("*")
                    .to_string(),
            },
            names: strs(r.get("resourceNames")),
        })
        .collect()
}

fn labels(j: Option<&Json>) -> Vec<(String, String)> {
    crate::k8s::labels_of(j.and_then(|o| o.at(&["metadata", "labels"])))
}

/// `matchConstraints` / `matchResources` 匹配这次请求（绑定的 `matchResources` 没写 `resourceRules` 时
/// 不限资源，只按选择器缩小范围）
fn matches(
    m: &Json,
    binding: bool,
    a: &Attrs,
    ns_labels: &[(String, String)],
    obj: Option<&Json>,
    old: Option<&Json>,
) -> bool {
    let exact = m.get("matchPolicy").and_then(Json::str) == Some("Exact");
    let hit = |rs: &[ResRule]| {
        rs.iter().any(|r| {
            r.rule.matches(a, exact) && (r.names.is_empty() || r.names.iter().any(|n| *n == a.name))
        })
    };
    let rules = res_rules(m.get("resourceRules"));
    if !(hit(&rules) || (binding && rules.is_empty()))
        || hit(&res_rules(m.get("excludeResourceRules")))
    {
        return false;
    }
    let sel = |k: &str| Selector::parse(m.get(k).unwrap_or(&Json::Null)).unwrap_or_default();
    let ns_sel = sel("namespaceSelector");
    let ns_ok = if a.group.is_empty() && a.resource == "namespaces" {
        ns_sel.matches(&labels(obj.or(old)))
    } else if a.namespaced {
        ns_sel.matches(ns_labels)
    } else {
        true
    };
    if !ns_ok {
        return false;
    }
    let obj_sel = sel("objectSelector");
    obj_sel == Selector::default()
        || obj.is_some_and(|o| obj_sel.matches(&labels(Some(o))))
        || old.is_some_and(|o| obj_sel.matches(&labels(Some(o))))
}

// ------------------------------------------------------------------ 参数

/// 按 `paramKind`（apiVersion + kind）找参数对象：内置类型、自定义资源和内置的扩展资源都行。
/// 返回 (这种资源是不是带命名空间, 对象)，`ns` 为 None 时不按命名空间过滤。
fn param_objects(s: &State, api: &str, kind: &str, ns: Option<&str>) -> Option<(bool, Vec<Json>)> {
    if let Some(k) = crate::k8s_api::Kind::ALL
        .iter()
        .find(|k| k.name() == kind && k.api() == api)
    {
        let objs = crate::k8s_api::views(s, *k, ns)
            .into_iter()
            .filter_map(|v| Json::parse(&v.json).ok())
            .collect();
        return Some((k.namespaced(), objs));
    }
    let (group, version) = api.rsplit_once('/')?;
    let crd = s
        .crds
        .values()
        .chain(crate::extres::all().iter())
        .find(|c| c.group == group && c.kind == kind && c.version(version).is_some())?;
    let objs = s
        .custom
        .get(&crd.name)
        .map(|m| {
            m.iter()
                .filter(|((n, _), _)| ns.is_none_or(|x| x == n))
                .map(|(_, o)| {
                    let mut j = o.obj.clone();
                    j.set("apiVersion", Json::Str(api.to_string()));
                    j
                })
                .collect()
        })
        .unwrap_or_default();
    Some((crd.namespaced, objs))
}

// ------------------------------------------------------------------ 求值

struct Failure {
    message: String,
    reason: String,
}

fn code_of(reason: &str) -> u16 {
    match reason {
        "Forbidden" => 403,
        "Unauthorized" => 401,
        "RequestEntityTooLarge" => 413,
        _ => 422,
    }
}

fn eval(
    src: &str,
    vars: &[(String, Val)],
    authz: &dyn Fn(&cel::AuthzReq) -> Result<(bool, String), String>,
) -> Result<Val, String> {
    let p = cel::compile_with(src, VARS)?;
    let opts = cel::Opts {
        cost_limit: cel::PER_CALL_LIMIT,
        authz: Some(authz),
    };
    cel::run(&p, vars.to_vec(), &opts).map(|x| x.0)
}

/// 一个绑定（对一个参数）的结果
enum Outcome {
    Pass,
    Fail(Vec<Failure>),
    /// 配置或者求值出错（按 failurePolicy 处理）
    Error(String),
}

#[allow(clippy::too_many_arguments)]
fn run_one(
    policy: &Json,
    base: &[(String, Val)],
    param: Option<&Json>,
    authz: &dyn Fn(&cel::AuthzReq) -> Result<(bool, String), String>,
    policy_name: &str,
) -> Outcome {
    let spec = policy.get("spec").cloned().unwrap_or(Json::Null);
    let mut vars = base.to_vec();
    vars.push((
        "params".into(),
        param.map(Val::from_json).unwrap_or(Val::Null),
    ));
    // matchConditions
    for c in spec
        .get("matchConditions")
        .and_then(Json::arr)
        .unwrap_or_default()
    {
        let e = c.get("expression").and_then(Json::str).unwrap_or("true");
        let n = c.get("name").and_then(Json::str).unwrap_or("");
        match eval(e, &vars, authz) {
            Ok(Val::Bool(true)) => {}
            Ok(Val::Bool(false)) => return Outcome::Pass,
            Ok(o) => {
                return Outcome::Error(format!(
                    "matchCondition {n:?} did not evaluate to a bool (got {})",
                    o.type_name()
                ))
            }
            Err(e) => return Outcome::Error(format!("matchCondition {n:?}: {e}")),
        }
    }
    // variables：按顺序算，后面的可以用前面的
    let mut vmap: Vec<(Val, Val)> = Vec::new();
    let mut var_errs: Vec<(String, String)> = Vec::new();
    for v in spec
        .get("variables")
        .and_then(Json::arr)
        .unwrap_or_default()
    {
        let n = v.get("name").and_then(Json::str).unwrap_or("").to_string();
        let e = v.get("expression").and_then(Json::str).unwrap_or("null");
        let mut vv = vars.clone();
        vv.push(("variables".into(), Val::Map(vmap.clone())));
        match eval(e, &vv, authz) {
            Ok(x) => vmap.push((Val::Str(n), x)),
            Err(err) => var_errs.push((n, err)),
        }
    }
    vars.push(("variables".into(), Val::Map(vmap)));
    // 用到了出错的变量时报那个变量的错
    let explain = |e: String| -> String {
        for (n, ve) in &var_errs {
            if e.contains(&format!("no such key: {n}")) {
                return format!("variable {n:?} resulted in error: {ve}");
            }
        }
        e
    };
    // auditAnnotations
    for a in spec
        .get("auditAnnotations")
        .and_then(Json::arr)
        .unwrap_or_default()
    {
        let k = a.get("key").and_then(Json::str).unwrap_or("");
        let e = a
            .get("valueExpression")
            .and_then(Json::str)
            .unwrap_or("null");
        match eval(e, &vars, authz) {
            Ok(Val::Str(v)) => crate::audit::annotate(&format!("{policy_name}/{k}"), &v),
            Ok(Val::Null) => {}
            Ok(o) => {
                return Outcome::Error(format!(
                    "valueExpression of auditAnnotation {k:?} must evaluate to a string or null, got {}",
                    o.type_name()
                ))
            }
            Err(e) => return Outcome::Error(explain(e)),
        }
    }
    let mut fails = Vec::new();
    for v in spec
        .get("validations")
        .and_then(Json::arr)
        .unwrap_or_default()
    {
        let e = v.get("expression").and_then(Json::str).unwrap_or("true");
        let reason = v
            .get("reason")
            .and_then(Json::str)
            .unwrap_or("Invalid")
            .to_string();
        match eval(e, &vars, authz) {
            Ok(Val::Bool(true)) => {}
            Ok(Val::Bool(false)) => {
                let mut msg = v
                    .get("message")
                    .and_then(Json::str)
                    .map(String::from)
                    .unwrap_or_else(|| format!("failed expression: {e}"));
                if let Some(me) = v.get("messageExpression").and_then(Json::str) {
                    if let Ok(Val::Str(m)) = eval(me, &vars, authz) {
                        if !m.trim().is_empty() && !m.contains(['\n', '\r']) {
                            msg = m;
                        }
                    }
                }
                fails.push(Failure {
                    message: msg,
                    reason,
                });
            }
            Ok(o) => {
                return Outcome::Error(format!(
                    "expression '{e}' did not evaluate to a bool (got {})",
                    o.type_name()
                ))
            }
            Err(err) => {
                return Outcome::Error(format!(
                    "expression '{e}' resulted in error: {}",
                    explain(err)
                ))
            }
        }
    }
    if fails.is_empty() {
        Outcome::Pass
    } else {
        Outcome::Fail(fails)
    }
}

/// 准入：所有匹配的绑定都通过才放行。`req_json` 是 AdmissionReview 的 request（`webhook::request_json`），
/// 里面有 object / oldObject（带命名空间）。拒绝时返回给客户端的回答。
pub fn admit(req: &Req, s: &State, a: &Attrs, req_json: &str) -> Result<(), Resp> {
    let Some(bindings) = s.custom.get(BINDING) else {
        return Ok(());
    };
    let rj = Json::parse(req_json).unwrap_or(Json::Null);
    let obj = rj.get("object").filter(|x| **x != Json::Null);
    let old = rj.get("oldObject").filter(|x| **x != Json::Null);
    let ns_labels = crate::k8s_api::ns_labels(s, &a.ns);
    let ns_obj = if a.namespaced && !a.ns.is_empty() {
        let mut l = json::Obj::new();
        for (k, v) in &ns_labels {
            l = l.s(k, v);
        }
        Val::from_json(
            &Json::parse(
                &json::Obj::new()
                    .s("apiVersion", "v1")
                    .s("kind", "Namespace")
                    .raw(
                        "metadata",
                        &json::Obj::new()
                            .s("name", &a.ns)
                            .raw("labels", &l.finish())
                            .finish(),
                    )
                    .finish(),
            )
            .unwrap_or(Json::Null),
        )
    } else {
        Val::Null
    };
    let user = req.user.clone().unwrap_or_else(crate::auth::User::admin);
    let authz = |r: &cel::AuthzReq| -> Result<(bool, String), String> {
        let u = match &r.service_account {
            Some((ns, n)) => crate::auth::User {
                name: format!("system:serviceaccount:{ns}:{n}"),
                groups: vec![
                    "system:serviceaccounts".into(),
                    format!("system:serviceaccounts:{ns}"),
                    "system:authenticated".into(),
                ],
            },
            None => user.clone(),
        };
        if !r.path.is_empty() {
            let ok = u.groups.iter().any(|g| g == "system:masters");
            return Ok((ok, String::new()));
        }
        let resource = if r.subresource.is_empty() {
            r.resource.clone()
        } else {
            format!("{}/{}", r.resource, r.subresource)
        };
        let attr = crate::auth::Attr {
            verb: r.verb.clone(),
            group: r.group.clone(),
            resource,
            ns: (!r.namespace.is_empty()).then(|| r.namespace.clone()),
            name: (!r.name.is_empty()).then(|| r.name.clone()),
        };
        let ok = crate::auth::authorize(s, &u, &attr);
        Ok((
            ok,
            if ok {
                "RBAC: allowed".into()
            } else {
                String::new()
            },
        ))
    };
    let request_tmpl = cel::AuthzReq {
        group: a.group.clone(),
        resource: a.resource.clone(),
        subresource: a.sub.clone(),
        namespace: a.ns.clone(),
        name: a.name.clone(),
        ..Default::default()
    };
    let base = vec![
        (
            "object".to_string(),
            obj.map(Val::from_json).unwrap_or(Val::Null),
        ),
        (
            "oldObject".to_string(),
            old.map(Val::from_json).unwrap_or(Val::Null),
        ),
        ("request".to_string(), Val::from_json(&rj)),
        ("namespaceObject".to_string(), ns_obj),
        (
            "authorizer".to_string(),
            Val::Authz(Box::new(cel::Authz::Root {
                sa: None,
                request: Some(request_tmpl),
            })),
        ),
    ];
    let policies = s.custom.get(POLICY);
    let mut names: Vec<&(String, String)> = bindings.keys().collect();
    names.sort();
    for key in names {
        let b = &bindings[key].obj;
        let bname = &key.1;
        let bspec = b.get("spec").cloned().unwrap_or(Json::Null);
        let pname = bspec.get("policyName").and_then(Json::str).unwrap_or("");
        let Some(p) = policies.and_then(|m| m.get(&(String::new(), pname.to_string()))) else {
            continue;
        };
        let policy = &p.obj;
        let pspec = policy.get("spec").cloned().unwrap_or(Json::Null);
        let mc = pspec.get("matchConstraints").cloned().unwrap_or(Json::Null);
        if !matches(&mc, false, a, &ns_labels, obj, old) {
            continue;
        }
        if let Some(mr) = bspec.get("matchResources").filter(|x| **x != Json::Null) {
            if !matches(mr, true, a, &ns_labels, obj, old) {
                continue;
            }
        }
        let ignore = pspec.get("failurePolicy").and_then(Json::str) == Some("Ignore");
        let actions = strs(bspec.get("validationActions"));
        let prefix = format!("ValidatingAdmissionPolicy '{pname}' with binding '{bname}'");
        // 和 kube-apiserver 一样：Forbidden 的消息前面是 `<资源> "<名字>" is forbidden: `
        let deny = |code: u16, reason: &str, msg: &str| {
            let m = format!("{prefix} denied request: {msg}");
            let m = if reason == "Forbidden" {
                let res = if a.group.is_empty() {
                    a.resource.clone()
                } else {
                    format!("{}.{}", a.resource, a.group)
                };
                format!("{res} \"{}\" is forbidden: {m}", a.name)
            } else {
                m
            };
            crate::k8s_api::status_err(code, reason, &m)
        };
        // 参数
        let params: Vec<Option<Json>> = match pspec.get("paramKind").filter(|x| **x != Json::Null) {
            None => vec![None],
            Some(pk) => {
                let api = pk.get("apiVersion").and_then(Json::str).unwrap_or("");
                let kind = pk.get("kind").and_then(Json::str).unwrap_or("");
                let Some(pr) = bspec.get("paramRef").filter(|x| **x != Json::Null) else {
                    if ignore {
                        continue;
                    }
                    return Err(deny(422, "Invalid", "failed to configure binding: paramRef is required when the policy has a paramKind"));
                };
                let Some((namespaced, _)) = param_objects(s, api, kind, Some("")) else {
                    if ignore {
                        continue;
                    }
                    return Err(deny(
                        422,
                        "Invalid",
                        &format!("failed to configure policy: failed to find resource referenced by paramKind: '{api}, Kind={kind}'"),
                    ));
                };
                let pns = match pr.get("namespace").and_then(Json::str) {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ if namespaced => {
                        if a.ns.is_empty() {
                            if ignore {
                                continue;
                            }
                            return Err(deny(422, "Invalid", "failed to configure binding: cannot use namespaced paramRef in policy binding that matches cluster-scoped resources"));
                        }
                        a.ns.clone()
                    }
                    _ => String::new(),
                };
                let (_, all) = param_objects(s, api, kind, Some(&pns)).unwrap_or((false, vec![]));
                let found: Vec<Json> =
                    if let Some(n) = pr.get("name").and_then(Json::str).filter(|n| !n.is_empty()) {
                        all.into_iter()
                            .filter(|o| o.at(&["metadata", "name"]).and_then(Json::str) == Some(n))
                            .collect()
                    } else {
                        let sel = Selector::parse(pr.get("selector").unwrap_or(&Json::Null))
                            .unwrap_or_default();
                        all.into_iter()
                            .filter(|o| sel.matches(&labels(Some(o))))
                            .collect()
                    };
                if found.is_empty() {
                    if pr.get("parameterNotFoundAction").and_then(Json::str) == Some("Deny") {
                        return Err(deny(
                            403,
                            "Forbidden",
                            "failed to configure binding: no params found for policy binding with `Deny` parameterNotFoundAction",
                        ));
                    }
                    continue;
                }
                found.into_iter().map(Some).collect()
            }
        };
        for param in &params {
            match run_one(policy, &base, param.as_ref(), &authz, pname) {
                Outcome::Pass => {}
                Outcome::Error(e) => {
                    if !ignore {
                        return Err(deny(422, "Invalid", &e));
                    }
                }
                Outcome::Fail(fails) => {
                    for f in &fails {
                        if actions.iter().any(|x| x == "Warn") {
                            crate::webhook::warn(&format!(
                                "Validation failed for {prefix}: {}",
                                f.message
                            ));
                        }
                        if actions.iter().any(|x| x == "Audit") {
                            let v = json::Obj::new()
                                .s("message", &f.message)
                                .s("policy", pname)
                                .s("binding", bname)
                                .s("validationActions", &actions.join(","))
                                .finish();
                            crate::audit::annotate(
                                "validation.policy.admission.k8s.io/validation_failure",
                                &format!("[{v}]"),
                            );
                        }
                    }
                    if actions.iter().any(|x| x == "Deny") {
                        let f = &fails[0];
                        return Err(deny(code_of(&f.reason), &f.reason, &f.message));
                    }
                }
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ 对象本身的校验

fn compile_check(src: Option<&str>, at: &str, errs: &mut Vec<String>) {
    match src {
        None | Some("") => errs.push(format!("{at}: Required value")),
        Some(e) => {
            if let Err(m) = cel::compile_with(e, VARS) {
                errs.push(format!(
                    "{at}: Invalid value: {e:?}: compilation failed: {m}"
                ));
            }
        }
    }
}

fn set_default(j: &mut Json, path: &[&str], v: Json) {
    let (last, parents) = path.split_last().unwrap();
    let mut cur = j;
    for p in parents {
        if cur.get(p).is_none_or(|x| *x == Json::Null) {
            cur.set(p, Json::Obj(vec![]));
        }
        cur = cur.get_mut(p).unwrap();
    }
    if cur.get(last).is_none_or(|x| *x == Json::Null) {
        cur.set(last, v);
    }
}

fn check_match(m: Option<&Json>, at: &str, required: bool, errs: &mut Vec<String>) {
    let Some(m) = m.filter(|x| **x != Json::Null) else {
        if required {
            errs.push(format!("{at}: Required value"));
        }
        return;
    };
    let rules = m
        .get("resourceRules")
        .and_then(Json::arr)
        .unwrap_or_default();
    if required && rules.is_empty() {
        errs.push(format!("{at}.resourceRules: Required value"));
    }
    for (i, r) in rules.iter().enumerate() {
        for f in ["apiGroups", "apiVersions", "operations", "resources"] {
            if strs(r.get(f)).is_empty() {
                errs.push(format!("{at}.resourceRules[{i}].{f}: Required value"));
            }
        }
        for op in strs(r.get("operations")) {
            if !matches!(
                op.as_str(),
                "*" | "CREATE" | "UPDATE" | "DELETE" | "CONNECT"
            ) {
                errs.push(format!(
                    "{at}.resourceRules[{i}].operations: Unsupported value: {op:?}: supported values: \"*\", \"CONNECT\", \"CREATE\", \"DELETE\", \"UPDATE\""
                ));
            }
        }
    }
    if let Some(mp) = m.get("matchPolicy").and_then(Json::str) {
        if !matches!(mp, "Exact" | "Equivalent") {
            errs.push(format!(
                "{at}.matchPolicy: Unsupported value: {mp:?}: supported values: \"Equivalent\", \"Exact\""
            ));
        }
    }
    for k in ["namespaceSelector", "objectSelector"] {
        if let Some(sel) = m.get(k) {
            if let Err(e) = Selector::parse(sel) {
                errs.push(format!("{at}.{k}: Invalid value: {e}"));
            }
        }
    }
}

/// ValidatingAdmissionPolicy 写入前：默认值、必填字段、表达式能编译
pub fn check_policy(j: &mut Json) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    set_default(j, &["spec", "failurePolicy"], Json::Str("Fail".into()));
    set_default(
        j,
        &["spec", "matchConstraints", "matchPolicy"],
        Json::Str("Equivalent".into()),
    );
    for k in ["namespaceSelector", "objectSelector"] {
        set_default(j, &["spec", "matchConstraints", k], Json::Obj(vec![]));
    }
    let spec = j.get("spec").cloned().unwrap_or(Json::Null);
    if let Some(fp) = spec.get("failurePolicy").and_then(Json::str) {
        if !matches!(fp, "Fail" | "Ignore") {
            errs.push(format!(
                "spec.failurePolicy: Unsupported value: {fp:?}: supported values: \"Fail\", \"Ignore\""
            ));
        }
    }
    check_match(
        spec.get("matchConstraints"),
        "spec.matchConstraints",
        true,
        &mut errs,
    );
    if let Some(pk) = spec.get("paramKind").filter(|x| **x != Json::Null) {
        for f in ["apiVersion", "kind"] {
            if pk.get(f).and_then(Json::str).is_none_or(str::is_empty) {
                errs.push(format!("spec.paramKind.{f}: Required value"));
            }
        }
    }
    let vals = spec
        .get("validations")
        .and_then(Json::arr)
        .unwrap_or_default();
    let audits = spec
        .get("auditAnnotations")
        .and_then(Json::arr)
        .unwrap_or_default();
    if vals.is_empty() && audits.is_empty() {
        errs.push("spec.validations: Required value: validations or auditAnnotations must contain at least one item".into());
    }
    for (i, v) in vals.iter().enumerate() {
        compile_check(
            v.get("expression").and_then(Json::str),
            &format!("spec.validations[{i}].expression"),
            &mut errs,
        );
        if let Some(me) = v.get("messageExpression").and_then(Json::str) {
            compile_check(
                Some(me),
                &format!("spec.validations[{i}].messageExpression"),
                &mut errs,
            );
        }
        if let Some(r) = v.get("reason").and_then(Json::str) {
            if !matches!(
                r,
                "Unauthorized" | "Forbidden" | "Invalid" | "RequestEntityTooLarge"
            ) {
                errs.push(format!(
                    "spec.validations[{i}].reason: Unsupported value: {r:?}: supported values: \"Forbidden\", \"Invalid\", \"RequestEntityTooLarge\", \"Unauthorized\""
                ));
            }
        }
    }
    for (i, a) in audits.iter().enumerate() {
        if a.get("key").and_then(Json::str).is_none_or(str::is_empty) {
            errs.push(format!("spec.auditAnnotations[{i}].key: Required value"));
        }
        compile_check(
            a.get("valueExpression").and_then(Json::str),
            &format!("spec.auditAnnotations[{i}].valueExpression"),
            &mut errs,
        );
    }
    let mut names = Vec::new();
    for (i, c) in spec
        .get("matchConditions")
        .and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let n = c.get("name").and_then(Json::str).unwrap_or("");
        if n.is_empty() {
            errs.push(format!("spec.matchConditions[{i}].name: Required value"));
        } else if names.contains(&n) {
            errs.push(format!(
                "spec.matchConditions[{i}].name: Duplicate value: {n:?}"
            ));
        }
        names.push(n);
        compile_check(
            c.get("expression").and_then(Json::str),
            &format!("spec.matchConditions[{i}].expression"),
            &mut errs,
        );
    }
    let mut vnames = Vec::new();
    for (i, v) in spec
        .get("variables")
        .and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let n = v.get("name").and_then(Json::str).unwrap_or("");
        let ident = n
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ident {
            errs.push(format!("spec.variables[{i}].name: Invalid value: {n:?}: name is not a valid CEL identifier"));
        } else if vnames.contains(&n) {
            errs.push(format!("spec.variables[{i}].name: Duplicate value: {n:?}"));
        }
        vnames.push(n);
        compile_check(
            v.get("expression").and_then(Json::str),
            &format!("spec.variables[{i}].expression"),
            &mut errs,
        );
    }
    errs.is_empty().then_some(()).ok_or(errs)
}

/// ValidatingAdmissionPolicyBinding 写入前
pub fn check_binding(j: &mut Json) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    if j.at(&["spec", "matchResources"])
        .is_some_and(|x| *x != Json::Null)
    {
        set_default(
            j,
            &["spec", "matchResources", "matchPolicy"],
            Json::Str("Equivalent".into()),
        );
        for k in ["namespaceSelector", "objectSelector"] {
            set_default(j, &["spec", "matchResources", k], Json::Obj(vec![]));
        }
    }
    let spec = j.get("spec").cloned().unwrap_or(Json::Null);
    if spec
        .get("policyName")
        .and_then(Json::str)
        .is_none_or(str::is_empty)
    {
        errs.push("spec.policyName: Required value".into());
    }
    let acts = strs(spec.get("validationActions"));
    if acts.is_empty() {
        errs.push(
            "spec.validationActions: Required value: at least one validation action is required"
                .into(),
        );
    }
    for (i, a) in acts.iter().enumerate() {
        if !matches!(a.as_str(), "Deny" | "Warn" | "Audit") {
            errs.push(format!(
                "spec.validationActions[{i}]: Unsupported value: {a:?}: supported values: \"Audit\", \"Deny\", \"Warn\""
            ));
        } else if acts[..i].contains(a) {
            errs.push(format!(
                "spec.validationActions[{i}]: Duplicate value: {a:?}"
            ));
        }
    }
    if acts.iter().any(|a| a == "Deny") && acts.iter().any(|a| a == "Warn") {
        errs.push("spec.validationActions: Invalid value: [\"Deny\",\"Warn\"]: must not contain both Deny and Warn (repeating the same validation failure information in the API response and headers serves no purpose)".into());
    }
    if let Some(pr) = spec.get("paramRef").filter(|x| **x != Json::Null) {
        let has_name = pr
            .get("name")
            .and_then(Json::str)
            .is_some_and(|n| !n.is_empty());
        let has_sel = pr.get("selector").is_some_and(|x| *x != Json::Null);
        if has_name == has_sel {
            errs.push(
                "spec.paramRef: Invalid value: one of name or selector must be specified".into(),
            );
        }
        match pr.get("parameterNotFoundAction").and_then(Json::str) {
            Some("Allow" | "Deny") => {}
            None => errs.push("spec.paramRef.parameterNotFoundAction: Required value".into()),
            Some(o) => errs.push(format!(
                "spec.paramRef.parameterNotFoundAction: Unsupported value: {o:?}: supported values: \"Allow\", \"Deny\""
            )),
        }
        if let Some(sel) = pr.get("selector") {
            if let Err(e) = Selector::parse(sel) {
                errs.push(format!("spec.paramRef.selector: Invalid value: {e}"));
            }
        }
    }
    check_match(
        spec.get("matchResources"),
        "spec.matchResources",
        false,
        &mut errs,
    );
    errs.is_empty().then_some(()).ok_or(errs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_and_binding_checks() {
        let mut p = Json::parse(
            r#"{"spec":{"matchConstraints":{"resourceRules":[{"apiGroups":["apps"],"apiVersions":["v1"],"operations":["CREATE","UPDATE"],"resources":["deployments"]}]},
              "validations":[{"expression":"object.spec.replicas <= 5"}]}}"#,
        )
        .unwrap();
        check_policy(&mut p).unwrap();
        assert_eq!(
            p.at(&["spec", "failurePolicy"]).and_then(Json::str),
            Some("Fail")
        );
        let mut bad = Json::parse(r#"{"spec":{"matchConstraints":{"resourceRules":[]},"validations":[{"expression":"object.spec.("}]}}"#).unwrap();
        let e = check_policy(&mut bad).unwrap_err();
        assert!(e.iter().any(|x| x.contains("compilation failed")), "{e:?}");
        assert!(
            e.iter().any(|x| x.contains("resourceRules: Required")),
            "{e:?}"
        );
        let mut b =
            Json::parse(r#"{"spec":{"policyName":"p","validationActions":["Deny","Warn"]}}"#)
                .unwrap();
        assert!(check_binding(&mut b).unwrap_err()[0].contains("both Deny and Warn"));
        let mut b = Json::parse(
            r#"{"spec":{"policyName":"p","validationActions":["Deny"],"paramRef":{"name":"x"}}}"#,
        )
        .unwrap();
        assert!(check_binding(&mut b).unwrap_err()[0].contains("parameterNotFoundAction"));
    }

    fn call(st: &crate::Shared, method: &str, path: &str, body: &str) -> Resp {
        let r = Req {
            method: method.into(),
            path: path.into(),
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
    fn policies_with_params_in_process() {
        let st = crate::new_state();
        let base = "/apis/admissionregistration.k8s.io/v1";
        let pol = r#"{"apiVersion":"admissionregistration.k8s.io/v1","kind":"ValidatingAdmissionPolicy",
          "metadata":{"name":"max-keys"},
          "spec":{"paramKind":{"apiVersion":"v1","kind":"ConfigMap"},
            "matchConstraints":{"resourceRules":[{"apiGroups":[""],"apiVersions":["v1"],"operations":["CREATE","UPDATE"],"resources":["configmaps"]}]},
            "matchConditions":[{"name":"not-params","expression":"!object.metadata.name.startsWith('limits')"}],
            "variables":[{"name":"n","expression":"size(object.data)"}],
            "validations":[{"expression":"variables.n <= int(params.data.max)","messageExpression":"'too many keys: ' + string(variables.n)","reason":"Forbidden"},
                           {"expression":"authorizer.group('').resource('secrets').namespace(object.metadata.namespace).check('get').allowed()"}],
            "auditAnnotations":[{"key":"keys","valueExpression":"string(variables.n)"}]}}"#;
        let r = call(
            &st,
            "POST",
            &format!("{base}/validatingadmissionpolicies"),
            pol,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let bind = r#"{"apiVersion":"admissionregistration.k8s.io/v1","kind":"ValidatingAdmissionPolicyBinding",
          "metadata":{"name":"max-keys-b"},
          "spec":{"policyName":"max-keys","validationActions":["Deny"],
            "paramRef":{"name":"limits","parameterNotFoundAction":"Deny"},
            "matchResources":{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"default"}}}}}"#;
        let cm = |name: &str, n: usize| {
            let data: Vec<String> = (0..n).map(|i| format!(r#""k{i}":"v""#)).collect();
            format!(
                r#"{{"apiVersion":"v1","kind":"ConfigMap","metadata":{{"name":"{name}"}},"data":{{{}}}}}"#,
                data.join(",")
            )
        };
        let cms = "/api/v1/namespaces/default/configmaps";
        let _ = call(&st, "GET", cms, "");
        // 参数对象本身被 matchConditions 排除
        let r = call(
            &st,
            "POST",
            cms,
            &cm("limits", 0).replace(r#""data":{}"#, r#""data":{"max":"2"}"#),
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let r = call(
            &st,
            "POST",
            &format!("{base}/validatingadmissionpolicybindings"),
            bind,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        // 没有参数对象：parameterNotFoundAction Deny
        let bp = format!("{base}/validatingadmissionpolicybindings/max-keys-b");
        assert_eq!(
            call(
                &st,
                "PATCH",
                &bp,
                r#"{"spec":{"paramRef":{"name":"missing"}}}"#
            )
            .code,
            200
        );
        let r = call(&st, "POST", cms, &cm("a", 1));
        assert_eq!(r.code, 403, "{}", r.body);
        assert!(r.body.contains("no params found"), "{}", r.body);
        assert_eq!(
            call(
                &st,
                "PATCH",
                &bp,
                r#"{"spec":{"paramRef":{"name":"limits"}}}"#
            )
            .code,
            200
        );
        assert_eq!(call(&st, "POST", cms, &cm("ok", 2)).code, 201);
        let r = call(&st, "POST", cms, &cm("big", 3));
        assert_eq!(r.code, 403, "{}", r.body);
        assert!(
            r.body.contains("ValidatingAdmissionPolicy 'max-keys' with binding 'max-keys-b' denied request: too many keys: 3"),
            "{}",
            r.body
        );
        // 别的命名空间不匹配绑定的 matchResources
        assert_eq!(
            call(
                &st,
                "POST",
                "/api/v1/namespaces/other/configmaps",
                &cm("big", 3)
            )
            .code,
            201
        );
        // 更新也查
        let r = call(&st, "PUT", &format!("{cms}/ok"), &cm("ok", 5));
        assert_eq!(r.code, 403, "{}", r.body);
        // 换成 Warn：放行，回警告
        let r = call(
            &st,
            "PATCH",
            &format!("{base}/validatingadmissionpolicybindings/max-keys-b"),
            r#"{"spec":{"validationActions":["Warn"]}}"#,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        crate::webhook::take_warnings();
        assert_eq!(call(&st, "POST", cms, &cm("big", 3)).code, 201);
        let w = crate::webhook::take_warnings();
        assert!(w.iter().any(|x| x.contains("Validation failed for ValidatingAdmissionPolicy 'max-keys' with binding 'max-keys-b': too many keys: 3")), "{w:?}");
        // 表达式出错：failurePolicy Fail 拒绝
        let r = call(
            &st,
            "PATCH",
            &format!("{base}/validatingadmissionpolicybindings/max-keys-b"),
            r#"{"spec":{"validationActions":["Deny"]}}"#,
        );
        assert_eq!(r.code, 200);
        let r = call(
            &st,
            "PUT",
            &format!("{cms}/limits"),
            &cm("limits", 0).replace(r#""data":{}"#, r#""data":{"max":"x"}"#),
        );
        assert_eq!(r.code, 200, "{}", r.body);
        let r = call(&st, "POST", cms, &cm("e", 1));
        assert_eq!(r.code, 422, "{}", r.body);
        assert!(r.body.contains("resulted in error"), "{}", r.body);
        // 编译不了的策略被拒绝
        let r = call(
            &st,
            "POST",
            &format!("{base}/validatingadmissionpolicies"),
            &pol.replace("max-keys", "bad")
                .replace("variables.n <=", "variables.n <= <"),
        );
        assert_eq!(r.code, 422, "{}", r.body);
    }
}
