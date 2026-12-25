//! Server-side apply（`PATCH` 的 `application/apply-patch+yaml`，`kubectl apply --server-side`）和
//! `metadata.managedFields`。
//!
//! 每个对象记下每个字段管理者（`fieldManager`）拥有的字段集合，格式和 Kubernetes 的 `FieldsV1` 一样：
//! `f:<字段>` 是对象里的键，`k:{"name":"agent"}` 是按合并键找到的列表元素（列表的合并键和
//! strategic merge patch 用同一张表），`v:"x"` 是按值合并的字符串列表里的一个值，`.` 是列表元素本身。
//! 没有合并键的列表整体算一个字段（atomic）。
//!
//! - Apply：这次配置里的字段归这个管理者（操作 `Apply`）。别的管理者也拥有、而且值不同的字段是冲突，
//!   回 409（`force=true` 时把字段抢过来）。上次 Apply 有、这次没有、别人也不拥有的字段从对象里删掉。
//!   对象不存在时直接创建。
//! - 其他写操作（POST / PUT / PATCH / scale）：改了的字段归这次请求的管理者（操作 `Update`），
//!   从别的管理者那里拿走；删掉的字段从所有管理者那里删掉。Update 不会冲突。
//!
//! 没有做的：按 apiVersion 区分字段集合（一个对象只记一套）、`x-kubernetes-list-type` / `map-keys`
//! （自定义资源的列表都是 atomic）、管理者条目的合并上限。
use crate::json::Json;
use std::collections::BTreeSet;

pub type Path = Vec<String>;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub manager: String,
    /// `Apply` 或 `Update`
    pub op: String,
    pub api_version: String,
    pub time: u64,
    pub fields: BTreeSet<Path>,
    /// 经子资源改的（`scale`）；管理者按 (名字, 操作, 子资源) 区分，和 Kubernetes 一样
    pub subresource: String,
}

impl Entry {
    fn is(&self, manager: &str, op: &str, sub: &str) -> bool {
        self.manager == manager && self.op == op && self.subresource == sub
    }
    /// 冲突信息里的名字：`"kubectl" with subresource "scale"`
    fn label(&self) -> String {
        if self.subresource.is_empty() {
            Json::Str(self.manager.clone()).to_string()
        } else {
            format!(
                "{} with subresource {}",
                Json::Str(self.manager.clone()),
                Json::Str(self.subresource.clone())
            )
        }
    }
}

/// 字段集合里不算的服务端字段。
fn skip_top(k: &str) -> bool {
    matches!(k, "apiVersion" | "kind" | "status")
}
fn skip_meta(k: &str) -> bool {
    matches!(
        k,
        "name"
            | "namespace"
            | "uid"
            | "resourceVersion"
            | "generation"
            | "creationTimestamp"
            | "deletionTimestamp"
            | "deletionGracePeriodSeconds"
            | "managedFields"
            | "selfLink"
    )
}

fn key_seg(key: &str, v: &Json) -> String {
    format!("k:{{{}:{}}}", Json::Str(key.into()), v)
}

/// 对象的所有叶子字段。`keyed` 为假时（自定义资源）列表都是 atomic。
pub fn leaves(j: &Json, keyed: bool) -> BTreeSet<Path> {
    let mut out = BTreeSet::new();
    if let Json::Obj(top) = j {
        for (k, v) in top {
            if skip_top(k) {
                continue;
            }
            if k == "metadata" {
                if let Json::Obj(m) = v {
                    for (mk, mv) in m {
                        if !skip_meta(mk) {
                            walk(
                                mv,
                                &mut vec!["f:metadata".into(), format!("f:{mk}")],
                                mk,
                                keyed,
                                &mut out,
                            );
                        }
                    }
                }
                continue;
            }
            walk(v, &mut vec![format!("f:{k}")], k, keyed, &mut out);
        }
    }
    out
}

