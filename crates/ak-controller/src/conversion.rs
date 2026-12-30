//! CRD 的版本转换（`spec.conversion`）。
//!
//! - `strategy: None`（默认）：各版本是同一份数据，只换 apiVersion（`crd.rs` 原来的做法）。
//! - `strategy: Webhook`：和 kube-apiserver 一样，对象按存储版本（`storage: true` 的那个）存；请求的版本和
//!   对象存的版本不一样时，把对象装进 `apiextensions.k8s.io/v1` 的 ConversionReview（`desiredAPIVersion`、
//!   `objects`）POST 给 `webhook.clientConfig`（`url` 只认 https，或者 `service`；用 `caBundle` 校验服务端
//!   证书，见 `webhook.rs` 的传输），回答里的 `convertedObjects` 个数要一样、apiVersion 是要的版本、kind 不变，
//!   metadata 除了 labels 和 annotations 都不许改（改了就报 `invalid metadata of converted object`）。
//!   webhook 出错时请求回 500（`conversion webhook for <组/版本>, Kind=<kind> failed: …`）。
//!
//! 读（get、list、表格、watch、scale）：先不拿锁把要转的对象转好放进缓存（按 CRD、uid、存的内容的哈希和目标
//! 版本），再照常处理，`crd::obj_view` 从缓存里取转好的内容；中间对象被改了、缓存没有时重来（最多三次）。
//! 变更按存的内容判断（内容的哈希不随版本变），所以转换不会产生多余的 watch 事件；resourceVersion 和
//! 原来一样每个版本的变更日志各自编号，换版本写的时候在同一把锁下把客户端拿到的版本号换成存储版本的。
//!
//! 写（create、update、patch、server-side apply、status、scale）到非存储版本时：请求体先转成存储版本，
//! 照存储版本处理，回答再转回请求的版本。merge / JSON patch 在请求的版本上做：先读出对象（转好的），在上面
//! 打补丁，再当成带 resourceVersion 的 update 写（冲突时重来）；scale 子资源同样在请求的版本里按那个版本的
//! `specReplicasPath` 改。限制：server-side apply 把 apply 的配置本身交给 webhook 转换（Kubernetes 是把现有
//! 对象转到请求的版本再合并），这些写入在 managedFields 里记的是存储版本；准入 webhook 和
//! ValidatingAdmissionPolicy 看到的是存储版本的对象。
use crate::api::{Req, Resp};
use crate::crd::{Crd, CustomObj};
use crate::json::{self, Json, Obj};
use crate::k8s_api::status_err;
use crate::Shared;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;

/// `strategy: Webhook` 的配置
#[derive(Debug, Clone)]
pub struct Webhook {
    pub client: crate::webhook::Client,
    /// caBundle（PEM）
    pub ca: Option<Vec<u8>>,
}

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

/// 检查 `spec.conversion`，`strategy: Webhook` 时返回它的配置。
pub fn parse(spec: &Json) -> Result<Option<Webhook>, String> {
    let Some(c) = spec.get("conversion").filter(|x| **x != Json::Null) else {
        return Ok(None);
    };
    let strategy = c.get("strategy").and_then(Json::str).unwrap_or("None");
    let wh = c.get("webhook").filter(|x| **x != Json::Null);
    match strategy {
        "None" => {
            if wh.is_some() {
                return Err("spec.conversion.webhook: Forbidden: should not be set when strategy is not set to Webhook".into());
            }
            Ok(None)
        }
        "Webhook" => {
            let Some(w) = wh else {
                return Err("spec.conversion.webhook: Required value: required when strategy is set to Webhook".into());
            };
            let rv = strs(w.get("conversionReviewVersions"));
            if rv.is_empty() {
                return Err("spec.conversion.webhook.conversionReviewVersions: Required value: must include at least one of v1, v1beta1".into());
            }
            if !rv.iter().any(|v| v == "v1") {
                return Err(format!(
                    "spec.conversion.webhook.conversionReviewVersions: Invalid value: {}: must include at least one of v1 (only v1 is supported by this server)",
                    json::str_arr(&rv)
                ));
            }
            let cc = w
                .get("clientConfig")
                .ok_or("spec.conversion.webhook.clientConfig: Required value")?;
            let url = cc.get("url").and_then(Json::str);
            let svc = cc.get("service").filter(|x| **x != Json::Null);
            let client = match (url, svc) {
                (Some(u), None) => {
                    if !u.starts_with("https://") {
                        return Err(format!("spec.conversion.webhook.clientConfig.url: Invalid value: {u:?}: 'https' is the only allowed URL scheme"));
                    }
                    if u.contains(['?', '#']) {
                        return Err(format!("spec.conversion.webhook.clientConfig.url: Invalid value: {u:?}: fragments and query parameters are not allowed"));
                    }
                    crate::webhook::Client::Url(u.to_string())
                }
                (None, Some(s)) => {
                    let g = |k: &str| s.get(k).and_then(Json::str).unwrap_or("").to_string();
                    if g("namespace").is_empty() || g("name").is_empty() {
                        return Err("spec.conversion.webhook.clientConfig.service: Required value: namespace and name are required".into());
                    }
                    let path = s.get("path").and_then(Json::str).unwrap_or("/").to_string();
                    if !path.starts_with('/') {
                        return Err(format!("spec.conversion.webhook.clientConfig.service.path: Invalid value: {path:?}: must start with a '/'"));
                    }
                    crate::webhook::Client::Service {
                        ns: g("namespace"),
                        name: g("name"),
                        path,
                        port: s.get("port").and_then(Json::u64).unwrap_or(443) as u16,
                    }
                }
                _ => {
                    return Err("spec.conversion.webhook.clientConfig: Required value: exactly one of url or service is required".into())
                }
            };
            let ca = match cc.get("caBundle").and_then(Json::str) {
                None => None,
                Some(b) => Some(json::b64_decode(b).filter(|x| !x.is_empty()).ok_or(
                    "spec.conversion.webhook.clientConfig.caBundle: Invalid value: must be base64-encoded PEM",
                )?),
            };
            Ok(Some(Webhook { client, ca }))
        }
        o => Err(format!(
            "spec.conversion.strategy: Unsupported value: {o:?}: supported values: \"None\", \"Webhook\""
        )),
    }
}

