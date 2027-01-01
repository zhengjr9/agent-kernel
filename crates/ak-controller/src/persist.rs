//! 状态持久化：`akd --data-dir DIR` 时，控制面状态每秒检查一次，改了的对象（只序列化改了的）追加到
//! `DIR/state.log`，日志长了再整个压缩进 `DIR/state.json`（见 `plog.rs`；先写临时文件再改名，崩溃不会留下
//! 半个文件；文件权限 0600，因为里面有 Secret）。启动时读回快照和日志。
//!
//! 保存的内容：Pod（规格、状态、输出）、Job、Deployment（含 revision 和上一个模板）、ConfigMap、
//! Secret、Service、Role/ClusterRole、RoleBinding/ClusterRoleBinding、AI Agent Hook，以及 id 计数器。
//! 不保存：节点（重启后内核节点会自动重连注册）、事件流、进行中的 Service 调用。
//! 重启时处于 Running 的 Pod 先保持 Running：节点重新注册时报告还在跑就接着用，没报告或宽限期内没回来才重排。
use crate::auth::{Binding, Role};
use crate::hstore::{
    key_run, key_sess, key_str, key_trace, parse_run, parse_sess, parse_str, parse_trace,
};
use crate::json::{self, Json, Obj};
use crate::k8s::{self, ConfigMap, Deployment, Job, PodTemplate, Secret, Service};
use crate::state::{HookReg, Meta, Phase, State, Task};
pub use crate::track::Ch;
use crate::track::Tracked;
use crate::Shared;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const VERSION: u64 = 1;

pub fn meta_obj_pub(m: &Meta) -> String {
    meta_obj(m)
}

pub fn meta_from_pub(j: Option<&Json>) -> Result<Meta, String> {
    meta_from(j)
}

fn meta_obj(m: &Meta) -> String {
    let owner = match &m.owner {
        Some((k, n)) => json::str_arr(&[k.clone(), n.clone()]),
        None => "null".into(),
    };
    Obj::new()
        .s("name", &m.name)
        .s("namespace", &m.namespace)
        .raw("labels", &k8s::labels_json(&m.labels))
        .raw("owner", &owner)
        .s("uid", &m.uid)
        .s("owner_uid", &m.owner_uid)
        .finish()
}

fn meta_from(j: Option<&Json>) -> Result<Meta, String> {
    let j = j.ok_or("missing meta")?;
    let owner = j
        .get("owner")
        .and_then(Json::arr)
        .and_then(|a| Some((a.first()?.str()?.to_string(), a.get(1)?.str()?.to_string())));
    Ok(Meta {
        name: j.get("name").and_then(Json::str).ok_or("meta.name")?.into(),
        namespace: j.get("namespace").and_then(Json::str).unwrap_or("").into(),
        labels: k8s::labels_of(j.get("labels")),
        owner,
        // 老的状态文件里没有 uid：读回来以后由 uid::ensure 补上一次
        uid: j.get("uid").and_then(Json::str).unwrap_or("").into(),
        owner_uid: j.get("owner_uid").and_then(Json::str).unwrap_or("").into(),
    })
}

fn kv_obj(data: &[(String, String)]) -> String {
    let mut o = Obj::new();
    for (k, v) in data {
        o = o.s(k, v);
    }
    o.finish()
}

fn kv_from(j: Option<&Json>) -> Vec<(String, String)> {
    k8s::labels_of(j)
}

fn u(j: &Json, k: &str) -> u64 {
    j.get(k).and_then(Json::u64).unwrap_or(0)
}

fn opt_u(j: &Json, k: &str) -> Option<u64> {
    j.get(k).and_then(Json::u64)
}

fn opt_num(v: Option<u64>) -> String {
    v.map(|x| x.to_string()).unwrap_or("null".into())
}

fn template_from(j: Option<&Json>) -> Result<PodTemplate, String> {
    k8s::template_from(j.ok_or("missing template")?)
}

// ------------------------------------------------------------------ 字段表
//
// 状态快照（`state.json`，也是高可用时 akv 里 `/ak/` 下的内容）是一个 JSON 对象，每个顶层字段在
// `FIELDS` 里有一项：
// - 普通值（计数器、密钥、pod_index）：整段序列化，很小。
// - 列表字段（Pod、ConfigMap……）：状态里是一个 `Tracked` 表，一个对象一项；对象有自己的键
//   （`#<id>`、`<命名空间>/<名字>`、`n:<名字>`……），高可用时存成 `/ak/e/<字段>/<键>`。
//   `take` 只序列化表里记下改过的对象（见 `track.rs`），`put`/`del` 把一个对象放进状态或删掉，
//   跟随者就是这样只改动提交过来的对象的。