fn walk(v: &Json, prefix: &mut Path, field: &str, keyed: bool, out: &mut BTreeSet<Path>) {
    match v {
        Json::Obj(m) if !m.is_empty() => {
            for (k, x) in m {
                if k.starts_with('$') {
                    continue;
                }
                prefix.push(format!("f:{k}"));
                walk(x, prefix, k, keyed, out);
                prefix.pop();
            }
        }
        Json::Arr(a) if keyed && !a.is_empty() => {
            if let Some(key) = list_key(field, a) {
                for e in a {
                    let kv = e.get(key).unwrap();
                    prefix.push(key_seg(key, kv));
                    prefix.push(".".into());
                    out.insert(prefix.clone());
                    prefix.pop();
                    walk(e, prefix, "", keyed, out);
                    prefix.pop();
                }
            } else if crate::smp::merge_primitive(field) && a.iter().all(|e| e.str().is_some()) {
                for e in a {
                    prefix.push(format!("v:{e}"));
                    out.insert(prefix.clone());
                    prefix.pop();
                }
            } else {
                out.insert(prefix.clone());
            }
        }
        _ => {
            out.insert(prefix.clone());
        }
    }
}

/// 列表的合并键：表里有、而且每个元素都是带这个键的对象。
fn list_key(field: &str, a: &[Json]) -> Option<&'static str> {
    let key = crate::smp::merge_key(field, a)?;
    a.iter()
        .all(|e| matches!(e, Json::Obj(_)) && e.get(key).is_some())
        .then_some(key)
}

fn parse_key(seg: &str) -> Option<(String, Json)> {
    let j = Json::parse(seg.strip_prefix("k:")?).ok()?;
    match j {
        Json::Obj(mut v) if v.len() == 1 => {
            let (k, x) = v.pop()?;
            Some((k, x))
        }
        _ => None,
    }
}

fn matches_seg(e: &Json, seg: &str) -> bool {
    if let Some(v) = seg.strip_prefix("v:") {
        return Json::parse(v).ok().as_ref() == Some(e);
    }
    parse_key(seg).is_some_and(|(k, x)| e.get(&k) == Some(&x))
}

/// 按路径取值；`.` 是列表元素本身。
pub fn get<'a>(j: &'a Json, p: &[String]) -> Option<&'a Json> {
    let mut cur = j;
    for seg in p {
        if seg == "." {
            continue;
        }
        cur = if let Some(k) = seg.strip_prefix("f:") {
            cur.get(k)?
        } else {
            match cur {
                Json::Arr(a) => a.iter().find(|e| matches_seg(e, seg))?,
                _ => return None,
            }
        };
    }
    Some(cur)
}

fn get_mut<'a>(j: &'a mut Json, p: &[String]) -> Option<&'a mut Json> {
    let mut cur = j;
    for seg in p {
        if seg == "." {
            continue;
        }
        cur = if let Some(k) = seg.strip_prefix("f:") {
            match cur {
                Json::Obj(m) => &mut m.iter_mut().find(|(x, _)| x == k)?.1,
                _ => return None,
            }
        } else {
            match cur {
                Json::Arr(a) => a.iter_mut().find(|e| matches_seg(e, seg))?,
                _ => return None,
            }
        };
    }
    Some(cur)
}

/// 删掉路径上的字段（以 `.` 结尾时删掉整个列表元素）。
pub fn remove(j: &mut Json, p: &[String]) {
    let (p, last) = match p.split_last() {
        Some((l, rest)) if l == "." => match rest.split_last() {
            Some((elem, parent)) => (parent, elem.as_str()),
            None => return,
        },
        Some((l, rest)) => (rest, l.as_str()),
        None => return,
    };
    let Some(parent) = get_mut(j, p) else {
        return;
    };
    if let Some(k) = last.strip_prefix("f:") {
        if let Json::Obj(m) = parent {
            m.retain(|(x, _)| x != k);
        }
    } else if let Json::Arr(a) = parent {
        a.retain(|e| !matches_seg(e, last));
    }
}

