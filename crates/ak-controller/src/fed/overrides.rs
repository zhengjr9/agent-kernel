//! OverridePolicy：同一个模板发到不同成员集群时按集群改一些字段。
//!
//! ```yaml
//! overrideRules:
//! - targetCluster: {clusterNames: [m3]}        # 或 labelSelector；不写是所有集群
//!   overriders:
//!     plaintext: [{path: /spec/replicas, operator: replace, value: 1}]   # JSON Pointer，add/replace/remove
//!     labelsOverrider: [{operator: add, value: {tier: edge}}]
//!     annotationsOverrider: [{operator: remove, value: {note: ""}}]
//!     imageOverrider: [{component: Tag, operator: replace, value: "1.2"}]   # Registry / Repository / Tag，不写是整个镜像
//!     programOverrider: {value: "\"hi from eu\" emit"}                     # AgentScript 程序（akd 的“镜像”）
//!     envOverrider: [{operator: add, value: [{name: REGION, value: eu}]}]
//! ```
//!
//! 规则按 OverridePolicy 的名字、再按 `overrideRules` 的顺序执行，后面的覆盖前面的；副本数的划分在覆盖之前，
//! 所以 `plaintext` 改 `/spec/replicas` 会盖过划分的结果。
use super::placement::{ClusterInfo, Target};
use crate::json::Json;

/// Pod 模板的 spec 在对象里的位置。
pub fn pod_spec_path(kind: &str) -> &'static [&'static str] {
    match kind {
        "Pod" => &["spec"],
        "CronJob" => &["spec", "jobTemplate", "spec", "template", "spec"],
        _ => &["spec", "template", "spec"],
    }
}

fn pointer(path: &str) -> Result<Vec<String>, String> {
    if path.is_empty() {
        return Ok(vec![]);
    }
    let rest = path
        .strip_prefix('/')
        .ok_or_else(|| format!("path {path:?} must start with /"))?;
    Ok(rest
        .split('/')
        .map(|p| p.replace("~1", "/").replace("~0", "~"))
        .collect())
}

fn child<'a>(j: &'a mut Json, key: &str, create: bool) -> Option<&'a mut Json> {
    match j {
        Json::Obj(_) => {
            if j.get(key).is_none() {
                if !create {
                    return None;
                }
                j.set(key, Json::Obj(vec![]));
            }
            j.get_mut(key)
        }
        Json::Arr(a) => key.parse::<usize>().ok().and_then(|i| a.get_mut(i)),
        _ => None,
    }
}

/// JSON Pointer 的 add / replace / remove。
pub fn apply_plain(
    obj: &mut Json,
    path: &str,
    op: &str,
    value: Option<&Json>,
) -> Result<(), String> {
    let segs = pointer(path)?;
    let Some((last, parents)) = segs.split_last() else {
        return Err("plaintext: the path cannot be the whole object".into());
    };
    let mut cur = obj;
    for p in parents {
        cur = child(cur, p, op == "add")
            .ok_or_else(|| format!("plaintext: {path}: no such field"))?;
    }
    if op == "remove" && matches!(cur, Json::Obj(_)) {
        cur.remove(last);
        return Ok(());
    }
    match (op, cur) {
        ("remove", Json::Arr(a)) => {
            let i: usize = last
                .parse()
                .map_err(|_| format!("plaintext: {path}: bad index"))?;
            if i < a.len() {
                a.remove(i);
            }
            Ok(())
        }
        ("add" | "replace", c) => {
            let v = value
                .cloned()
                .ok_or_else(|| format!("plaintext: {path}: {op} needs a value"))?;
            match c {
                Json::Obj(_) => {
                    if op == "replace" && c.get(last).is_none() {
                        return Err(format!("plaintext: {path}: no such field to replace"));
                    }
                    c.set(last, v);
                    Ok(())
                }
                Json::Arr(a) if last == "-" && op == "add" => {
                    a.push(v);
                    Ok(())
                }
                Json::Arr(a) => {
                    let i: usize = last
                        .parse()
                        .map_err(|_| format!("plaintext: {path}: bad index"))?;
                    if op == "add" && i <= a.len() {
                        a.insert(i, v);
                    } else if i < a.len() {
                        a[i] = v;
                    } else {
                        return Err(format!("plaintext: {path}: index out of range"));
                    }
                    Ok(())
                }
                _ => Err(format!(
                    "plaintext: {path}: parent is not an object or array"
                )),
            }
        }
        (o, _) => Err(format!(
            "plaintext: operator {o:?} is not supported (add, replace, remove)"
        )),
    }
}

