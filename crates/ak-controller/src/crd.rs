//! CustomResourceDefinition（apiextensions.k8s.io/v1）和自定义资源。
//!
//! 建一个 CRD 之后，`/apis/<group>/<version>/[namespaces/<ns>/]<plural>` 就能用了：发现文档、
//! list / get / watch / create / PUT / PATCH（merge patch 和 JSON patch，和 k8s 一样不接受
//! strategic merge patch）/ delete，`kubectl get` 的表格按 `additionalPrinterColumns` 出列，
//! OpenAPI v3 文档里有它的 schema（`kubectl explain` 能用）。
//!
//! 写入时按版本的 `openAPIV3Schema` 处理对象（和 k8s 的结构化 schema 一样）：
//! - 剪掉 schema 里没有的字段（`x-kubernetes-preserve-unknown-fields: true` 的地方保留）；
//!   `fieldValidation=Strict`（kubectl 默认）时不剪，直接报 unknown field；
//! - 补上 `default`；
//! - 校验 `type`、`required`、`enum`、`minimum` / `maximum`、`minLength` / `maxLength`、
//!   `minItems` / `maxItems`、`nullable`、`x-kubernetes-int-or-string`（`pattern` 和 `format` 不查）。
//!
//! `subresources.status`：主资源的写入不改 `status`，`/status` 只改 `status`；
//! `subresources.scale`：`/scale` 读写 `specReplicasPath`（kubectl scale 用）。
//! 多个版本都 served 时按同一份数据提供（相当于 `conversion: None`，只换 apiVersion）。
//! 删掉 CRD 会删掉它的所有对象；删命名空间会删掉里面的自定义资源。
use crate::api::{Req, Resp};
use crate::json::{self, merge_patch, Json, Obj};
use crate::k8s_api::{status_err, FieldSel, Selector, View};
use crate::state::{unix_now, State};
use crate::Shared;
use std::collections::BTreeMap;
use std::io::Write;

pub const GROUP: &str = "apiextensions.k8s.io";

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub ty: String,
    pub path: String,
    pub description: String,
    pub priority: u64,
}

#[derive(Debug, Clone)]
pub struct Version {
    pub name: String,
    pub served: bool,
    pub storage: bool,
    pub schema: Option<Json>,
    pub status: bool,
    /// (specReplicasPath, statusReplicasPath)
    pub scale: Option<(String, String)>,
    pub columns: Vec<Column>,
    /// scale 子资源的 labelSelectorPath（HPA 按它选 Pod）
    pub scale_selector: Option<String>,
    /// `selectableFields` 的字段（`spec.color` 这样，去掉开头的点）：字段选择器除了 metadata.name /
    /// metadata.namespace 只认这些
    pub selectable: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Crd {
    pub name: String,
    /// metadata.uid（创建时分配的随机 UUID，见 `uid.rs`）
    pub uid: String,
    pub created: u64,
    pub labels: Vec<(String, String)>,
    pub group: String,
    pub kind: String,
    pub list_kind: String,
    pub plural: String,
    pub singular: String,
    pub short: Vec<String>,
    pub categories: Vec<String>,
    pub namespaced: bool,
    pub versions: Vec<Version>,
    /// 原样保存的 spec（输出和持久化用）
    pub spec: String,
    /// `spec.conversion` 是 Webhook 时的配置（见 `conversion.rs`）
    pub conversion: Option<crate::conversion::Webhook>,
}

/// 一个自定义资源对象：完整的 JSON（`metadata` 里的 resourceVersion 输出时再算）。
#[derive(Debug, Clone)]
pub struct CustomObj {
    pub obj: Json,
    pub created: u64,
    /// metadata.uid（创建时分配的随机 UUID，见 `uid.rs`）
    pub uid: String,
    pub generation: u64,
    /// metadata.managedFields（见 `ssa.rs`；自定义资源的列表都是 atomic）
    pub managed: Vec<crate::ssa::Entry>,
}

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

fn dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// 内置的组不能被 CRD 占用。
fn builtin_group(g: &str) -> bool {
    g.is_empty()
        || g == GROUP
        || crate::k8s_api::Kind::ALL.iter().any(|k| k.group() == g)
        || g.ends_with(".k8s.io") && g != "ak.agent"
        || g == "ak.agent"
}

impl Crd {
    pub fn parse(j: &Json, uid: String, created: u64) -> Result<Crd, String> {
        Crd::parse_inner(j, uid, created, false)
    }

    /// 内置的扩展资源（`extres.rs`）：组是内置的组，不走用户 CRD 的组名检查。
    pub(crate) fn parse_builtin(j: &Json, uid: String, created: u64) -> Result<Crd, String> {
        Crd::parse_inner(j, uid, created, true)
    }

    fn parse_inner(j: &Json, uid: String, created: u64, builtin: bool) -> Result<Crd, String> {
        let name = j
            .at(&["metadata", "name"])
            .and_then(Json::str)
            .ok_or("metadata.name is required")?
            .to_string();
        let labels = j
            .at(&["metadata", "labels"])
            .and_then(Json::obj)
            .unwrap_or_default()
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
            .collect();
        let spec = j.get("spec").ok_or("spec is required")?;
        let group = spec
            .get("group")
            .and_then(Json::str)
            .ok_or("spec.group is required")?
            .to_string();
        // 内置的扩展资源可以在没有点的内置组里（autoscaling）
        if (!builtin && !group.contains('.')) || !group.split('.').all(dns_label) {
            return Err(format!(
                "spec.group: Invalid value: {group:?}: should be a domain with at least one dot"
            ));
        }
        if builtin_group(&group) && !builtin {
            return Err(format!(
                "spec.group: Invalid value: {group:?}: is a built-in API group"
            ));
        }
        let names = spec.get("names").ok_or("spec.names is required")?;
        let g = |k: &str| names.get(k).and_then(Json::str).map(String::from);
        let plural = g("plural").ok_or("spec.names.plural is required")?;
        let kind = g("kind").ok_or("spec.names.kind is required")?;
        if !dns_label(&plural) {
            return Err(format!(
                "spec.names.plural: Invalid value: {plural:?}: must be lowercase"
            ));
        }
        if !kind.starts_with(|c: char| c.is_ascii_uppercase())
            || !kind.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(format!(
                "spec.names.kind: Invalid value: {kind:?}: must be a CamelCase name"
            ));
        }
        if name != format!("{plural}.{group}") {
            return Err(format!(
                "metadata.name: Invalid value: {name:?}: must be spec.names.plural+\".\"+spec.group"
            ));
        }
        let singular = g("singular").unwrap_or_else(|| kind.to_ascii_lowercase());
        let list_kind = g("listKind").unwrap_or_else(|| format!("{kind}List"));
        let namespaced = match spec.get("scope").and_then(Json::str) {
            Some("Namespaced") => true,
            Some("Cluster") => false,
            Some(o) => {
                return Err(format!(
                    "spec.scope: Unsupported value: {o:?}: supported values: \"Cluster\", \"Namespaced\""
                ))
            }
            None => return Err("spec.scope is required".into()),
        };
        let mut versions = Vec::new();
        for (i, v) in spec
            .get("versions")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let vname = v
                .get("name")
                .and_then(Json::str)
                .ok_or(format!("spec.versions[{i}].name is required"))?
                .to_string();
            if !dns_label(&vname) {
                return Err(format!("spec.versions[{i}].name {vname:?} is not valid"));
            }
            let schema = v.at(&["schema", "openAPIV3Schema"]).cloned();
            if let Some(sch) = &schema {
                let p = format!("spec.versions[{i}].schema.openAPIV3Schema");
                check_schema(sch, &p)?;
                check_rules(sch, &p)?;
            }
            let sub = v.get("subresources");
            let scale = sub.and_then(|s| s.get("scale")).map(|s| {
                (
                    s.get("specReplicasPath")
                        .and_then(Json::str)
                        .unwrap_or(".spec.replicas")
                        .to_string(),
                    s.get("statusReplicasPath")
                        .and_then(Json::str)
                        .unwrap_or(".status.replicas")
                        .to_string(),
                )
            });
            let columns = v
                .get("additionalPrinterColumns")
                .and_then(Json::arr)
                .unwrap_or_default()
                .iter()
                .map(|c| {
                    let g = |k: &str| c.get(k).and_then(Json::str).unwrap_or("").to_string();
                    Column {
                        name: g("name"),
                        ty: g("type"),
                        path: g("jsonPath"),
                        description: g("description"),
                        priority: c.get("priority").and_then(Json::u64).unwrap_or(0),
                    }
                })
                .collect();
            let scale_selector = sub
                .and_then(|s| s.at(&["scale", "labelSelectorPath"]))
                .and_then(Json::str)
                .map(String::from);
            let selectable = selectable_fields(v, schema.as_ref(), i)?;
            versions.push(Version {
                selectable,
                scale_selector,
                name: vname,
                served: v.get("served").and_then(Json::bool).unwrap_or(false),
                storage: v.get("storage").and_then(Json::bool).unwrap_or(false),
                schema,
                status: sub.and_then(|s| s.get("status")).is_some(),
                scale,
                columns,
            });
        }
        if versions.is_empty() {
            return Err("spec.versions: Invalid value: must have at least one version".into());
        }
        if versions.iter().filter(|v| v.storage).count() != 1 {
            return Err("spec.versions: Invalid value: must have exactly one version marked as storage version".into());
        }
        for v in &versions {
            if v.schema.is_none() {
                return Err(format!(
                    "spec.versions[{}].schema.openAPIV3Schema: Required value: schemas are required",
                    v.name
                ));
            }
        }
        let conversion = crate::conversion::parse(spec)?;
        Ok(Crd {
            conversion,
            name,
            uid,
            created,
            labels,
            group,
            kind,
            list_kind,
            plural,
            singular,
            short: strs(names.get("shortNames")),
            categories: strs(names.get("categories")),
            namespaced,
            versions,
            spec: spec.to_string(),
        })
    }

    pub fn version(&self, v: &str) -> Option<&Version> {
        self.versions.iter().find(|x| x.name == v && x.served)
    }

    pub fn to_json(&self) -> String {
        let accepted = Obj::new()
            .s("kind", &self.kind)
            .s("listKind", &self.list_kind)
            .s("plural", &self.plural)
            .s("singular", &self.singular)
            .raw("shortNames", &json::str_arr(&self.short))
            .raw("categories", &json::str_arr(&self.categories))
            .finish();
        let ts = crate::k8s::rfc3339(self.created);
        let cond = |t: &str, reason: &str, msg: &str| {
            Obj::new()
                .s("type", t)
                .s("status", "True")
                .s("reason", reason)
                .s("message", msg)
                .s("lastTransitionTime", &ts)
                .finish()
        };
        let stored: Vec<String> = self
            .versions
            .iter()
            .filter(|v| v.storage)
            .map(|v| v.name.clone())
            .collect();
        let mut labels = Obj::new();
        for (k, v) in &self.labels {
            labels = labels.s(k, v);
        }
        Obj::new()
            .s("apiVersion", "apiextensions.k8s.io/v1")
            .s("kind", "CustomResourceDefinition")
            .raw(
                "metadata",
                &Obj::new()
                    .s("name", &self.name)
                    .s("uid", &self.uid)
                    .s("resourceVersion", "0")
                    .n("generation", 1)
                    .s("creationTimestamp", &ts)
                    .raw("labels", &labels.finish())
                    .finish(),
            )
            .raw("spec", &self.spec)
            .raw(
                "status",
                &Obj::new()
                    .raw(
                        "conditions",
                        &json::arr([
                            cond("NamesAccepted", "NoConflicts", "no conflicts found"),
                            cond(
                                "Established",
                                "InitialNamesAccepted",
                                "the initial names have been accepted",
                            ),
                        ]),
                    )
                    .raw("acceptedNames", &accepted)
                    .raw("storedVersions", &json::str_arr(&stored))
                    .finish(),
            )
            .finish()
    }
}

// ------------------------------------------------------------------ 路径

/// 自定义资源的请求目标。
#[derive(Debug, PartialEq)]
pub struct Target {
    pub group: String,
    pub version: String,
    pub ns: Option<String>,
    pub plural: String,
    pub name: Option<String>,
    pub sub: Option<String>,
}

/// `/apis/<g>/<v>/[namespaces/<ns>/]<plural>[/<name>[/<sub>]]`（不查状态，RBAC 也用它）。
pub fn parse_path(path: &str) -> Option<Target> {
    let segs: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let ["apis", group, version, rest @ ..] = segs.as_slice() else {
        return None;
    };
    let (ns, rest) = match rest {
        ["namespaces", ns, plural, more @ ..] => (Some(ns.to_string()), {
            let mut v = vec![*plural];
            v.extend_from_slice(more);
            v
        }),
        r => (None, r.to_vec()),
    };
    let (plural, name, sub) = match rest.as_slice() {
        [p] => (p, None, None),
        [p, n] => (p, Some(n.to_string()), None),
        [p, n, s] => (p, Some(n.to_string()), Some(s.to_string())),
        _ => return None,
    };
    Some(Target {
        group: group.to_string(),
        version: version.to_string(),
        ns,
        plural: plural.to_string(),
        name,
        sub,
    })
}

fn find<'a>(s: &'a State, group: &str, plural: &str) -> Option<&'a Crd> {
    let name = format!("{plural}.{group}");
    s.crds.get(&name).or_else(|| crate::extres::find(&name))
}

/// 按组和复数名找 CRD（k8s_api.rs 用）
pub fn by_group_plural<'a>(s: &'a State, group: &str, plural: &str) -> Option<&'a Crd> {
    find(s, group, plural)
}

/// 按名字找 CRD，包括内置的扩展资源（`extres.rs`）。
pub fn by_name<'a>(s: &'a State, name: &str) -> Option<&'a Crd> {
    s.crds.get(name).or_else(|| crate::extres::find(name))
}

// ------------------------------------------------------------------ schema

struct Check<'a> {
    strict: bool,
    unknown: &'a mut Vec<String>,
    errs: &'a mut Vec<String>,
    /// 这次写入还剩下的 CEL 实际代价（apiserver 的 RuntimeCELCostBudget，一个对象 10,000,000）
    budget: u64,
    /// 代价用完了，后面的规则不再跑
    out_of_budget: bool,
}

/// 一个对象所有规则的实际代价总和上限（和 Kubernetes 一样）
const RUNTIME_BUDGET: u64 = 10_000_000;

/// 根上的 `self.metadata` 只有 name 和 generateName（和 Kubernetes 一样）
fn root_view(v: &Json) -> Json {
    let mut v = v.clone();
    if let Some(m) = v.get("metadata").cloned() {
        let mut keep = Json::Obj(vec![]);
        for k in ["name", "generateName"] {
            if let Some(x) = m.get(k) {
                keep.set(k, x.clone());
            }
        }
        v.set("metadata", keep);
    }
    v
}

