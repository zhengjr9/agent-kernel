//! Strategic merge patch（`application/strategic-merge-patch+json`）。
//!
//! 和 JSON merge patch（RFC 7386）的区别在列表上：有合并键的对象列表按键合并元素，
//! 不整体替换。k8s 按 Go 类型上的 `patchMergeKey` 决定合并键；这里按字段名查一张表
//! （`containers` / `env` / `volumes` 按 `name`，`volumeMounts` 按 `mountPath`……），
//! 覆盖 akd 认识的对象里出现的列表。表里没有的列表还是整体替换，和 k8s 里没有合并键的列表一样。
//!
//! 支持的指令：
//! - 列表元素 `{"$patch": "delete", <键>: …}` 删掉这个元素；`{"$patch": "replace"}` 整个列表换成补丁里的其他元素；
//! - 对象里 `"$patch": "replace"` 整个对象换成补丁（去掉指令），`"$patch": "delete"` 删掉这个对象；
//! - `"$setElementOrder/<字段>"`：按给出的顺序排列合并后的元素（没列出的元素保持原来的相对顺序，放在后面）；
//! - `"$deleteFromPrimitiveList/<字段>"`：从字符串列表里删掉这些值；
//! - `"$retainKeys"`：合并后只保留这些键。
//!
//! `finalizers` 这种按值合并的字符串列表做并集；值是 `null` 的键被删掉。
use crate::json::Json;

/// 字段名 → 合并键。`ports` 的键看元素里有什么：Pod 的端口用 `containerPort`，Service 的用 `port`。
pub(crate) fn merge_key(field: &str, sample: &[Json]) -> Option<&'static str> {
    Some(match field {
        "containers"
        | "initContainers"
        | "ephemeralContainers"
        | "env"
        | "volumes"
        | "imagePullSecrets"
        | "volumeClaimTemplates"
        // admissionregistration.k8s.io 的 webhooks、CSINode 的 drivers
        | "webhooks"
        | "drivers" => "name",
        "volumeMounts" | "volumeDevices" => {
            if field == "volumeDevices" {
                "devicePath"
            } else {
                "mountPath"
            }
        }
        "ports" => {
            if sample.iter().any(|e| e.get("containerPort").is_some()) {
                "containerPort"
            } else {
                "port"
            }
        }
        "hostAliases" => "ip",
        "ownerReferences" => "uid",
        "conditions" => "type",
        "topologySpreadConstraints" => "topologyKey",
        _ => return None,
    })
}

/// 按值合并的字符串列表。
pub(crate) fn merge_primitive(field: &str) -> bool {
    matches!(field, "finalizers")
}

fn is_directive(k: &str) -> bool {
    k.starts_with('$')
}

/// 去掉所有指令键（新建的元素里不能留下）。
fn strip(j: &Json) -> Json {
    match j {
        Json::Obj(m) => Json::Obj(
            m.iter()
                .filter(|(k, _)| !is_directive(k))
                .map(|(k, v)| (k.clone(), strip(v)))
                .collect(),
        ),
        Json::Arr(a) => Json::Arr(
            a.iter()
                .filter(|e| e.get("$patch").and_then(Json::str) != Some("delete"))
                .map(strip)
                .collect(),
        ),
        other => other.clone(),
    }
}

fn key_of<'a>(e: &'a Json, key: &str) -> Option<&'a Json> {
    e.get(key)
}

/// 把 `patch` 按 strategic merge patch 合进 `target`。
pub fn apply(target: &mut Json, patch: &Json) -> Result<(), String> {
    let Json::Obj(p) = patch else {
        *target = strip(patch);
        return Ok(());
    };
    match patch.get("$patch").and_then(Json::str) {
        Some("replace") => {
            *target = strip(patch);
            return Ok(());
        }
        Some("delete") => {
            *target = Json::Null;
            return Ok(());
        }
        Some("merge") | None => {}
        Some(other) => return Err(format!("unknown $patch directive {other:?}")),
    }
    if !matches!(target, Json::Obj(_)) {
        *target = Json::Obj(Vec::new());
    }
    for (k, v) in p {
        if is_directive(k) {
            continue;
        }
        if *v == Json::Null {
            target.remove(k);
            continue;
        }
        let order = patch
            .get(&format!("$setElementOrder/{k}"))
            .and_then(Json::arr);
        match v {
            Json::Arr(items) => {
                let cur = target.get(k).and_then(Json::arr).map(<[Json]>::to_vec);
                let merged = merge_list(k, cur.unwrap_or_default(), items, order)?;
                target.set(k, Json::Arr(merged));
            }
            Json::Obj(_) => {
                let mut cur = target.remove(k).unwrap_or(Json::Null);
                apply(&mut cur, v)?;
                if cur != Json::Null {
                    target.set(k, cur);
                }
            }
            _ => target.set(k, v.clone()),
        }
    }
    // 只有 $setElementOrder 没有元素的字段（比如只改了顺序）
    for (k, v) in p {
        if let Some(field) = k.strip_prefix("$setElementOrder/") {
            if patch.get(field).is_none() {
                if let (Some(cur), Some(order)) = (target.get(field).and_then(Json::arr), v.arr()) {
                    let sorted = reorder(field, cur.to_vec(), order);
                    target.set(field, Json::Arr(sorted));
                }
            }
        } else if let Some(field) = k.strip_prefix("$deleteFromPrimitiveList/") {
            let gone = v.arr().unwrap_or_default();
            if let Some(Json::Arr(cur)) = target.get_mut(field) {
                cur.retain(|e| !gone.contains(e));
            }
        }
    }
    if let Some(keep) = patch.get("$retainKeys").and_then(Json::arr) {
        let keep: Vec<&str> = keep.iter().filter_map(Json::str).collect();
        if let Json::Obj(m) = target {
            m.retain(|(k, _)| keep.contains(&k.as_str()));
        }
    }
    Ok(())
}