/// 一个列表字段里改过的对象
pub struct Elems {
    /// 整个字段都比较过：`changed` 是全部对象，没列出来的对象都没了
    pub all: bool,
    /// 键 → 新的 JSON（`None` 是删掉了）
    pub changed: Vec<(String, Option<String>)>,
    /// 有对象加进来或删掉时：现在对象的顺序
    pub order: Option<Vec<String>>,
    /// 只改了里面几个元素的对象（`custom`：一个 CRD 的自定义对象里改了的那几个）：键 → 改了的部分
    pub partial: Vec<(String, Partial)>,
    /// 按顶层成员序列化的对象（Pod，见 `fieldtrack.rs`）：键 → 所有顶层成员（按快照里的顺序）。
    /// 成员是 None 时它在这一份记录（`Ch`）上次取走以后没改过，没有序列化：用上次取走时的原文
    pub members: Vec<(String, Vec<(&'static str, Option<String>)>)>,
}

/// 按顶层成员拼出整个对象的文本（成员都在时；和 `Obj` 写出来的一样）
pub fn join_members(m: &[(&str, Option<String>)]) -> Option<String> {
    let mut o = Obj::new();
    for (k, v) in m {
        o = o.raw(k, v.as_deref()?);
    }
    Some(o.finish())
}

/// 跟随者：拆开存的对象只改了几个顶层成员时只放这几个成员（Pod）
pub struct PutMember {
    /// 放这个成员时还要用到的别的成员（取已提交的样子，按顺序交给 `put`）
    pub needs: fn(&str) -> &'static [&'static str],
    /// (对象的键, 成员名, 新的值, `needs` 的那几个成员)；不认识、状态里没有这个对象时返回 false
    /// （调用方拼出整个对象再放）
    pub put: fn(&mut State, &str, &str, &Json, &[Option<Json>]) -> bool,
}

/// 一个对象里改了的数组元素（对象拆开存时一个元素一个键 `…/items[<身份>]`，见 `ha::split`）
pub struct Partial {
    /// 身份 → 元素新的 JSON（None 是删掉了）
    pub items: Vec<(String, Option<String>)>,
    /// 有元素加进来或删掉时：现在所有元素的身份（按数组里的顺序）
    pub ids: Option<Vec<String>>,
}

pub enum Kind {
    Plain {
        ser: fn(&State) -> String,
        /// 整段替换（没有这个字段时是 `null`）
        put: fn(&mut State, &Json) -> Result<(), String>,
    },
    Keyed {
        /// 整个字段（数组）
        full: fn(&State) -> String,
        /// 拿走 `Ch` 那一份记下的改动，序列化改过的对象；`all` 时比较整个字段
        take: fn(&mut State, bool, Ch) -> Elems,
        /// 按键序列化一个对象（`Elems::partial` 用不上时整个写；没有这个对象时 None）
        one: fn(&State, &str) -> Option<String>,
        /// 丢掉记下的改动
        clean: fn(&mut State),
        /// 记成全部改过
        mark_all: fn(&mut State),
        /// 放进（或替换）一个对象
        put: fn(&mut State, &Json) -> Result<(), String>,
        /// 按键删掉一个对象（键的写法不认识时返回 false）
        del: fn(&mut State, &str) -> bool,
        /// 跟随者：拆开存的对象只改了 `items` 里的一个元素时只放（`Some`）或删（`None`）这一个元素：
        /// (对象的键, 元素的身份, 元素)；不认识、状态里没有这个对象时返回 false（调用方拼出整个对象再放）。
        /// 只有 `custom` 有（一个 CRD 的自定义对象）
        put_item: Option<fn(&mut State, &str, &str, Option<&Json>) -> bool>,
        /// 现在的对象：键 → JSON（检查用）
        each: fn(&State) -> Vec<(String, String)>,
        /// 跟随者：只放改了的顶层成员（只有 `pods` 有）
        put_member: Option<PutMember>,
    },
}

pub struct Field {
    pub name: &'static str,
    pub kind: Kind,
}

fn take_elems<K: Ord + Clone, V>(
    t: &mut Tracked<K, V>,
    all: bool,
    ch: Ch,
    key: fn(&K) -> String,
    ser: fn(&K, &V) -> String,
) -> Elems {
    let d = t.take_dirt_ch(ch);
    if all || d.all {
        return Elems {
            all: true,
            changed: t.iter().map(|(k, v)| (key(k), Some(ser(k, v)))).collect(),
            order: Some(t.keys().map(key).collect()),
            partial: Vec::new(),
            members: Vec::new(),
        };
    }
    Elems {
        all: false,
        changed: d
            .keys
            .iter()
            .map(|k| (key(k), t.get(k).map(|v| ser(k, v))))
            .collect(),
        order: d.members.then(|| t.keys().map(key).collect()),
        partial: Vec::new(),
        members: Vec::new(),
    }
}

/// `pods` 字段：Pod 记着哪个对象可能改了（`Tracked`），对象里 meta / spec / output 还各自记着可能改了没有
/// （`fieldtrack::Tr`）。改过的 Pod 按顶层成员给出来，这一份记录上没改的 meta / spec / output 不序列化
/// （`Elems::members` 里是 None），所以只改了 Pod 的状态时不碰它的程序、环境变量、标签和输出。
fn take_pods(s: &mut State, all: bool, ch: Ch) -> Elems {
    let d = s.tasks.take_dirt_ch(ch);
    if all || d.all {
        for t in s.tasks.values_mut_unrecorded() {
            t.meta.take_dirty_ch(ch);
            t.spec.take_dirty_ch(ch);
            t.output.take_dirty_ch(ch);
        }
        return Elems {
            all: true,
            changed: s
                .tasks
                .iter()
                .map(|(k, v)| (key_id(k), Some(pod_json(k, v))))
                .collect(),
            order: Some(s.tasks.keys().map(key_id).collect()),
            partial: Vec::new(),
            members: Vec::new(),
        };
    }
    let mut changed = Vec::new();
    let mut members = Vec::new();
    for k in &d.keys {
        match s.tasks.get_mut_unrecorded(k) {
            None => changed.push((key_id(k), None)),
            Some(t) => {
                let fresh = [
                    t.meta.take_dirty_ch(ch),
                    t.spec.take_dirty_ch(ch),
                    t.output.take_dirty_ch(ch),
                ];
                members.push((key_id(k), pod_parts(t, fresh)));
            }
        }
    }
    Elems {
        all: false,
        changed,
        order: d.members.then(|| s.tasks.keys().map(key_id).collect()),
        partial: Vec::new(),
        members,
    }
}

/// 自定义对象在拆开存的对象里的身份：`<命名空间>|<名字>`（和 `ha::item_id` 一样）
pub fn custom_item_id(k: &(String, String)) -> String {
    format!("{}|{}", k.0, k.1).replace('/', "|")
}

/// `custom` 字段：外层记着哪些 CRD 的对象可能改了，里层记着是哪几个对象；只序列化里层记下的对象
/// （一个 CRD 下有几千个自定义对象时，改一个只序列化这一个）。里层全部改过（新的表、恢复的）时整个序列化。
fn take_custom(s: &mut State, all: bool, ch: Ch) -> Elems {
    let d = s.custom.take_dirt_ch(ch);
    if all || d.all {
        for m in s.custom.values_mut_unrecorded() {
            m.take_dirt_ch(ch);
        }
        return Elems {
            all: true,
            changed: s
                .custom
                .iter()
                .map(|(k, v)| (key_name(k), Some(crate::crd::custom_json(k, v))))
                .collect(),
            order: Some(s.custom.keys().map(key_name).collect()),
            partial: Vec::new(),
            members: Vec::new(),
        };
    }
    let mut changed = Vec::new();
    let mut partial = Vec::new();
    for k in &d.keys {
        let Some(m) = s.custom.get_mut_unrecorded(k) else {
            changed.push((key_name(k), None));
            continue;
        };
        let inner = m.take_dirt_ch(ch);
        if inner.all {
            changed.push((key_name(k), Some(crate::crd::custom_json(k, m))));
        } else if !inner.is_clean() {
            partial.push((
                key_name(k),
                Partial {
                    items: inner
                        .keys
                        .iter()
                        .map(|ik| {
                            (
                                custom_item_id(ik),
                                m.get(ik).map(crate::crd::custom_item_json),
                            )
                        })
                        .collect(),
                    ids: inner
                        .members
                        .then(|| m.keys().map(custom_item_id).collect()),
                },
            ));
        }
    }
    Elems {
        all: false,
        changed,
        order: d.members.then(|| s.custom.keys().map(key_name).collect()),
        partial,
        members: Vec::new(),
    }
}

// 对象的键：和 `ha::ops` 按对象内容认身份时的写法一样（`#<id>`、`<命名空间>/<名字>`、`n:<名字>`）
fn key_id(k: &u64) -> String {
    format!("#{k}")
}
fn parse_id(k: &str) -> Option<u64> {
    k.strip_prefix('#')?.parse().ok()
}
fn key_ns(k: &(String, String)) -> String {
    format!("{}/{}", k.0, k.1)
}
fn parse_ns(k: &str) -> Option<(String, String)> {
    let (a, b) = k.split_once('/')?;
    Some((a.into(), b.into()))
}
fn key_name(k: &String) -> String {
    format!("n:{k}")
}
fn parse_name(k: &str) -> Option<String> {
    k.strip_prefix("n:").map(String::from)
}
/// (kind, 命名空间, 名字)
fn key_obj(k: &(String, String, String)) -> String {
    format!("o:{}/{}/{}", k.0, k.1, k.2)
}
fn parse_obj(k: &str) -> Option<(String, String, String)> {
    let mut p = k.strip_prefix("o:")?.splitn(3, '/');
    Some((p.next()?.into(), p.next()?.into(), p.next()?.into()))
}
/// 模板历史：快照里的名字是 `<命名空间>/<kind>/<对象>`
fn key_rev(k: &(String, String, String)) -> String {
    format!("n:{}/{}/{}", k.0, k.1, k.2)
}
fn parse_rev(k: &str) -> Option<(String, String, String)> {
    let mut p = k.strip_prefix("n:")?.splitn(3, '/');
    Some((p.next()?.into(), p.next()?.into(), p.next()?.into()))
}

macro_rules! keyed {
    ($name:literal, $f:ident, $key:ident, $parse:ident, $ser:expr, $put:expr) => {
        keyed!(
            $name,
            $f,
            $key,
            $parse,
            $ser,
            $put,
            |s, all, ch| take_elems(&mut s.$f, all, ch, $key, $ser),
            None
        )
    };
    ($name:literal, $f:ident, $key:ident, $parse:ident, $ser:expr, $put:expr, $take:expr, $members:expr) => {
        Field {
            name: $name,
            kind: Kind::Keyed {
                full: |s| json::arr(s.$f.iter().map(|(k, v)| ($ser)(k, v))),
                take: $take,
                one: |s, k| {
                    let k = $parse(k)?;
                    s.$f.get(&k).map(|v| ($ser)(&k, v))
                },
                clean: |s| {
                    s.$f.take_dirt();
                },
                mark_all: |s| s.$f.mark_all(),
                put: $put,
                del: |s, k| match $parse(k) {
                    Some(k) => {
                        s.$f.remove(&k);
                        true
                    }
                    None => false,
                },
                each: |s| s.$f.iter().map(|(k, v)| ($key(k), ($ser)(k, v))).collect(),
                put_item: None,
                put_member: $members,
            },
        }
    };
}

macro_rules! plain {
    ($name:literal, $ser:expr, $put:expr) => {
        Field {
            name: $name,
            kind: Kind::Plain {
                ser: $ser,
                put: $put,
            },
        }
    };
}

/// 状态快照的所有顶层字段，按快照里的顺序。
pub static FIELDS: &[Field] = &[
    plain!("version", |_| VERSION.to_string(), |_, _| Ok(())),
    keyed!(
        "priorityclasses",
        priority_classes,
        key_name,
        parse_name,
        |_: &String, c: &crate::priority::PriorityClass| crate::priority::elem_json(c),
        crate::priority::restore_elem
    ),
    keyed!(
        "pdbs",
        pdbs,
        key_ns,
        parse_ns,
        |_: &(String, String), p: &crate::pdb::Pdb| crate::pdb::elem_json(p),
        crate::pdb::restore_elem
    ),
    keyed!(
        "csrs",
        csrs,
        key_name,
        parse_name,
        |_: &String, c: &crate::certs::Csr| crate::certs::elem_json(c),
        crate::certs::restore_elem
    ),
    keyed!(
        "nodeusers",
        node_users,
        key_name,
        parse_name,
        nodeuser_json,
        restore_nodeuser
    ),
    keyed!(
        "managed",
        managed,
        key_obj,
        parse_obj,
        managed_json,
        restore_managed
    ),
    plain!("next_task", |s| s.next_task.to_string(), |s, v| {
        // 和 Pod 的编号取大的（Pod 可能先到）
        let top = s.tasks.keys().next_back().copied().unwrap_or(0);
        s.next_task = v.u64().unwrap_or(0).max(top);
        Ok(())
    }),
    plain!("next_hook", |s| s.next_hook.to_string(), |s, v| {
        let top = s.hooks.keys().next_back().copied().unwrap_or(0);
        s.next_hook = v.u64().unwrap_or(0).max(top);
        Ok(())
    }),
    keyed!(
        "pods",
        tasks,
        key_id,
        parse_id,
        pod_json,
        restore_pod,
        take_pods,
        Some(PutMember {
            needs: |m| if m == "phase" { &["node"] } else { &[] },
            put: pod_put_member,
        })
    ),
    keyed!("jobs", jobs, key_ns, parse_ns, job_json, restore_job),
    keyed!(
        "deployments",
        deployments,
        key_ns,
        parse_ns,
        set_json,
        |s, x| restore_set(s, x, false)
    ),
    keyed!(
        "replicasets",
        replicasets,
        key_ns,
        parse_ns,
        set_json,
        |s, x| restore_set(s, x, true)
    ),
    keyed!(
        "leases",
        leases,
        key_ns,
        parse_ns,
        lease_json,
        restore_lease
    ),
    keyed!(
        "namespaces",
        namespaces,
        key_name,
        parse_name,
        namespace_json,
        restore_namespace
    ),
    keyed!(
        "networkpolicies",
        netpols,
        key_ns,
        parse_ns,
        netpol_json,
        restore_netpol
    ),
    keyed!(
        "ingresses",
        ingresses,
        key_ns,
        parse_ns,
        ingress_json,
        restore_ingress
    ),
    keyed!(
        "crds",
        crds,
        key_name,
        parse_name,
        |_: &String, c: &crate::crd::Crd| crate::crd::crd_json(c),
        crate::crd::restore_crd
    ),
    keyed!(
        "revisions",
        revisions,
        key_rev,
        parse_rev,
        |k: &(String, String, String), r: &Vec<crate::revision::Revision>| {
            crate::revision::elem_json(k, r)
        },
        crate::revision::restore_elem
    ),
    // 两层都记着改动的表：取改动时只序列化改了的那几个自定义对象（`take_custom`）
    Field {
        name: "custom",
        kind: Kind::Keyed {
            full: |s| json::arr(s.custom.iter().map(|(k, v)| crate::crd::custom_json(k, v))),
            take: take_custom,
            one: |s, k| {
                let k = parse_name(k)?;
                s.custom.get(&k).map(|v| crate::crd::custom_json(&k, v))
            },
            clean: |s| {
                s.custom.take_dirt();
                for m in s.custom.values_mut_unrecorded() {
                    m.take_dirt();
                }
            },
            mark_all: |s| s.custom.mark_all(),
            put: crate::crd::restore_custom,
            del: |s, k| match parse_name(k) {
                Some(k) => {
                    s.custom.remove(&k);
                    true
                }
                None => false,
            },
            each: |s| {
                s.custom
                    .iter()
                    .map(|(k, v)| (key_name(k), crate::crd::custom_json(k, v)))
                    .collect()
            },
            put_item: Some(|s, k, id, item| {
                let Some(m) = parse_name(k).and_then(|crd| s.custom.get_mut(&crd)) else {
                    return false;
                };
                match item {
                    Some(j) => {
                        let (key, o) = crate::crd::custom_item_from(j);
                        if custom_item_id(&key) != id {
                            return false;
                        }
                        m.insert(key, o);
                        true
                    }
                    None => match id.split_once('|') {
                        Some((ns, name)) => {
                            m.remove(&(ns.to_string(), name.to_string()));
                            true
                        }
                        None => false,
                    },
                }
            }),
            put_member: None,
        },
    },
    plain!(
        "next_custom_uid",
        |s| s.next_custom_uid.to_string(),
        |s, v| {
            s.next_custom_uid = v.u64().unwrap_or(0);
            Ok(())
        }
    ),
    keyed!(
        "resourcequotas",
        quotas,
        key_ns,
        parse_ns,
        |_: &(String, String), q: &crate::quota::ResourceQuota| crate::quota::quota_json(q),
        restore_quota
    ),
    keyed!(
        "limitranges",
        limitranges,
        key_ns,
        parse_ns,
        |_: &(String, String), l: &crate::quota::LimitRange| crate::quota::limitrange_json(l),
        restore_limitrange
    ),
    plain!(
        "pod_index",
        |s| {
            let mut o = Obj::new();
            for (k, v) in &s.pod_index {
                o = o.n(k, *v);
            }
            o.finish()
        },
        |s, v| {
            s.pod_index.clear();
            if let Json::Obj(m) = v {
                for (k, v) in m {
                    if let Some(n) = v.u64() {
                        s.pod_index.insert(k.clone(), n as u32);
                    }
                }
            }
            Ok(())
        }
    ),
    keyed!(
        "daemonsets",
        daemonsets,
        key_ns,
        parse_ns,
        daemonset_json,
        restore_daemonset
    ),
    keyed!(
        "statefulsets",
        statefulsets,
        key_ns,
        parse_ns,
        statefulset_json,
        restore_statefulset
    ),
    keyed!(
        "cronjobs",
        cronjobs,
        key_ns,
        parse_ns,
        cronjob_json,
        restore_cronjob
    ),
    keyed!(
        "annotations",
        annotations,
        key_obj,
        parse_obj,
        annotations_json,
        restore_annotations
    ),
    keyed!(
        "serviceaccounts",
        serviceaccounts,
        key_ns,
        parse_ns,
        serviceaccount_json,
        restore_serviceaccount
    ),
    keyed!(
        "storageclasses",
        storage_classes,
        key_name,
        parse_name,
        storageclass_json,
        restore_storageclass
    ),
    plain!(
        "local_class_added",
        |s| s.local_class_added.to_string(),
        |s, v| {
            s.local_class_added = v.bool().unwrap_or(false);
            Ok(())
        }
    ),
    keyed!(
        "persistentvolumes",
        pvs,
        key_name,
        parse_name,
        pv_json,
        restore_pv
    ),
    keyed!(
        "persistentvolumeclaims",
        pvcs,
        key_ns,
        parse_ns,
        pvc_json,
        restore_pvc
    ),
    plain!("next_pvc_uid", |s| s.next_pvc_uid.to_string(), |s, v| {
        s.next_pvc_uid = v.u64().unwrap_or(0);
        Ok(())
    }),
    plain!("next_sa_uid", |s| s.next_sa_uid.to_string(), |s, v| {
        s.next_sa_uid = v.u64().unwrap_or(0);
        Ok(())
    }),
    plain!(
        "sa_key",
        |s| json::esc(&ak_proto::hex_encode(&s.sa_key)),
        |s, v| {
            s.sa_key = v.str().and_then(ak_proto::hex_decode).unwrap_or_default();
            Ok(())
        }
    ),
    plain!(
        "sa_jwt_key",
        |s| json::esc(&ak_proto::hex_encode(&s.sa_jwt_key)),
        |s, v| {
            s.sa_jwt_key = v.str().and_then(ak_proto::hex_decode).unwrap_or_default();
            Ok(())
        }
    ),
    keyed!(
        "configmaps",
        configmaps,
        key_ns,
        parse_ns,
        configmap_json,
        restore_configmap
    ),
    keyed!(
        "secrets",
        secrets,
        key_ns,
        parse_ns,
        secret_json,
        restore_secret
    ),
    keyed!(
        "services",
        services,
        key_ns,
        parse_ns,
        service_json,
        restore_service
    ),
    keyed!("roles", roles, key_ns, parse_ns, role_json, restore_role),
    keyed!(
        "bindings",
        bindings,
        key_ns,
        parse_ns,
        binding_json,
        restore_binding
    ),
    keyed!("hooks", hooks, key_id, parse_id, hook_json, restore_hook),
    keyed!(
        "memory",
        memory,
        key_name,
        parse_name,
        crate::memory::elem_json,
        crate::memory::restore_elem
    ),
    keyed!(
        "checkpoints",
        checkpoints,
        key_id,
        parse_id,
        crate::checkpoint::ckpt_json,
        crate::checkpoint::restore_ckpt
    ),
    keyed!(
        "journal",
        journal,
        key_id,
        parse_id,
        crate::checkpoint::journal_json,
        crate::checkpoint::restore_journal
    ),
    keyed!(
        "approvals",
        approvals,
        key_id,
        parse_id,
        crate::governance::approval_json,
        crate::governance::restore_approval
    ),
    keyed!(
        "audit",
        audit,
        key_id,
        parse_id,
        crate::governance::audit_json,
        crate::governance::restore_audit
    ),
    plain!("next_approval", |s| s.next_approval.to_string(), |s, v| {
        let top = s.approvals.keys().next_back().copied().unwrap_or(0);
        s.next_approval = v.u64().unwrap_or(0).max(top);
        Ok(())
    }),
    plain!("next_audit", |s| s.next_audit.to_string(), |s, v| {
        let top = s.audit.keys().next_back().copied().unwrap_or(0);
        s.next_audit = v.u64().unwrap_or(0).max(top);
        Ok(())
    }),
    // 批准通知的投递记录（approval_notify.rs）
    keyed!(
        "notify_log",
        notify_log,
        key_id,
        parse_id,
        crate::approval_notify::delivery_json,
        crate::approval_notify::restore_delivery
    ),
    // 节点上 Hook 的 kv（hookkv.rs）
    keyed!(
        "hook_kv",
        hook_kv,
        key_name,
        parse_name,
        crate::hookkv::elem_json,
        crate::hookkv::restore_elem
    ),
    // 有副作用的调用的大结果（bigresult.rs）
    keyed!(
        "journal_parts",
        journal_parts,
        key_name,
        parse_name,
        crate::bigresult::part_json,
        crate::bigresult::restore_part
    ),
    // 模型 harness 的持久状态（见 hstore.rs）
    keyed!(
        "model_sessions",
        model_sessions,
        key_sess,
        parse_sess,
        crate::hstore::session_json,
        crate::hstore::restore_session
    ),
    keyed!(
        "model_traces",
        model_traces,
        key_trace,
        parse_trace,
        crate::hstore::chunk_json,
        crate::hstore::restore_chunk
    ),
    keyed!(
        "model_usage",
        model_usage,
        key_str,
        parse_str,
        crate::hstore::ledger_json,
        crate::hstore::restore_ledger
    ),
    keyed!(
        "model_rate",
        model_rate,
        key_str,
        parse_str,
        crate::hstore::window_json,
        crate::hstore::restore_window
    ),
    keyed!(
        "model_runs",
        model_runs,
        key_run,
        parse_run,
        crate::hstore::run_json,
        crate::hstore::restore_run
    ),
    keyed!(
        "watchcache",
        watch_cache,
        key_name,
        parse_name,
        |k: &String, v: &String| Obj::new().s("name", k).raw("v", v).finish(),
        |s: &mut State, x: &Json| {
            let k = x.get("name").and_then(Json::str).ok_or("watchcache.name")?;
            let v = x
                .get("v")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".into());
            s.watch_cache.insert(k.to_string(), v);
            Ok(())
        }
    ),
    // 检查点的内容：底和增量各一个对象（见 checkpoint.rs），新来一个增量时只写这一块
    keyed!(
        "ckptparts",
        ckpt_parts,
        key_name,
        parse_name,
        crate::checkpoint::part_json,
        crate::checkpoint::restore_part
    ),
    // Hook 签名的信任配置（复制的密钥表、CA 证书、CRL，见 hookpki.rs）
    plain!(
        "hooktrust",
        |s| crate::hookpki::trust_json(&s.hook_trust),
        |s, v| {
            s.hook_trust = if v.obj().is_some() {
                crate::hookpki::restore_trust(v)
            } else {
                crate::hookpki::Trust::default()
            };
            Ok(())
        }
    ),
];

pub fn field(name: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.name == name)
}