/// 根 schema 的形状加上 apiVersion / kind / metadata
fn root_shape(sch: &Json) -> crate::cel::Shape {
    use crate::cel::Shape;
    let mut s = Shape::of(sch);
    if let Shape::Obj(props, _) = &mut s {
        for (k, v) in [
            ("apiVersion", Shape::Str(253)),
            ("kind", Shape::Str(63)),
            (
                "metadata",
                Shape::Obj(
                    vec![
                        ("name".into(), Shape::Str(253)),
                        ("generateName".into(), Shape::Str(253)),
                    ],
                    None,
                ),
            ),
        ] {
            if !props.iter().any(|(x, _)| x == k) {
                props.push((k.to_string(), v));
            }
        }
    }
    s
}

/// `x-kubernetes-validations`：每条规则在它所在的 schema 位置求值，`self` 是那里的值（按 schema 的类型，
/// `date-time` 是 timestamp……），`oldSelf` 是旧对象里对应的值（列表只有 `x-kubernetes-list-type: map`
/// 的元素按键对应）。没有旧值时转换规则不检查，`optionalOldSelf: true` 的照样检查、`oldSelf` 是
/// `optional.none()`。`messageExpression` 算出消息，`reason` 决定错误的类型，`fieldPath` 是相对的路径。
fn run_rules(v: &Json, sch: &Json, path: &str, old: Option<&Json>, c: &mut Check<'_>) {
    use crate::cel::{self, Val};
    let Some(rules) = sch.get("x-kubernetes-validations").and_then(Json::arr) else {
        return;
    };
    let at = if path.is_empty() { "<root>" } else { path };
    let (this, old) = if path.is_empty() {
        (root_view(v), old.map(root_view))
    } else {
        (v.clone(), old.cloned())
    };
    let self_v = Val::from_json_schema(&this, Some(sch));
    let old_v = old.as_ref().map(|o| Val::from_json_schema(o, Some(sch)));
    for r in rules {
        if c.out_of_budget {
            return;
        }
        let Some(src) = r.get("rule").and_then(Json::str) else {
            continue;
        };
        let p = match cel::compile(src) {
            Ok(p) => p,
            Err(e) => {
                c.errs.push(format!(
                    "{at}: Invalid value: {src:?}: compilation failed: {e}"
                ));
                continue;
            }
        };
        let optional_old = r.get("optionalOldSelf").and_then(Json::bool) == Some(true);
        // 转换规则：没有旧值（新建、或者这个字段是新加的）时不检查
        if p.uses_old && old_v.is_none() && !optional_old {
            continue;
        }
        let old_val = if optional_old {
            Some(Val::Optional(old_v.clone().map(Box::new)))
        } else {
            old_v.clone()
        };
        let field = match r.get("fieldPath").and_then(Json::str) {
            Some(fp) => format!("{}{fp}", if path.is_empty() { "" } else { path }),
            None => at.to_string(),
        };
        let field = field.trim_start_matches('.').to_string();
        let mut vars = vec![("self".to_string(), self_v.clone())];
        if let Some(o) = &old_val {
            vars.push(("oldSelf".into(), o.clone()));
        }
        let opts = cel::Opts {
            cost_limit: cel::PER_CALL_LIMIT.min(c.budget),
            authz: None,
        };
        let ty = type_name(v);
        let res = cel::run(&p, vars.clone(), &opts);
        let res = match res {
            Ok((val, cost)) => {
                c.budget = c.budget.saturating_sub(cost);
                Ok(val)
            }
            Err(e) if e == cel::COST_EXCEEDED => {
                if c.budget < cel::PER_CALL_LIMIT {
                    c.out_of_budget = true;
                    c.errs.push(format!(
                        "{field}: Invalid value: \"{ty}\": validation failed due to running out of cost budget, no further validation rules will be run"
                    ));
                } else {
                    c.errs.push(format!(
                        "{field}: Invalid value: \"{ty}\": call cost exceeds limit for rule: {src}"
                    ));
                }
                continue;
            }
            Err(e) => Err(e),
        };
        match res {
            Ok(Val::Bool(true)) => {}
            Ok(Val::Bool(false)) => {
                let fallback = r
                    .get("message")
                    .and_then(Json::str)
                    .map(String::from)
                    .unwrap_or(format!("failed rule: {src}"));
                let mut msg = fallback.clone();
                if let Some(me) = r.get("messageExpression").and_then(Json::str) {
                    // messageExpression 出错、不是字符串、为空或者有换行时用 message（和 Kubernetes 一样）
                    if let Ok(mp) = cel::compile(me) {
                        let opts = cel::Opts {
                            cost_limit: cel::PER_CALL_LIMIT.min(c.budget),
                            authz: None,
                        };
                        if let Ok((Val::Str(m), cost)) = cel::run(&mp, vars, &opts) {
                            c.budget = c.budget.saturating_sub(cost);
                            if !m.trim().is_empty() && !m.contains(['\n', '\r']) {
                                msg = m;
                            }
                        }
                    }
                }
                let e = match r.get("reason").and_then(Json::str) {
                    Some("FieldValueForbidden") => format!("{field}: Forbidden: {msg}"),
                    Some("FieldValueRequired") => format!("{field}: Required value: {msg}"),
                    Some("FieldValueDuplicate") => format!("{field}: Duplicate value: \"{ty}\""),
                    _ => format!("{field}: Invalid value: \"{ty}\": {msg}"),
                };
                c.errs.push(e);
            }
            Ok(o) => c.errs.push(format!(
                "{field}: Invalid value: \"{ty}\": rule evaluation error: {src}: rule did not evaluate to a bool (got {})",
                o.type_name()
            )),
            Err(e) => c.errs.push(format!(
                "{field}: Invalid value: \"{ty}\": rule evaluation error: {src}: {e}"
            )),
        }
    }
}

/// 列表 `x-kubernetes-list-type: map` 的元素：按键在旧列表里找对应的元素
fn old_item<'a>(sch: &Json, old: Option<&'a Json>, e: &Json) -> Option<&'a Json> {
    if sch.get("x-kubernetes-list-type").and_then(Json::str) != Some("map") {
        return None;
    }
    let keys = strs(sch.get("x-kubernetes-list-map-keys"));
    old?.arr()?
        .iter()
        .find(|o| keys.iter().all(|k| o.get(k) == e.get(k)))
}

/// CRD 的规则本身：能编译，按 schema 静态检查字段和类型，`reason` 合法，转换规则只能在能对应上旧值的
/// 位置（所有上层的列表都是 `x-kubernetes-list-type: map`），估算的代价不超过每条和整个 CRD 的上限
/// （和 apiserver 的 StaticEstimatedCostLimit / StaticEstimatedCRDCostLimit 一样）。
fn check_rules(sch: &Json, path: &str) -> Result<(), String> {
    let mut total = 0f64;
    check_rules_at(sch, path, true, true, 1.0, &mut total)?;
    if total > crate::cel::CRD_COST_LIMIT as f64 {
        return Err(format!(
            "{path}: Forbidden: x-kubernetes-validations estimated rule cost total for entire OpenAPIv3 schema exceeds budget by factor of {:.1}x (try simplifying the rule, or adding maxItems, maxProperties, and maxLength where arrays, maps, and strings are declared)",
            total / crate::cel::CRD_COST_LIMIT as f64
        ));
    }
    Ok(())
}

fn check_rules_at(
    sch: &Json,
    path: &str,
    root: bool,
    correlatable: bool,
    card: f64,
    total: &mut f64,
) -> Result<(), String> {
    use crate::cel::{self, Shape};
    let rules = sch
        .get("x-kubernetes-validations")
        .and_then(Json::arr)
        .unwrap_or_default();
    if !rules.is_empty() {
        let shape = if root {
            root_shape(sch)
        } else {
            Shape::of(sch)
        };
        for (i, r) in rules.iter().enumerate() {
            let rp = format!("{path}.x-kubernetes-validations[{i}]");
            let src = r
                .get("rule")
                .and_then(Json::str)
                .ok_or(format!("{rp}.rule: Required value"))?;
            let optional_old = r.get("optionalOldSelf").and_then(Json::bool) == Some(true);
            let old_shape = if optional_old {
                Shape::Dyn
            } else {
                shape.clone()
            };
            let vars = [("self", shape.clone()), ("oldSelf", old_shape)];
            let p = cel::compile(src).map_err(|e| {
                format!("{rp}.rule: Invalid value: {src:?}: compilation failed: {e}")
            })?;
            let cost = cel::estimate(&p, &vars).map_err(|e| {
                format!("{rp}.rule: Invalid value: {src:?}: compilation failed: {e}")
            })?;
            if cost > cel::RULE_COST_LIMIT {
                return Err(format!(
                    "{rp}.rule: Forbidden: {}",
                    cel::over_budget(cost, cel::RULE_COST_LIMIT)
                ));
            }
            *total += cost as f64 * card;
            if p.uses_old && !correlatable {
                return Err(format!(
                    "{rp}.rule: Forbidden: oldSelf cannot be used on the uncorrelatable portion of the schema within {path}"
                ));
            }
            if optional_old && !p.uses_old {
                return Err(format!(
                    "{rp}.optionalOldSelf: Forbidden: may not be set if oldSelf is not referenced in rule"
                ));
            }
            if let Some(me) = r.get("messageExpression").and_then(Json::str) {
                if r.get("message")
                    .and_then(Json::str)
                    .is_some_and(|m| m.contains('\n'))
                {
                    return Err(format!(
                        "{rp}.message: Invalid value: must not contain line breaks"
                    ));
                }
                let mp = cel::compile(me).map_err(|e| {
                    format!("{rp}.messageExpression: Invalid value: {me:?}: messageExpression compilation failed: {e}")
                })?;
                let mc = cel::estimate(&mp, &vars).map_err(|e| {
                    format!("{rp}.messageExpression: Invalid value: {me:?}: messageExpression compilation failed: {e}")
                })?;
                if mc > cel::RULE_COST_LIMIT {
                    return Err(format!(
                        "{rp}.messageExpression: Forbidden: estimated messageExpression cost exceeds budget by factor of {:.1}x",
                        mc as f64 / cel::RULE_COST_LIMIT as f64
                    ));
                }
                *total += mc as f64 * card;
            }
            match r.get("reason").and_then(Json::str) {
                None
                | Some("FieldValueInvalid" | "FieldValueForbidden" | "FieldValueRequired" | "FieldValueDuplicate") => {}
                Some(o) => {
                    return Err(format!(
                        "{rp}.reason: Unsupported value: {o:?}: supported values: \"FieldValueDuplicate\", \"FieldValueForbidden\", \"FieldValueInvalid\", \"FieldValueRequired\""
                    ))
                }
            }
            if let Some(fp) = r.get("fieldPath").and_then(Json::str) {
                if !field_path_ok(sch, fp) {
                    return Err(format!(
                        "{rp}.fieldPath: Invalid value: {fp:?}: fieldPath must be a valid path"
                    ));
                }
            }
        }
    }
    if let Some(props) = sch.get("properties").and_then(Json::obj) {
        for (k, v) in props {
            check_rules_at(
                v,
                &format!("{path}.properties[{k}]"),
                false,
                correlatable,
                card,
                total,
            )?;
        }
    }
    if let Some(it @ Json::Obj(_)) = sch.get("items") {
        let n = match Shape::of(sch) {
            Shape::List(n, _) => n as f64,
            _ => 1.0,
        };
        let map = sch.get("x-kubernetes-list-type").and_then(Json::str) == Some("map");
        check_rules_at(
            it,
            &format!("{path}.items"),
            false,
            correlatable && map,
            card * n,
            total,
        )?;
    }
    if let Some(a @ Json::Obj(_)) = sch.get("additionalProperties") {
        let n = match Shape::of(sch) {
            Shape::Map(n, _) => n as f64,
            _ => 1.0,
        };
        check_rules_at(
            a,
            &format!("{path}.additionalProperties"),
            false,
            correlatable,
            card * n,
            total,
        )?;
    }
    Ok(())
}

/// `fieldPath`：`.a.b`、`.a['k.x']`、`.list[0]`，每一段都要在 schema 里
fn field_path_ok(sch: &Json, fp: &str) -> bool {
    let mut cur = sch;
    let b: Vec<char> = fp.chars().collect();
    let mut i = 0;
    if b.first() != Some(&'.') {
        return false;
    }
    while i < b.len() {
        let key: String;
        if b[i] == '.' {
            i += 1;
            let st = i;
            while i < b.len() && b[i] != '.' && b[i] != '[' {
                i += 1;
            }
            key = b[st..i].iter().collect();
            if key.is_empty() {
                return false;
            }
        } else if b[i] == '[' {
            let close = match b[i..].iter().position(|c| *c == ']') {
                Some(p) => i + p,
                None => return false,
            };
            let inner: String = b[i + 1..close].iter().collect();
            i = close + 1;
            if inner.chars().all(|c| c.is_ascii_digit()) && !inner.is_empty() {
                match cur.get("items") {
                    Some(it) => {
                        cur = it;
                        continue;
                    }
                    None => return false,
                }
            }
            let t = inner.trim_matches('\'');
            if t.len() + 2 != inner.len() {
                return false;
            }
            key = t.to_string();
        } else {
            return false;
        }
        if let Some(p) = cur.get("properties").and_then(|p| p.get(&key)) {
            cur = p;
        } else if let Some(a @ Json::Obj(_)) = cur.get("additionalProperties") {
            cur = a;
        } else if cur
            .get("x-kubernetes-preserve-unknown-fields")
            .and_then(Json::bool)
            == Some(true)
        {
            return true;
        } else {
            return false;
        }
    }
    true
}

fn type_name(v: &Json) -> &'static str {
    match v {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Num(n) if n.fract() == 0.0 => "integer",
        Json::Num(_) => "number",
        Json::Str(_) => "string",
        Json::Arr(_) => "array",
        Json::Obj(_) => "object",
    }
}

fn shown(v: &Json) -> String {
    let s = v.to_string();
    if s.len() > 60 {
        format!("{}...", &s[..60])
    } else {
        s
    }
}

/// CRD 里的 schema 本身：`pattern` 要能编译，`uniqueItems: true` 不允许（和 Kubernetes 一样，
/// 用 `x-kubernetes-list-type: set` 代替），`x-kubernetes-list-type: map` 要有 `x-kubernetes-list-map-keys`。
fn check_schema(sch: &Json, path: &str) -> Result<(), String> {
    if let Some(p) = sch.get("pattern").and_then(Json::str) {
        crate::regex::Regex::new(p)
            .map_err(|e| format!("{path}.pattern: Invalid value: {p:?}: {e}"))?;
    }
    if sch.get("uniqueItems").and_then(Json::bool) == Some(true) {
        return Err(format!(
            "{path}.uniqueItems: Forbidden: uniqueItems cannot be set to true since the runtime complexity becomes quadratic"
        ));
    }
    match sch.get("x-kubernetes-list-type").and_then(Json::str) {
        None | Some("atomic") | Some("set") => {}
        Some("map") => {
            if strs(sch.get("x-kubernetes-list-map-keys")).is_empty() {
                return Err(format!(
                    "{path}.x-kubernetes-list-map-keys: Required value: must not be empty if x-kubernetes-list-type is map"
                ));
            }
        }
        Some(o) => {
            return Err(format!(
                "{path}.x-kubernetes-list-type: Unsupported value: {o:?}: supported values: \"atomic\", \"map\", \"set\""
            ))
        }
    }
    if let Some(props) = sch.get("properties").and_then(Json::obj) {
        for (k, v) in props {
            check_schema(v, &format!("{path}.properties[{k}]"))?;
        }
    }
    for k in ["items", "additionalProperties"] {
        if let Some(v @ Json::Obj(_)) = sch.get(k) {
            check_schema(v, &format!("{path}.{k}"))?;
        }
    }
    Ok(())
}