/// 把配置合并进对象：对象按键合并，有合并键的列表按键合并元素，其他列表和值整体替换。
pub fn merge(target: &mut Json, applied: &Json, field: &str, keyed: bool) {
    match (target, applied) {
        (Json::Obj(t), Json::Obj(a)) => {
            for (k, v) in a {
                if k.starts_with('$') || matches!(v, Json::Null) {
                    continue;
                }
                match t.iter_mut().find(|(x, _)| x == k) {
                    Some((_, tv)) => merge(tv, v, k, keyed),
                    None => t.push((k.clone(), v.clone())),
                }
            }
        }
        (Json::Arr(t), Json::Arr(a)) if keyed => {
            if let Some(key) = list_key(field, a) {
                for e in a {
                    let kv = e.get(key);
                    match t.iter_mut().find(|x| x.get(key) == kv) {
                        Some(x) => merge(x, e, "", keyed),
                        None => t.push(e.clone()),
                    }
                }
            } else if crate::smp::merge_primitive(field) {
                for e in a {
                    if !t.contains(e) {
                        t.push(e.clone());
                    }
                }
            } else {
                *t = a.clone();
            }
        }
        (t, a) => *t = a.clone(),
    }
}

/// `.spec.template.spec.containers[name="agent"].env`
pub fn path_text(p: &[String]) -> String {
    let mut s = String::new();
    for seg in p {
        if let Some(k) = seg.strip_prefix("f:") {
            s.push('.');
            s.push_str(k);
        } else if let Some((k, v)) = parse_key(seg) {
            s.push_str(&format!("[{k}={v}]"));
        } else if let Some(v) = seg.strip_prefix("v:") {
            s.push_str(&format!("[={v}]"));
        }
    }
    s
}

/// 一次 Apply 遇到的冲突：(别的管理者（带引号，可能带子资源）, 字段)。
pub type Conflicts = Vec<(String, String)>;

/// Apply：返回合并后的对象，或者冲突列表。`current` 为 None 时是新建。
pub fn apply(
    entries: &mut Vec<Entry>,
    current: Option<&Json>,
    applied: &Json,
    manager: &str,
    force: bool,
    keyed: bool,
    api_version: &str,
    now: u64,
) -> Result<Json, Conflicts> {
    let new_set = leaves(applied, keyed);
    let Some(cur) = current else {
        entries.clear();
        entries.push(Entry {
            manager: manager.into(),
            op: "Apply".into(),
            api_version: api_version.into(),
            time: now,
            fields: new_set,
            subresource: String::new(),
        });
        return Ok(applied.clone());
    };
    let differs = |p: &Path| p.last().is_some_and(|l| l != ".") && get(cur, p) != get(applied, p);
    let mut conflicts = Conflicts::new();
    for e in entries.iter().filter(|e| !e.is(manager, "Apply", "")) {
        for p in e.fields.intersection(&new_set) {
            if differs(p) {
                conflicts.push((e.label(), path_text(p)));
            }
        }
    }
    if !conflicts.is_empty() && !force {
        return Err(conflicts);
    }
    for e in entries.iter_mut().filter(|e| !e.is(manager, "Apply", "")) {
        e.fields.retain(|p| !(new_set.contains(p) && differs(p)));
    }
    let prev: BTreeSet<Path> = entries
        .iter()
        .find(|e| e.is(manager, "Apply", ""))
        .map(|e| e.fields.clone())
        .unwrap_or_default();
    let others: BTreeSet<&Path> = entries
        .iter()
        .filter(|e| !e.is(manager, "Apply", ""))
        .flat_map(|e| e.fields.iter())
        .collect();
    let mut merged = cur.clone();
    // 先删列表元素里的字段，再删元素本身（`.` 排在后面也没关系：删元素时字段一起没了）
    for p in prev.difference(&new_set) {
        if !others.contains(p) {
            remove(&mut merged, p);
        }
    }
    merge(&mut merged, applied, "", keyed);
    entries.retain(|e| !e.is(manager, "Apply", ""));
    entries.push(Entry {
        manager: manager.into(),
        op: "Apply".into(),
        api_version: api_version.into(),
        time: now,
        fields: new_set,
        subresource: String::new(),
    });
    entries.retain(|e| !e.fields.is_empty());
    Ok(merged)
}