/// 把状态序列化成 JSON 文本。
pub fn snapshot(s: &State) -> String {
    let mut o = Obj::new();
    for f in FIELDS {
        let v = match &f.kind {
            Kind::Plain { ser, .. } => ser(s),
            Kind::Keyed { full, .. } => full(s),
        };
        o = o.raw(f.name, &v);
    }
    o.finish()
}

/// 改过某些对象以后要做的事（跟随者应用了一批改动以后调用）
pub fn after_update(s: &State, fields: &std::collections::BTreeSet<&str>) {
    if fields.contains("namespaces") {
        crate::netpol::sync_ns_labels(s);
    }
}

// ------------------------------------------------------------------ 每种对象

fn pod_json(_: &u64, t: &Task) -> String {
    join_members(&pod_parts(t, [true; 3])).unwrap_or_default()
}

fn opt_str(v: Option<&str>) -> String {
    v.map(json::esc).unwrap_or_else(|| "null".into())
}

/// Pod 的顶层成员，按快照里的顺序。`fresh` 是 meta、spec、output 要不要序列化（false 时是 None：调用方
/// 用上次的原文）；其余的成员都是几个标量，总是序列化。
fn pod_parts(t: &Task, fresh: [bool; 3]) -> Vec<(&'static str, Option<String>)> {
    let [meta, spec, output] = fresh;
    vec![
        ("id", Some(t.id.to_string())),
        ("meta", meta.then(|| meta_obj(&t.meta))),
        ("spec", spec.then(|| k8s::spec_json(&t.spec))),
        ("phase", Some(json::esc(t.phase.name()))),
        ("node", Some(opt_str(t.node.as_deref()))),
        ("attempts", Some(t.attempts.to_string())),
        ("output", output.then(|| json::esc(&t.output))),
        ("fuel_used", Some(t.fuel_used.to_string())),
        (
            "exit_code",
            Some(t.exit_code.map(|c| c.to_string()).unwrap_or("null".into())),
        ),
        ("reason", Some(json::esc(&t.reason))),
        ("created", Some(t.created.to_string())),
        ("finished", Some(opt_num(t.finished))),
        ("started", Some(opt_num(t.started))),
        ("host_ip", Some(opt_str(t.host_ip.as_deref()))),
        ("pod_ip", Some(opt_str(t.pod_ip.as_deref()))),
        ("served", Some(t.served.to_string())),
        ("serve_errors", Some(t.serve_errors.to_string())),
        ("denied", Some(t.denied.to_string())),
        ("deleting", Some(crate::lifecycle::persist_json(t))),
    ]
}