/// Go 的 time.ParseDuration 认的写法：`1h30m`、`300ms`、`1.5s`、`-2m`。
fn go_duration(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s == "0" {
        return true;
    }
    let b = s.as_bytes();
    let mut i = 0;
    if b.is_empty() {
        return false;
    }
    while i < b.len() {
        let st = i;
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
            i += 1;
        }
        if i == st || s[st..i].parse::<f64>().is_err() {
            return false;
        }
        let us = i;
        while i < b.len() && !(b[i].is_ascii_digit() || b[i] == b'.') {
            i += 1;
        }
        if !matches!(
            &s[us..i],
            "ns" | "us" | "µs" | "μs" | "ms" | "s" | "m" | "h"
        ) {
            return false;
        }
    }
    true
}

/// `format` 的检查（Kubernetes 认的格式里常用的几种；不认识的格式不检查，和 Kubernetes 一样）。
fn format_ok(f: &str, s: &str) -> bool {
    let digits = |x: &str, n: usize| x.len() == n && x.bytes().all(|b| b.is_ascii_digit());
    let date = |d: &str| {
        let p: Vec<&str> = d.split('-').collect();
        p.len() == 3
            && digits(p[0], 4)
            && digits(p[1], 2)
            && digits(p[2], 2)
            && (1..=12).contains(&p[1].parse::<u32>().unwrap_or(0))
            && (1..=31).contains(&p[2].parse::<u32>().unwrap_or(0))
    };
    let ipv4 = |x: &str| x.parse::<std::net::Ipv4Addr>().is_ok();
    let ipv6 = |x: &str| x.parse::<std::net::Ipv6Addr>().is_ok();
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    let hex = |x: &str, n: usize| x.len() == n && x.bytes().all(|b| b.is_ascii_hexdigit());
    match f {
        "date" => date(s),
        "date-time" | "datetime" => {
            let Some((d, t)) = s.split_once(['T', 't']) else {
                return false;
            };
            let (clock, zone_ok) = if let Some(c) = t.strip_suffix(['Z', 'z']) {
                (c, true)
            } else if let Some(i) = t.rfind(['+', '-']) {
                let z = &t[i + 1..];
                (
                    &t[..i],
                    z.len() == 5 && digits(&z[..2], 2) && &z[2..3] == ":" && digits(&z[3..], 2),
                )
            } else {
                (t, false)
            };
            let hms = clock.split('.').next().unwrap_or("");
            let p: Vec<&str> = hms.split(':').collect();
            date(d)
                && zone_ok
                && p.len() == 3
                && p.iter().all(|x| digits(x, 2))
                && p[0].parse::<u32>().unwrap_or(99) < 24
                && p[1].parse::<u32>().unwrap_or(99) < 60
                && p[2].parse::<u32>().unwrap_or(99) < 61
        }
        "ipv4" => ipv4(s),
        "ipv6" => ipv6(s),
        "cidr" => s.split_once('/').is_some_and(|(ip, n)| {
            let bits = n.parse::<u8>().unwrap_or(255);
            (ipv4(ip) && bits <= 32) || (ipv6(ip) && bits <= 128)
        }),
        "hostname" => s.len() <= 253 && s.split('.').all(label),
        "email" => s.split_once('@').is_some_and(|(u, d)| {
            !u.is_empty()
                && !u.contains(char::is_whitespace)
                && d.contains('.')
                && d.split('.').all(label)
        }),
        "uri" => s.split_once(':').is_some_and(|(sc, rest)| {
            !sc.is_empty()
                && sc.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                && sc
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
                && !rest.is_empty()
                && !rest.contains(char::is_whitespace)
        }),
        "uuid" | "uuid3" | "uuid4" | "uuid5" => {
            let p: Vec<&str> = s.split('-').collect();
            let ok = p.len() == 5
                && hex(p[0], 8)
                && hex(p[1], 4)
                && hex(p[2], 4)
                && hex(p[3], 4)
                && hex(p[4], 12);
            ok && match f {
                "uuid3" => p[2].starts_with('3'),
                "uuid4" => p[2].starts_with('4'),
                "uuid5" => p[2].starts_with('5'),
                _ => true,
            }
        }
        "mac" => {
            let p: Vec<&str> = s.split([':', '-']).collect();
            p.len() == 6 && p.iter().all(|x| hex(x, 2))
        }
        "byte" => {
            s.len() % 4 == 0
                && s.trim_end_matches('=')
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        }
        "duration" => go_duration(s),
        "hexcolor" => s.strip_prefix('#').is_some_and(|h| hex(h, 6) || hex(h, 3)),
        _ => true,
    }
}

/// 按结构化 schema 剪枝、补默认值、校验。`path` 是给报错看的路径（`spec.replicas`）。
fn apply_schema(v: &mut Json, sch: &Json, path: &str, old: Option<&Json>, c: &mut Check<'_>) {
    let at = |p: &str| {
        if p.is_empty() {
            "<root>".to_string()
        } else {
            p.to_string()
        }
    };
    if *v == Json::Null {
        if sch.get("nullable").and_then(Json::bool) != Some(true) {
            c.errs.push(format!(
                "{}: Invalid value: \"null\": {} in body must be of type {}",
                at(path),
                at(path),
                sch.get("type").and_then(Json::str).unwrap_or("object")
            ));
        }
        return;
    }
    let int_or_string = sch
        .get("x-kubernetes-int-or-string")
        .and_then(Json::bool)
        .unwrap_or(false);
    if let Some(want) = sch.get("type").and_then(Json::str) {
        let have = type_name(v);
        let ok = have == want
            || (want == "number" && have == "integer")
            || (int_or_string && matches!(have, "integer" | "string"));
        if !ok {
            c.errs.push(format!(
                "{}: Invalid value: \"{have}\": {} in body must be of type {want}: {:?}",
                at(path),
                at(path),
                shown(v)
            ));
            return;
        }
    } else if int_or_string && !matches!(type_name(v), "integer" | "string") {
        c.errs.push(format!(
            "{}: Invalid value: {}: must be an integer or a string",
            at(path),
            shown(v)
        ));
        return;
    }
    if let Some(e) = sch.get("enum").and_then(Json::arr) {
        if !e.contains(v) {
            let allowed: Vec<String> = e.iter().map(|x| x.to_string()).collect();
            c.errs.push(format!(
                "{}: Unsupported value: {}: supported values: {}",
                at(path),
                v,
                allowed.join(", ")
            ));
        }
    }
    let num = |k: &str| {
        sch.get(k).and_then(|x| match x {
            Json::Num(n) => Some(*n),
            _ => None,
        })
    };
    if let Json::Num(n) = v {
        let excl_min = sch.get("exclusiveMinimum").and_then(Json::bool) == Some(true);
        let excl_max = sch.get("exclusiveMaximum").and_then(Json::bool) == Some(true);
        if let Some(m) = num("minimum") {
            if *n < m || (excl_min && *n == m) {
                c.errs.push(format!(
                    "{}: Invalid value: {n}: {} in body should be greater than or equal to {m}",
                    at(path),
                    at(path)
                ));
            }
        }
        if let Some(m) = num("maximum") {
            if *n > m || (excl_max && *n == m) {
                c.errs.push(format!(
                    "{}: Invalid value: {n}: {} in body should be less than or equal to {m}",
                    at(path),
                    at(path)
                ));
            }
        }
    }
    if let Json::Num(n) = v {
        if let Some(m) = num("multipleOf").filter(|m| *m > 0.0) {
            let q = *n / m;
            if (q - q.round()).abs() > 1e-9 {
                c.errs.push(format!(
                    "{}: Invalid value: {n}: {} in body should be a multiple of {m}",
                    at(path),
                    at(path)
                ));
            }
        }
        if sch.get("format").and_then(Json::str) == Some("int32")
            && (n.fract() != 0.0 || *n < i32::MIN as f64 || *n > i32::MAX as f64)
        {
            c.errs.push(format!(
                "{}: Invalid value: {n}: {} in body must be of type int32",
                at(path),
                at(path)
            ));
        }
    }
    if let Json::Str(s) = v {
        if let Some(p) = sch.get("pattern").and_then(Json::str) {
            match crate::regex::Regex::new(p).and_then(|r| r.is_match(s)) {
                Ok(true) => {}
                Ok(false) => c.errs.push(format!(
                    "{}: Invalid value: {:?}: {} in body should match '{p}'",
                    at(path),
                    s,
                    at(path)
                )),
                Err(e) => c
                    .errs
                    .push(format!("{}: Invalid value: {:?}: {e}", at(path), s)),
            }
        }
        if let Some(f) = sch.get("format").and_then(Json::str) {
            if !format_ok(f, s) {
                c.errs.push(format!(
                    "{}: Invalid value: {:?}: {} in body must be of type {f}: {:?}",
                    at(path),
                    s,
                    at(path),
                    s
                ));
            }
        }
        let len = s.chars().count() as f64;
        if num("minLength").is_some_and(|m| len < m) {
            c.errs.push(format!(
                "{}: Invalid value: {:?}: {} in body should be at least {} chars long",
                at(path),
                s,
                at(path),
                num("minLength").unwrap_or(0.0)
            ));
        }
        if num("maxLength").is_some_and(|m| len > m) {
            c.errs.push(format!(
                "{}: Too long: may not be more than {} bytes",
                at(path),
                num("maxLength").unwrap_or(0.0)
            ));
        }
    }
    let preserve = sch
        .get("x-kubernetes-preserve-unknown-fields")
        .and_then(Json::bool)
        .unwrap_or(false);
    match v {
        Json::Arr(items) => {
            let n = items.len() as f64;
            if num("minItems").is_some_and(|m| n < m) {
                c.errs.push(format!(
                    "{}: Invalid value: {} items: should have at least {} items",
                    at(path),
                    n,
                    num("minItems").unwrap_or(0.0)
                ));
            }
            if num("maxItems").is_some_and(|m| n > m) {
                c.errs.push(format!(
                    "{}: Too many: {n}: must have at most {} items",
                    at(path),
                    num("maxItems").unwrap_or(0.0)
                ));
            }
            if let Some(it) = sch.get("items") {
                for (i, e) in items.iter_mut().enumerate() {
                    let o = old_item(sch, old, e);
                    apply_schema(e, it, &format!("{path}[{i}]"), o, c);
                }
            }
            // x-kubernetes-list-type：set 的元素、map 的键不能重复
            match sch.get("x-kubernetes-list-type").and_then(Json::str) {
                Some("set") => {
                    for (i, e) in items.iter().enumerate() {
                        if items[..i].contains(e) {
                            c.errs.push(format!("{path}[{i}]: Duplicate value: {e}"));
                        }
                    }
                }
                Some("map") => {
                    let keys = strs(sch.get("x-kubernetes-list-map-keys"));
                    let key_of = |e: &Json| -> Vec<Option<Json>> {
                        keys.iter().map(|k| e.get(k).cloned()).collect()
                    };
                    for (i, e) in items.iter().enumerate() {
                        let k = key_of(e);
                        if items[..i].iter().any(|x| key_of(x) == k) {
                            let shown: Vec<String> = keys
                                .iter()
                                .zip(&k)
                                .map(|(n, v)| {
                                    format!(
                                        "{}:{}",
                                        Json::Str(n.clone()),
                                        v.as_ref().map(|v| v.to_string()).unwrap_or("null".into())
                                    )
                                })
                                .collect();
                            c.errs.push(format!(
                                "{path}[{i}]: Duplicate value: map[string]interface {{}}{{{}}}",
                                shown.join(", ")
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        Json::Obj(m) => {
            let props = sch.get("properties").and_then(Json::obj);
            let addl = sch.get("additionalProperties");
            let embedded = sch
                .get("x-kubernetes-embedded-resource")
                .and_then(Json::bool)
                .unwrap_or(false);
            // 默认值：先补上，再和其他字段一起往下处理
            if let Some(props) = props {
                for (k, ps) in props {
                    if !m.iter().any(|(x, _)| x == k) {
                        if let Some(d) = ps.get("default") {
                            m.push((k.clone(), d.clone()));
                        }
                    }
                }
            }
            let mut keep = Vec::with_capacity(m.len());
            for (k, mut val) in std::mem::take(m) {
                let sub = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                // 对象的 apiVersion / kind / metadata 不按 schema 处理
                if (path.is_empty() || embedded)
                    && matches!(k.as_str(), "apiVersion" | "kind" | "metadata")
                {
                    keep.push((k, val));
                    continue;
                }
                if let Some(ps) = props
                    .and_then(|p| p.iter().find(|(x, _)| *x == k))
                    .map(|(_, s)| s)
                {
                    let o = old.and_then(|o| o.get(&k));
                    apply_schema(&mut val, ps, &sub, o, c);
                    keep.push((k, val));
                } else if let Some(a) = addl.filter(|a| matches!(a, Json::Obj(_))) {
                    let o = old.and_then(|o| o.get(&k));
                    apply_schema(&mut val, a, &sub, o, c);
                    keep.push((k, val));
                } else if preserve || addl.and_then(Json::bool) == Some(true) {
                    keep.push((k, val));
                } else if c.strict {
                    c.unknown.push(sub);
                }
                // 不认识的字段：剪掉
            }
            *m = keep;
            let n = m.len() as f64;
            if num("minProperties").is_some_and(|x| n < x) {
                c.errs.push(format!(
                    "{}: Invalid value: {n}: {} in body should have at least {} properties",
                    at(path),
                    at(path),
                    num("minProperties").unwrap_or(0.0)
                ));
            }
            if num("maxProperties").is_some_and(|x| n > x) {
                c.errs.push(format!(
                    "{}: Too many: {n}: must have at most {} items",
                    at(path),
                    num("maxProperties").unwrap_or(0.0)
                ));
            }
            for r in strs(sch.get("required")) {
                if !m.iter().any(|(k, _)| *k == r) {
                    let p = if path.is_empty() {
                        r.clone()
                    } else {
                        format!("{path}.{r}")
                    };
                    c.errs.push(format!("{p}: Required value"));
                }
            }
        }
        _ => {}
    }
    run_rules(v, sch, path, old, c);
}

/// 简单的 JSONPath（`additionalPrinterColumns` 和 scale 的路径）：`.a.b`、`.a[0]`、`.a[?(@.k=="v")].b`。
pub fn jsonpath<'a>(j: &'a Json, path: &str) -> Option<&'a Json> {
    let mut cur = j;
    let mut rest = path.trim();
    rest = rest.trim_start_matches('{').trim_end_matches('}');
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('.') {
            let end = r.find(['.', '[']).unwrap_or(r.len());
            let key = &r[..end];
            if !key.is_empty() {
                cur = cur.get(key)?;
            }
            rest = &r[end..];
        } else if let Some(r) = rest.strip_prefix('[') {
            let end = r.find(']')?;
            let inner = &r[..end];
            rest = &r[end + 1..];
            if let Some(f) = inner.strip_prefix("?(@.").and_then(|f| f.strip_suffix(')')) {
                let (k, want) = f.split_once("==")?;
                let want = want.trim().trim_matches('"').trim_matches('\'');
                cur = cur.arr()?.iter().find(|e| {
                    e.get(k.trim()).map(|x| match x {
                        Json::Str(s) => s.clone(),
                        o => o.to_string(),
                    }) == Some(want.to_string())
                })?;
            } else {
                let i: usize = inner.parse().ok()?;
                cur = cur.arr()?.get(i)?;
            }
        } else {
            return None;
        }
    }
    Some(cur)
}

pub(crate) fn set_path(j: &mut Json, path: &str, v: Json) -> bool {
    let keys: Vec<&str> = path.trim_start_matches('.').split('.').collect();
    let Some((last, parents)) = keys.split_last() else {
        return false;
    };
    let mut cur = j;
    for k in parents {
        if cur.get(k).is_none() {
            cur.set(k, Json::Obj(vec![]));
        }
        let Some(next) = cur.get_mut(k) else {
            return false;
        };
        cur = next;
    }
    cur.set(last, v);
    true
}

/// RFC 3339 → Unix 秒（`date` 类型的列显示年龄用）。
fn parse_time(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (
        n(0..4)?,
        n(5..7)?,
        n(8..10)?,
        n(11..13)?,
        n(14..16)?,
        n(17..19)?,
    );
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + se).ok()
}

// ------------------------------------------------------------------ 输出

fn obj_view(crd: &Crd, version: &str, o: &CustomObj) -> View {
    // conversion webhook 转好的内容（metadata 照存的，只取它的 labels 和 annotations）
    let mut j = match crate::conversion::view_obj(crd, o, version) {
        Some(mut c) => {
            let mut m = o.obj.get("metadata").cloned().unwrap_or(Json::Obj(vec![]));
            for k in ["labels", "annotations"] {
                match c.at(&["metadata", k]) {
                    Some(v) => m.set(k, v.clone()),
                    None => {
                        m.remove(k);
                    }
                }
            }
            c.set("metadata", m);
            c
        }
        None => o.obj.clone(),
    };
    j.set("apiVersion", Json::Str(format!("{}/{version}", crd.group)));
    j.set("kind", Json::Str(crd.kind.clone()));
    let name = j
        .at(&["metadata", "name"])
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    let ns = j
        .at(&["metadata", "namespace"])
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    let labels: Vec<(String, String)> = j
        .at(&["metadata", "labels"])
        .and_then(Json::obj)
        .unwrap_or_default()
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
        .collect();
    if let Some(m) = j.get_mut("metadata") {
        m.set("uid", Json::Str(o.uid.clone()));
        m.set(
            "creationTimestamp",
            Json::Str(crate::k8s::rfc3339(o.created)),
        );
        m.set("generation", Json::Num(o.generation as f64));
        m.set("resourceVersion", Json::Str("0".into()));
        if o.managed.is_empty() {
            m.remove("managedFields");
        } else {
            m.set("managedFields", crate::ssa::managed_json(&o.managed));
        }
    }
    // resourceVersion 是内容的哈希（和内置对象一样）；不同版本的输出内容只差 apiVersion，所以先按
    // 存储的 apiVersion 算，各版本拿到的版本号一样
    // 转换过的对象也按存的内容算（各版本的版本号一样）
    let mut base = if crd.conversion.is_some() {
        let mut b = o.obj.clone();
        if let Some(m) = b.get_mut("metadata") {
            m.set("uid", Json::Str(o.uid.clone()));
            m.set(
                "creationTimestamp",
                Json::Str(crate::k8s::rfc3339(o.created)),
            );
            m.set("generation", Json::Num(o.generation as f64));
            m.set("resourceVersion", Json::Str("0".into()));
            if o.managed.is_empty() {
                m.remove("managedFields");
            } else {
                m.set("managedFields", crate::ssa::managed_json(&o.managed));
            }
        }
        b
    } else {
        j.clone()
    };
    base.set("apiVersion", Json::Str(crd.group.clone()));
    base.set("kind", Json::Str(crd.kind.clone()));
    let (_, rv) = crate::k8s::finish_rv(base.to_string());
    if let Some(m) = j.get_mut("metadata") {
        m.set("resourceVersion", Json::Str(rv.clone()));
    }
    View {
        ns,
        name,
        labels,
        json: j.to_string(),
        rv,
    }
}

/// 存的对象的 apiVersion 写成存储版本（`conversion: None` 时各版本只差 apiVersion；Webhook 时请求已经
/// 转成了存储版本，见 `conversion.rs`）
fn stamp(crd: &Crd, mut j: Json) -> Json {
    j.set(
        "apiVersion",
        Json::Str(format!("{}/{}", crd.group, crate::conversion::storage(crd))),
    );
    j
}

/// 这个版本的 openAPIV3Schema（server-side apply 按它的 x-kubernetes-list-type 合并列表）。
fn schema_of<'a>(crd: &'a Crd, version: &str) -> Option<&'a Json> {
    crd.version(version).and_then(|v| v.schema.as_ref())
}

/// 一个版本的 schema（server-side apply 按它合并列表）
pub fn schema_for<'a>(crd: &'a Crd, version: &str) -> Option<&'a Json> {
    schema_of(crd, version)
}