/// 对象存的版本（apiVersion 的斜杠后面）
pub fn stored_version(o: &Json) -> &str {
    o.get("apiVersion")
        .and_then(Json::str)
        .and_then(|a| a.rsplit_once('/'))
        .map(|x| x.1)
        .unwrap_or("")
}

/// 存储版本
pub fn storage(crd: &Crd) -> &str {
    crd.versions
        .iter()
        .find(|v| v.storage)
        .map(|v| v.name.as_str())
        .unwrap_or("")
}

/// 单元测试：不走网络，由测试给出 ConversionReview 的回答
#[cfg(test)]
type TestConv = Box<dyn Fn(&str) -> Result<String, String> + Send>;
#[cfg(test)]
static TEST: Mutex<Option<TestConv>> = Mutex::new(None);

// ------------------------------------------------------------------ 缓存

/// (CRD 名, 对象 uid, 存的内容的哈希, 目标版本, CRD spec 的哈希：webhook 配置改了就重新转)
type Key = (String, String, u64, String, u64);

static CACHE: Mutex<Option<HashMap<Key, Json>>> = Mutex::new(None);

thread_local! {
    static MISSED: Cell<bool> = const { Cell::new(false) };
}

fn key(crd: &Crd, o: &CustomObj, version: &str) -> Key {
    (
        crd.name.clone(),
        o.uid.clone(),
        crate::json::fnv(&o.obj.to_string()),
        version.to_string(),
        crate::json::fnv(&crd.spec),
    )
}

/// 要不要经 webhook 转换才能按 `version` 显示
fn needs(crd: &Crd, o: &CustomObj, version: &str) -> bool {
    crd.conversion.is_some() && stored_version(&o.obj) != version
}

/// `obj_view` 用：按 `version` 显示的内容。None 表示不用转（只换 apiVersion）。缓存里没有时记下
/// （外面会重来），先给存的内容。
pub fn view_obj(crd: &Crd, o: &CustomObj, version: &str) -> Option<Json> {
    if !needs(crd, o, version) {
        return None;
    }
    let hit = CACHE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&key(crd, o, version)).cloned());
    if hit.is_none() {
        MISSED.with(|m| m.set(true));
    }
    hit
}

/// 算 `f` 的时候有没有缓存没有的对象（之前的记号留着）
pub fn missed_during<T>(f: impl FnOnce() -> T) -> (T, bool) {
    let before = MISSED.with(|m| m.replace(false));
    let out = f();
    let now = MISSED.with(|m| m.get());
    MISSED.with(|m| m.set(before || now));
    (out, now)
}

fn take_missed() -> bool {
    MISSED.with(|m| m.replace(false))
}

fn remember(entries: Vec<(Key, Json)>) {
    let mut c = CACHE.lock().unwrap();
    let m = c.get_or_insert_with(HashMap::new);
    // 简单的上限：满了就整个清掉（下次读的时候再转）
    if m.len() + entries.len() > 20_000 {
        m.clear();
    }
    m.extend(entries);
}

// ------------------------------------------------------------------ 调 webhook

fn failed(crd: &Crd, version: &str, e: &str) -> String {
    format!(
        "conversion webhook for {}/{version}, Kind={} failed: {}",
        crd.group,
        crd.kind,
        e.trim_start_matches("failed to call webhook: ")
    )
}