/// 跟随者：只放 Pod 的一个顶层成员（和 `restore_pod` 对这个成员做的一样）。`extra` 是 `needs` 要的成员：
/// 放 `phase` 时要已提交的 `node`（只有 Running 和跑完的 Pod 记着节点）。
fn pod_put_member(s: &mut State, k: &str, m: &str, v: &Json, extra: &[Option<Json>]) -> bool {
    let Some(id) = parse_id(k) else {
        return false;
    };
    let Some(t) = s.tasks.get_mut(&id) else {
        return false;
    };
    let num = || v.u64().unwrap_or(0);
    let s_opt = || v.str().map(String::from);
    match m {
        "id" => return v.u64() == Some(id),
        "meta" => match meta_from(Some(v)) {
            Ok(x) => t.meta.set(x),
            Err(_) => return false,
        },
        "spec" => match k8s::parse_pod_spec(v) {
            Ok(x) => t.spec.set(x),
            Err(_) => return false,
        },
        "phase" => {
            let ph = phase(v.str().unwrap_or(""));
            t.phase = ph;
            t.node = if ph.finished() || ph == Phase::Running {
                extra
                    .first()
                    .and_then(|n| n.as_ref())
                    .and_then(Json::str)
                    .map(String::from)
            } else {
                None
            };
            t.adopt_by = (ph == Phase::Running)
                .then(|| std::time::Instant::now() + crate::state::ADOPT_GRACE);
        }
        "node" => {
            t.node = if t.phase.finished() || t.phase == Phase::Running {
                s_opt()
            } else {
                None
            }
        }
        "attempts" => t.attempts = num() as u32,
        "output" => t.output.set(v.str().unwrap_or("").into()),
        "fuel_used" => t.fuel_used = num(),
        "exit_code" => t.exit_code = v.u64().map(|c| c as i32),
        "reason" => t.reason = v.str().unwrap_or("").into(),
        "created" => t.created = num(),
        "finished" => t.finished = v.u64(),
        "started" => t.started = v.u64(),
        "host_ip" => t.host_ip = s_opt(),
        "pod_ip" => t.pod_ip = s_opt(),
        "served" => t.served = num(),
        "serve_errors" => t.serve_errors = num(),
        "denied" => t.denied = num(),
        "deleting" => t.life = crate::lifecycle::restore(Some(v)),
        _ => return false,
    }
    true
}

fn restore_pod(s: &mut State, p: &Json) -> Result<(), String> {
    let id = u(p, "id");
    let ph = phase(p.get("phase").and_then(Json::str).unwrap_or(""));
    s.tasks.insert(
        id,
        Task {
            id,
            meta: meta_from(p.get("meta"))?.into(),
            spec: k8s::parse_pod_spec(p.get("spec").ok_or("pod spec")?)?.into(),
            phase: ph,
            node: if ph.finished() || ph == Phase::Running {
                p.get("node").and_then(Json::str).map(String::from)
            } else {
                None
            },
            attempts: u(p, "attempts") as u32,
            output: String::from(p.get("output").and_then(Json::str).unwrap_or("")).into(),
            fuel_used: u(p, "fuel_used"),
            exit_code: p.get("exit_code").and_then(Json::u64).map(|c| c as i32),
            reason: p.get("reason").and_then(Json::str).unwrap_or("").into(),
            created: u(p, "created"),
            finished: opt_u(p, "finished"),
            started: opt_u(p, "started"),
            host_ip: p.get("host_ip").and_then(Json::str).map(String::from),
            pod_ip: p.get("pod_ip").and_then(Json::str).map(String::from),
            served: u(p, "served"),
            serve_errors: u(p, "serve_errors"),
            denied: u(p, "denied"),
            policy_sent: None,
            adopt_by: (ph == Phase::Running)
                .then(|| std::time::Instant::now() + crate::state::ADOPT_GRACE),
            sched_event_at: None,
            nominated: None,
            life: crate::lifecycle::restore(p.get("deleting")),
        },
    );
    s.next_task = s.next_task.max(id);
    Ok(())
}