/// 变更日志里一个 CRD 的一个版本（每个版本单独一份，版本号各自单调）。
fn cr_key(crd: &str, version: &str) -> String {
    format!("cr:{crd}/{version}")
}

const CRD_KEY: &str = "apiextensions.k8s.io/v1/customresourcedefinitions";

pub fn views(s: &State, crd: &Crd, version: &str, ns: Option<&str>) -> Vec<View> {
    let (all, missed) = crate::conversion::missed_during(|| -> Vec<View> {
        s.custom
            .get(&crd.name)
            .map(|m| m.values().map(|o| obj_view(crd, version, o)).collect())
            .unwrap_or_default()
    });
    // 有对象还没转好（conversion webhook，见 `conversion.rs`）：这次只读不记，免得把没转的内容记进变更日志
    let all = if missed {
        crate::rv::peek(&cr_key(&crd.name, version), all)
    } else {
        crate::rv::observe(&cr_key(&crd.name, version), all)
    };
    match ns {
        Some(n) => all.into_iter().filter(|v| v.ns == n).collect(),
        None => all,
    }
}

/// 一个对象现在的样子（resourceVersion 和 list、watch 一致）。
fn one(s: &State, crd: &Crd, version: &str, ns: &str, name: &str) -> Option<View> {
    views(s, crd, version, Some(ns))
        .into_iter()
        .find(|v| v.name == name)
}

/// 同一把锁下一个对象在两个版本里的 resourceVersion（各版本的变更日志各自编号，`conversion.rs` 换版本写时
/// 用它把客户端拿到的版本号换成存储版本的）
pub(crate) fn rv_pair(
    st: &Shared,
    crd: &Crd,
    ns: &str,
    name: &str,
    a: &str,
    b: &str,
) -> Option<(String, String)> {
    let s = st.lock().unwrap();
    let crd = by_name(&s, &crd.name)?.clone();
    let x = one(&s, &crd, a, ns, name)?.rv;
    let y = one(&s, &crd, b, ns, name)?.rv;
    Some((x, y))
}

/// `observe_watched` 用：按变更日志里的名字取一次快照。
pub fn observe_key(s: &State, key: &str) {
    if key == CRD_KEY {
        crd_views(s);
        return;
    }
    let Some((name, version)) = key.strip_prefix("cr:").and_then(|k| k.rsplit_once('/')) else {
        return;
    };
    if let Some(crd) = by_name(s, name) {
        views(s, crd, version, None);
    }
}

fn crd_views(s: &State) -> Vec<View> {
    let all = s
        .crds
        .values()
        .map(|c| {
            // status.storedVersions：存储版本加上还有对象存着的版本（见 `conversion.rs`）
            let mut stored: Vec<String> = s
                .custom
                .get(&c.name)
                .map(|m| {
                    m.values()
                        .map(|o| crate::conversion::stored_version(&o.obj).to_string())
                        .filter(|v| c.versions.iter().any(|x| &x.name == v))
                        .collect()
                })
                .unwrap_or_default();
            stored.push(crate::conversion::storage(c).to_string());
            stored.sort();
            stored.dedup();
            let mut cj = Json::parse(&c.to_json()).unwrap_or(Json::Null);
            if let Some(stt) = cj.get_mut("status") {
                stt.set(
                    "storedVersions",
                    Json::Arr(stored.into_iter().map(Json::Str).collect()),
                );
            }
            let (json, rv) = crate::k8s::finish_rv(cj.to_string());
            View {
                ns: String::new(),
                name: c.name.clone(),
                labels: c.labels.clone(),
                json,
                rv,
            }
        })
        .collect();
    crate::rv::observe(CRD_KEY, all)
}

fn crd_one(s: &State, name: &str) -> Option<View> {
    crd_views(s).into_iter().find(|v| v.name == name)
}

fn cell(j: &Json, col: &Column) -> Json {
    let v = jsonpath(j, &col.path);
    match (col.ty.as_str(), v) {
        (_, None) => Json::Str("<none>".into()),
        ("date", Some(Json::Str(t))) => Json::Str(
            parse_time(t)
                .map(crate::k8s_api::age)
                .unwrap_or_else(|| t.clone()),
        ),
        ("integer" | "number", Some(n @ Json::Num(_))) => n.clone(),
        ("boolean", Some(b @ Json::Bool(_))) => b.clone(),
        (_, Some(Json::Str(t))) => Json::Str(t.clone()),
        (_, Some(o)) => Json::Str(o.to_string()),
    }
}

/// meta.k8s.io/v1 Table：NAME，加上 `additionalPrinterColumns`（没写时是 AGE）。
fn table(crd: Option<&Crd>, version: &str, items: &[View], rv: &str, ns_col: bool) -> String {
    // 经 CRD 机制提供的内置资源（HPA、webhook 配置、APF……）：列和 kube-apiserver 一样（printers.rs）
    if let Some(c) = crd {
        if let Some(cols) = crate::printers::ext_columns(&c.group, &c.kind) {
            let defs = json::arr(cols.iter().map(|(name, ty, prio)| {
                Obj::new()
                    .s("name", name)
                    .s("type", ty)
                    .s("format", if *name == "Name" { "name" } else { "" })
                    .s("description", "")
                    .n("priority", *prio)
                    .finish()
            }));
            let rows = json::arr(items.iter().map(|v| {
                let j = Json::parse(&v.json).unwrap_or(Json::Null);
                let meta = j
                    .get("metadata")
                    .map(Json::to_string)
                    .unwrap_or("{}".into());
                Obj::new()
                    .raw(
                        "cells",
                        &Json::Arr(crate::printers::ext_cells(&c.kind, &j)).to_string(),
                    )
                    .raw(
                        "object",
                        &Obj::new()
                            .s("kind", "PartialObjectMetadata")
                            .s("apiVersion", "meta.k8s.io/v1")
                            .raw("metadata", &meta)
                            .finish(),
                    )
                    .finish()
            }));
            return Obj::new()
                .s("kind", "Table")
                .s("apiVersion", "meta.k8s.io/v1")
                .raw("metadata", &Obj::new().s("resourceVersion", rv).finish())
                .raw("columnDefinitions", &defs)
                .raw("rows", &rows)
                .finish();
        }
    }
    let cols: Vec<Column> = match crd {
        Some(c) => {
            let v = c.version(version);
            let cols = v.map(|v| v.columns.clone()).unwrap_or_default();
            if cols.is_empty() {
                vec![Column {
                    name: "Age".into(),
                    ty: "date".into(),
                    path: ".metadata.creationTimestamp".into(),
                    description: String::new(),
                    priority: 0,
                }]
            } else {
                cols
            }
        }
        None => vec![Column {
            name: "Created At".into(),
            ty: "date".into(),
            path: ".metadata.creationTimestamp".into(),
            description: String::new(),
            priority: 0,
        }],
    };
    let _ = ns_col;
    let mut defs = vec![Obj::new()
        .s("name", "Name")
        .s("type", "string")
        .s("format", "name")
        .s("description", "Name of the object")
        .n("priority", 0)
        .finish()];
    for c in &cols {
        defs.push(
            Obj::new()
                .s("name", &c.name)
                .s("type", if c.ty == "date" { "string" } else { &c.ty })
                .s("format", if c.ty == "date" { "date" } else { "" })
                .s("description", &c.description)
                .n("priority", c.priority)
                .finish(),
        );
    }
    let rows = json::arr(items.iter().map(|v| {
        let j = Json::parse(&v.json).unwrap_or(Json::Null);
        let mut cells = vec![Json::Str(v.name.clone())];
        cells.extend(cols.iter().map(|c| cell(&j, c)));
        let meta = j
            .get("metadata")
            .map(Json::to_string)
            .unwrap_or("{}".into());
        Obj::new()
            .raw("cells", &Json::Arr(cells).to_string())
            .raw(
                "object",
                &Obj::new()
                    .s("kind", "PartialObjectMetadata")
                    .s("apiVersion", "meta.k8s.io/v1")
                    .raw("metadata", &meta)
                    .finish(),
            )
            .finish()
    }));
    Obj::new()
        .s("kind", "Table")
        .s("apiVersion", "meta.k8s.io/v1")
        .raw("metadata", &Obj::new().s("resourceVersion", rv).finish())
        .raw("columnDefinitions", &json::arr(defs))
        .raw("rows", &rows)
        .finish()
}

fn list_rv(_items: &[View]) -> String {
    crate::rv::current().to_string()
}

fn list_json(api: &str, list_kind: &str, items: Vec<View>) -> String {
    let rv = list_rv(&items);
    format!(
        r#"{{"apiVersion":{},"kind":{},"metadata":{{"resourceVersion":{}}},"items":{}}}"#,
        json::esc(api),
        json::esc(list_kind),
        json::esc(&rv),
        json::arr(items.into_iter().map(|v| v.json))
    )
}

// ------------------------------------------------------------------ 写入

fn invalid(kind: &str, name: &str, errs: &[String]) -> Resp {
    let msg = if errs.len() == 1 {
        format!("{kind} {name:?} is invalid: {}", errs[0])
    } else {
        format!("{kind} {name:?} is invalid: [{}]", errs.join(", "))
    };
    status_err(422, "Invalid", &msg)
}

