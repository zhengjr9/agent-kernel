//! 认证与 RBAC。
//!
//! 认证：静态令牌文件（`akd --token-file`），每行 `令牌,用户名,组1|组2`，`#` 开头是注释。
//! 请求带 `Authorization: Bearer <令牌>`。没有配置令牌文件时不做认证（所有请求视为集群管理员），
//! 这只适合本机开发。
//!
//! 授权：Kubernetes 风格 RBAC —— Role / ClusterRole 定义规则（verbs × apiGroups × resources ×
//! resourceNames），RoleBinding / ClusterRoleBinding 把规则授予用户或组。`system:masters` 组拥有一切权限。
//! 子资源写成 `pods/log`、`deployments/scale`。
//!
//! 非 k8s 的原生接口也受同一套 RBAC 管理，归在 `ak.agent` API 组下：
//! `tasks`（/tasks）、`hooks`（/hooks）、`events`（/events）。
use crate::json::{self, Json, Obj};
use crate::state::{Meta, State};

#[derive(Debug, Clone, PartialEq)]
pub struct User {
    pub name: String,
    pub groups: Vec<String>,
}

impl User {
    pub fn admin() -> User {
        User {
            name: "admin".into(),
            groups: vec!["system:masters".into(), "system:authenticated".into()],
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AuthConfig {
    /// None = 不认证
    pub tokens: Option<Vec<(String, User)>>,
    /// 节点加入集群需要的引导令牌（None = 不检查）
    pub node_token: Option<String>,
}

impl AuthConfig {
    pub fn enabled(&self) -> bool {
        self.tokens.is_some()
    }

    pub fn load_tokens(text: &str) -> Result<Vec<(String, User)>, String> {
        let mut out = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let mut parts = l.splitn(3, ',');
            let token = parts.next().unwrap_or("").trim();
            let name = parts.next().unwrap_or("").trim();
            if token.len() < 8 || name.is_empty() {
                return Err(format!(
                    "token file line {}: want 'token,user,group1|group2' with a token of 8+ chars",
                    i + 1
                ));
            }
            let mut groups: Vec<String> = parts
                .next()
                .unwrap_or("")
                .split('|')
                .map(|g| g.trim().trim_matches('"').to_string())
                .filter(|g| !g.is_empty())
                .collect();
            groups.push("system:authenticated".into());
            out.push((
                token.to_string(),
                User {
                    name: name.into(),
                    groups,
                },
            ));
        }
        Ok(out)
    }

    /// 根据 Authorization 头认证；返回 None 表示 401。
    pub fn authenticate(&self, header: Option<&str>) -> Option<User> {
        let Some(tokens) = &self.tokens else {
            return Some(User::admin());
        };
        let tok = header?.strip_prefix("Bearer ")?.trim();
        tokens
            .iter()
            .find(|(t, _)| constant_eq(t, tok))
            .map(|(_, u)| u.clone())
    }
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub verbs: Vec<String>,
    pub api_groups: Vec<String>,
    pub resources: Vec<String>,
    pub resource_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Role {
    /// namespace 为空表示 ClusterRole
    pub meta: Meta,
    pub rules: Vec<Rule>,
    pub created: u64,
}

#[derive(Debug, Clone)]
pub struct Binding {
    /// namespace 为空表示 ClusterRoleBinding
    pub meta: Meta,
    /// Role 或 ClusterRole
    pub role_kind: String,
    pub role_name: String,
    /// (User|Group, 名字)
    pub subjects: Vec<(String, String)>,
    pub created: u64,
}

/// 一次请求要做的事。
#[derive(Debug, Clone, PartialEq)]
pub struct Attr {
    pub verb: String,
    pub group: String,
    pub resource: String,
    pub ns: Option<String>,
    pub name: Option<String>,
}

fn has(list: &[String], x: &str) -> bool {
    list.iter().any(|v| v == "*" || v == x)
}

impl Rule {
    fn allows(&self, a: &Attr) -> bool {
        has(&self.verbs, &a.verb)
            && has(&self.api_groups, &a.group)
            && has(&self.resources, &a.resource)
            && (self.resource_names.is_empty()
                || a.name
                    .as_deref()
                    .map(|n| self.resource_names.iter().any(|r| r == n))
                    .unwrap_or(false))
    }
}

fn subject_matches(b: &Binding, u: &User) -> bool {
    b.subjects.iter().any(|(kind, name)| match kind.as_str() {
        "User" => *name == u.name,
        "Group" => u.groups.contains(name),
        // ServiceAccount 的 subject 存成 "命名空间/名字"
        "ServiceAccount" => name
            .split_once('/')
            .map(|(ns, n)| u.name == format!("system:serviceaccount:{ns}:{n}"))
            .unwrap_or(false),
        _ => false,
    })
}

fn role<'a>(s: &'a State, ns: &str, name: &str) -> Option<&'a Role> {
    s.roles.get(&(ns.to_string(), name.to_string()))
}

pub fn authorize(s: &State, u: &User, a: &Attr) -> bool {
    if u.groups.iter().any(|g| g == "system:masters") {
        return true;
    }
    let allows = |r: Option<&Role>| {
        r.map(|r| r.rules.iter().any(|rule| rule.allows(a)))
            .unwrap_or(false)
    };
    for b in s.bindings.values().filter(|b| subject_matches(b, u)) {
        if b.meta.namespace.is_empty() {
            // ClusterRoleBinding：在所有命名空间生效
            if b.role_kind == "ClusterRole" && allows(role(s, "", &b.role_name)) {
                return true;
            }
        } else if a.ns.as_deref() == Some(b.meta.namespace.as_str()) {
            let r = if b.role_kind == "ClusterRole" {
                role(s, "", &b.role_name)
            } else {
                role(s, &b.meta.namespace, &b.role_name)
            };
            if allows(r) {
                return true;
            }
        }
    }
    false
}

/// kubectl `--as` / `--as-group`：请求带 `Impersonate-User`（和 `Impersonate-Group`）时，检查当前用户
/// 有没有对 users / groups / serviceaccounts 的 `impersonate` 权限，有就换成被伪装的身份。
pub fn impersonate(s: &State, u: &User, req: &crate::api::Req) -> Result<User, String> {
    let target = req.header("impersonate-user");
    let groups = req.headers_all("impersonate-group");
    let Some(target) = target else {
        if !groups.is_empty() {
            return Err("requested impersonation of groups without a user".into());
        }
        return Ok(u.clone());
    };
    let deny = |res: &str, name: &str, ns: Option<&str>| {
        let scope = match ns {
            Some(n) => format!("in the namespace \"{n}\""),
            None => "at the cluster scope".into(),
        };
        format!(
            "{res} \"{name}\" is forbidden: User \"{}\" cannot impersonate resource \"{res}\" in API group \"\" {scope}",
            u.name
        )
    };
    let sa = target
        .strip_prefix("system:serviceaccount:")
        .and_then(|r| r.split_once(':'));
    let check = match sa {
        Some((ns, name)) => (
            Attr {
                verb: "impersonate".into(),
                group: String::new(),
                resource: "serviceaccounts".into(),
                ns: Some(ns.into()),
                name: Some(name.into()),
            },
            deny("serviceaccounts", name, Some(ns)),
        ),
        None => (
            Attr {
                verb: "impersonate".into(),
                group: String::new(),
                resource: "users".into(),
                ns: None,
                name: Some(target.into()),
            },
            deny("users", target, None),
        ),
    };
    if !authorize(s, u, &check.0) {
        return Err(check.1);
    }
    for g in &groups {
        let a = Attr {
            verb: "impersonate".into(),
            group: String::new(),
            resource: "groups".into(),
            ns: None,
            name: Some(g.clone()),
        };
        if !authorize(s, u, &a) {
            return Err(deny("groups", g, None));
        }
    }
    let mut who = match sa {
        Some((ns, name)) => crate::serviceaccount::user_of(ns, name),
        None => User {
            name: target.into(),
            groups: vec![],
        },
    };
    for g in groups {
        if !who.groups.contains(&g) {
            who.groups.push(g);
        }
    }
    if !who.groups.iter().any(|g| g == "system:authenticated") {
        who.groups.push("system:authenticated".into());
    }
    Ok(who)
}

pub fn deny_message(u: &User, a: &Attr) -> String {
    let res = if a.group.is_empty() {
        a.resource.clone()
    } else {
        format!("{}.{}", a.resource, a.group)
    };
    match &a.ns {
        Some(ns) => format!(
            "User \"{}\" cannot {} resource \"{res}\" in the namespace \"{ns}\"",
            u.name, a.verb
        ),
        None => format!(
            "User \"{}\" cannot {} resource \"{res}\" at the cluster scope",
            u.name, a.verb
        ),
    }
}

// ------------------------------------------------------------------ 内置角色

fn rule(verbs: &[&str], groups: &[&str], resources: &[&str]) -> Rule {
    let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect();
    Rule {
        verbs: v(verbs),
        api_groups: v(groups),
        resources: v(resources),
        resource_names: vec![],
    }
}

/// 开启认证时创建的默认 ClusterRole（已存在则不覆盖）。
pub fn bootstrap(s: &mut State) {
    let read = ["get", "list", "watch"];
    let write = [
        "get", "list", "watch", "create", "update", "patch", "delete",
    ];
    let defaults = [
        ("cluster-admin", vec![rule(&["*"], &["*"], &["*"])]),
        (
            "view",
            vec![
                rule(
                    &read,
                    &["", "apps", "batch"],
                    &[
                        "pods",
                        "pods/log",
                        "nodes",
                        "namespaces",
                        "configmaps",
                        "services",
                        "serviceaccounts",
                        "events",
                        "persistentvolumeclaims",
                        "jobs",
                        "deployments",
                        "replicasets",
                        "daemonsets",
                        "statefulsets",
                        "cronjobs",
                    ],
                ),
                rule(&read, &["coordination.k8s.io"], &["leases"]),
                rule(
                    &read,
                    &["networking.k8s.io"],
                    &["networkpolicies", "ingresses", "ingressclasses"],
                ),
                rule(&read, &[""], &["endpoints"]),
                rule(&read, &["discovery.k8s.io"], &["endpointslices"]),
                rule(&read, &["events.k8s.io"], &["events"]),
                rule(&read, &["ak.agent"], &["tasks", "events"]),
            ],
        ),
        (
            "edit",
            vec![
                rule(
                    &write,
                    &["", "apps", "batch"],
                    &[
                        "pods",
                        "pods/log",
                        "pods/exec",
                        "configmaps",
                        "secrets",
                        "services",
                        "serviceaccounts",
                        "serviceaccounts/token",
                        "persistentvolumeclaims",
                        "jobs",
                        "deployments",
                        "deployments/scale",
                        "deployments/rollback",
                        "replicasets",
                        "replicasets/scale",
                        "services/proxy",
                        "daemonsets",
                        "statefulsets",
                        "statefulsets/scale",
                        "cronjobs",
                    ],
                ),
                rule(
                    &read,
                    &[""],
                    &["nodes", "namespaces", "events", "persistentvolumes"],
                ),
                rule(&read, &["storage.k8s.io"], &["storageclasses"]),
                rule(&write, &["coordination.k8s.io"], &["leases"]),
                rule(
                    &write,
                    &["networking.k8s.io"],
                    &["networkpolicies", "ingresses"],
                ),
                rule(&read, &["networking.k8s.io"], &["ingressclasses"]),
                rule(&read, &[""], &["endpoints"]),
                rule(&read, &["discovery.k8s.io"], &["endpointslices"]),
                rule(&read, &["events.k8s.io"], &["events"]),
                rule(&["get", "list", "create"], &["ak.agent"], &["tasks"]),
                rule(&read, &["ak.agent"], &["events"]),
            ],
        ),
        (
            // 给外部 AI Agent 用：管理 Hook、提交任务、订阅事件，看得到集群但改不了工作负载
            "ai-agent",
            vec![
                rule(&write, &["ak.agent"], &["hooks", "tasks"]),
                rule(&read, &["ak.agent"], &["events"]),
                rule(
                    &read,
                    &["", "apps", "batch"],
                    &[
                        "pods",
                        "pods/log",
                        "nodes",
                        "jobs",
                        "deployments",
                        "daemonsets",
                        "statefulsets",
                        "cronjobs",
                        "services",
                    ],
                ),
            ],
        ),
    ];
    for (name, rules) in defaults {
        let key = (String::new(), name.to_string());
        s.roles.entry(key).or_insert_with(|| Role {
            meta: Meta {
                name: name.into(),
                namespace: String::new(),
                labels: vec![("kubernetes.io/bootstrapping".into(), "rbac-defaults".into())],
                owner: None,
            },
            rules,
            created: crate::state::unix_now(),
        });
    }
}

// ------------------------------------------------------------------ 清单与 JSON

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .map(|a| a.iter().filter_map(|x| x.str().map(String::from)).collect())
        .unwrap_or_default()
}