fn job_json(_: &(String, String), j: &Job) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&j.meta))
        .raw("template", &k8s::template_json(&j.template))
        .n("completions", j.completions)
        .n("parallelism", j.parallelism)
        .n("backoff_limit", j.backoff_limit)
        .n("created", j.created)
        .n("seq", j.seq)
        .opt_s("condition", j.condition)
        .raw("completion_time", &opt_num(j.completion_time))
        .raw("ext", &j.ext.persist_json(&j.ext.spec_json()))
        .finish()
}

fn restore_job(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let cond = match x.get("condition").and_then(Json::str) {
        Some("Complete") => Some("Complete"),
        Some("Failed") => Some("Failed"),
        _ => None,
    };
    let key = (meta.namespace.clone(), meta.name.clone());
    s.jobs.insert(
        key,
        Job {
            meta,
            template: template_from(x.get("template"))?,
            completions: u(x, "completions").max(1),
            parallelism: u(x, "parallelism").max(1),
            backoff_limit: u(x, "backoff_limit"),
            created: u(x, "created"),
            seq: u(x, "seq"),
            succeeded: 0,
            failed: 0,
            active: 0,
            condition: cond,
            completion_time: opt_u(x, "completion_time"),
            ext: x
                .get("ext")
                .map(|e| crate::jobx::JobExt::restore(e, u(x, "completions").max(1)))
                .unwrap_or_default(),
        },
    );
    Ok(())
}

fn set_json(_: &(String, String), d: &Deployment) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&d.meta))
        .raw("template", &k8s::template_json(&d.template))
        .raw(
            "previous",
            &d.previous
                .as_ref()
                .map(k8s::template_json)
                .unwrap_or("null".into()),
        )
        .n("replicas", d.replicas)
        .n("created", d.created)
        .n("seq", d.seq)
        .n("revision", d.revision)
        .n("gc_succeeded", d.gc_succeeded)
        .n("gc_failed", d.gc_failed)
        .raw(
            "spec_strategy",
            &format!(
                r#"{{"strategy":{},"minReadySeconds":{},"progressDeadlineSeconds":{}}}"#,
                d.strategy.json(),
                d.strategy.min_ready,
                d.strategy.progress_deadline
            ),
        )
        .b("paused", d.paused)
        .raw(
            "pending",
            &d.pending
                .as_ref()
                .map(k8s::template_json)
                .unwrap_or("null".into()),
        )
        .finish()
}

fn restore_set(s: &mut State, x: &Json, rs: bool) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let previous = match x.get("previous") {
        Some(Json::Null) | None => None,
        Some(p) => Some(k8s::template_from(p)?),
    };
    let key = (meta.namespace.clone(), meta.name.clone());
    let map = if rs {
        &mut s.replicasets
    } else {
        &mut s.deployments
    };
    map.insert(
        key,
        Deployment {
            meta,
            template: template_from(x.get("template"))?,
            replicas: u(x, "replicas"),
            created: u(x, "created"),
            seq: u(x, "seq"),
            revision: u(x, "revision").max(1),
            previous,
            active: 0,
            running: 0,
            updated: 0,
            gc_succeeded: u(x, "gc_succeeded"),
            gc_failed: u(x, "gc_failed"),
            strategy: crate::k8s::Strategy::parse(x.get("spec_strategy")).unwrap_or_default(),
            available: 0,
            observed: 0,
            paused: x.get("paused").and_then(Json::bool).unwrap_or(false),
            pending: match x.get("pending") {
                Some(Json::Null) | None => None,
                p => Some(template_from(p)?),
            },
            progress: (0, 0, 0, 0),
            deadline_exceeded: false,
        },
    );
    Ok(())
}

fn lease_json(_: &(String, String), l: &crate::lease::Lease) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&l.meta))
        .opt_s("holder", l.holder.as_deref())
        .opt_s("acquire", l.acquire.as_deref())
        .opt_s("renew", l.renew.as_deref())
        .raw("duration", &opt_num(l.duration))
        .n("transitions", l.transitions)
        .n("created", l.created)
        .finish()
}

fn restore_lease(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let st = |k: &str| x.get(k).and_then(Json::str).map(String::from);
    s.leases.insert(
        key,
        crate::lease::Lease {
            meta,
            holder: st("holder"),
            acquire: st("acquire"),
            renew: st("renew"),
            duration: opt_u(x, "duration"),
            transitions: u(x, "transitions"),
            created: u(x, "created"),
        },
    );
    Ok(())
}

fn namespace_json(n: &String, x: &crate::state::NamespaceObj) -> String {
    Obj::new()
        .s("name", n)
        .raw("labels", &kv_obj(&x.labels))
        .n("created", x.created)
        .s("uid", &x.uid)
        .finish()
}

fn restore_namespace(s: &mut State, x: &Json) -> Result<(), String> {
    if let Some(n) = x.get("name").and_then(Json::str) {
        s.namespaces.insert(
            n.to_string(),
            crate::state::NamespaceObj {
                labels: kv_from(x.get("labels")),
                created: u(x, "created"),
                uid: st(x, "uid"),
            },
        );
    }
    Ok(())
}

fn netpol_json(_: &(String, String), p: &crate::netpol::NetworkPolicy) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&p.meta))
        .raw("spec", &p.spec)
        .n("created", p.created)
        .finish()
}

fn restore_netpol(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let wrapped = Json::Obj(vec![(
        "spec".into(),
        x.get("spec").cloned().unwrap_or(Json::Null),
    )]);
    s.netpols.insert(
        key,
        crate::netpol::NetworkPolicy::parse(meta, &wrapped, u(x, "created"))?,
    );
    Ok(())
}

fn ingress_json(_: &(String, String), i: &crate::ingress::Ingress) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&i.meta))
        .raw("spec", &i.spec)
        .n("created", i.created)
        .finish()
}

fn restore_ingress(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let wrapped = Json::Obj(vec![(
        "spec".into(),
        x.get("spec").cloned().unwrap_or(Json::Null),
    )]);
    s.ingresses.insert(
        key,
        crate::ingress::Ingress::parse(meta, &wrapped, u(x, "created"))?,
    );
    Ok(())
}

fn restore_quota(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let body = Obj::new()
        .raw(
            "spec",
            &match x.get("spec") {
                Some(sp) => sp.to_string(),
                None => Obj::new()
                    .raw(
                        "hard",
                        &x.get("hard").map(|h| h.to_string()).unwrap_or("{}".into()),
                    )
                    .finish(),
            },
        )
        .finish();
    let q = crate::quota::ResourceQuota::parse(meta, &Json::parse(&body)?, u(x, "created"))?;
    s.quotas.insert(key, q);
    Ok(())
}

fn restore_limitrange(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let body = Obj::new()
        .raw(
            "spec",
            &x.get("spec").map(|h| h.to_string()).unwrap_or("{}".into()),
        )
        .finish();
    let l = crate::quota::LimitRange::parse(meta, &Json::parse(&body)?, u(x, "created"))?;
    s.limitranges.insert(key, l);
    Ok(())
}

fn configmap_json(_: &(String, String), c: &ConfigMap) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&c.meta))
        .raw("data", &kv_obj(&c.data))
        .n("created", c.created)
        .finish()
}

fn restore_configmap(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    s.configmaps.insert(
        key,
        ConfigMap {
            meta,
            data: kv_from(x.get("data")),
            created: u(x, "created"),
        },
    );
    Ok(())
}

fn secret_json(_: &(String, String), c: &Secret) -> String {
    // 明文用 base64 存，避免文件里出现可读的密钥（这不是加密，文件本身是 0600）
    let enc: Vec<(String, String)> = c
        .data
        .iter()
        .map(|(k, v)| (k.clone(), json::b64_encode(v.as_bytes())))
        .collect();
    Obj::new()
        .raw("meta", &meta_obj(&c.meta))
        .s("type", &c.kind)
        .raw("data", &kv_obj(&enc))
        .n("created", c.created)
        .finish()
}

fn restore_secret(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let mut data = Vec::new();
    for (k, v) in kv_from(x.get("data")) {
        let raw = json::b64_decode(&v).ok_or("secret data")?;
        data.push((k, String::from_utf8(raw).map_err(|_| "secret utf-8")?));
    }
    let key = (meta.namespace.clone(), meta.name.clone());
    s.secrets.insert(
        key,
        Secret {
            meta,
            kind: x.get("type").and_then(Json::str).unwrap_or("Opaque").into(),
            data,
            created: u(x, "created"),
        },
    );
    Ok(())
}

fn service_json(_: &(String, String), v: &Service) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&v.meta))
        .raw("selector", &kv_obj(&v.selector))
        .s("cluster_ip", v.cluster_ip.as_deref().unwrap_or("None"))
        .raw(
            "external_name",
            &v.external_name
                .as_deref()
                .map(json::esc)
                .unwrap_or("null".into()),
        )
        .raw("ports", &crate::k8s::service_ports_json(&v.ports))
        .b("node_port", v.node_port)
        .n("created", v.created)
        .n("seq", v.seq)
        .n("calls_ok", v.calls_ok)
        .n("calls_failed", v.calls_failed)
        .raw("net", &crate::dualstack::persist_json(&v.net))
        .raw("aff", &crate::svcaff::persist_json(&v.aff))
        .raw(
            "lb",
            &v.lb
                .as_ref()
                .map(crate::lb::persist_json)
                .unwrap_or("null".into()),
        )
        .finish()
}