fn map_op(obj: &mut Json, field: &str, op: &str, value: &Json) -> Result<(), String> {
    let meta = child(obj, "metadata", true).ok_or("object has no metadata")?;
    let m = child(meta, field, true).ok_or("bad metadata")?;
    for (k, v) in value.obj().unwrap_or(&[]) {
        match op {
            "add" | "replace" => m.set(k, v.clone()),
            "remove" => {
                m.remove(k);
            }
            o => {
                return Err(format!(
                    "{field}Overrider: operator {o:?} is not supported (add, replace, remove)"
                ))
            }
        }
    }
    Ok(())
}

/// 镜像拆成 (registry, repository, tag)：`reg.io/a/b:1` → ("reg.io", "a/b", "1")
fn split_image(img: &str) -> (String, String, String) {
    let (reg, rest) = match img.split_once('/') {
        Some((r, rest)) if r.contains('.') || r.contains(':') || r == "localhost" => {
            (r.to_string(), rest.to_string())
        }
        _ => (String::new(), img.to_string()),
    };
    let (repo, tag) = match rest.rsplit_once(':') {
        Some((r, t)) if !t.contains('/') => (r.to_string(), t.to_string()),
        _ => (rest, String::new()),
    };
    (reg, repo, tag)
}

fn join_image(reg: &str, repo: &str, tag: &str) -> String {
    let mut s = String::new();
    if !reg.is_empty() {
        s.push_str(reg);
        s.push('/');
    }
    s.push_str(repo);
    if !tag.is_empty() {
        s.push(':');
        s.push_str(tag);
    }
    s
}

fn image_op(img: &str, component: &str, op: &str, value: &str) -> Result<String, String> {
    let (mut reg, mut repo, mut tag) = split_image(img);
    let slot = match component {
        "" => {
            return match op {
                "add" | "replace" => Ok(value.to_string()),
                "remove" => Ok(String::new()),
                o => Err(format!("imageOverrider: operator {o:?} is not supported")),
            }
        }
        "Registry" => &mut reg,
        "Repository" => &mut repo,
        "Tag" => &mut tag,
        o => {
            return Err(format!(
                "imageOverrider: component {o:?} is not supported (Registry, Repository, Tag)"
            ))
        }
    };
    match op {
        "add" | "replace" => *slot = value.to_string(),
        "remove" => slot.clear(),
        o => return Err(format!("imageOverrider: operator {o:?} is not supported")),
    }
    Ok(join_image(&reg, &repo, &tag))
}

fn pod_spec<'a>(obj: &'a mut Json, kind: &str) -> Option<&'a mut Json> {
    let mut cur = obj;
    for k in pod_spec_path(kind) {
        cur = child(cur, k, false)?;
    }
    Some(cur)
}

fn env_op_list(list: &mut Json, op: &str, value: &Json) -> Result<(), String> {
    let Json::Arr(items) = list else {
        return Err("env is not a list".into());
    };
    for v in value.arr().unwrap_or(&[]) {
        let name = v
            .get("name")
            .and_then(Json::str)
            .ok_or("envOverrider: value[].name is required")?
            .to_string();
        let pos = items
            .iter()
            .position(|e| e.get("name").and_then(Json::str) == Some(name.as_str()));
        match (op, pos) {
            ("remove", Some(i)) => {
                items.remove(i);
            }
            ("remove", None) => {}
            ("add" | "replace", Some(i)) => items[i] = v.clone(),
            ("add" | "replace", None) => items.push(v.clone()),
            (o, _) => {
                return Err(format!(
                    "envOverrider: operator {o:?} is not supported (add, replace, remove)"
                ))
            }
        }
    }
    Ok(())
}

