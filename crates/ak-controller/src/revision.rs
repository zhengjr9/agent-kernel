//! ControllerRevision（apps/v1）：StatefulSet 和 DaemonSet 的模板历史。
//!
//! 控制器每次看到一个新的 Pod 模板就记一个版本（`<名字>-<模板哈希>`，`revision` 递增）；模板回到某个
//! 旧版本时（`kubectl rollout undo`），那个旧版本改成最新的编号，和 k8s 一样。最多留
//! `revisionHistoryLimit` 个（默认 10，正在用的不删）。`data` 是 strategic merge patch 的形式
//! （`{"spec":{"template":{…,"$patch":"replace"}}}`），`kubectl rollout undo` 直接把它 PATCH 回对象上。
use crate::json::{Json, Obj};
use crate::k8s::{labels_json, template_json, PodTemplate};
use crate::state::{unix_now, State};

#[derive(Debug, Clone)]
pub struct Revision {
    pub num: u64,
    pub hash: String,
    pub template: PodTemplate,
    pub created: u64,
    /// metadata.uid（记下这个版本时分配）
    pub uid: String,
}

/// (命名空间, 控制器的 kind, 控制器名)
pub type Key = (String, String, String);

pub fn name(owner: &str, hash: &str) -> String {
    format!("{owner}-{hash}")
}

/// 记下这个模板（已经是最新的就什么都不做），返回它的编号。`keep` 里的哈希（正在用的版本）不会被清掉。
pub fn record(s: &mut State, key: &Key, tmpl: &PodTemplate, limit: u64, keep: &[&str]) -> u64 {
    let hash = tmpl.hash();
    let revs = s.revisions.entry(key.clone()).or_default();
    let max = revs.iter().map(|r| r.num).max().unwrap_or(0);
    if let Some(last) = revs.iter().max_by_key(|r| r.num) {
        if last.hash == hash {
            return last.num;
        }
    }
    let num = max + 1;
    if let Some(r) = revs.iter_mut().find(|r| r.hash == hash) {
        // 回到旧模板：旧版本变成最新的编号
        r.num = num;
    } else {
        revs.push(Revision {
            num,
            hash: hash.clone(),
            template: tmpl.clone(),
            created: unix_now(),
            uid: crate::uid::new(),
        });
    }
    revs.sort_by_key(|r| r.num);
    let limit = limit.max(1) as usize;
    while revs.len() > limit {
        let Some(i) = revs
            .iter()
            .position(|r| r.hash != hash && !keep.contains(&r.hash.as_str()))
        else {
            break;
        };
        revs.remove(i);
    }
    num
}

pub fn find<'a>(s: &'a State, key: &Key, hash: &str) -> Option<&'a Revision> {
    s.revisions.get(key)?.iter().find(|r| r.hash == hash)
}

/// 控制器删掉时它的版本历史也删掉。
pub fn remove_owner(s: &mut State, ns: &str, kind: &str, owner: &str) {
    s.revisions
        .remove(&(ns.to_string(), kind.to_string(), owner.to_string()));
}

/// `owner_uid` 是 StatefulSet / DaemonSet 现在的 uid（ownerReferences 用）。
pub fn to_json(key: &Key, r: &Revision, owner_uid: &str) -> String {
    let (ns, kind, owner) = key;
    let mut labels = r.template.labels.clone();
    labels.push(("controller-revision-hash".into(), name(owner, &r.hash)));
    let mut tmpl = Json::parse(&template_json(&r.template)).unwrap_or(Json::Obj(vec![]));
    tmpl.set("$patch", Json::Str("replace".into()));
    Obj::new()
        .s("apiVersion", "apps/v1")
        .s("kind", "ControllerRevision")
        .raw(
            "metadata",
            &Obj::new()
                .s("name", &name(owner, &r.hash))
                .s("namespace", ns)
                .s("uid", &r.uid)
                .s("resourceVersion", "0")
                .raw("labels", &labels_json(&labels))
                .raw(
                    "ownerReferences",
                    &format!(
                        "[{}]",
                        Obj::new()
                            .s("apiVersion", "apps/v1")
                            .s("kind", kind)
                            .s("name", owner)
                            .s("uid", owner_uid)
                            .b("controller", true)
                            .b("blockOwnerDeletion", true)
                            .finish()
                    ),
                )
                .s("creationTimestamp", &crate::k8s::rfc3339(r.created))
                .finish(),
        )
        .raw(
            "data",
            &Obj::new()
                .raw(
                    "spec",
                    &Obj::new().raw("template", &tmpl.to_string()).finish(),
                )
                .finish(),
        )
        .n("revision", r.num)
        .finish()
}

// ------------------------------------------------------------------ 持久化

pub fn persist_json(s: &State) -> String {
    crate::json::arr(s.revisions.iter().map(|(k, revs)| elem_json(k, revs)))
}