fn restore_service(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let svc = Service {
        meta,
        selector: kv_from(x.get("selector")),
        external_name: x.get("external_name").and_then(Json::str).map(String::from),
        cluster_ip: match x.get("cluster_ip").and_then(Json::str) {
            Some("None") => None,
            _ if x.get("external_name").and_then(Json::str).is_some() => None,
            Some(ip) => Some(ip.to_string()),
            // 早期的快照没有 ClusterIP：读进来时补分配
            None => Some(crate::k8s::allocate_cluster_ip(s, None)?),
        },
        ports: crate::k8s::parse_service_ports(&Json::Obj(vec![(
            "spec".into(),
            Json::Obj(vec![(
                "ports".into(),
                x.get("ports").cloned().unwrap_or(Json::Arr(vec![])),
            )]),
        )]))?,
        node_port: x.get("node_port").and_then(Json::bool).unwrap_or(false),
        created: u(x, "created"),
        seq: u(x, "seq"),
        calls_ok: u(x, "calls_ok"),
        calls_failed: u(x, "calls_failed"),
        net: crate::dualstack::persist_from(x.get("net")),
        lb: crate::lb::persist_from(x.get("lb")),
        aff: crate::svcaff::persist_from(x.get("aff")),
    };
    s.services.insert(key, svc);
    Ok(())
}

fn role_json(_: &(String, String), r: &Role) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&r.meta))
        .raw("rules", &crate::auth::rules_json(&r.rules))
        .n("created", r.created)
        .finish()
}

fn restore_role(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    s.roles.insert(
        key,
        Role {
            meta,
            rules: crate::auth::parse_rules(x)?,
            created: u(x, "created"),
        },
    );
    Ok(())
}

fn binding_json(_: &(String, String), b: &Binding) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&b.meta))
        .raw(
            "roleRef",
            &Obj::new()
                .s("kind", &b.role_kind)
                .s("name", &b.role_name)
                .finish(),
        )
        .raw(
            "subjects",
            &json::arr(
                b.subjects
                    .iter()
                    .map(|(k, n)| Obj::new().s("kind", k).s("name", n).finish()),
            ),
        )
        .n("created", b.created)
        .finish()
}

fn restore_binding(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let rr = x.get("roleRef").ok_or("roleRef")?;
    let subjects = items(x, "subjects")
        .iter()
        .filter_map(|sj| {
            Some((
                sj.get("kind")?.str()?.to_string(),
                sj.get("name")?.str()?.to_string(),
            ))
        })
        .collect();
    let key = (meta.namespace.clone(), meta.name.clone());
    s.bindings.insert(
        key,
        Binding {
            meta,
            role_kind: rr
                .get("kind")
                .and_then(Json::str)
                .unwrap_or("ClusterRole")
                .into(),
            role_name: rr.get("name").and_then(Json::str).unwrap_or("").into(),
            subjects,
            created: u(x, "created"),
        },
    );
    Ok(())
}

fn hook_json(_: &u64, h: &HookReg) -> String {
    Obj::new()
        .n("id", h.id)
        .s("point", &h.point)
        .s("owner", &h.owner)
        .s("user", &h.user)
        .opt_s("ns", h.ns.as_deref())
        .opt_s("signer", h.signer.as_deref())
        .raw("caps", &json::str_arr(&h.caps))
        .s("src", &h.src)
        .finish()
}

fn restore_hook(s: &mut State, h: &Json) -> Result<(), String> {
    let id = u(h, "id");
    let owner: String = h.get("owner").and_then(Json::str).unwrap_or("").into();
    let mut reg = HookReg {
        id,
        point: h.get("point").and_then(Json::str).unwrap_or("").into(),
        user: h
            .get("user")
            .and_then(Json::str)
            .map(String::from)
            .unwrap_or_else(|| owner.clone()),
        owner,
        ns: h.get("ns").and_then(Json::str).map(String::from),
        signer: h.get("signer").and_then(Json::str).map(String::from),
        caps: h
            .get("caps")
            .and_then(Json::arr)
            .map(|a| a.iter().filter_map(|c| c.str().map(String::from)).collect())
            .unwrap_or_default(),
        src: h.get("src").and_then(Json::str).unwrap_or("").into(),
        installed: BTreeMap::new(),
        prog: None,
    };
    // 控制面上的点：恢复时重新编译
    if !reg.on_nodes() {
        reg.prog = crate::governance::compile_cp(&reg).ok();
        reg.installed.insert("control-plane".into(), "ok".into());
    }
    s.hooks.insert(id, reg);
    s.next_hook = s.next_hook.max(id);
    Ok(())
}

fn daemonset_json(_: &(String, String), d: &crate::workloads::DaemonSet) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&d.meta))
        .raw("template", &k8s::template_json(&d.template))
        .n("created", d.created)
        .n("seq", d.seq)
        .n("gc_succeeded", d.gc_succeeded)
        .n("gc_failed", d.gc_failed)
        .raw(
            "spec_extra",
            &format!(
                r#"{{"updateStrategy":{},"revisionHistoryLimit":{}}}"#,
                d.rollout_strategy_json(),
                d.rollout.history
            ),
        )
        .n("generation", d.generation)
        .finish()
}

fn restore_daemonset(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let mut spec = vec![(
        "template".into(),
        x.get("template").cloned().ok_or("missing template")?,
    )];
    if let Some(Json::Obj(extra)) = x.get("spec_extra") {
        spec.extend(extra.iter().cloned());
    }
    let manifest = Json::Obj(vec![("spec".into(), Json::Obj(spec))]);
    let mut d = crate::workloads::DaemonSet::parse(meta, &manifest, u(x, "created"))?;
    d.generation = u(x, "generation").max(1);
    d.seq = u(x, "seq");
    d.gc_succeeded = u(x, "gc_succeeded");
    d.gc_failed = u(x, "gc_failed");
    s.daemonsets.insert(key, d);
    Ok(())
}

fn statefulset_json(_: &(String, String), d: &crate::workloads::StatefulSet) -> String {
    let map = |m: &std::collections::BTreeMap<u64, String>| {
        m.iter()
            .fold(Obj::new(), |o, (k, v)| o.s(&k.to_string(), v))
            .finish()
    };
    let runs = d
        .runs
        .iter()
        .fold(Obj::new(), |o, (k, v)| o.n(&k.to_string(), *v))
        .finish();
    Obj::new()
        .raw("meta", &meta_obj(&d.meta))
        .raw("template", &k8s::template_json(&d.template))
        .raw("claims", &json::arr(d.claims.iter().map(|c| c.to_string())))
        .n("replicas", d.replicas)
        .n("created", d.created)
        .raw("sticky", &map(&d.sticky))
        .raw("runs", &runs)
        .n("gc_succeeded", d.gc_succeeded)
        .n("gc_failed", d.gc_failed)
        .raw("spec_extra", &d.spec_extra_json())
        .n("generation", d.generation)
        .s("current_rev", &d.current_rev)
        .finish()
}

fn restore_statefulset(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let manifest = Json::Obj(vec![(
        "spec".into(),
        Json::Obj(
            vec![
                (
                    "template".into(),
                    x.get("template").cloned().ok_or("missing template")?,
                ),
                ("replicas".into(), Json::Num(u(x, "replicas") as f64)),
                (
                    "volumeClaimTemplates".into(),
                    x.get("claims").cloned().unwrap_or(Json::Arr(vec![])),
                ),
            ]
            .into_iter()
            .chain(match x.get("spec_extra") {
                Some(Json::Obj(extra)) => extra.clone(),
                _ => vec![],
            })
            .collect(),
        ),
    )]);
    let mut d = crate::workloads::StatefulSet::parse(meta, &manifest, u(x, "created"))?;
    d.generation = u(x, "generation").max(1);
    d.current_rev = x
        .get("current_rev")
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    if let Some(Json::Obj(m)) = x.get("sticky") {
        for (k, v) in m {
            if let (Ok(i), Some(n)) = (k.parse::<u64>(), v.str()) {
                d.sticky.insert(i, n.into());
            }
        }
    }
    if let Some(Json::Obj(m)) = x.get("runs") {
        for (k, v) in m {
            if let (Ok(i), Some(n)) = (k.parse::<u64>(), v.u64()) {
                d.runs.insert(i, n);
            }
        }
    }
    d.gc_succeeded = u(x, "gc_succeeded");
    d.gc_failed = u(x, "gc_failed");
    s.statefulsets.insert(key, d);
    Ok(())
}

fn cronjob_json(_: &(String, String), c: &crate::workloads::CronJob) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&c.meta))
        .raw("spec", &c.spec_json())
        .n("created", c.created)
        .n("seq", c.seq)
        .raw("last_schedule", &opt_num(c.last_schedule))
        .n("skipped", c.skipped)
        .raw("last_success", &opt_num(c.last_success))
        .finish()
}