/// 准备要存的对象：检查 apiVersion / kind / 名字，按 schema 剪枝、补默认值、校验。
fn admit(
    crd: &Crd,
    version: &str,
    ns: Option<&str>,
    mut j: Json,
    strict: bool,
    old: Option<&Json>,
) -> Result<(String, Json), Resp> {
    let what = format!("{}.{}", crd.kind, crd.group);
    let api = format!("{}/{version}", crd.group);
    if let Some(a) = j.get("apiVersion").and_then(Json::str) {
        if a != api
            && !crd
                .versions
                .iter()
                .any(|v| a == format!("{}/{}", crd.group, v.name))
        {
            return Err(status_err(
                400,
                "BadRequest",
                &format!("the API version in the data ({a}) does not match the expected API version ({api})"),
            ));
        }
    }
    if let Some(k) = j.get("kind").and_then(Json::str) {
        if k != crd.kind {
            return Err(status_err(
                400,
                "BadRequest",
                &format!(
                    "the kind in the data ({k}) does not match the expected kind ({})",
                    crd.kind
                ),
            ));
        }
    }
    let name = j
        .at(&["metadata", "name"])
        .and_then(Json::str)
        .map(String::from)
        .or_else(|| {
            let g = j.at(&["metadata", "generateName"]).and_then(Json::str)?;
            Some(format!("{g}{}", crate::uid::name_suffix()))
        })
        .ok_or_else(|| {
            status_err(
                422,
                "Invalid",
                &format!("{what} is invalid: metadata.name: Required value"),
            )
        })?;
    if !name.split('.').all(dns_label) || name.len() > 253 {
        return Err(invalid(
            &what,
            &name,
            &[format!("metadata.name: Invalid value: {name:?}: a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.'")],
        ));
    }
    if !matches!(j, Json::Obj(_)) {
        return Err(status_err(
            400,
            "BadRequest",
            "the body must be a JSON object",
        ));
    }
    let mut meta = j.get("metadata").cloned().unwrap_or(Json::Obj(vec![]));
    // 只留下用户能写的元数据
    if let Json::Obj(m) = &mut meta {
        m.retain(|(k, _)| {
            matches!(
                k.as_str(),
                "name" | "labels" | "annotations" | "ownerReferences" | "finalizers"
            )
        });
    }
    meta.set("name", Json::Str(name.clone()));
    if let Some(ns) = ns.filter(|_| crd.namespaced) {
        meta.set("namespace", Json::Str(ns.into()));
    }
    j.set("metadata", meta);
    j.set("apiVersion", Json::Str(api));
    j.set("kind", Json::Str(crd.kind.clone()));
    if let Some(sch) = crd.version(version).and_then(|v| v.schema.as_ref()) {
        let (mut unknown, mut errs) = (Vec::new(), Vec::new());
        let mut c = Check {
            strict,
            unknown: &mut unknown,
            errs: &mut errs,
            budget: RUNTIME_BUDGET,
            out_of_budget: false,
        };
        apply_schema(&mut j, sch, "", old, &mut c);
        if !unknown.is_empty() {
            let list: Vec<String> = unknown
                .iter()
                .map(|u| format!("unknown field \"{u}\""))
                .collect();
            return Err(status_err(
                400,
                "BadRequest",
                &format!(
                    "{} in version \"{version}\" cannot be handled as a {}: strict decoding error: {}",
                    crd.kind,
                    crd.kind,
                    list.join(", ")
                ),
            ));
        }
        if !errs.is_empty() {
            return Err(invalid(&what, &name, &errs));
        }
    }
    // 内置的扩展资源（webhook 配置、CSI、快照）：默认值和 Kubernetes 的字段校验
    if crate::extres::is_builtin(&crd.name) {
        match crate::extres::check(&crd.name, &mut j, old) {
            Ok(warns) => warns.iter().for_each(|w| crate::webhook::warn(w)),
            Err(errs) => return Err(invalid(&what, &name, &errs)),
        }
    }
    Ok((name, j))
}

/// 准入 webhook（`webhook.rs`）：对象要存的那一刻；webhook 改了对象时按 schema 重新校验一遍。
#[allow(clippy::too_many_arguments)]
fn hooked(
    crd: &Crd,
    version: &str,
    ns: Option<&str>,
    sub: Option<&str>,
    op: &'static str,
    name: &str,
    j: Json,
    old_view: Option<&Json>,
    old_obj: Option<&Json>,
) -> Result<Json, Resp> {
    let mut changed = j.clone();
    crate::webhook::at_store(
        crate::webhook::Attrs::custom(crd, version, sub, ns.unwrap_or(""), name, op),
        Some(&mut changed),
        old_view,
    )?;
    if changed == j {
        return Ok(j);
    }
    admit(crd, version, ns, changed, false, old_obj).map(|(_, j)| j)
}

/// 主资源和 status 以外的部分（变了 generation 才加一）。
fn spec_part(j: &Json) -> Json {
    match j {
        Json::Obj(m) => Json::Obj(
            m.iter()
                .filter(|(k, _)| {
                    !matches!(k.as_str(), "metadata" | "status" | "apiVersion" | "kind")
                })
                .cloned()
                .collect(),
        ),
        o => o.clone(),
    }
}

pub(crate) fn patch(base: &mut Json, req: &Req, body: &Json, crd: &Crd) -> Result<(), Resp> {
    if req.ctype.contains("json-patch") {
        crate::k8s_api::json_patch(base, body).map_err(|e| status_err(422, "Invalid", &e))
    } else if req.ctype.contains("strategic-merge-patch") && crate::extres::is_builtin(&crd.name) {
        // 内置的扩展资源在 kubectl 看来是内置类型，`kubectl apply` 发 strategic merge patch
        // （webhooks 按 name 合并，见 smp.rs）
        crate::smp::apply(base, body).map_err(|e| status_err(422, "Invalid", &e))
    } else if req.ctype.contains("strategic-merge-patch") {
        Err(status_err(
            415,
            "UnsupportedMediaType",
            "strategic merge patch is not supported for custom resources; use --type merge or --type json",
        ))
    } else {
        merge_patch(base, body);
        Ok(())
    }
}

// ------------------------------------------------------------------ 路由

/// 处理 CRD 和自定义资源的请求；不归这里管的路径返回 None。
pub fn handle(req: &Req, st: &Shared) -> Option<Resp> {
    let t = parse_path(&req.path)?;
    if t.group == GROUP {
        return (t.version == "v1" && t.plural == "customresourcedefinitions")
            .then(|| handle_crd(req, st, &t));
    }
    let s = st.lock().unwrap();
    let crd = find(&s, &t.group, &t.plural)?.clone();
    drop(s);
    if crd.version(&t.version).is_none() {
        return None;
    }
    // 自定义资源只有 JSON（还有 YAML、CBOR）：客户端要 protobuf 时 api.rs 回 406（pbx.rs）
    crate::pbx::mark_unstructured();
    if crd.namespaced != t.ns.is_some()
        && !(crd.namespaced && t.ns.is_none() && t.name.is_none() && req.method == "GET")
    {
        return Some(status_err(
            404,
            "NotFound",
            "the server could not find the requested resource",
        ));
    }
    if crd.conversion.is_some() {
        let route = |r: &Req| match parse_path(&r.path) {
            Some(t2) => {
                // 用现在的 CRD（中间可能改了）
                let c = by_name(&st.lock().unwrap(), &crd.name).cloned();
                match c {
                    Some(c) if c.version(&t2.version).is_some() => handle_custom(r, st, &c, &t2),
                    _ => status_err(
                        404,
                        "NotFound",
                        "the server could not find the requested resource",
                    ),
                }
            }
            None => status_err(
                404,
                "NotFound",
                "the server could not find the requested resource",
            ),
        };
        return Some(crate::conversion::serve(
            req,
            st,
            &crd,
            &t.version,
            t.ns.as_deref().filter(|_| crd.namespaced),
            t.name.as_deref(),
            t.sub.as_deref(),
            &route,
        ));
    }
    Some(handle_custom(req, st, &crd, &t))
}

/// `spec.versions[i].selectableFields`：最多 8 个，`jsonPath` 是点开头的简单路径，schema 里那个字段是
/// string、integer 或 boolean（和 kube-apiserver 的校验一样），不能重复
fn selectable_fields(v: &Json, schema: Option<&Json>, i: usize) -> Result<Vec<String>, String> {
    let list = v
        .get("selectableFields")
        .and_then(Json::arr)
        .unwrap_or_default();
    if list.len() > 8 {
        return Err(format!(
            "spec.versions[{i}].selectableFields: Too many: {}: must have at most 8 items",
            list.len()
        ));
    }
    let mut out: Vec<String> = Vec::new();
    for (j, f) in list.iter().enumerate() {
        let at = format!("spec.versions[{i}].selectableFields[{j}].jsonPath");
        let path = f.get("jsonPath").and_then(Json::str).unwrap_or("");
        let segs: Vec<&str> = path.strip_prefix('.').unwrap_or("").split('.').collect();
        if !path.starts_with('.') || segs.iter().any(|s| s.is_empty()) {
            return Err(format!(
                "{at}: Invalid value: \"{path}\": must be a simple path like .spec.color"
            ));
        }
        if segs[0] == "metadata" {
            return Err(format!(
                "{at}: Invalid value: \"{path}\": metadata fields are always selectable"
            ));
        }
        if let Some(sch) = schema {
            let mut node = Some(sch);
            for seg in &segs {
                node = node.and_then(|n| n.at(&["properties", seg]));
            }
            let ty = node.and_then(|n| n.get("type")).and_then(Json::str);
            if !matches!(ty, Some("string" | "integer" | "boolean")) {
                return Err(format!(
                    "{at}: Invalid value: \"{path}\": selectable fields must be of type string, integer or boolean in the schema"
                ));
            }
        }
        let p = segs.join(".");
        if out.contains(&p) {
            return Err(format!("{at}: Duplicate value: \"{path}\""));
        }
        out.push(p);
    }
    Ok(out)
}

/// 自定义资源的字段选择器只认 metadata.name / metadata.namespace 和这个版本的 `selectableFields`
fn check_fields(req: &Req, vdef: Option<&Version>) -> Result<(), Resp> {
    let fsel = req
        .query
        .get("fieldSelector")
        .map(String::as_str)
        .unwrap_or("");
    for term in fsel.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let k = term
            .split("!=")
            .next()
            .unwrap_or("")
            .split('=')
            .next()
            .unwrap_or("")
            .trim();
        let ok = k == "metadata.name"
            || k == "metadata.namespace"
            || vdef.is_some_and(|v| v.selectable.iter().any(|f| f == k));
        if !ok {
            return Err(status_err(
                400,
                "BadRequest",
                &format!("field label not supported: {k}"),
            ));
        }
    }
    Ok(())
}

fn selectors(req: &Req) -> Result<(Selector, FieldSel), Resp> {
    let sel = Selector::parse(
        req.query
            .get("labelSelector")
            .map(String::as_str)
            .unwrap_or(""),
    )
    .map_err(|e| status_err(400, "BadRequest", &e))?;
    let fsel = FieldSel::parse(
        req.query
            .get("fieldSelector")
            .map(String::as_str)
            .unwrap_or(""),
    )
    .map_err(|e| status_err(400, "BadRequest", &e))?;
    Ok((sel, fsel))
}

fn body_of(req: &Req) -> Result<Json, Resp> {
    crate::k8s_api::parse_body(&req.body).map_err(|e| status_err(400, "BadRequest", &e))
}

fn strict(req: &Req) -> bool {
    req.query.get("fieldValidation").map(String::as_str) == Some("Strict")
}