/// 把一组对象转成 `version`（ConversionReview v1）。不拿锁调用。
pub fn convert(st: &Shared, crd: &Crd, objs: &[Json], version: &str) -> Result<Vec<Json>, String> {
    let Some(w) = &crd.conversion else {
        return Ok(objs
            .iter()
            .map(|o| {
                let mut o = o.clone();
                o.set("apiVersion", Json::Str(format!("{}/{version}", crd.group)));
                o
            })
            .collect());
    };
    // 本来就是这个版本的不用发
    let todo: Vec<usize> = (0..objs.len())
        .filter(|i| stored_version(&objs[*i]) != version)
        .collect();
    let mut out = objs.to_vec();
    if todo.is_empty() {
        return Ok(out);
    }
    let desired = format!("{}/{version}", crd.group);
    let uid = crate::uid::new();
    let review = Obj::new()
        .s("apiVersion", "apiextensions.k8s.io/v1")
        .s("kind", "ConversionReview")
        .raw(
            "request",
            &Obj::new()
                .s("uid", &uid)
                .s("desiredAPIVersion", &desired)
                .raw(
                    "objects",
                    &json::arr(todo.iter().map(|i| objs[*i].to_string())),
                )
                .finish(),
        )
        .finish();
    #[cfg(test)]
    let body = match TEST.lock().unwrap().as_ref() {
        Some(f) => f(&review),
        None => crate::webhook::post_review(st, &w.client, w.ca.as_deref(), 30, &review),
    }
    .map_err(|e| failed(crd, version, &e))?;
    #[cfg(not(test))]
    let body = crate::webhook::post_review(st, &w.client, w.ca.as_deref(), 30, &review)
        .map_err(|e| failed(crd, version, &e))?;
    let r = Json::parse(&body).map_err(|e| {
        failed(
            crd,
            version,
            &format!("invalid ConversionReview response: {e}"),
        )
    })?;
    let resp = r
        .get("response")
        .ok_or_else(|| failed(crd, version, "conversion webhook response was absent"))?;
    if resp.get("uid").and_then(Json::str) != Some(uid.as_str()) {
        return Err(failed(
            crd,
            version,
            &format!(
                "expected response uid {uid:?}, got {:?}",
                resp.get("uid").and_then(Json::str).unwrap_or("")
            ),
        ));
    }
    let status = resp
        .at(&["result", "status"])
        .and_then(Json::str)
        .unwrap_or("");
    if status != "Success" {
        let msg = resp
            .at(&["result", "message"])
            .and_then(Json::str)
            .unwrap_or("conversion failed");
        return Err(failed(crd, version, msg));
    }
    let conv = resp
        .get("convertedObjects")
        .and_then(Json::arr)
        .unwrap_or_default();
    if conv.len() != todo.len() {
        return Err(failed(
            crd,
            version,
            &format!("returned {} objects, expected {}", conv.len(), todo.len()),
        ));
    }
    for (i, c) in todo.iter().zip(conv.iter()) {
        let orig = &objs[*i];
        if c.get("apiVersion").and_then(Json::str) != Some(desired.as_str()) {
            return Err(failed(
                crd,
                version,
                &format!(
                    "invalid converted object: apiVersion {:?}, expected {desired:?}",
                    c.get("apiVersion").and_then(Json::str).unwrap_or("")
                ),
            ));
        }
        if c.get("kind").and_then(Json::str) != Some(crd.kind.as_str()) {
            return Err(failed(
                crd,
                version,
                "invalid converted object: kind must not change",
            ));
        }
        // metadata 只许改 labels 和 annotations
        let strip = |m: Option<&Json>| {
            let mut m = m.cloned().unwrap_or(Json::Obj(vec![]));
            m.remove("labels");
            m.remove("annotations");
            m
        };
        if strip(c.get("metadata")) != strip(orig.get("metadata")) {
            return Err(failed(
                crd,
                version,
                "invalid metadata of converted object: must not change metadata other than labels and annotations",
            ));
        }
        out[*i] = c.clone();
    }
    Ok(out)
}

/// 把这个 CRD 里（`ns`、`name` 限定的）要按 `version` 显示、缓存里还没有的对象转好放进缓存。
pub fn prefill(
    st: &Shared,
    crd: &Crd,
    version: &str,
    ns: Option<&str>,
    name: Option<&str>,
) -> Result<(), String> {
    if crd.conversion.is_none() {
        return Ok(());
    }
    let todo: Vec<(Key, Json)> = {
        let s = st.lock().unwrap();
        let c = CACHE.lock().unwrap();
        s.custom
            .get(&crd.name)
            .map(|m| {
                m.iter()
                    .filter(|((n, nm), _)| {
                        ns.is_none_or(|x| x == n) && name.is_none_or(|x| x == nm)
                    })
                    .filter(|(_, o)| needs(crd, o, version))
                    .map(|(_, o)| (key(crd, o, version), o.obj.clone()))
                    .filter(|(k, _)| c.as_ref().is_none_or(|m| !m.contains_key(k)))
                    .collect()
            })
            .unwrap_or_default()
    };
    if todo.is_empty() {
        return Ok(());
    }
    // 一次最多发 100 个
    for chunk in todo.chunks(100) {
        let objs: Vec<Json> = chunk.iter().map(|(_, o)| o.clone()).collect();
        let conv = convert(st, crd, &objs, version)?;
        remember(chunk.iter().map(|(k, _)| k.clone()).zip(conv).collect());
    }
    Ok(())
}