fn restore_cronjob(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    let manifest = Json::Obj(vec![(
        "spec".into(),
        x.get("spec").cloned().ok_or("missing spec")?,
    )]);
    let mut c = crate::workloads::CronJob::parse(meta, &manifest, u(x, "created"))?;
    c.seq = u(x, "seq");
    c.last_schedule = opt_u(x, "last_schedule");
    c.skipped = u(x, "skipped");
    c.last_success = opt_u(x, "last_success");
    s.cronjobs.insert(key, c);
    Ok(())
}

fn serviceaccount_json(_: &(String, String), a: &crate::serviceaccount::ServiceAccount) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&a.meta))
        .n("created", a.created)
        // 键名沿用 uid（老的状态文件里就是这个序号）
        .n("uid", a.seq)
        .raw(
            "automount",
            match a.automount {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            },
        )
        .finish()
}

fn restore_serviceaccount(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    s.serviceaccounts.insert(
        key,
        crate::serviceaccount::ServiceAccount {
            meta,
            created: u(x, "created"),
            seq: u(x, "uid"),
            automount: x.get("automount").and_then(Json::bool),
        },
    );
    Ok(())
}

fn strs(x: &Json, k: &str) -> Vec<String> {
    x.get(k)
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|v| v.str().map(String::from))
        .collect()
}

fn st(x: &Json, k: &str) -> String {
    x.get(k).and_then(Json::str).unwrap_or("").to_string()
}

fn storageclass_json(_: &String, c: &crate::storage::StorageClass) -> String {
    Obj::new()
        .s("name", &c.name)
        .raw("labels", &kv_obj(&c.labels))
        .s("provisioner", &c.provisioner)
        .s("reclaim", &c.reclaim)
        .b("default", c.default)
        .n("created", c.created)
        .s("binding_mode", &c.binding_mode)
        .s("uid", &c.uid)
        .raw("parameters", &kv_obj(&c.parameters))
        .finish()
}

fn restore_storageclass(s: &mut State, x: &Json) -> Result<(), String> {
    let c = crate::storage::StorageClass {
        name: st(x, "name"),
        labels: kv_from(x.get("labels")),
        provisioner: st(x, "provisioner"),
        reclaim: st(x, "reclaim"),
        default: x.get("default").and_then(Json::bool).unwrap_or(false),
        created: u(x, "created"),
        binding_mode: x
            .get("binding_mode")
            .and_then(Json::str)
            .unwrap_or("Immediate")
            .into(),
        uid: st(x, "uid"),
        parameters: kv_from(x.get("parameters")),
    };
    s.storage_classes.insert(c.name.clone(), c);
    Ok(())
}

fn pv_json(_: &String, p: &crate::storage::Pv) -> String {
    let files = json::arr(p.files.iter().map(|(k, v)| {
        Obj::new()
            .s("path", k)
            .s("data", &json::b64_encode(v))
            .finish()
    }));
    let mut o = Obj::new()
        .s("name", &p.name)
        .raw("labels", &kv_obj(&p.labels))
        .n("capacity", p.capacity)
        .raw("modes", &json::str_arr(&p.access_modes))
        .s("reclaim", &p.reclaim)
        .s("class", &p.class)
        .s("phase", &p.phase)
        .n("created", p.created)
        .raw("files", &files)
        .opt_s("local", p.local.as_deref())
        .opt_s("node", p.node.as_deref())
        .s("uid", &p.uid);
    if let Some((ns, n)) = &p.claim {
        o = o.s("claim_ns", ns).s("claim", n);
    }
    // 外部 CSI 驱动的卷（spec.csi）
    if let Some(c) = &p.csi {
        o = o.raw("csi", &c.json());
    }
    o.finish()
}

fn restore_pv(s: &mut State, x: &Json) -> Result<(), String> {
    let mut files = std::collections::BTreeMap::new();
    for f in items(x, "files") {
        files.insert(
            st(f, "path"),
            json::b64_decode(&st(f, "data")).ok_or("bad volume data")?,
        );
    }
    let claim = x
        .get("claim")
        .and_then(Json::str)
        .map(|c| (st(x, "claim_ns"), c.to_string()));
    let p = crate::storage::Pv {
        name: st(x, "name"),
        labels: kv_from(x.get("labels")),
        capacity: u(x, "capacity"),
        access_modes: strs(x, "modes"),
        reclaim: st(x, "reclaim"),
        class: st(x, "class"),
        claim,
        phase: st(x, "phase"),
        created: u(x, "created"),
        files,
        local: x.get("local").and_then(Json::str).map(String::from),
        node: x.get("node").and_then(Json::str).map(String::from),
        uid: st(x, "uid"),
        csi: x.get("csi").and_then(crate::csi::CsiSource::parse),
    };
    s.pvs.insert(p.name.clone(), p);
    Ok(())
}

fn pvc_json(_: &(String, String), c: &crate::storage::Pvc) -> String {
    Obj::new()
        .raw("meta", &meta_obj(&c.meta))
        .n("request", c.request)
        .raw("modes", &json::str_arr(&c.access_modes))
        .opt_s("class", c.class.as_deref())
        .opt_s("volume", c.volume.as_deref())
        .n("created", c.created)
        .n("uid", c.uid)
        .b("deleting", c.deleting)
        .opt_s("selected_node", c.selected_node.as_deref())
        .raw_items(
            c.data_source
                .iter()
                .map(|d| ("data_source".to_string(), d.json())),
        )
        .finish()
}

fn restore_pvc(s: &mut State, x: &Json) -> Result<(), String> {
    let meta = meta_from(x.get("meta"))?;
    let key = (meta.namespace.clone(), meta.name.clone());
    s.pvcs.insert(
        key,
        crate::storage::Pvc {
            meta,
            request: u(x, "request"),
            access_modes: strs(x, "modes"),
            class: x.get("class").and_then(Json::str).map(String::from),
            volume: x.get("volume").and_then(Json::str).map(String::from),
            created: u(x, "created"),
            uid: u(x, "uid"),
            deleting: x.get("deleting").and_then(Json::bool).unwrap_or(false),
            selected_node: x.get("selected_node").and_then(Json::str).map(String::from),
            data_source: x.get("data_source").and_then(|d| {
                crate::csi::DataSource::parse(&Json::Obj(vec![("dataSource".into(), d.clone())]))
            }),
        },
    );
    Ok(())
}

fn annotations_json((k, ns, n): &(String, String, String), a: &Vec<(String, String)>) -> String {
    Obj::new()
        .s("kind", k)
        .s("namespace", ns)
        .s("name", n)
        .raw("annotations", &kv_obj(a))
        .finish()
}

fn restore_annotations(s: &mut State, x: &Json) -> Result<(), String> {
    let g = |k: &str| x.get(k).and_then(Json::str).unwrap_or("").to_string();
    s.annotations.insert(
        (g("kind"), g("namespace"), g("name")),
        kv_from(x.get("annotations")),
    );
    Ok(())
}

fn managed_json((k, ns, n): &(String, String, String), e: &Vec<crate::ssa::Entry>) -> String {
    Obj::new()
        .s("kind", k)
        .s("namespace", ns)
        .s("name", n)
        .raw("fields", &crate::ssa::persist_json(e).to_string())
        .finish()
}

fn restore_managed(s: &mut State, x: &Json) -> Result<(), String> {
    let g = |k: &str| x.get(k).and_then(Json::str).unwrap_or("").to_string();
    let key = (g("kind"), g("namespace"), g("name"));
    let e = crate::ssa::entries_from(x.get("fields"));
    if e.is_empty() {
        s.managed.remove(&key);
    } else {
        s.managed.insert(key, e);
    }
    Ok(())
}

fn nodeuser_json(n: &String, u: &crate::placement::NodeUser) -> String {
    Obj::new()
        .s("name", n)
        .raw("labels", &kv_obj(&u.labels))
        .raw("taints", &crate::placement::taints_json_full(&u.taints))
        .b("unschedulable", u.unschedulable)
        .s("uid", &u.uid)
        .raw(
            "extended",
            &kv_obj(
                &u.extended
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_string()))
                    .collect::<Vec<_>>(),
            ),
        )
        .finish()
}

fn restore_nodeuser(s: &mut State, x: &Json) -> Result<(), String> {
    let name = x.get("name").and_then(Json::str).unwrap_or("").to_string();
    let taints = crate::placement::parse_taints(x.get("taints"), &[], 0)?
        .into_iter()
        .zip(x.get("taints").and_then(Json::arr).unwrap_or(&[]))
        .map(|(mut t, j)| {
            t.added = j.get("added").and_then(Json::u64).unwrap_or(0);
            t
        })
        .collect();
    let u = crate::placement::NodeUser {
        labels: kv_from(x.get("labels")),
        annotations: Vec::new(),
        taints,
        unschedulable: x.get("unschedulable").and_then(Json::bool).unwrap_or(false),
        extended: kv_from(x.get("extended"))
            .into_iter()
            .filter_map(|(k, v)| Some((k, v.parse().ok()?)))
            .collect(),
        uid: st(x, "uid"),
    };
    if let Some(n) = s.nodes.get_mut(&name) {
        n.user = u.clone();
    }
    s.node_users.insert(name, u);
    Ok(())
}