fn handle_custom(req: &Req, st: &Shared, crd: &Crd, t: &Target) -> Resp {
    let version = t.version.as_str();
    let api = format!("{}/{version}", crd.group);
    // managedFields 记请求的版本（经 conversion webhook 转到存储版本的写入也记原来的版本）
    let mf_api = crate::conversion::request_api().unwrap_or_else(|| api.clone());
    let res = format!("{}.{}", crd.plural, crd.group);
    let ns = t.ns.clone().unwrap_or_default();
    let key = (
        if crd.namespaced {
            ns.clone()
        } else {
            String::new()
        },
        t.name.clone().unwrap_or_default(),
    );
    let not_found =
        |name: &str| status_err(404, "NotFound", &format!("{res} \"{name}\" not found"));
    let vdef = crd.version(version).cloned();
    let status_sub = vdef.as_ref().is_some_and(|v| v.status);
    let mut s = st.lock().unwrap();
    // Agent 的批准（approvals.rs）：镜像只能由控制面写；kubectl 的 patch 是做决定
    if crd.name == crate::extres::APPROVALS && req.method != "GET" {
        return crate::approvals::cr_write(req, &mut s, &ns, t.name.as_deref(), t.sub.as_deref());
    }
    match (req.method.as_str(), t.name.as_deref(), t.sub.as_deref()) {
        ("GET", None, None) => {
            if let Err(r) = check_fields(req, vdef.as_ref()) {
                return r;
            }
            let (sel, fsel) = match selectors(req) {
                Ok(x) => x,
                Err(r) => return r,
            };
            let items: Vec<View> = views(&s, crd, version, t.ns.as_deref())
                .into_iter()
                .filter(|v| sel.matches(&v.labels) && fsel.matches(v))
                .collect();
            if req.accept.contains("as=Table") {
                let rv = list_rv(&items);
                return Resp::json(200, table(Some(crd), version, &items, &rv, t.ns.is_none()));
            }
            Resp::json(200, list_json(&api, &crd.list_kind, items))
        }
        ("GET", Some(name), sub) if sub.is_none() || sub == Some("status") => {
            match one(&s, crd, version, &key.0, name) {
                Some(v) => {
                    if req.accept.contains("as=Table") {
                        let rv = v.rv.clone();
                        Resp::json(200, table(Some(crd), version, &[v], &rv, false))
                    } else {
                        Resp::json(200, v.json)
                    }
                }
                None => not_found(name),
            }
        }
        ("GET", Some(name), Some("scale")) => {
            let Some((spec_p, status_p)) = vdef.clone().and_then(|v| v.scale) else {
                return status_err(
                    404,
                    "NotFound",
                    "the server could not find the requested resource",
                );
            };
            match s.custom.get(&crd.name).and_then(|m| m.get(&key)) {
                Some(o) => Resp::json(
                    200,
                    scale_json_sel(
                        &crate::conversion::view_obj(crd, o, version)
                            .unwrap_or_else(|| o.obj.clone()),
                        &ns,
                        name,
                        &spec_p,
                        &status_p,
                        vdef.as_ref().and_then(|v| v.scale_selector.as_deref()),
                    ),
                ),
                None => not_found(name),
            }
        }
        ("PUT" | "PATCH", Some(name), Some("scale")) => {
            let Some((spec_p, status_p)) = vdef.clone().and_then(|v| v.scale) else {
                return status_err(
                    404,
                    "NotFound",
                    "the server could not find the requested resource",
                );
            };
            let body = match body_of(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(o) = s.custom.get_mut(&crd.name).and_then(|m| m.get_mut(&key)) else {
                return not_found(name);
            };
            let mut cur = Json::parse(&scale_json(&o.obj, &ns, name, &spec_p, &status_p))
                .unwrap_or(Json::Null);
            if req.method == "PATCH" {
                if let Err(r) = patch(&mut cur, req, &body, crd) {
                    return r;
                }
            } else {
                cur = body;
            }
            let Some(n) = cur.at(&["spec", "replicas"]).and_then(Json::u64) else {
                return status_err(422, "Invalid", "spec.replicas: Required value");
            };
            set_path(&mut o.obj, &spec_p, Json::Num(n as f64));
            o.generation += 1;
            let segs: Vec<String> = spec_p
                .trim_start_matches('.')
                .split('.')
                .map(|k| format!("f:{k}"))
                .collect();
            let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
            crate::ssa::take(
                &mut o.managed,
                &segs,
                &crate::ssa::manager_of(req),
                "scale",
                &mf_api,
                unix_now(),
            );
            let out = scale_json_sel(
                &o.obj,
                &ns,
                name,
                &spec_p,
                &status_p,
                vdef.as_ref().and_then(|v| v.scale_selector.as_deref()),
            );
            Resp::json(200, out)
        }
        ("POST", None, None) => {
            if crd.namespaced && t.ns.is_none() {
                return status_err(400, "BadRequest", "create requires a namespace in the path");
            }
            let body = match body_of(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let (name, j) = match admit(crd, version, t.ns.as_deref(), body, strict(req), None) {
                Ok(x) => x,
                Err(r) => return r,
            };
            let mut j = match hooked(
                crd,
                version,
                t.ns.as_deref(),
                None,
                "CREATE",
                &name,
                j,
                None,
                None,
            ) {
                Ok(j) => j,
                Err(r) => return r,
            };
            if status_sub {
                j.remove("status");
            }
            let key = (key.0, name.clone());
            let objs = s.custom.entry(crd.name.clone()).or_default();
            if objs.contains_key(&key) {
                return status_err(
                    409,
                    "AlreadyExists",
                    &format!("{res} \"{name}\" already exists"),
                );
            }
            let mut managed = Vec::new();
            crate::ssa::record_update(
                &mut managed,
                None,
                &j,
                &crate::ssa::manager_of(req),
                crate::ssa::Keys::Schema(schema_of(crd, version)),
                &mf_api,
                unix_now(),
            );
            let o = CustomObj {
                obj: stamp(crd, j),
                created: unix_now(),
                uid: crate::uid::new(),
                generation: 1,
                managed,
            };
            s.custom
                .entry(crd.name.clone())
                .or_default()
                .insert(key.clone(), o);
            let v = one(&s, crd, version, &key.0, &key.1)
                .map(|v| v.json)
                .unwrap_or_default();
            Resp::json(201, v)
        }
        ("PUT" | "PATCH", Some(name), sub) if sub.is_none() || sub == Some("status") => {
            if sub == Some("status") && !status_sub {
                return status_err(
                    404,
                    "NotFound",
                    "the server could not find the requested resource",
                );
            }
            let is_apply = req.method == "PATCH" && req.ctype.contains("apply-patch");
            let manager = crate::ssa::manager_of(req);
            if is_apply && !req.query.get("fieldManager").is_some_and(|m| !m.is_empty()) {
                return status_err(
                    400,
                    "BadRequest",
                    "PATCH with application/apply-patch+yaml requires the fieldManager query parameter",
                );
            }
            let force = req.query.get("force").map(String::as_str) == Some("true");
            let existing = s.custom.get(&crd.name).and_then(|m| m.get(&key)).cloned();
            let Some(cur) = existing else {
                if !is_apply || sub.is_some() {
                    return not_found(name);
                }
                // server-side apply 一个还不存在的对象：直接创建
                let mut body = match body_of(req) {
                    Ok(b) => b,
                    Err(r) => return r,
                };
                if body
                    .at(&["metadata", "name"])
                    .and_then(Json::str)
                    .is_some_and(|n| n != name)
                {
                    return status_err(
                        400,
                        "BadRequest",
                        "the name of the object does not match the name in the URL",
                    );
                }
                body.set_path_name(name);
                let mut managed = Vec::new();
                let body = crate::ssa::apply(
                    &mut managed,
                    None,
                    &body,
                    &manager,
                    force,
                    crate::ssa::Keys::Schema(schema_of(crd, version)),
                    &mf_api,
                    unix_now(),
                )
                .unwrap_or(body);
                let (_, j) = match admit(crd, version, t.ns.as_deref(), body, strict(req), None) {
                    Ok(x) => x,
                    Err(r) => return r,
                };
                let mut j = match hooked(
                    crd,
                    version,
                    t.ns.as_deref(),
                    None,
                    "CREATE",
                    name,
                    j,
                    None,
                    None,
                ) {
                    Ok(j) => j,
                    Err(r) => return r,
                };
                if status_sub {
                    j.remove("status");
                }
                let o = CustomObj {
                    obj: stamp(crd, j),
                    created: unix_now(),
                    uid: crate::uid::new(),
                    generation: 1,
                    managed,
                };
                s.custom
                    .entry(crd.name.clone())
                    .or_default()
                    .insert(key.clone(), o);
                let v = one(&s, crd, version, &key.0, &key.1)
                    .map(|v| v.json)
                    .unwrap_or_default();
                return Resp::json(201, v);
            };
            let body = match body_of(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(cur_view) = one(&s, crd, version, &key.0, name) else {
                return not_found(name);
            };
            let mut managed = cur.managed.clone();
            if let Some(rv) = body
                .at(&["metadata", "resourceVersion"])
                .and_then(Json::str)
            {
                if rv != cur_view.rv && !rv.is_empty() {
                    return status_err(
                        409,
                        "Conflict",
                        &format!("Operation cannot be fulfilled on {res} \"{name}\": the object has been modified; please apply your changes to the latest version and try again"),
                    );
                }
            }
            let old_json = Json::parse(&cur_view.json).unwrap_or(Json::Null);
            let mut new = if is_apply {
                match crate::ssa::apply(
                    &mut managed,
                    Some(&old_json),
                    &body,
                    &manager,
                    force,
                    crate::ssa::Keys::Schema(schema_of(crd, version)),
                    &mf_api,
                    unix_now(),
                ) {
                    Ok(m) => m,
                    Err(c) => return Resp::json(409, crate::ssa::conflict_status(&c)),
                }
            } else if req.method == "PATCH" {
                let mut base = old_json.clone();
                if let Err(r) = patch(&mut base, req, &body, crd) {
                    return r;
                }
                base
            } else {
                body
            };
            if !is_apply {
                crate::ssa::record_update(
                    &mut managed,
                    Some(&old_json),
                    &new,
                    &manager,
                    crate::ssa::Keys::Schema(schema_of(crd, version)),
                    &mf_api,
                    unix_now(),
                );
            }
            if new
                .at(&["metadata", "name"])
                .and_then(Json::str)
                .is_some_and(|n| n != name)
            {
                return status_err(
                    400,
                    "BadRequest",
                    "the name of the object does not match the name in the URL",
                );
            }
            new.set_path_name(name);
            // status 子资源：主资源不改 status，/status 只改 status
            if status_sub {
                match sub {
                    Some(_) => {
                        let st = new.get("status").cloned();
                        new = cur.obj.clone();
                        match st {
                            Some(v) => new.set("status", v),
                            None => {
                                new.remove("status");
                            }
                        }
                    }
                    None => match cur.obj.get("status") {
                        Some(v) => new.set("status", v.clone()),
                        None => {
                            new.remove("status");
                        }
                    },
                }
            }
            let (_, j) = match admit(
                crd,
                version,
                t.ns.as_deref(),
                new,
                strict(req),
                Some(&cur.obj),
            ) {
                Ok(x) => x,
                Err(r) => return r,
            };
            let j = match hooked(
                crd,
                version,
                t.ns.as_deref(),
                sub,
                "UPDATE",
                name,
                j,
                Some(&old_json),
                Some(&cur.obj),
            ) {
                Ok(j) => j,
                Err(r) => return r,
            };
            let generation = if spec_part(&j) != spec_part(&cur.obj) {
                cur.generation + 1
            } else {
                cur.generation
            };
            let o = CustomObj {
                obj: stamp(crd, j),
                created: cur.created,
                uid: cur.uid.clone(),
                generation,
                managed,
            };
            s.custom
                .entry(crd.name.clone())
                .or_default()
                .insert(key.clone(), o);
            let v = one(&s, crd, version, &key.0, &key.1)
                .map(|v| v.json)
                .unwrap_or_default();
            Resp::json(200, v)
        }
        ("DELETE", Some(name), None) => {
            // DeleteOptions.preconditions（uid、resourceVersion）
            if let Some((what, want, have)) = views(&s, crd, version, None)
                .into_iter()
                .find(|v| v.ns == key.0 && v.name == key.1)
                .and_then(|cur| crate::k8s_api::preconditions_check(req, &cur.json))
            {
                return status_err(409, "Conflict", &format!("Operation cannot be fulfilled on {res} \"{name}\": Precondition failed: {what} in precondition: {want}, {what} in object meta: {have}"));
            }
            if let Some(cur) = one(&s, crd, version, &key.0, name) {
                if let Err(r) = crate::webhook::at_store(
                    crate::webhook::Attrs::custom(crd, version, None, &key.0, name, "DELETE"),
                    None,
                    Json::parse(&cur.json).ok().as_ref(),
                ) {
                    return r;
                }
            }
            match s.custom.get_mut(&crd.name).and_then(|m| m.remove(&key)) {
                Some(o) => {
                    let out = obj_view(crd, version, &o).json;
                    // 记下删除（watch 看到 DELETED）
                    views(&s, crd, version, None);
                    Resp::json(200, out)
                }
                None => not_found(name),
            }
        }
        _ => status_err(
            405,
            "MethodNotAllowed",
            "method not allowed on this resource",
        ),
    }
}

trait SetName {
    fn set_path_name(&mut self, name: &str);
}

impl SetName for Json {
    fn set_path_name(&mut self, name: &str) {
        if self.get("metadata").is_none() {
            self.set("metadata", Json::Obj(vec![]));
        }
        if let Some(m) = self.get_mut("metadata") {
            m.set("name", Json::Str(name.into()));
        }
    }
}

fn scale_json(obj: &Json, ns: &str, name: &str, spec_p: &str, status_p: &str) -> String {
    scale_json_sel(obj, ns, name, spec_p, status_p, None)
}

/// 带 labelSelectorPath 的 Scale（status.selector 是那个路径上的字符串）
fn scale_json_sel(
    obj: &Json,
    ns: &str,
    name: &str,
    spec_p: &str,
    status_p: &str,
    sel_p: Option<&str>,
) -> String {
    let n = |p: &str| jsonpath(obj, p).and_then(Json::u64).unwrap_or(0);
    let mut status = Obj::new().n("replicas", n(status_p));
    if let Some(sel) = sel_p.and_then(|p| jsonpath(obj, p)).and_then(Json::str) {
        status = status.s("selector", sel);
    }
    let mut meta = Obj::new().s("name", name);
    if !ns.is_empty() {
        meta = meta.s("namespace", ns);
    }
    Obj::new()
        .s("apiVersion", "autoscaling/v1")
        .s("kind", "Scale")
        .raw("metadata", &meta.finish())
        .raw("spec", &Obj::new().n("replicas", n(spec_p)).finish())
        .raw("status", &status.finish())
        .finish()
}

fn handle_crd(req: &Req, st: &Shared, t: &Target) -> Resp {
    let mut s = st.lock().unwrap();
    let not_found = |name: &str| {
        status_err(
            404,
            "NotFound",
            &format!("customresourcedefinitions.apiextensions.k8s.io \"{name}\" not found"),
        )
    };
    let view_of = |c: &Crd| crate::k8s::finish_rv(c.to_json());
    match (req.method.as_str(), t.name.as_deref(), t.sub.as_deref()) {
        ("GET", None, None) => {
            let (sel, fsel) = match selectors(req) {
                Ok(x) => x,
                Err(r) => return r,
            };
            let items: Vec<View> = crd_views(&s)
                .into_iter()
                .filter(|v| sel.matches(&v.labels) && fsel.matches(v))
                .collect();
            if req.accept.contains("as=Table") {
                let rv = list_rv(&items);
                return Resp::json(200, table(None, "v1", &items, &rv, false));
            }
            Resp::json(
                200,
                list_json(
                    "apiextensions.k8s.io/v1",
                    "CustomResourceDefinitionList",
                    items,
                ),
            )
        }
        ("GET", Some(name), _) => match crd_one(&s, name) {
            Some(v) => {
                if req.accept.contains("as=Table") {
                    let rv = v.rv.clone();
                    return Resp::json(200, table(None, "v1", &[v], &rv, false));
                }
                Resp::json(200, v.json)
            }
            None => not_found(name),
        },
        ("POST", None, None) => {
            let body = match body_of(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let c = match Crd::parse(&body, crate::uid::new(), unix_now()) {
                Ok(c) => c,
                Err(e) => {
                    let name = body
                        .at(&["metadata", "name"])
                        .and_then(Json::str)
                        .unwrap_or("");
                    return status_err(
                        422,
                        "Invalid",
                        &format!("CustomResourceDefinition.apiextensions.k8s.io {name:?} is invalid: {e}"),
                    );
                }
            };
            if s.crds.contains_key(&c.name) {
                return status_err(
                    409,
                    "AlreadyExists",
                    &format!(
                        "customresourcedefinitions.apiextensions.k8s.io \"{}\" already exists",
                        c.name
                    ),
                );
            }
            if let Some(o) = s.crds.values().find(|o| {
                o.group == c.group
                    && (o.kind == c.kind || c.short.iter().any(|x| o.short.contains(x)))
            }) {
                return status_err(
                    422,
                    "Invalid",
                    &format!("CustomResourceDefinition.apiextensions.k8s.io {:?} is invalid: spec.names: kind or short names conflict with {}", c.name, o.name),
                );
            }
            let name = c.name.clone();
            s.crds.insert(name.clone(), c);
            Resp::json(201, crd_one(&s, &name).map(|v| v.json).unwrap_or_default())
        }
        ("PUT" | "PATCH", Some(name), None | Some("status")) => {
            let Some(cur) = s.crds.get(name).cloned() else {
                return not_found(name);
            };
            let body = match body_of(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let new = if req.method == "PATCH" {
                let cur_json = crd_one(&s, name).map(|v| v.json).unwrap_or_default();
                let mut base = Json::parse(&cur_json).unwrap_or(Json::Null);
                if req.ctype.contains("json-patch") {
                    if let Err(e) = crate::k8s_api::json_patch(&mut base, &body) {
                        return status_err(422, "Invalid", &e);
                    }
                } else if req.ctype.contains("strategic-merge-patch") {
                    if let Err(e) = crate::smp::apply(&mut base, &body) {
                        return status_err(422, "Invalid", &e);
                    }
                } else {
                    merge_patch(&mut base, &body);
                }
                base
            } else {
                body
            };
            let c = match Crd::parse(&new, cur.uid.clone(), cur.created) {
                Ok(c) => c,
                Err(e) => {
                    return status_err(
                        422,
                        "Invalid",
                        &format!(
                        "CustomResourceDefinition.apiextensions.k8s.io {name:?} is invalid: {e}"
                    ),
                    )
                }
            };
            if c.name != cur.name {
                return status_err(
                    400,
                    "BadRequest",
                    "the name of the object does not match the name in the URL",
                );
            }
            if c.group != cur.group || c.plural != cur.plural || c.namespaced != cur.namespaced {
                return status_err(
                    422,
                    "Invalid",
                    &format!("CustomResourceDefinition.apiextensions.k8s.io {name:?} is invalid: spec: group, names.plural and scope are immutable"),
                );
            }
            let name = c.name.clone();
            s.crds.insert(name.clone(), c);
            Resp::json(200, crd_one(&s, &name).map(|v| v.json).unwrap_or_default())
        }
        ("DELETE", Some(name), None) => {
            if let Some((what, want, have)) = crd_one(&s, name)
                .and_then(|cur| crate::k8s_api::preconditions_check(req, &cur.json))
            {
                return status_err(409, "Conflict", &format!("Operation cannot be fulfilled on customresourcedefinitions.apiextensions.k8s.io \"{name}\": Precondition failed: {what} in precondition: {want}, {what} in object meta: {have}"));
            }
            match s.crds.remove(name) {
                Some(c) => {
                    // 和 k8s 一样：删掉 CRD 会删掉它的所有对象
                    s.custom.remove(&c.name);
                    let out = view_of(&c).0;
                    crd_views(&s);
                    Resp::json(200, out)
                }
                None => not_found(name),
            }
        }
        _ => status_err(
            405,
            "MethodNotAllowed",
            "method not allowed on this resource",
        ),
    }
}

/// `?watch=true` 的自定义资源和 CRD。
pub fn watch<W: Write>(stream: &mut W, req: &Req, st: &Shared) -> std::io::Result<()> {
    let bad = |stream: &mut W| {
        crate::api::write_resp(
            stream,
            &status_err(
                404,
                "NotFound",
                "the server could not find the requested resource",
            ),
        )
    };
    let Some(t) = parse_path(&req.path).filter(|t| t.name.is_none()) else {
        return bad(stream);
    };
    let table_wanted = req.accept.contains("as=Table");
    if t.group == GROUP && t.plural == "customresourcedefinitions" {
        return crate::k8s_api::watch_loop(
            stream,
            req,
            "CustomResourceDefinition",
            "apiextensions.k8s.io/v1",
            CRD_KEY,
            None,
            || crd_views(&st.lock().unwrap()),
            |v: &View| {
                if table_wanted {
                    table(None, "v1", std::slice::from_ref(v), &v.rv, false)
                } else {
                    v.json.clone()
                }
            },
        );
    }
    let Some(crd) = find(&st.lock().unwrap(), &t.group, &t.plural).cloned() else {
        return bad(stream);
    };
    if crd.version(&t.version).is_none() {
        return bad(stream);
    }
    // 要 protobuf 的事件流：kube-apiserver 协商到 protobuf（自定义资源的序列化器里有它），回 200 和
    // protobuf 的事件流，第一个事件编不了（unstructured 的对象）就把流结束掉。这里一开始就结束
    // （APIService 这类有 protobuf 编码的内置扩展资源照常）
    if crate::api::wants_protobuf()
        && crate::pbx::meta_target().is_none()
        && !crate::pbx::known(&format!("{}/{}", crd.group, t.version), &crd.kind)
    {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {};stream=watch\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
            crate::pbx::MEDIA
        )?;
        return stream.flush();
    }
    if let Err(r) = check_fields(req, crd.version(&t.version)) {
        return crate::api::write_resp(stream, &r);
    }
    let version = t.version.clone();
    let api = format!("{}/{version}", crd.group);
    let ns = t.ns.clone();
    let key = cr_key(&crd.name, &version);
    crate::k8s_api::watch_loop(
        stream,
        req,
        &crd.kind,
        &api,
        &key,
        ns.clone(),
        || {
            // conversion webhook：先不拿锁把要转的对象转好（失败时这一轮显示存的内容，下一轮再试）
            let _ = crate::conversion::prefill(st, &crd, &version, ns.as_deref(), None);
            let s = st.lock().unwrap();
            // CRD 被删掉了：对象都没了（watch 看到 DELETED）
            match by_name(&s, &crd.name) {
                Some(c) => views(&s, c, &version, ns.as_deref()),
                None => vec![],
            }
        },
        |v: &View| {
            if table_wanted {
                table(Some(&crd), &version, std::slice::from_ref(v), &v.rv, false)
            } else {
                v.json.clone()
            }
        },
    )
}

// ------------------------------------------------------------------ 发现文档

fn resource_entry(
    name: &str,
    singular: &str,
    kind: &str,
    namespaced: bool,
    verbs: &str,
    short: &[String],
    cats: &[String],
) -> String {
    Obj::new()
        .s("name", name)
        .s("singularName", singular)
        .b("namespaced", namespaced)
        .s("kind", kind)
        .raw("verbs", verbs)
        .raw("shortNames", &json::str_arr(short))
        .raw("categories", &json::str_arr(cats))
        .finish()
}

/// `/apis/<g>/<v>` 的 APIResourceList；不是自定义的组版本返回 None。
pub fn resource_list(s: &State, gv: &str) -> Option<String> {
    // 指标 API（metrics.rs）：只读、不存储
    if let Some(l) = crate::metrics::resource_list(gv) {
        return Some(l);
    }
    // 聚合的 API 服务器（aggregator.rs）回的 APIResourceList
    if let Some(l) = crate::aggregator::resource_list(gv) {
        return Some(l);
    }
    let all = r#"["create","delete","get","list","patch","update","watch"]"#;
    let mut items = Vec::new();
    if gv == "apiextensions.k8s.io/v1" {
        items.push(resource_entry(
            "customresourcedefinitions",
            "customresourcedefinition",
            "CustomResourceDefinition",
            false,
            all,
            &["crd".into(), "crds".into()],
            &["api-extensions".into()],
        ));
        items.push(resource_entry(
            "customresourcedefinitions/status",
            "",
            "CustomResourceDefinition",
            false,
            r#"["get","patch","update"]"#,
            &[],
            &[],
        ));
    } else {
        let (g, v) = gv.split_once('/')?;
        let builtin = crate::extres::all().iter().filter(|c| c.group == g);
        for c in s.crds.values().filter(|c| c.group == g).chain(builtin) {
            let Some(ver) = c.version(v) else { continue };
            items.push(resource_entry(
                &c.plural,
                &c.singular,
                &c.kind,
                c.namespaced,
                all,
                &c.short,
                &c.categories,
            ));
            if ver.status {
                items.push(resource_entry(
                    &format!("{}/status", c.plural),
                    "",
                    &c.kind,
                    c.namespaced,
                    r#"["get","patch","update"]"#,
                    &[],
                    &[],
                ));
            }
            if ver.scale.is_some() {
                items.push(resource_entry(
                    &format!("{}/scale", c.plural),
                    "",
                    "Scale",
                    c.namespaced,
                    r#"["get","patch","update"]"#,
                    &[],
                    &[],
                ));
            }
        }
        if items.is_empty() {
            return None;
        }
        // 内置组版本里加了扩展资源（storage.k8s.io/v1 的 CSIDriver 等）：合上原来的资源
        if crate::extres::builtin_gv(gv) {
            if let Some(Json::Arr(more)) = crate::k8s_api::resource_list(gv)
                .and_then(|l| Json::parse(&l).ok())
                .and_then(|l| l.get("resources").cloned())
            {
                items.extend(more.iter().map(|r| r.to_string()));
            }
        }
    }
    Some(
        Obj::new()
            .s("kind", "APIResourceList")
            .s("apiVersion", "v1")
            .s("groupVersion", gv)
            .raw("resources", &json::arr(items))
            .finish(),
    )
}

/// `/apis` 里要加上的组：apiextensions.k8s.io 和每个 CRD 的组（版本按 CRD 里的顺序，第一个是首选）。
pub fn groups(s: &State) -> Vec<(String, Vec<String>)> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    out.insert(GROUP.into(), vec!["v1".into()]);
    let builtin = crate::extres::all().iter().filter(|c| {
        !c.versions
            .iter()
            .any(|v| crate::extres::builtin_gv(&format!("{}/{}", c.group, v.name)))
    });
    for c in s.crds.values().chain(builtin) {
        let e = out.entry(c.group.clone()).or_default();
        for v in c.versions.iter().filter(|v| v.served) {
            if !e.contains(&v.name) {
                e.push(v.name.clone());
            }
        }
    }
    // 指标 API（metrics.rs）
    for (g, vs) in crate::metrics::groups() {
        out.insert(g, vs);
    }
    // 聚合的 API 服务器（aggregator.rs）：可用的 APIService 的组版本
    for (g, v) in crate::aggregator::groups() {
        let e = out.entry(g).or_default();
        if !e.contains(&v) {
            e.push(v);
        }
    }
    out.into_iter().filter(|(_, v)| !v.is_empty()).collect()
}

/// OpenAPI v3：自定义组版本的文档（`kubectl explain` 用），以及在索引里加上它们。
pub fn openapi(s: &State, path: &str) -> Option<String> {
    let p = path.trim_end_matches('/');
    if p == "/openapi/v3" {
        let mut idx = Json::parse(&crate::openapi::index()).ok()?;
        let mut extra = Vec::new();
        for (g, vs) in groups(s) {
            for v in vs {
                let gv = format!("{g}/{v}");
                // 没有文档的组版本（指标 API）不列；聚合的 API 服务器用它自己的文档（aggregator.rs）
                let Some(hash) = doc(s, &gv)
                    .or_else(|| crate::aggregator::openapi(&gv))
                    .map(|d| json::fnv(&d))
                else {
                    continue;
                };
                extra.push((
                    format!("apis/{gv}"),
                    Json::Obj(vec![(
                        "serverRelativeURL".into(),
                        Json::Str(format!("/openapi/v3/apis/{gv}?hash={hash:016X}")),
                    )]),
                ));
            }
        }
        if let Some(Json::Obj(paths)) = idx.get_mut("paths") {
            paths.extend(extra);
        }
        return Some(idx.to_string());
    }
    let gv = p.strip_prefix("/openapi/v3/apis/")?;
    let Some(custom) = doc(s, gv) else {
        return crate::aggregator::openapi(gv);
    };
    // 内置组版本：合上内置资源的文档
    if crate::extres::builtin_gv(gv) {
        if let (Ok(mut a), Some(Ok(b))) = (
            Json::parse(&custom),
            crate::openapi::serve(p).map(|d| Json::parse(&d)),
        ) {
            for key in [&["paths"][..], &["components", "schemas"][..]] {
                let extra: Vec<(String, Json)> =
                    b.at(key).and_then(Json::obj).unwrap_or_default().to_vec();
                let mut cur = &mut a;
                for k in key {
                    cur = cur.get_mut(k).expect("doc layout");
                }
                if let Json::Obj(m) = cur {
                    for (k, v) in extra {
                        if !m.iter().any(|(x, _)| *x == k) {
                            m.push((k, v));
                        }
                    }
                }
            }
            return Some(a.to_string());
        }
    }
    Some(custom)
}

fn doc(s: &State, gv: &str) -> Option<String> {
    let (g, v) = gv.split_once('/')?;
    const META: &str = "io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta";
    let meta_ref = || {
        Json::parse(&format!(
            r##"{{"allOf":[{{"$ref":"#/components/schemas/{META}"}}]}}"##
        ))
        .unwrap_or(Json::Null)
    };
    let mut paths = Obj::new();
    let mut schemas = Obj::new().raw(META, &crate::openapi::object_meta());
    let mut any = false;
    let crds: Vec<&Crd> = if g == GROUP && v == "v1" {
        vec![]
    } else {
        let builtin = crate::extres::all().iter().filter(|c| c.group == g);
        s.crds
            .values()
            .filter(|c| c.group == g)
            .chain(builtin)
            .collect()
    };
    if g == GROUP && v == "v1" {
        any = true;
        schemas = schemas.raw(
            "io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceDefinition",
            &Obj::new()
                .s("type", "object")
                .raw(
                    "x-kubernetes-group-version-kind",
                    r#"[{"group":"apiextensions.k8s.io","version":"v1","kind":"CustomResourceDefinition"}]"#,
                )
                .s("description", "CustomResourceDefinition: a new resource type served by akd.")
                .raw("properties", &format!(r##"{{"apiVersion":{{"type":"string"}},"kind":{{"type":"string"}},"metadata":{{"allOf":[{{"$ref":"#/components/schemas/{META}"}}]}},"spec":{{"type":"object","x-kubernetes-preserve-unknown-fields":true}},"status":{{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}}"##))
                .finish(),
        );
        let (c, one) = ops(
            "CustomResourceDefinition",
            GROUP,
            "v1",
            "io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceDefinition",
        );
        paths = paths
            .raw(
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
                &c,
            )
            .raw(
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions/{name}",
                &one,
            );
    }
    for c in crds {
        let Some(ver) = c.version(v) else { continue };
        any = true;
        let rev: String = c.group.split('.').rev().collect::<Vec<_>>().join(".");
        let sname = format!("{rev}.{v}.{}", c.kind);
        let mut sch = ver.schema.clone().unwrap_or(Json::Obj(vec![]));
        // apiVersion / kind / metadata 总是有（kubectl explain 要）
        if let Json::Obj(_) = sch {
            if sch.get("properties").is_none() {
                sch.set("properties", Json::Obj(vec![]));
            }
            if let Some(Json::Obj(p)) = sch.get_mut("properties") {
                for (k, d) in [
                    ("apiVersion", "APIVersion defines the versioned schema of this representation of an object."),
                    ("kind", "Kind is a string value representing the REST resource this object represents."),
                ] {
                    if !p.iter().any(|(x, _)| x == k) {
                        p.push((k.into(), Json::Obj(vec![("type".into(), Json::Str("string".into())), ("description".into(), Json::Str(d.into()))])));
                    }
                }
                p.retain(|(x, _)| x != "metadata");
                p.push(("metadata".into(), meta_ref()));
            }
            sch.set(
                "x-kubernetes-group-version-kind",
                Json::parse(&format!(
                    r#"[{{"group":"{}","version":"{v}","kind":"{}"}}]"#,
                    c.group, c.kind
                ))
                .unwrap_or(Json::Null),
            );
        }
        schemas = schemas.raw(&sname, &sch.to_string());
        let coll = if c.namespaced {
            format!("/apis/{gv}/namespaces/{{namespace}}/{}", c.plural)
        } else {
            format!("/apis/{gv}/{}", c.plural)
        };
        let (cl, one) = ops(&c.kind, &c.group, v, &sname);
        paths = paths.raw(&coll, &cl).raw(&format!("{coll}/{{name}}"), &one);
    }
    if !any {
        return None;
    }
    Some(
        Obj::new()
            .s("openapi", "3.0.0")
            .raw(
                "info",
                r#"{"title":"agent-kernel","version":"v1.30.0-agent-kernel"}"#,
            )
            .raw("paths", &paths.finish())
            .raw(
                "components",
                &Obj::new().raw("schemas", &schemas.finish()).finish(),
            )
            .finish(),
    )
}

/// 集合路径和单个对象路径的操作。PATCH 声明了 `fieldValidation` 参数，kubectl 才会把字段校验交给服务端
/// （不然它要下载 OpenAPI v2 自己校验）。
fn ops(kind: &str, group: &str, version: &str, schema: &str) -> (String, String) {
    let op = |action: &str| {
        let mut o = Obj::new()
            .s("operationId", &format!("{action}{kind}"))
            .s("x-kubernetes-action", action)
            .raw(
                "x-kubernetes-group-version-kind",
                &Obj::new().s("group", group).s("version", version).s("kind", kind).finish(),
            )
            .raw(
                "responses",
                &format!(r##"{{"200":{{"description":"OK","content":{{"application/json":{{"schema":{{"$ref":"#/components/schemas/{schema}"}}}}}}}}}}"##),
            );
        if action == "patch" {
            let body = r#"{"schema":{"type":"object"}}"#;
            o = o.raw(
                "requestBody",
                &format!(r#"{{"required":true,"content":{{"application/json-patch+json":{body},"application/merge-patch+json":{body},"application/apply-patch+yaml":{body}}}}}"#),
            );
        }
        if matches!(action, "post" | "put" | "patch") {
            o = o.raw(
                "parameters",
                r#"[{"name":"fieldValidation","in":"query","schema":{"type":"string","uniqueItems":true},"description":"Ignore, Warn or Strict: what to do with unknown fields."},{"name":"fieldManager","in":"query","schema":{"type":"string","uniqueItems":true}},{"name":"dryRun","in":"query","schema":{"type":"string","uniqueItems":true}}]"#,
            );
        }
        o.finish()
    };
    (
        Obj::new()
            .raw("get", &op("list"))
            .raw("post", &op("post"))
            .finish(),
        Obj::new()
            .raw("get", &op("get"))
            .raw("put", &op("put"))
            .raw("patch", &op("patch"))
            .raw("delete", &op("delete"))
            .finish(),
    )
}

/// 删命名空间时删掉里面的自定义资源，返回删了几个。
pub fn delete_namespace(s: &mut State, ns: &str) -> usize {
    let mut n = 0;
    for m in s.custom.values_mut() {
        let before = m.len();
        m.retain(|(o, _), _| o != ns);
        n += before - m.len();
    }
    n
}

// ------------------------------------------------------------------ 持久化

pub fn persist_json(s: &State) -> (String, String) {
    let crds = json::arr(s.crds.values().map(crd_json));
    let custom = json::arr(s.custom.iter().map(|(crd, m)| custom_json(crd, m)));
    (crds, custom)
}

/// 一个 CRD 在状态快照里的样子
pub fn crd_json(c: &Crd) -> String {
    {
        Obj::new()
            .s("name", &c.name)
            .s("uid", &c.uid)
            .n("created", c.created)
            .raw("labels", &{
                let mut o = Obj::new();
                for (k, v) in &c.labels {
                    o = o.s(k, v);
                }
                o.finish()
            })
            .raw("spec", &c.spec)
            .finish()
    }
}

/// 一个 CRD 的所有自定义对象在状态快照里的样子（一个 CRD 一项）
pub fn custom_json(crd: &str, m: &BTreeMap<(String, String), CustomObj>) -> String {
    {
        Obj::new()
            .s("name", crd)
            .raw(
                "items",
                &json::arr(m.values().map(|o| {
                    Obj::new()
                        .raw("obj", &o.obj.to_string())
                        .n("created", o.created)
                        .s("uid", &o.uid)
                        .n("generation", o.generation)
                        .raw("managed", &crate::ssa::persist_json(&o.managed).to_string())
                        .finish()
                })),
            )
            .finish()
    }
}

pub fn restore(s: &mut State, j: &Json) -> Result<(), String> {
    for x in j.get("crds").and_then(Json::arr).unwrap_or_default() {
        restore_crd(s, x)?;
    }
    for x in j.get("custom").and_then(Json::arr).unwrap_or_default() {
        restore_custom(s, x)?;
    }
    s.next_custom_uid = j.get("next_custom_uid").and_then(Json::u64).unwrap_or(0);
    Ok(())
}

/// 从快照里的一项恢复一个 CRD
pub fn restore_crd(s: &mut State, x: &Json) -> Result<(), String> {
    {
        let name = x.get("name").and_then(Json::str).unwrap_or("");
        let wrapped = Json::Obj(vec![
            (
                "metadata".into(),
                Json::Obj(vec![
                    ("name".into(), Json::Str(name.into())),
                    (
                        "labels".into(),
                        x.get("labels").cloned().unwrap_or(Json::Obj(vec![])),
                    ),
                ]),
            ),
            ("spec".into(), x.get("spec").cloned().unwrap_or(Json::Null)),
        ]);
        let c = Crd::parse(
            &wrapped,
            // 老的状态文件里是数字：读成空的，由 uid::ensure 补上
            x.get("uid").and_then(Json::str).unwrap_or("").into(),
            x.get("created").and_then(Json::u64).unwrap_or(0),
        )?;
        s.crds.insert(c.name.clone(), c);
    }
    Ok(())
}

/// 从快照里的一项恢复一个 CRD 的所有自定义对象（整个替换）
pub fn restore_custom(s: &mut State, x: &Json) -> Result<(), String> {
    {
        let crd = x.get("name").and_then(Json::str).unwrap_or("").to_string();
        let mut m = BTreeMap::new();
        for o in x.get("items").and_then(Json::arr).unwrap_or_default() {
            let obj = o.get("obj").cloned().unwrap_or(Json::Null);
            let ns = obj
                .at(&["metadata", "namespace"])
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            let name = obj
                .at(&["metadata", "name"])
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            m.insert(
                (ns, name),
                CustomObj {
                    obj,
                    created: o.get("created").and_then(Json::u64).unwrap_or(0),
                    uid: o.get("uid").and_then(Json::str).unwrap_or("").into(),
                    generation: o.get("generation").and_then(Json::u64).unwrap_or(1),
                    managed: crate::ssa::entries_from(o.get("managed")),
                },
            );
        }
        s.custom.insert(crd, m);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRD: &str = r#"{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
      "metadata":{"name":"widgets.example.com"},
      "spec":{"group":"example.com","scope":"Namespaced",
        "names":{"plural":"widgets","singular":"widget","kind":"Widget","shortNames":["wg"]},
        "versions":[{"name":"v1","served":true,"storage":true,
          "subresources":{"status":{},"scale":{"specReplicasPath":".spec.replicas","statusReplicasPath":".status.replicas"}},
          "additionalPrinterColumns":[{"name":"Size","type":"integer","jsonPath":".spec.size"},{"name":"Ready","type":"string","jsonPath":".status.conditions[?(@.type==\"Ready\")].status"}],
          "schema":{"openAPIV3Schema":{"type":"object","properties":{
            "spec":{"type":"object","required":["size"],"properties":{
              "size":{"type":"integer","minimum":1,"maximum":10},
              "color":{"type":"string","enum":["red","blue"],"default":"red"},
              "replicas":{"type":"integer"},
              "extra":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}},
            "status":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}}}]}}"#;

    fn crd() -> Crd {
        Crd::parse(&Json::parse(CRD).unwrap(), crate::uid::new(), 0).unwrap()
    }

    #[test]
    fn schema_prunes_defaults_and_validates() {
        let c = crd();
        let j = Json::parse(r#"{"apiVersion":"example.com/v1","kind":"Widget","metadata":{"name":"w"},"spec":{"size":3,"bogus":1,"extra":{"any":"thing"}}}"#).unwrap();
        let (name, out) = admit(&c, "v1", Some("default"), j.clone(), false, None).unwrap();
        assert_eq!(name, "w");
        assert_eq!(out.at(&["spec", "color"]).and_then(Json::str), Some("red"));
        assert!(out.at(&["spec", "bogus"]).is_none());
        assert_eq!(
            out.at(&["spec", "extra", "any"]).and_then(Json::str),
            Some("thing")
        );
        assert_eq!(
            out.at(&["metadata", "namespace"]).and_then(Json::str),
            Some("default")
        );
        // Strict：不剪，报 unknown field
        let r = admit(&c, "v1", Some("default"), j, true, None).unwrap_err();
        assert!(
            r.body.contains(r#"unknown field \"spec.bogus\""#),
            "{}",
            r.body
        );
        for (bad, want) in [
            (r#"{"spec":{"size":"x"}}"#, "must be of type integer"),
            (r#"{"spec":{"size":20}}"#, "less than or equal to 10"),
            (r#"{"spec":{}}"#, "spec.size: Required value"),
            (
                r#"{"spec":{"size":2,"color":"green"}}"#,
                "Unsupported value",
            ),
        ] {
            let mut j = Json::parse(bad).unwrap();
            j.set("metadata", Json::parse(r#"{"name":"w"}"#).unwrap());
            let r = admit(&c, "v1", Some("default"), j, false, None).unwrap_err();
            assert_eq!(r.code, 422, "{bad}");
            assert!(r.body.contains(want), "{bad}: {}", r.body);
        }
    }

    #[test]
    fn crd_validation_and_paths() {
        assert!(Crd::parse(
            &Json::parse(&CRD.replace("widgets.example.com", "w.example.com")).unwrap(),
            String::new(),
            0
        )
        .is_err());
        assert!(Crd::parse(
            &Json::parse(
                &CRD.replace("\"example.com\"", "\"apps\"")
                    .replace("widgets.example.com", "widgets.apps")
            )
            .unwrap(),
            String::new(),
            0
        )
        .is_err());
        assert_eq!(
            parse_path("/apis/example.com/v1/namespaces/ns/widgets/w/status"),
            Some(Target {
                group: "example.com".into(),
                version: "v1".into(),
                ns: Some("ns".into()),
                plural: "widgets".into(),
                name: Some("w".into()),
                sub: Some("status".into()),
            })
        );
        let j = Json::parse(r#"{"status":{"conditions":[{"type":"A","status":"x"},{"type":"Ready","status":"True"}]},"spec":{"items":[5,6]}}"#).unwrap();
        assert_eq!(
            jsonpath(&j, r#".status.conditions[?(@.type=="Ready")].status"#).and_then(Json::str),
            Some("True")
        );
        assert_eq!(jsonpath(&j, ".spec.items[1]").and_then(Json::u64), Some(6));
        assert_eq!(parse_time("2026-12-25T00:00:00Z"), Some(1798156800));
    }

    fn rules_crd(spec_schema: &str) -> Result<Crd, String> {
        let j = CRD.replace(
            r#""spec":{"type":"object","required":["size"],"properties":{
              "size":{"type":"integer","minimum":1,"maximum":10},
              "color":{"type":"string","enum":["red","blue"],"default":"red"},
              "replicas":{"type":"integer"},
              "extra":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}"#,
            &format!(r#""spec":{spec_schema}"#),
        );
        Crd::parse(&Json::parse(&j).unwrap(), String::new(), 0)
    }

    fn obj(spec: &str) -> Json {
        Json::parse(&format!(
            r#"{{"apiVersion":"example.com/v1","kind":"Widget","metadata":{{"name":"w"}},"spec":{spec}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn cel_rules_full() {
        // messageExpression、reason、按 schema 类型的值（date-time 是 timestamp）
        let c = rules_crd(
            r#"{"type":"object","properties":{
                "start":{"type":"string","format":"date-time"},
                "end":{"type":"string","format":"date-time"},
                "mem":{"type":"string"},
                "items":{"type":"array","maxItems":10,"x-kubernetes-list-type":"map","x-kubernetes-list-map-keys":["name"],
                  "items":{"type":"object","properties":{"name":{"type":"string","maxLength":10},"v":{"type":"integer",
                    "x-kubernetes-validations":[{"rule":"self >= oldSelf","message":"v may not decrease"}]}}}}},
              "x-kubernetes-validations":[
                {"rule":"!has(self.start) || !has(self.end) || self.end - self.start <= duration('1h')",
                 "messageExpression":"'window is ' + string(self.end - self.start)","reason":"FieldValueForbidden"},
                {"rule":"!has(self.mem) || quantity(self.mem).compareTo(quantity('1Gi')) <= 0","message":"too much","fieldPath":".mem"},
                {"rule":"!oldSelf.hasValue() || !has(oldSelf.value().mem) || self.mem == oldSelf.value().mem","optionalOldSelf":true,"message":"mem is immutable"}]}"#,
        )
        .unwrap();
        let e = admit(
            &c,
            "v1",
            Some("d"),
            obj(r#"{"start":"2024-01-01T00:00:00Z","end":"2024-01-01T03:00:00Z"}"#),
            false,
            None,
        )
        .unwrap_err();
        assert!(
            e.body.contains("spec: Forbidden: window is 10800s"),
            "{}",
            e.body
        );
        // optionalOldSelf：新建时也检查
        let e = admit(&c, "v1", Some("d"), obj(r#"{"mem":"2Gi"}"#), false, None).unwrap_err();
        assert!(
            e.body
                .contains("spec.mem: Invalid value: \\\"object\\\": too much"),
            "{}",
            e.body
        );
        let old = obj(r#"{"mem":"1Gi","items":[{"name":"a","v":3},{"name":"b","v":1}]}"#);
        assert!(admit(&c, "v1", Some("d"), old.clone(), false, None).is_ok());
        let e = admit(
            &c,
            "v1",
            Some("d"),
            obj(r#"{"mem":"512Mi"}"#),
            false,
            Some(&old),
        )
        .unwrap_err();
        assert!(e.body.contains("mem is immutable"), "{}", e.body);
        // 列表 map 的元素按键对应旧值：b 换到前面不算减少，a 减少了
        let ok = obj(
            r#"{"mem":"1Gi","items":[{"name":"b","v":1},{"name":"a","v":3},{"name":"c","v":0}]}"#,
        );
        assert!(admit(&c, "v1", Some("d"), ok, false, Some(&old)).is_ok());
        let bad = obj(r#"{"mem":"1Gi","items":[{"name":"a","v":2}]}"#);
        let e = admit(&c, "v1", Some("d"), bad, false, Some(&old)).unwrap_err();
        assert!(
            e.body
                .contains("spec.items[0].v: Invalid value: \\\"integer\\\": v may not decrease"),
            "{}",
            e.body
        );
        // 编译时的静态检查：没有的字段、代价超限、不能对应旧值的位置、reason
        let e = rules_crd(r#"{"type":"object","properties":{"a":{"type":"string"}},"x-kubernetes-validations":[{"rule":"self.b == 'x'"}]}"#).unwrap_err();
        assert!(e.contains("undefined field 'b'"), "{e}");
        let e = rules_crd(r#"{"type":"object","properties":{"l":{"type":"array","items":{"type":"string"}}},"x-kubernetes-validations":[{"rule":"self.l.all(x, self.l.all(y, x == y))"}]}"#).unwrap_err();
        assert!(
            e.contains("estimated rule cost exceeds budget by factor of"),
            "{e}"
        );
        assert!(rules_crd(r#"{"type":"object","properties":{"l":{"type":"array","maxItems":5,"items":{"type":"string","maxLength":8}}},"x-kubernetes-validations":[{"rule":"self.l.all(x, self.l.all(y, x == y))"}]}"#).is_ok());
        let e = rules_crd(r#"{"type":"object","properties":{"l":{"type":"array","items":{"type":"integer","x-kubernetes-validations":[{"rule":"self >= oldSelf"}]}}}}"#).unwrap_err();
        assert!(e.contains("uncorrelatable"), "{e}");
        let e = rules_crd(
            r#"{"type":"object","x-kubernetes-validations":[{"rule":"true","reason":"Nope"}]}"#,
        )
        .unwrap_err();
        assert!(e.contains("reason: Unsupported value"), "{e}");
        let e = rules_crd(r#"{"type":"object","properties":{"a":{"type":"string"}},"x-kubernetes-validations":[{"rule":"true","fieldPath":".b"}]}"#).unwrap_err();
        assert!(e.contains("fieldPath must be a valid path"), "{e}");
        // 根上的 self 有 metadata.name
        let c = rules_crd(r#"{"type":"object","properties":{"a":{"type":"string"}}}"#).unwrap();
        let _ = c;
    }
}