// ------------------------------------------------------------------ 请求

fn internal(msg: &str) -> Resp {
    status_err(500, "InternalError", msg)
}

/// 路径里的版本换成 `to`（`/apis/<组>/<版本>/…`）
fn with_version(path: &str, group: &str, from: &str, to: &str) -> String {
    let p = format!("/apis/{group}/{from}");
    match path.strip_prefix(&p) {
        Some(rest) => format!("/apis/{group}/{to}{rest}"),
        None => path.to_string(),
    }
}

/// 回答里的对象（单个对象或者列表）转回请求的版本
fn convert_resp(st: &Shared, crd: &Crd, r: Resp, version: &str) -> Resp {
    if r.code >= 300 {
        return r;
    }
    let Ok(j) = Json::parse(&r.body) else {
        return r;
    };
    if j.get("kind").and_then(Json::str) != Some(crd.kind.as_str()) {
        return r;
    }
    match convert(st, crd, std::slice::from_ref(&j), version) {
        Ok(mut v) => Resp::json(r.code, v.remove(0).to_string()),
        Err(e) => internal(&e),
    }
}

/// 把对象里（请求的版本的）resourceVersion 换成存储版本的。对不上（对象已经改了）时回 409。
fn translate_rv(
    st: &Shared,
    crd: &Crd,
    obj: &mut Json,
    version: &str,
    sv: &str,
    ns: Option<&str>,
    name: Option<&str>,
) -> Result<(), Resp> {
    let Some(rv) = obj
        .at(&["metadata", "resourceVersion"])
        .and_then(Json::str)
        .filter(|r| !r.is_empty())
        .map(String::from)
    else {
        return Ok(());
    };
    let Some(n) = name else {
        return Ok(());
    };
    for v in [version, sv] {
        prefill(st, crd, v, ns, Some(n)).map_err(|e| internal(&e))?;
    }
    let res = format!("{}.{}", crd.plural, crd.group);
    match crate::crd::rv_pair(st, crd, ns.unwrap_or(""), n, version, sv) {
        Some((a, b)) if a == rv => {
            if let Some(m) = obj.get_mut("metadata") {
                m.set("resourceVersion", Json::Str(b));
            }
            Ok(())
        }
        Some(_) => Err(status_err(
            409,
            "Conflict",
            &format!("Operation cannot be fulfilled on {res} \"{n}\": the object has been modified; please apply your changes to the latest version and try again"),
        )),
        // 对象不在了：交给存储版本的处理去回 404
        None => Ok(()),
    }
}

/// 读：先转好，处理时缓存没有就重来
fn read(
    req: &Req,
    st: &Shared,
    crd: &Crd,
    version: &str,
    ns: Option<&str>,
    name: Option<&str>,
    route: &dyn Fn(&Req) -> Resp,
) -> Resp {
    for _ in 0..3 {
        if let Err(e) = prefill(st, crd, version, ns, name) {
            return internal(&e);
        }
        take_missed();
        let r = route(req);
        if !take_missed() {
            return r;
        }
    }
    internal(&failed(
        crd,
        version,
        "objects kept changing during conversion",
    ))
}