/// 普通写操作：改了的字段归 `manager`（Update），删掉的字段谁都不再拥有。
pub fn record_update(
    entries: &mut Vec<Entry>,
    old: Option<&Json>,
    new: &Json,
    manager: &str,
    keyed: bool,
    api_version: &str,
    now: u64,
) {
    let nl = leaves(new, keyed);
    let ol = old.map(|o| leaves(o, keyed)).unwrap_or_default();
    let changed: BTreeSet<Path> = nl
        .iter()
        .filter(|p| match old {
            None => true,
            Some(o) => {
                if p.last().is_some_and(|l| l == ".") {
                    !ol.contains(*p)
                } else {
                    get(o, p) != get(new, p)
                }
            }
        })
        .cloned()
        .collect();
    if old.is_none() {
        entries.clear();
    }
    let removed: BTreeSet<&Path> = ol.difference(&nl).collect();
    for e in entries.iter_mut() {
        e.fields.retain(|p| !removed.contains(p));
        if !e.is(manager, "Update", "") {
            e.fields.retain(|p| !changed.contains(p));
        }
    }
    if !changed.is_empty() {
        match entries.iter_mut().find(|e| e.is(manager, "Update", "")) {
            Some(e) => {
                e.fields.extend(changed);
                e.time = now;
            }
            None => entries.push(Entry {
                manager: manager.into(),
                op: "Update".into(),
                api_version: api_version.into(),
                time: now,
                fields: changed,
                subresource: String::new(),
            }),
        }
    }
    entries.retain(|e| !e.fields.is_empty());
}

/// 把一个字段给 `manager`（scale 子资源改 `spec.replicas` 用）。
pub fn take(
    entries: &mut Vec<Entry>,
    p: &[&str],
    manager: &str,
    subresource: &str,
    api_version: &str,
    now: u64,
) {
    let p: Path = p.iter().map(|s| s.to_string()).collect();
    for e in entries.iter_mut() {
        e.fields.remove(&p);
    }
    match entries
        .iter_mut()
        .find(|e| e.is(manager, "Update", subresource))
    {
        Some(e) => {
            e.fields.insert(p);
            e.time = now;
        }
        None => entries.push(Entry {
            manager: manager.into(),
            op: "Update".into(),
            api_version: api_version.into(),
            time: now,
            fields: [p].into(),
            subresource: subresource.into(),
        }),
    }
    entries.retain(|e| !e.fields.is_empty());
}

/// 字段集合 → `fieldsV1`。
pub fn fields_v1(set: &BTreeSet<Path>) -> Json {
    fn insert(node: &mut Json, p: &[String]) {
        let Some((first, rest)) = p.split_first() else {
            return;
        };
        let Json::Obj(m) = node else {
            return;
        };
        let child = match m.iter().position(|(k, _)| k == first) {
            Some(i) => &mut m[i].1,
            None => {
                m.push((first.clone(), Json::Obj(vec![])));
                &mut m.last_mut().unwrap().1
            }
        };
        insert(child, rest);
    }
    let mut root = Json::Obj(vec![]);
    for p in set {
        insert(&mut root, p);
    }
    root
}

/// `fieldsV1` → 字段集合（读回快照用）。
pub fn from_fields_v1(j: &Json) -> BTreeSet<Path> {
    fn go(j: &Json, prefix: &mut Path, out: &mut BTreeSet<Path>) {
        match j {
            Json::Obj(m) if !m.is_empty() => {
                for (k, v) in m {
                    prefix.push(k.clone());
                    go(v, prefix, out);
                    prefix.pop();
                }
            }
            _ => {
                if !prefix.is_empty() {
                    out.insert(prefix.clone());
                }
            }
        }
    }
    let mut out = BTreeSet::new();
    go(j, &mut Vec::new(), &mut out);
    out
}