/// 一个对象的模板历史在状态快照里的样子
pub fn elem_json((ns, kind, owner): &Key, revs: &[Revision]) -> String {
    {
        Obj::new()
            .s("name", &format!("{ns}/{kind}/{owner}"))
            .raw(
                "items",
                &crate::json::arr(revs.iter().map(|r| {
                    Obj::new()
                        .n("num", r.num)
                        .s("hash", &r.hash)
                        .raw("template", &template_json(&r.template))
                        .n("created", r.created)
                        .s("uid", &r.uid)
                        .finish()
                })),
            )
            .finish()
    }
}

/// StatefulSet 的模板里 volumeMounts 可以指向 volumeClaimTemplates（模板里没有这个卷）：
/// 先补上占位卷再解析，解析完去掉。
fn lenient_template(mut t: Json) -> Result<PodTemplate, String> {
    let mut missing = Vec::new();
    if let Some(spec) = t.get("spec") {
        let vols: Vec<String> = spec
            .get("volumes")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .filter_map(|v| v.get("name").and_then(Json::str).map(String::from))
            .collect();
        let mounts = spec
            .get("volumeMounts")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .chain(
                spec.get("containers")
                    .and_then(Json::arr)
                    .unwrap_or_default()
                    .iter()
                    .flat_map(|c| {
                        c.get("volumeMounts")
                            .and_then(Json::arr)
                            .unwrap_or_default()
                    }),
            )
            .filter_map(|m| m.get("name").and_then(Json::str).map(String::from))
            .collect::<Vec<_>>();
        for m in mounts {
            if !vols.contains(&m) && !missing.contains(&m) {
                missing.push(m);
            }
        }
    }
    if !missing.is_empty() {
        if let Some(spec) = t.get_mut("spec") {
            let mut vols = spec
                .get("volumes")
                .and_then(Json::arr)
                .map(<[Json]>::to_vec)
                .unwrap_or_default();
            for m in &missing {
                vols.push(Json::Obj(vec![
                    ("name".into(), Json::Str(m.clone())),
                    ("emptyDir".into(), Json::Obj(vec![])),
                ]));
            }
            spec.set("volumes", Json::Arr(vols));
        }
    }
    let mut tmpl = crate::k8s::template_from(&t)?;
    tmpl.spec.volumes.retain(|v| !missing.contains(&v.name));
    Ok(tmpl)
}

pub fn restore(s: &mut State, j: &Json) -> Result<(), String> {
    for x in j.get("revisions").and_then(Json::arr).unwrap_or_default() {
        restore_elem(s, x)?;
    }
    Ok(())
}

/// 从快照里的一项恢复一个对象的模板历史
pub fn restore_elem(s: &mut State, x: &Json) -> Result<(), String> {
    {
        let n = x.get("name").and_then(Json::str).unwrap_or("");
        let mut parts = n.splitn(3, '/');
        let (Some(ns), Some(kind), Some(owner)) = (parts.next(), parts.next(), parts.next()) else {
            return Ok(());
        };
        let mut revs = Vec::new();
        for r in x.get("items").and_then(Json::arr).unwrap_or_default() {
            revs.push(Revision {
                num: r.get("num").and_then(Json::u64).unwrap_or(0),
                hash: r.get("hash").and_then(Json::str).unwrap_or("").into(),
                template: lenient_template(r.get("template").cloned().unwrap_or(Json::Null))?,
                created: r.get("created").and_then(Json::u64).unwrap_or(0),
                // 老的状态文件里没有：读回来以后由 uid::ensure 补上
                uid: r.get("uid").and_then(Json::str).unwrap_or("").into(),
            });
        }
        s.revisions
            .insert((ns.into(), kind.into(), owner.into()), revs);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpl(v: &str) -> PodTemplate {
        let j = Json::parse(&format!(
            r#"{{"spec":{{"template":{{"metadata":{{"labels":{{"app":"x"}}}},"spec":{{"program":"{v} emit"}}}}}}}}"#
        ))
        .unwrap();
        crate::k8s::template_of(&j).unwrap()
    }

    #[test]
    fn records_renumbers_and_trims() {
        let mut s = State::default();
        let key: Key = ("default".into(), "StatefulSet".into(), "web".into());
        assert_eq!(record(&mut s, &key, &tmpl("1"), 2, &[]), 1);
        assert_eq!(record(&mut s, &key, &tmpl("1"), 2, &[]), 1);
        assert_eq!(record(&mut s, &key, &tmpl("2"), 2, &[]), 2);
        // 回到旧模板：旧版本变成最新的编号
        assert_eq!(record(&mut s, &key, &tmpl("1"), 2, &[]), 3);
        assert_eq!(s.revisions[&key].len(), 2);
        // 超过 revisionHistoryLimit：最老的删掉，但 keep 里的留着
        let h2 = tmpl("2").hash();
        assert_eq!(record(&mut s, &key, &tmpl("3"), 2, &[h2.as_str()]), 4);
        let hashes: Vec<&str> = s.revisions[&key].iter().map(|r| r.hash.as_str()).collect();
        assert!(hashes.contains(&h2.as_str()) && hashes.contains(&tmpl("3").hash().as_str()));
        let j = Json::parse(&to_json(&key, &s.revisions[&key][0], "")).unwrap();
        assert_eq!(
            j.at(&["data", "spec", "template", "$patch"])
                .and_then(Json::str),
            Some("replace")
        );
    }
}