thread_local! {
    /// 正在处理的写请求的 apiVersion（转到存储版本以后 managedFields 还记原来的版本）
    static REQ_API: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// 经 `serve` 转换的写请求原来的 apiVersion
pub fn request_api() -> Option<String> {
    REQ_API.with(|r| r.borrow().clone())
}

/// server-side apply 和别的写入以后：apiVersion 不是存储版本的 managedFields 条目，把它拥有的那部分对象
/// 交给 webhook 转成条目的版本，算出那个版本的字段集合（`ssa::Entry::shown`）。不拿锁转换，转完对象
/// 没变才写回；webhook 出错时条目照旧显示存储版本的字段。
pub fn refresh_managed(st: &Shared, crd: &Crd, ns: &str, name: &str) {
    let sv_api = format!("{}/{}", crd.group, storage(crd));
    let key = (ns.to_string(), name.to_string());
    let Some((obj, entries)) = ({
        let s = st.lock().unwrap();
        s.custom
            .get(&crd.name)
            .and_then(|m| m.get(&key))
            .map(|o| (o.obj.clone(), o.managed.clone()))
    }) else {
        return;
    };
    let keys = crate::ssa::Keys::Schema(crate::crd::schema_for(crd, storage(crd)));
    let mut by_version: std::collections::BTreeMap<String, Vec<usize>> = Default::default();
    for (i, e) in entries.iter().enumerate() {
        if e.api_version != sv_api && e.shown.is_none() {
            if let Some(v) = e.api_version.strip_prefix(&format!("{}/", crd.group)) {
                if crd.version(v).is_some() {
                    by_version.entry(v.to_string()).or_default().push(i);
                }
            }
        }
    }
    if by_version.is_empty() {
        return;
    }
    let mut shown: Vec<(usize, std::collections::BTreeSet<crate::ssa::Path>)> = Vec::new();
    for (v, idx) in by_version {
        let parts: Vec<Json> = idx
            .iter()
            .map(|&i| {
                let mut p = crate::ssa::restrict(&obj, &entries[i].fields, keys);
                p.set("apiVersion", Json::Str(sv_api.clone()));
                p
            })
            .collect();
        let Ok(conv) = convert(st, crd, &parts, &v) else {
            continue;
        };
        let vkeys = crate::ssa::Keys::Schema(crate::crd::schema_for(crd, &v));
        for (&i, c) in idx.iter().zip(&conv) {
            shown.push((i, crate::ssa::leaves(c, vkeys)));
        }
    }
    let mut s = st.lock().unwrap();
    let Some(o) = s.custom.get_mut(&crd.name).and_then(|m| m.get_mut(&key)) else {
        return;
    };
    // 中间又被改了：下一次写入时再算
    if o.managed.len() != entries.len()
        || o.managed
            .iter()
            .zip(&entries)
            .any(|(a, b)| a.fields != b.fields || a.api_version != b.api_version)
    {
        return;
    }
    for (i, set) in shown {
        o.managed[i].shown = Some(set);
    }
}

/// CRD 有 conversion webhook 时自定义资源的请求从这里过（`crd::handle` 调）。`route` 处理一个（路径里
/// 可能换了版本的）请求。
#[allow(clippy::too_many_arguments)]
pub fn serve(
    req: &Req,
    st: &Shared,
    crd: &Crd,
    version: &str,
    ns: Option<&str>,
    name: Option<&str>,
    sub: Option<&str>,
    route: &dyn Fn(&Req) -> Resp,
) -> Resp {
    if req.method == "GET" || req.method == "DELETE" {
        return serve_inner(req, st, crd, version, ns, name, sub, route);
    }
    REQ_API.with(|r| *r.borrow_mut() = Some(format!("{}/{version}", crd.group)));
    let r = serve_inner(req, st, crd, version, ns, name, sub, route);
    REQ_API.with(|r| *r.borrow_mut() = None);
    if r.code < 300 && !matches!(crate::dryrun::requested(req), Ok(true)) {
        if let Ok(j) = Json::parse(&r.body) {
            let n = j.at(&["metadata", "name"]).and_then(Json::str);
            let ns = j
                .at(&["metadata", "namespace"])
                .and_then(Json::str)
                .unwrap_or("");
            if let Some(n) = n {
                refresh_managed(st, crd, if crd.namespaced { ns } else { "" }, n);
            }
        }
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn serve_inner(
    req: &Req,
    st: &Shared,
    crd: &Crd,
    version: &str,
    ns: Option<&str>,
    name: Option<&str>,
    sub: Option<&str>,
    route: &dyn Fn(&Req) -> Resp,
) -> Resp {
    let sv = storage(crd).to_string();
    if req.method == "GET" || req.method == "DELETE" || version == sv {
        return read(req, st, crd, version, ns, name, route);
    }
    let to_storage = |mut r: Req, body: Json| -> Result<Req, Resp> {
        let conv = convert(st, crd, std::slice::from_ref(&body), &sv).map_err(|e| internal(&e))?;
        r.body = conv[0].to_string();
        r.raw.clear();
        r.path = with_version(&req.path, &crd.group, version, &sv);
        Ok(r)
    };
    let parse =
        |b: &str| crate::k8s_api::parse_body(b).map_err(|e| status_err(400, "BadRequest", &e));
    let is_apply = req.method == "PATCH" && req.ctype.contains("apply-patch");
    match (req.method.as_str(), sub) {
        ("POST" | "PUT", None | Some("status")) => {
            let body = match parse(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let mut body = body;
            body.set("apiVersion", Json::Str(format!("{}/{version}", crd.group)));
            if req.method == "PUT" {
                if let Err(r) = translate_rv(st, crd, &mut body, version, &sv, ns, name) {
                    return r;
                }
            }
            let r2 = match to_storage(req.clone(), body) {
                Ok(r) => r,
                Err(r) => return r,
            };
            let r = read(&r2, st, crd, &sv, ns, name, route);
            convert_resp(st, crd, r, version)
        }
        ("PATCH", None | Some("status")) if is_apply => {
            let mut body = match parse(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            body.set("apiVersion", Json::Str(format!("{}/{version}", crd.group)));
            let r2 = match to_storage(req.clone(), body) {
                Ok(r) => r,
                Err(r) => return r,
            };
            let r = read(&r2, st, crd, &sv, ns, name, route);
            convert_resp(st, crd, r, version)
        }
        ("PATCH" | "PUT", _) => {
            // 在请求的版本上改：读出（转好的）对象，打补丁，带 resourceVersion 写回存储版本
            let patch_body = match parse(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let user_rv = patch_body
                .at(&["metadata", "resourceVersion"])
                .and_then(Json::str)
                .is_some();
            for _ in 0..3 {
                let get = Req {
                    method: "GET".into(),
                    path: req
                        .path
                        .trim_end_matches("/scale")
                        .trim_end_matches("/status")
                        .to_string(),
                    body: String::new(),
                    raw: vec![],
                    ctype: "application/json".into(),
                    accept: "application/json".into(),
                    query: Default::default(),
                    ..req.clone()
                };
                let cur = read(&get, st, crd, version, ns, name, route);
                if cur.code >= 300 {
                    return cur;
                }
                let Ok(mut obj) = Json::parse(&cur.body) else {
                    return internal("bad object");
                };
                let scale_resp;
                if sub == Some("scale") {
                    let Some((spec_p, n)) = (|| {
                        let v = crd.version(version)?;
                        let (sp, _) = v.scale.clone()?;
                        // 现在的 Scale，打上补丁后取 spec.replicas
                        let sg = Req {
                            path: req.path.clone(),
                            ..get.clone()
                        };
                        let sr = route(&sg);
                        let mut sj = Json::parse(&sr.body).ok()?;
                        if req.method == "PATCH" {
                            crate::crd::patch(&mut sj, req, &patch_body, crd).ok()?;
                        } else {
                            sj = patch_body.clone();
                        }
                        Some((sp, sj.at(&["spec", "replicas"]).and_then(Json::u64)?))
                    })() else {
                        return status_err(422, "Invalid", "spec.replicas: Required value");
                    };
                    crate::crd::set_path(&mut obj, &spec_p, Json::Num(n as f64));
                    scale_resp = true;
                } else {
                    if req.method == "PATCH" {
                        if let Err(r) = crate::crd::patch(&mut obj, req, &patch_body, crd) {
                            return r;
                        }
                    } else {
                        obj = patch_body.clone();
                    }
                    scale_resp = false;
                }
                obj.set("apiVersion", Json::Str(format!("{}/{version}", crd.group)));
                // 不带版本号的 patch：用读出来的那个（带了的照写的比）
                if req.method == "PATCH" && !user_rv {
                    let cur_rv = Json::parse(&cur.body)
                        .ok()
                        .and_then(|c| c.at(&["metadata", "resourceVersion"]).cloned());
                    if let (Some(m), Some(v)) = (obj.get_mut("metadata"), cur_rv) {
                        m.set("resourceVersion", v);
                    }
                }
                match translate_rv(st, crd, &mut obj, version, &sv, ns, name) {
                    Ok(()) => {}
                    Err(r) if r.code == 409 && !user_rv && req.method == "PATCH" => continue,
                    Err(r) => return r,
                }
                let put = Req {
                    method: "PUT".into(),
                    path: if scale_resp {
                        get.path.clone()
                    } else {
                        req.path.clone()
                    },
                    ctype: "application/json".into(),
                    ..req.clone()
                };
                let r2 = match to_storage(put, obj) {
                    Ok(r) => r,
                    Err(r) => return r,
                };
                let r = read(&r2, st, crd, &sv, ns, name, route);
                if r.code == 409 && !user_rv && req.method == "PATCH" {
                    continue;
                }
                if scale_resp && r.code < 300 {
                    let sg = Req {
                        path: req.path.clone(),
                        ..get.clone()
                    };
                    return read(&sg, st, crd, version, ns, name, route);
                }
                return convert_resp(st, crd, r, version);
            }
            status_err(
                409,
                "Conflict",
                "the object kept changing; please try again",
            )
        }
        _ => read(req, st, crd, version, ns, name, route),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_checks() {
        let p = |s: &str| parse(&Json::parse(s).unwrap());
        assert!(p(r#"{}"#).unwrap().is_none());
        assert!(p(r#"{"conversion":{"strategy":"None"}}"#)
            .unwrap()
            .is_none());
        assert!(p(r#"{"conversion":{"strategy":"Webhook"}}"#)
            .unwrap_err()
            .contains("required when strategy is set to Webhook"));
        assert!(p(r#"{"conversion":{"strategy":"None","webhook":{}}}"#)
            .unwrap_err()
            .contains("should not be set"));
        assert!(p(r#"{"conversion":{"strategy":"Webhook","webhook":{"conversionReviewVersions":["v1beta1"],"clientConfig":{"url":"https://x/"}}}}"#)
            .unwrap_err()
            .contains("must include at least one of v1"));
        assert!(p(r#"{"conversion":{"strategy":"Webhook","webhook":{"conversionReviewVersions":["v1"],"clientConfig":{"url":"http://x/"}}}}"#)
            .unwrap_err()
            .contains("'https' is the only allowed URL scheme"));
        assert!(p(r#"{"conversion":{"strategy":"Bogus"}}"#)
            .unwrap_err()
            .contains("Unsupported value"));
        let w = p(r#"{"conversion":{"strategy":"Webhook","webhook":{"conversionReviewVersions":["v1"],"clientConfig":{"service":{"namespace":"d","name":"conv","path":"/convert","port":8443}}}}}"#)
            .unwrap()
            .unwrap();
        assert!(matches!(
            w.client,
            crate::webhook::Client::Service { port: 8443, .. }
        ));
        assert!(p(r#"{"conversion":{"strategy":"Webhook","webhook":{"conversionReviewVersions":["v1"],"clientConfig":{"url":"https://x/","caBundle":"!!"}}}}"#)
            .unwrap_err()
            .contains("caBundle"));
        assert_eq!(
            with_version(
                "/apis/ex.com/v2/namespaces/d/things/a",
                "ex.com",
                "v2",
                "v1"
            ),
            "/apis/ex.com/v1/namespaces/d/things/a"
        );
    }

    /// 测试用的转换：v1 的 spec.cronSpec <-> v2 的 spec.schedule
    fn fake(review: &str) -> Result<String, String> {
        let r = Json::parse(review).unwrap();
        let req = r.get("request").unwrap();
        let want = req
            .get("desiredAPIVersion")
            .and_then(Json::str)
            .unwrap()
            .to_string();
        let mut out = vec![];
        for o in req.get("objects").and_then(Json::arr).unwrap() {
            let mut o = o.clone();
            if o.at(&["metadata", "labels", "break"]).is_some() {
                return Ok(Obj::new()
                    .raw(
                        "response",
                        &Obj::new()
                            .s("uid", req.get("uid").and_then(Json::str).unwrap())
                            .raw(
                                "result",
                                r#"{"status":"Failure","message":"cannot convert broken things"}"#,
                            )
                            .finish(),
                    )
                    .finish());
            }
            let spec = o.get("spec").cloned().unwrap_or(Json::Obj(vec![]));
            let mut ns = spec.clone();
            let (from, to) = if want.ends_with("/v2") {
                ("cronSpec", "schedule")
            } else {
                ("schedule", "cronSpec")
            };
            if let Some(v) = spec.get(from) {
                ns.remove(from);
                ns.set(to, v.clone());
            }
            o.set("spec", ns);
            o.set("apiVersion", Json::Str(want.clone()));
            out.push(o.to_string());
        }
        Ok(Obj::new()
            .s("apiVersion", "apiextensions.k8s.io/v1")
            .s("kind", "ConversionReview")
            .raw(
                "response",
                &Obj::new()
                    .s("uid", req.get("uid").and_then(Json::str).unwrap())
                    .raw("result", r#"{"status":"Success"}"#)
                    .raw("convertedObjects", &json::arr(out))
                    .finish(),
            )
            .finish())
    }

    fn call(st: &Shared, method: &str, path: &str, body: &str) -> Resp {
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

    fn crd_body(storage_v2: bool) -> String {
        let sch = |f: &str| {
            format!(
                r#"{{"openAPIV3Schema":{{"type":"object","properties":{{"spec":{{"type":"object","properties":{{"{f}":{{"type":"string"}},"replicas":{{"type":"integer"}}}}}},"status":{{"type":"object","properties":{{"replicas":{{"type":"integer"}}}}}}}}}}}}"#
            )
        };
        let sub = r#"{"status":{},"scale":{"specReplicasPath":".spec.replicas","statusReplicasPath":".status.replicas"}}"#;
        format!(
            r#"{{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition","metadata":{{"name":"crontabs.conv.example.com"}},"spec":{{"group":"conv.example.com","scope":"Namespaced","names":{{"plural":"crontabs","kind":"CronTab"}},"conversion":{{"strategy":"Webhook","webhook":{{"conversionReviewVersions":["v1"],"clientConfig":{{"url":"https://127.0.0.1:1/convert"}}}}}},"versions":[{{"name":"v1","served":true,"storage":{},"schema":{},"subresources":{sub}}},{{"name":"v2","served":true,"storage":{},"schema":{},"subresources":{sub}}}]}}}}"#,
            !storage_v2,
            sch("cronSpec"),
            storage_v2,
            sch("schedule")
        )
    }

    #[test]
    fn webhook_conversion_end_to_end() {
        *TEST.lock().unwrap() = Some(Box::new(fake));
        let st = crate::new_state();
        let r = call(
            &st,
            "POST",
            "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
            &crd_body(false),
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let v1 = "/apis/conv.example.com/v1/namespaces/default/crontabs";
        let v2 = "/apis/conv.example.com/v2/namespaces/default/crontabs";
        // 写 v2：存成 v1
        let r = call(
            &st,
            "POST",
            v2,
            r#"{"apiVersion":"conv.example.com/v2","kind":"CronTab","metadata":{"name":"a"},"spec":{"schedule":"* * * * *","replicas":1}}"#,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        assert!(
            r.body.contains(r#""schedule":"* * * * *""#) && r.body.contains("conv.example.com/v2"),
            "{}",
            r.body
        );
        {
            let s = st.lock().unwrap();
            let o = &s.custom.get("crontabs.conv.example.com").unwrap()
                [&("default".to_string(), "a".to_string())];
            assert_eq!(stored_version(&o.obj), "v1");
            assert_eq!(
                o.obj.at(&["spec", "cronSpec"]).and_then(Json::str),
                Some("* * * * *")
            );
        }
        let g1 = Json::parse(&call(&st, "GET", &format!("{v1}/a"), "").body).unwrap();
        let g2 = Json::parse(&call(&st, "GET", &format!("{v2}/a"), "").body).unwrap();
        assert_eq!(
            g1.at(&["spec", "cronSpec"]).and_then(Json::str),
            Some("* * * * *")
        );
        assert_eq!(
            g2.at(&["spec", "schedule"]).and_then(Json::str),
            Some("* * * * *")
        );
        assert!(g2.at(&["spec", "cronSpec"]).is_none());
        let l = call(&st, "GET", v2, "");
        assert!(l.body.contains(r#""schedule":"* * * * *""#), "{}", l.body);
        // merge patch 在 v2 上做
        let r = call(
            &st,
            "PATCH",
            &format!("{v2}/a"),
            r#"{"spec":{"schedule":"5 * * * *"}}"#,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(r.body.contains(r#""schedule":"5 * * * *""#), "{}", r.body);
        let g1 = call(&st, "GET", &format!("{v1}/a"), "");
        assert!(g1.body.contains(r#""cronSpec":"5 * * * *""#), "{}", g1.body);
        // PUT v2，带旧的版本号：409
        let mut stale = g2.clone();
        stale.set("spec", Json::parse(r#"{"schedule":"1 1 1 1 1"}"#).unwrap());
        assert_eq!(
            call(&st, "PUT", &format!("{v2}/a"), &stale.to_string()).code,
            409
        );
        // scale 子资源按版本
        let r = call(
            &st,
            "PATCH",
            &format!("{v2}/a/scale"),
            r#"{"spec":{"replicas":4}}"#,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(r.body.contains(r#""replicas":4"#), "{}", r.body);
        let g1 = call(&st, "GET", &format!("{v1}/a"), "");
        assert!(g1.body.contains(r#""replicas":4"#), "{}", g1.body);
        // status 子资源
        let r = call(
            &st,
            "PATCH",
            &format!("{v2}/a/status"),
            r#"{"status":{"replicas":4}}"#,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(call(&st, "GET", &format!("{v1}/a"), "")
            .body
            .contains(r#""status":{"replicas":4}"#));
        // webhook 失败：500
        let r = call(
            &st,
            "POST",
            v2,
            r#"{"apiVersion":"conv.example.com/v2","kind":"CronTab","metadata":{"name":"b","labels":{"break":"x"}},"spec":{"schedule":"x"}}"#,
        );
        assert_eq!(r.code, 500, "{}", r.body);
        assert!(r.body.contains("conversion webhook for conv.example.com/v1, Kind=CronTab failed: cannot convert broken things"), "{}", r.body);
        let crds =
            "/apis/apiextensions.k8s.io/v1/customresourcedefinitions/crontabs.conv.example.com";
        assert!(call(&st, "GET", crds, "")
            .body
            .contains(r#""storedVersions":["v1"]"#));
        // 存储版本换成 v2：旧对象还是 v1，storedVersions 两个都有
        let r = call(&st, "PUT", crds, &crd_body(true));
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(call(&st, "GET", crds, "")
            .body
            .contains(r#""storedVersions":["v1","v2"]"#));
        assert_eq!(call(&st, "POST", v1, r#"{"apiVersion":"conv.example.com/v1","kind":"CronTab","metadata":{"name":"c"},"spec":{"cronSpec":"2 * * * *"}}"#).code, 201);
        {
            let s = st.lock().unwrap();
            let o = &s.custom.get("crontabs.conv.example.com").unwrap()
                [&("default".to_string(), "c".to_string())];
            assert_eq!(stored_version(&o.obj), "v2");
            assert_eq!(
                o.obj.at(&["spec", "schedule"]).and_then(Json::str),
                Some("2 * * * *")
            );
        }
        let l = call(&st, "GET", v1, "");
        assert!(
            l.body.contains(r#""cronSpec":"2 * * * *""#)
                && l.body.contains(r#""cronSpec":"5 * * * *""#),
            "{}",
            l.body
        );
    }
}