pub fn managed_json(entries: &[Entry]) -> Json {
    Json::Arr(
        entries
            .iter()
            .map(|e| {
                let mut v = vec![
                    ("manager".into(), Json::Str(e.manager.clone())),
                    ("operation".into(), Json::Str(e.op.clone())),
                    ("apiVersion".into(), Json::Str(e.api_version.clone())),
                    ("time".into(), Json::Str(crate::k8s::rfc3339(e.time))),
                    ("fieldsType".into(), Json::Str("FieldsV1".into())),
                    ("fieldsV1".into(), fields_v1(&e.fields)),
                ];
                if !e.subresource.is_empty() {
                    v.push(("subresource".into(), Json::Str(e.subresource.clone())));
                }
                Json::Obj(v)
            })
            .collect(),
    )
}

pub fn entries_from(j: Option<&Json>) -> Vec<Entry> {
    j.and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|e| {
            let s = |k: &str| e.get(k).and_then(Json::str).unwrap_or("").to_string();
            Some(Entry {
                manager: s("manager"),
                op: s("operation"),
                api_version: s("apiVersion"),
                time: e.get("timeUnix").and_then(Json::u64).unwrap_or(0),
                fields: from_fields_v1(e.get("fieldsV1")?),
                subresource: s("subresource"),
            })
        })
        .collect()
}

/// 持久化用：和 managed_json 一样，另外带 unix 时间。
pub fn persist_json(entries: &[Entry]) -> Json {
    match managed_json(entries) {
        Json::Arr(v) => Json::Arr(
            v.into_iter()
                .zip(entries)
                .map(|(j, e)| match j {
                    Json::Obj(mut m) => {
                        m.push(("timeUnix".into(), Json::Num(e.time as f64)));
                        Json::Obj(m)
                    }
                    o => o,
                })
                .collect(),
        ),
        o => o,
    }
}