/// akd 的 Pod 环境变量是 `spec.env` 加上 `containers[0].env`（同名的以容器的为准）：两处都改，
/// 都没写时加在 `spec.env`。
fn env_op(spec: &mut Json, op: &str, value: &Json) -> Result<(), String> {
    let mut touched = false;
    if let Some(Json::Arr(cs)) = spec.get_mut("containers") {
        for c in cs.iter_mut() {
            if let Some(l) = c.get_mut("env") {
                env_op_list(l, op, value)?;
                touched = true;
            }
        }
    }
    if spec.get("env").is_none() && !touched {
        spec.set("env", Json::Arr(vec![]));
    }
    if let Some(l) = spec.get_mut("env") {
        env_op_list(l, op, value)?;
    }
    Ok(())
}

/// 一条规则的 overriders 作用到对象上。
pub fn apply_overriders(obj: &mut Json, kind: &str, ov: &Json) -> Result<(), String> {
    for p in ov.get("plaintext").and_then(Json::arr).unwrap_or(&[]) {
        let path = p.get("path").and_then(Json::str).unwrap_or("");
        let op = p.get("operator").and_then(Json::str).unwrap_or("replace");
        apply_plain(obj, path, op, p.get("value"))?;
    }
    for (field, key) in [
        ("labels", "labelsOverrider"),
        ("annotations", "annotationsOverrider"),
    ] {
        for p in ov.get(key).and_then(Json::arr).unwrap_or(&[]) {
            let op = p.get("operator").and_then(Json::str).unwrap_or("add");
            map_op(obj, field, op, p.get("value").unwrap_or(&Json::Null))?;
        }
    }
    if let Some(list) = ov.get("imageOverrider").and_then(Json::arr) {
        if let Some(spec) = pod_spec(obj, kind) {
            if let Some(Json::Arr(cs)) = spec.get_mut("containers") {
                for c in cs.iter_mut() {
                    let mut img = c.get("image").and_then(Json::str).unwrap_or("").to_string();
                    for p in list {
                        img = image_op(
                            &img,
                            p.get("component").and_then(Json::str).unwrap_or(""),
                            p.get("operator").and_then(Json::str).unwrap_or("replace"),
                            p.get("value").and_then(Json::str).unwrap_or(""),
                        )?;
                    }
                    c.set("image", Json::Str(img));
                }
            }
        }
    }
    if let Some(p) = ov.get("programOverrider") {
        let v = p
            .get("value")
            .and_then(Json::str)
            .ok_or("programOverrider.value is required")?;
        let spec = pod_spec(obj, kind).ok_or("programOverrider: the object has no pod template")?;
        spec.set("program", Json::Str(v.to_string()));
    }
    for p in ov.get("envOverrider").and_then(Json::arr).unwrap_or(&[]) {
        let spec = pod_spec(obj, kind).ok_or("envOverrider: the object has no pod template")?;
        env_op(
            spec,
            p.get("operator").and_then(Json::str).unwrap_or("add"),
            p.get("value").unwrap_or(&Json::Null),
        )?;
    }
    Ok(())
}