pub fn parse_rules(j: &Json) -> Result<Vec<Rule>, String> {
    let mut out = Vec::new();
    for r in j.get("rules").and_then(Json::arr).unwrap_or(&[]) {
        let rule = Rule {
            verbs: strs(r.get("verbs")),
            api_groups: strs(r.get("apiGroups")),
            resources: strs(r.get("resources")),
            resource_names: strs(r.get("resourceNames")),
        };
        if rule.verbs.is_empty() || rule.resources.is_empty() {
            return Err("each rule needs verbs and resources".into());
        }
        out.push(rule);
    }
    Ok(out)
}

pub fn parse_binding(
    j: &Json,
    namespaced: bool,
    binding_ns: &str,
) -> Result<(String, String, Vec<(String, String)>), String> {
    let rr = j.get("roleRef").ok_or("roleRef is required")?;
    let kind = rr
        .get("kind")
        .and_then(Json::str)
        .ok_or("roleRef.kind is required")?;
    if kind != "ClusterRole" && !(namespaced && kind == "Role") {
        return Err(format!("roleRef.kind {kind} is not allowed here"));
    }
    let name = rr
        .get("name")
        .and_then(Json::str)
        .ok_or("roleRef.name is required")?;
    let mut subjects = Vec::new();
    for sj in j.get("subjects").and_then(Json::arr).unwrap_or(&[]) {
        let k = sj
            .get("kind")
            .and_then(Json::str)
            .ok_or("subjects[].kind is required")?;
        let name = sj
            .get("name")
            .and_then(Json::str)
            .ok_or("subjects[].name is required")?;
        match k {
            "User" | "Group" => subjects.push((k.to_string(), name.to_string())),
            "ServiceAccount" => {
                let ns = sj
                    .get("namespace")
                    .and_then(Json::str)
                    .filter(|n| !n.is_empty())
                    .or((!binding_ns.is_empty()).then_some(binding_ns))
                    .ok_or("subjects[].namespace is required for a ServiceAccount")?;
                subjects.push(("ServiceAccount".into(), format!("{ns}/{name}")));
            }
            _ => {
                return Err(format!(
                    "subject kind {k} is not supported (use User, Group or ServiceAccount)"
                ))
            }
        }
    }
    Ok((kind.into(), name.into(), subjects))
}