/// 请求的字段管理者：`?fieldManager=`，没有时取 User-Agent 斜杠前面的部分（和 Kubernetes 一样）。
pub fn manager_of(req: &crate::api::Req) -> String {
    if let Some(m) = req.query.get("fieldManager").filter(|m| !m.is_empty()) {
        return m.clone();
    }
    req.header("user-agent")
        .and_then(|u| u.split('/').next())
        .filter(|u| !u.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

/// 409 冲突的 Status。
pub fn conflict_status(c: &Conflicts) -> String {
    let lines: Vec<String> = c
        .iter()
        .map(|(m, f)| format!("conflict with {m}: {f}"))
        .collect();
    let causes: Vec<Json> = c
        .iter()
        .map(|(m, f)| {
            Json::Obj(vec![
                ("reason".into(), Json::Str("FieldManagerConflict".into())),
                ("message".into(), Json::Str(format!("conflict with {m}"))),
                ("field".into(), Json::Str(f.clone())),
            ])
        })
        .collect();
    Json::Obj(vec![
        ("kind".into(), Json::Str("Status".into())),
        ("apiVersion".into(), Json::Str("v1".into())),
        ("metadata".into(), Json::Obj(vec![])),
        ("status".into(), Json::Str("Failure".into())),
        (
            "message".into(),
            Json::Str(format!(
                "Apply failed with {} conflict{}: {}",
                c.len(),
                if c.len() == 1 { "" } else { "s" },
                lines.join("\n")
            )),
        ),
        ("reason".into(), Json::Str("Conflict".into())),
        (
            "details".into(),
            Json::Obj(vec![("causes".into(), Json::Arr(causes))]),
        ),
        ("code".into(), Json::Num(409.0)),
    ])
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(s: &str) -> Json {
        Json::parse(s).unwrap()
    }

    #[test]
    fn leaves_use_merge_keys() {
        let d = j(
            r#"{"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"x","labels":{"a":"1"}},"spec":{"replicas":2,"template":{"spec":{"containers":[{"name":"agent","env":[{"name":"A","value":"1"}]}]}}},"status":{"replicas":2}}"#,
        );
        let l: Vec<String> = leaves(&d, true).iter().map(|p| path_text(p)).collect();
        assert!(l.contains(&".metadata.labels.a".to_string()), "{l:?}");
        assert!(l.contains(&".spec.replicas".to_string()));
        assert!(
            l.contains(
                &r#".spec.template.spec.containers[name="agent"].env[name="A"].value"#.to_string()
            ),
            "{l:?}"
        );
        assert!(!l
            .iter()
            .any(|x| x.starts_with(".status") || x == ".metadata.name"));
        let fv = fields_v1(&leaves(&d, true));
        assert_eq!(from_fields_v1(&fv), leaves(&d, true));
    }

    #[test]
    fn apply_conflicts_and_removal() {
        let mut e = Vec::new();
        let a1 = j(r#"{"metadata":{"name":"x","labels":{"a":"1","b":"2"}},"spec":{"replicas":2}}"#);
        let cur = apply(&mut e, None, &a1, "kubectl", false, true, "apps/v1", 1).unwrap();
        // 另一个管理者改了 replicas
        let mut cur2 = cur.clone();
        merge(&mut cur2, &j(r#"{"spec":{"replicas":5}}"#), "", true);
        record_update(
            &mut e,
            Some(&cur),
            &cur2,
            "kubectl-scale",
            true,
            "apps/v1",
            2,
        );
        // 再 apply replicas: 3 冲突
        let a2 = j(r#"{"metadata":{"name":"x","labels":{"a":"1"}},"spec":{"replicas":3}}"#);
        let c = apply(
            &mut e,
            Some(&cur2),
            &a2,
            "kubectl",
            false,
            true,
            "apps/v1",
            3,
        )
        .unwrap_err();
        assert_eq!(
            c,
            vec![(
                r#""kubectl-scale""#.to_string(),
                ".spec.replicas".to_string()
            )]
        );
        // 不写 replicas：没有冲突，replicas 留着（kubectl-scale 拥有），标签 b 被删掉
        let a3 = j(r#"{"metadata":{"name":"x","labels":{"a":"1"}}}"#);
        let m = apply(
            &mut e,
            Some(&cur2),
            &a3,
            "kubectl",
            false,
            true,
            "apps/v1",
            4,
        )
        .unwrap();
        assert_eq!(m.at(&["spec", "replicas"]).and_then(Json::u64), Some(5));
        assert!(m.at(&["metadata", "labels", "b"]).is_none());
        // force 抢过来
        let m = apply(&mut e, Some(&m), &a2, "kubectl", true, true, "apps/v1", 5).unwrap();
        assert_eq!(m.at(&["spec", "replicas"]).and_then(Json::u64), Some(3));
        assert!(e.iter().all(|x| x.manager == "kubectl"), "{e:?}");
    }

    #[test]
    fn keyed_list_elements_are_owned_separately() {
        let mut e = Vec::new();
        let cur = j(r#"{"spec":{"containers":[{"name":"a","image":"1"}]}}"#);
        let cur = apply(&mut e, None, &cur, "one", false, true, "v1", 1).unwrap();
        let b = j(r#"{"spec":{"containers":[{"name":"b","image":"2"}]}}"#);
        let m = apply(&mut e, Some(&cur), &b, "two", false, true, "v1", 2).unwrap();
        assert_eq!(
            m.at(&["spec", "containers"])
                .and_then(Json::arr)
                .map(|a| a.len()),
            Some(2)
        );
        // two 不再写 b：b 被删掉，a 留着
        let none = j(r#"{"spec":{}}"#);
        let m = apply(&mut e, Some(&m), &none, "two", false, true, "v1", 3).unwrap();
        let c = m.at(&["spec", "containers"]).and_then(Json::arr).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].get("name").and_then(Json::str), Some("a"));
    }
}