fn items<'a>(j: &'a Json, k: &str) -> &'a [Json] {
    j.get(k).and_then(Json::arr).unwrap_or(&[])
}

fn phase(s: &str) -> Phase {
    match s {
        "Succeeded" => Phase::Succeeded,
        "Failed" => Phase::Failed,
        // Running 的 Pod 先保持 Running：节点重新注册时报告它还在跑就接着用，没报告或者宽限期内
        // 节点没回来才重排（见 State::adopt_running），免得同一个 Pod 两处在跑
        "Running" => Phase::Running,
        _ => Phase::Pending,
    }
}

/// 从 JSON 文本恢复状态（覆盖现有对象，节点和事件保持不变）。
pub fn restore(s: &mut State, text: &str) -> Result<(), String> {
    let j = Json::parse(text)?;
    if j.get("version").and_then(Json::u64) != Some(VERSION) {
        return Err("unsupported state file version".into());
    }
    for f in FIELDS {
        match &f.kind {
            Kind::Plain { put, .. } => put(s, j.get(f.name).unwrap_or(&Json::Null))?,
            Kind::Keyed { put, .. } => {
                for x in items(&j, f.name) {
                    put(s, x)?;
                }
            }
        }
    }
    crate::netpol::sync_ns_labels(s);
    Ok(())
}

pub fn state_file(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

/// 启动时调用：有状态文件就读回来（快照加上日志里的改动，见 `plog.rs`），然后马上压缩一次。
pub fn load(st: &Shared, dir: &Path) -> Result<bool, String> {
    let _ = DIR.set(dir.to_path_buf());
    let f = state_file(dir);
    if !f.exists() {
        if crate::plog::log_file(dir).exists() {
            eprintln!(
                "[persist] {} has no {} to go with it; it is not used",
                crate::plog::log_file(dir).display(),
                f.display()
            );
        }
        return Ok(false);
    }
    let base = std::fs::read(&f).map_err(|e| format!("read {}: {e}", f.display()))?;
    {
        let mut s = st.lock().unwrap();
        restore(&mut s, &String::from_utf8_lossy(&base))?;
        let r = crate::plog::replay(&mut s, dir, &base);
        if r.records > 0 || r.torn || r.stale || r.failed > 0 {
            eprintln!(
                "[persist] replayed {} record(s) of {}{}{}{}",
                r.records,
                crate::plog::log_file(dir).display(),
                if r.torn {
                    "; its torn tail (an interrupted write) was cut off"
                } else {
                    ""
                },
                if r.stale {
                    "; it belonged to an older state.json and was not used"
                } else {
                    ""
                },
                if r.failed > 0 {
                    "; some changes did not apply"
                } else {
                    ""
                }
            );
        }
        // 老的状态文件里没有 uid：这里补上一次（下面压缩时存下来，之后就不变了）
        crate::uid::ensure(&mut s);
        // watch 缓存（rv.rs）：上次给出去的 resourceVersion 接着有效
        crate::rv::restore(&s);
    }
    // 读回来的状态整个写成新的快照，日志从空的开始
    crate::plog::start(st, dir).map_err(|e| format!("write {}: {e}", f.display()))?;
    Ok(true)
}

/// `--data-dir`（`run` 开始时记下）；`flush` 用它马上写一次
static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 马上把到现在为止的改动落盘（追加一条日志记录并 fsync；模型 harness 在“先落盘再动作”的地方调用，
/// 见 `hstore::durable`）。没有 `--data-dir` 时什么都不做，返回 true；写盘失败返回 false。
pub fn flush(st: &Shared) -> bool {
    let Some(dir) = DIR.get() else {
        return true;
    };
    match crate::plog::step(st, dir) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "[persist] write {}: {e}",
                crate::plog::log_file(dir).display()
            );
            false
        }
    }
}

/// 后台线程：每秒一次，把改动追加到日志（该压缩时压缩）。
pub fn run(st: Shared, dir: PathBuf) {
    let _ = DIR.set(dir.clone());
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if let Err(e) = crate::plog::step(&st, &dir) {
            eprintln!(
                "[persist] write {}: {e}",
                crate::plog::log_file(&dir).display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Req;
    use std::collections::HashMap;

    fn post(st: &Shared, path: &str, body: &str) {
        let r = crate::k8s_api::route(
            &Req {
                method: "POST".into(),
                path: path.into(),
                query: HashMap::new(),
                body: body.into(),
                auth: None,
                user: None,
                ..Default::default()
            },
            st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
    }

    #[test]
    fn roundtrip() {
        let st = crate::new_state();
        post(
            &st,
            "/api/v1/namespaces/default/configmaps",
            r#"{"metadata":{"name":"c"},"data":{"a":"1"}}"#,
        );
        post(
            &st,
            "/api/v1/namespaces/default/secrets",
            r#"{"metadata":{"name":"s"},"stringData":{"k":"v"}}"#,
        );
        post(
            &st,
            "/api/v1/namespaces/default/services",
            r#"{"metadata":{"name":"svc"},"spec":{"selector":{"app":"x"}}}"#,
        );
        post(
            &st,
            "/apis/apps/v1/namespaces/default/deployments",
            r#"{"metadata":{"name":"d"},"spec":{"replicas":2,"template":{"metadata":{"labels":{"app":"x"}},"spec":{"program":"1 .","env":[{"name":"A","value":"b"}]}}}}"#,
        );
        post(
            &st,
            "/apis/batch/v1/namespaces/default/jobs",
            r#"{"metadata":{"name":"j"},"spec":{"completions":2,"template":{"spec":{"program":"2 ."}}}}"#,
        );
        post(
            &st,
            "/apis/apps/v1/namespaces/default/statefulsets",
            r#"{"metadata":{"name":"ss"},"spec":{"replicas":2,"template":{"spec":{"program":"3 .","volumeMounts":[{"name":"data","mountPath":"/data"}]}},"volumeClaimTemplates":[{"metadata":{"name":"data"},"spec":{"resources":{"requests":{"storage":"1Mi"}}}}]}}"#,
        );
        post(
            &st,
            "/apis/apps/v1/namespaces/default/daemonsets",
            r#"{"metadata":{"name":"ds"},"spec":{"template":{"spec":{"program":"4 ."}}}}"#,
        );
        post(
            &st,
            "/apis/batch/v1/namespaces/default/cronjobs",
            r#"{"metadata":{"name":"cj"},"spec":{"schedule":"*/5 * * * *","concurrencyPolicy":"Forbid","jobTemplate":{"spec":{"template":{"spec":{"program":"5 ."}}}}}}"#,
        );
        post(
            &st,
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings",
            r#"{"metadata":{"name":"b"},"roleRef":{"kind":"ClusterRole","name":"view"},"subjects":[{"kind":"User","name":"bob"}]}"#,
        );
        {
            let mut s = st.lock().unwrap();
            crate::auth::bootstrap(&mut s);
            s.add_hook("task.exit", "audit", vec![], "drop drop drop".into());
            k8s::reconcile(&mut s);
        }
        let r = crate::k8s_api::route(
            &Req {
                method: "PATCH".into(),
                path: "/apis/batch/v1/namespaces/default/cronjobs/cj".into(),
                body: r#"{"spec":{"suspend":true}}"#.into(),
                ..Default::default()
            },
            &st,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        {
            // 卷里的文件要跟着状态一起保存
            let mut s = st.lock().unwrap();
            let id = s.find_pod("default", "ss-0").unwrap();
            crate::storage::file_op(&mut s, id, "write", "/data/x", "kept").unwrap();
        }
        let snap = snapshot(&st.lock().unwrap());
        let st2 = crate::new_state();
        restore(&mut st2.lock().unwrap(), &snap).unwrap();
        // 再序列化一次应当完全一致
        assert_eq!(snapshot(&st2.lock().unwrap()), snap);
        let s2 = st2.lock().unwrap();
        assert_eq!(s2.secrets[&("default".into(), "s".into())].data[0].1, "v");
        assert_eq!(s2.deployments[&("default".into(), "d".into())].replicas, 2);
        assert!(s2
            .roles
            .contains_key(&(String::new(), "cluster-admin".into())));
        assert_eq!(s2.hooks.len(), 1);
        assert_eq!(
            s2.statefulsets[&("default".into(), "ss".into())].replicas,
            2
        );
        assert!(s2.daemonsets.contains_key(&("default".into(), "ds".into())));
        let cj = &s2.cronjobs[&("default".into(), "cj".into())];
        assert_eq!(cj.schedule_src, "*/5 * * * *");
        assert_eq!(cj.concurrency, crate::workloads::Concurrency::Forbid);
        assert!(cj.suspend);
        // 2 个 Deployment Pod + 1 个 Job Pod + StatefulSet 的 ss-0（没有节点，ss-1 要等 ss-0 跑起来）
        assert_eq!(s2.tasks.len(), 4);
        let c = &s2.pvcs[&("default".into(), "data-ss-0".into())];
        let pv = &s2.pvs[c.volume.as_ref().unwrap()];
        assert_eq!(pv.files["x"], b"kept");
        assert!(s2.storage_classes.contains_key("standard"));
    }
}