/// 一个 OverridePolicy 的所有规则里，目标是这个集群的那些依次作用；返回改了几条规则。
pub fn apply_policy(
    obj: &mut Json,
    kind: &str,
    spec: &Json,
    cluster: &ClusterInfo,
) -> Result<usize, String> {
    let mut n = 0;
    for r in spec.get("overrideRules").and_then(Json::arr).unwrap_or(&[]) {
        let t = match r.get("targetCluster") {
            Some(t) => Target::parse(t)?,
            None => Target::default(),
        };
        if !t.matches(cluster) {
            continue;
        }
        apply_overriders(obj, kind, r.get("overriders").unwrap_or(&Json::Null))?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cl(name: &str, region: &str) -> ClusterInfo {
        ClusterInfo {
            name: name.into(),
            region: region.into(),
            ..Default::default()
        }
    }

    #[test]
    fn overriders_change_only_the_target_cluster() {
        let spec = Json::parse(
            r#"{"overrideRules":[
              {"targetCluster":{"labelSelector":{"matchLabels":{"region":"eu"}}},"overriders":{
                "plaintext":[{"path":"/spec/replicas","operator":"replace","value":1},{"path":"/spec/template/metadata/labels/extra","operator":"add","value":"x"}],
                "labelsOverrider":[{"operator":"add","value":{"tier":"edge"}}],
                "imageOverrider":[{"component":"Tag","operator":"replace","value":"2.0"},{"component":"Registry","operator":"replace","value":"eu.reg.io"}],
                "programOverrider":{"value":"\"eu\" emit"},
                "envOverrider":[{"operator":"add","value":[{"name":"REGION","value":"eu"}]},{"operator":"remove","value":[{"name":"OLD"}]}]}},
              {"overriders":{"annotationsOverrider":[{"operator":"add","value":{"everywhere":"yes"}}]}}]}"#,
        )
        .unwrap();
        let obj = Json::parse(
            r#"{"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"web","labels":{"app":"web"}},
              "spec":{"replicas":4,"template":{"metadata":{"labels":{"app":"web"}},"spec":{"program":"\"hi\" emit",
              "env":[{"name":"OLD","value":"1"},{"name":"KEEP","value":"2"}],
              "containers":[{"name":"agent","image":"docker.io/lib/agent:1.0","env":[{"name":"OLD","value":"1"}]}]}}}}"#,
        )
        .unwrap();
        let mut eu = obj.clone();
        assert_eq!(
            apply_policy(&mut eu, "Deployment", &spec, &cl("m3", "eu")).unwrap(),
            2
        );
        assert_eq!(eu.at(&["spec", "replicas"]).and_then(Json::u64), Some(1));
        assert_eq!(
            eu.at(&["metadata", "labels", "tier"]).and_then(Json::str),
            Some("edge")
        );
        assert_eq!(
            eu.at(&["metadata", "annotations", "everywhere"])
                .and_then(Json::str),
            Some("yes")
        );
        let ps = eu.at(&["spec", "template", "spec"]).unwrap();
        assert_eq!(ps.get("program").and_then(Json::str), Some("\"eu\" emit"));
        assert_eq!(
            ps.get("env").unwrap().to_string(),
            r#"[{"name":"KEEP","value":"2"},{"name":"REGION","value":"eu"}]"#
        );
        assert_eq!(
            ps.at(&["containers"]).and_then(Json::arr).unwrap()[0]
                .get("env")
                .unwrap()
                .to_string(),
            r#"[{"name":"REGION","value":"eu"}]"#
        );
        assert_eq!(
            ps.at(&["containers"]).and_then(Json::arr).unwrap()[0]
                .get("image")
                .and_then(Json::str),
            Some("eu.reg.io/lib/agent:2.0")
        );
        assert_eq!(
            eu.at(&["spec", "template", "metadata", "labels", "extra"])
                .and_then(Json::str),
            Some("x")
        );
        let mut ap = obj.clone();
        assert_eq!(
            apply_policy(&mut ap, "Deployment", &spec, &cl("m1", "ap")).unwrap(),
            1
        );
        assert_eq!(ap.at(&["spec", "replicas"]).and_then(Json::u64), Some(4));
        assert!(ap.at(&["metadata", "labels", "tier"]).is_none());
    }

    #[test]
    fn json_pointer_errors_and_arrays() {
        let mut j = Json::parse(r#"{"a":{"b":[1,2]},"x/y":1}"#).unwrap();
        apply_plain(&mut j, "/a/b/-", "add", Some(&Json::Num(3.0))).unwrap();
        apply_plain(&mut j, "/a/b/0", "remove", None).unwrap();
        apply_plain(&mut j, "/x~1y", "remove", None).unwrap();
        assert_eq!(j.to_string(), r#"{"a":{"b":[2,3]}}"#);
        assert!(apply_plain(&mut j, "/a/nope", "replace", Some(&Json::Null)).is_err());
        assert!(apply_plain(&mut j, "a", "add", Some(&Json::Null)).is_err());
        assert_eq!(split_image("agent"), ("".into(), "agent".into(), "".into()));
        assert_eq!(image_op("agent", "Tag", "add", "v2").unwrap(), "agent:v2");
        assert_eq!(
            image_op("localhost:5000/a:1", "Tag", "remove", "").unwrap(),
            "localhost:5000/a"
        );
    }
}