pub fn rules_json(rules: &[Rule]) -> String {
    json::arr(rules.iter().map(|r| {
        Obj::new()
            .raw("verbs", &json::str_arr(&r.verbs))
            .raw("apiGroups", &json::str_arr(&r.api_groups))
            .raw("resources", &json::str_arr(&r.resources))
            .raw("resourceNames", &json::str_arr(&r.resource_names))
            .finish()
    }))
}

pub fn role_json(r: &Role) -> String {
    let kind = if r.meta.namespace.is_empty() {
        "ClusterRole"
    } else {
        "Role"
    };
    Obj::new()
        .s("apiVersion", "rbac.authorization.k8s.io/v1")
        .s("kind", kind)
        .raw(
            "metadata",
            &crate::k8s::meta_json(&r.meta, &format!("role-{}", r.meta.name), r.created),
        )
        .raw("rules", &rules_json(&r.rules))
        .finish()
}

pub fn binding_json(b: &Binding) -> String {
    let kind = if b.meta.namespace.is_empty() {
        "ClusterRoleBinding"
    } else {
        "RoleBinding"
    };
    Obj::new()
        .s("apiVersion", "rbac.authorization.k8s.io/v1")
        .s("kind", kind)
        .raw(
            "metadata",
            &crate::k8s::meta_json(&b.meta, &format!("binding-{}", b.meta.name), b.created),
        )
        .raw(
            "roleRef",
            &Obj::new()
                .s("apiGroup", "rbac.authorization.k8s.io")
                .s("kind", &b.role_kind)
                .s("name", &b.role_name)
                .finish(),
        )
        .raw(
            "subjects",
            &json::arr(b.subjects.iter().map(|(k, n)| {
                match (k.as_str(), n.split_once('/')) {
                    ("ServiceAccount", Some((ns, name))) => Obj::new()
                        .s("kind", k)
                        .s("name", name)
                        .s("namespace", ns)
                        .finish(),
                    _ => Obj::new().s("kind", k).s("name", n).finish(),
                }
            })),
        )
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_rbac() {
        let toks = AuthConfig::load_tokens(
            "# c\nadmintoken1,alice,system:masters\nviewtoken12,bob,devs|qa\n",
        )
        .unwrap();
        let cfg = AuthConfig {
            tokens: Some(toks),
            node_token: None,
        };
        assert_eq!(
            cfg.authenticate(Some("Bearer viewtoken12")).unwrap().name,
            "bob"
        );
        assert!(cfg.authenticate(Some("Bearer nope")).is_none());
        assert!(cfg.authenticate(None).is_none());
        assert!(AuthConfig::load_tokens("short,x\n").is_err());

        let mut s = State::default();
        bootstrap(&mut s);
        let bob = cfg.authenticate(Some("Bearer viewtoken12")).unwrap();
        let a = |verb: &str, group: &str, res: &str, ns: Option<&str>| Attr {
            verb: verb.into(),
            group: group.into(),
            resource: res.into(),
            ns: ns.map(String::from),
            name: None,
        };
        assert!(!authorize(
            &s,
            &bob,
            &a("list", "", "pods", Some("default"))
        ));
        // 在 dev 命名空间把 view 授予组 devs
        s.bindings.insert(
            ("dev".into(), "devs-view".into()),
            Binding {
                meta: Meta {
                    name: "devs-view".into(),
                    namespace: "dev".into(),
                    ..Meta::default()
                },
                role_kind: "ClusterRole".into(),
                role_name: "view".into(),
                subjects: vec![("Group".into(), "devs".into())],
                created: 0,
            },
        );
        assert!(authorize(&s, &bob, &a("list", "", "pods", Some("dev"))));
        assert!(authorize(&s, &bob, &a("get", "", "pods/log", Some("dev"))));
        assert!(!authorize(
            &s,
            &bob,
            &a("list", "", "pods", Some("default"))
        ));
        assert!(!authorize(&s, &bob, &a("delete", "", "pods", Some("dev"))));
        assert!(!authorize(&s, &bob, &a("get", "", "secrets", Some("dev"))));
        let alice = cfg.authenticate(Some("Bearer admintoken1")).unwrap();
        assert!(authorize(
            &s,
            &alice,
            &a("delete", "", "secrets", Some("x"))
        ));
    }
}