fn merge_list(
    field: &str,
    mut cur: Vec<Json>,
    items: &[Json],
    order: Option<&[Json]>,
) -> Result<Vec<Json>, String> {
    // 列表里的 {"$patch": "replace"}：整个列表换成补丁里的其他元素
    if items
        .iter()
        .any(|e| e.get("$patch").and_then(Json::str) == Some("replace"))
    {
        return Ok(items
            .iter()
            .filter(|e| e.get("$patch").is_none())
            .map(strip)
            .collect());
    }
    if merge_primitive(field) && items.iter().all(|e| matches!(e, Json::Str(_))) {
        for e in items {
            if !cur.contains(e) {
                cur.push(e.clone());
            }
        }
        return Ok(cur);
    }
    let sample: Vec<Json> = items.iter().chain(cur.iter()).cloned().collect();
    let Some(key) = merge_key(field, &sample) else {
        return Ok(items.iter().map(strip).collect());
    };
    if !items.iter().all(|e| matches!(e, Json::Obj(_))) {
        return Ok(items.iter().map(strip).collect());
    }
    for e in items {
        let Some(kv) = key_of(e, key) else {
            return Err(format!("{field}: an item is missing the merge key {key:?}"));
        };
        let pos = cur.iter().position(|c| key_of(c, key) == Some(kv));
        match (e.get("$patch").and_then(Json::str), pos) {
            (Some("delete"), Some(i)) => {
                cur.remove(i);
            }
            (Some("delete"), None) => {}
            (Some("replace"), _) => unreachable!(),
            (_, Some(i)) => apply(&mut cur[i], e)?,
            (_, None) => cur.push(strip(e)),
        }
    }
    Ok(match order {
        Some(o) => reorder(field, cur, o),
        None => cur,
    })
}

/// `$setElementOrder`：列出的元素按给出的顺序，其余的保持相对顺序放在后面。
fn reorder(field: &str, cur: Vec<Json>, order: &[Json]) -> Vec<Json> {
    let key = merge_key(field, &cur);
    let id = |e: &Json| -> Option<Json> {
        match (key, e) {
            (Some(k), Json::Obj(_)) => e.get(k).cloned(),
            (_, Json::Obj(_)) => None,
            _ => Some(e.clone()),
        }
    };
    let mut rest = cur;
    let mut out = Vec::new();
    for o in order {
        let want = match (key, o) {
            (Some(k), Json::Obj(_)) => o.get(k).cloned(),
            _ => Some(o.clone()),
        };
        if let Some(i) = rest.iter().position(|e| id(e).is_some() && id(e) == want) {
            out.push(rest.remove(i));
        }
    }
    out.extend(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(s: &str) -> Json {
        Json::parse(s).unwrap()
    }

    #[test]
    fn keyed_lists_merge_by_name() {
        let mut t = j(r#"{"spec":{"env":[{"name":"A","value":"1"},{"name":"B","value":"2"}]}}"#);
        apply(
            &mut t,
            &j(r#"{"spec":{"env":[{"name":"B","value":"20"},{"name":"C","value":"3"}]}}"#),
        )
        .unwrap();
        assert_eq!(
            t,
            j(
                r#"{"spec":{"env":[{"name":"A","value":"1"},{"name":"B","value":"20"},{"name":"C","value":"3"}]}}"#
            )
        );
    }

    #[test]
    fn delete_and_order_directives() {
        // kubectl apply 去掉 A、加上 C 时发的补丁
        let mut t = j(r#"{"env":[{"name":"A","value":"1"},{"name":"B","value":"2"}]}"#);
        apply(
            &mut t,
            &j(r#"{"$setElementOrder/env":[{"name":"C"},{"name":"B"}],"env":[{"$patch":"delete","name":"A"},{"name":"C","value":"3"}]}"#),
        )
        .unwrap();
        assert_eq!(
            t,
            j(r#"{"env":[{"name":"C","value":"3"},{"name":"B","value":"2"}]}"#)
        );
    }

    #[test]
    fn replace_and_primitive_and_retain() {
        let mut t =
            j(r#"{"ports":[{"port":80},{"port":81}],"finalizers":["a"],"m":{"x":1,"y":2}}"#);
        apply(
            &mut t,
            &j(r#"{"ports":[{"$patch":"replace"},{"port":90}],"finalizers":["b"],"$deleteFromPrimitiveList/finalizers":["a"],"m":{"$patch":"replace","z":3}}"#),
        )
        .unwrap();
        assert_eq!(
            t,
            j(r#"{"ports":[{"port":90}],"finalizers":["b"],"m":{"z":3}}"#)
        );
        let mut t = j(r#"{"s":{"type":"A","a":{"k":1}}}"#);
        apply(
            &mut t,
            &j(r#"{"s":{"$retainKeys":["type","b"],"type":"B","b":{"k":2}}}"#),
        )
        .unwrap();
        assert_eq!(t, j(r#"{"s":{"type":"B","b":{"k":2}}}"#));
        // 没有合并键的列表整体替换；值为 null 的键删掉
        let mut t = j(r#"{"args":["a","b"],"x":1}"#);
        apply(&mut t, &j(r#"{"args":["c"],"x":null}"#)).unwrap();
        assert_eq!(t, j(r#"{"args":["c"]}"#));
    }
}
