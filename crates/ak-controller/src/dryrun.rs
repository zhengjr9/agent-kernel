//! `dryRun=All`（`kubectl apply/create/delete --dry-run=server`、`kubectl diff` 发的）：请求照常处理，
//! 但什么都不改。
//!
//! 做法：把状态拷一份（[`State::dry_copy`]：存储的对象、计数器、配置；不拷连到节点的通道、高可用、
//! 进行中的调用），请求在副本上走和真写一样的路由——解析、默认值、校验（包括 `fieldValidation=Strict`）、
//! 准入（配额、LimitRange、PriorityClass、控制面上的 admission Hook）、冲突检查（resourceVersion、
//! uid 前置条件）——回答就是对象存进去以后的样子（生成的名字、uid、creationTimestamp 都填好），
//! 然后副本丢掉。真正的状态不变：没有持久化、没有高可用日志、没有 watch 事件、没有 Event，
//! 控制器和调度器看不到副本。RBAC 在进路由之前按同样的动词检查，和真写一样。
//!
//! 副本上运行时这里的线程标记是开着的（[`active`]），几处会碰到进程级全局状态的代码看它：
//! - `rv::observe` 只读不记：不分配新的 resourceVersion，不写变更日志（watch 看不到）；
//! - `netpol::sync_ns_labels` 不改策略检查用的命名空间标签；
//! - TokenRequest 不签发真正的令牌（`status.token` 为空），CSR 批准不签证书（副本里没有签发 CA）。
//!
//! 控制面上的 Hook 只有 `notify`（变成 Event）、`node`、`clock` 这几个没有副作用的工具，和 Kubernetes
//! `sideEffects: None` 的 webhook 一样照常跑（事件参数里 `dryRun` 为真），它们的输出只进副本的事件流。
//!
//! 值只认 `All`（查询参数 `dryRun`，DELETE 也看请求体 DeleteOptions 的 `dryRun`，Eviction 看
//! `deleteOptions.dryRun`），别的值回 400。
use crate::api::{Req, Resp};
use crate::json::Json;
use crate::Shared;
use std::cell::Cell;
use std::sync::{Arc, Mutex};

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// 当前线程是不是在 dryRun 的副本上处理请求。
pub fn active() -> bool {
    ACTIVE.with(Cell::get)
}

/// 离开时恢复原来的标记
struct Guard(bool);

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|a| a.set(self.0));
    }
}

fn push_vals(out: &mut Vec<String>, j: Option<&Json>) {
    match j {
        Some(Json::Str(s)) => out.push(s.clone()),
        Some(Json::Arr(a)) => out.extend(a.iter().filter_map(|v| v.str().map(String::from))),
        _ => {}
    }
}

/// 请求体（DELETE 的 DeleteOptions、Eviction）：JSON，或者 kubectl 发的 protobuf
pub(crate) fn body_json(req: &Req) -> Option<Json> {
    if req.ctype.contains("protobuf") && !req.raw.is_empty() {
        return match crate::pb::to_json(&req.raw) {
            Some(Ok(t)) => Json::parse(&t).ok(),
            _ => None,
        };
    }
    if req.body.trim().is_empty() {
        return None;
    }
    crate::k8s_api::parse_body(&req.body).ok()
}

/// 请求里写的 dryRun 值
fn values(req: &Req) -> Vec<String> {
    let mut out: Vec<String> = req
        .query
        .get("dryRun")
        .into_iter()
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    let eviction = req.method == "POST" && req.path.trim_end_matches('/').ends_with("/eviction");
    if req.method == "DELETE" || eviction {
        if let Some(b) = body_json(req) {
            if eviction {
                push_vals(&mut out, b.at(&["deleteOptions", "dryRun"]));
            } else if b
                .get("kind")
                .and_then(Json::str)
                .is_none_or(|k| k == "DeleteOptions")
            {
                push_vals(&mut out, b.get("dryRun"));
            }
        }
    }
    out
}

/// 这个写请求要不要 dry run；值不认识时返回 400 的回答。
pub fn requested(req: &Req) -> Result<bool, Resp> {
    if !matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
        return Ok(false);
    }
    // services/…/proxy 是转发给后端的请求，查询参数属于后端
    if crate::k8s_api::parse_proxy(&req.path).is_some() {
        return Ok(false);
    }
    let vals = values(req);
    if let Some(bad) = vals.iter().find(|v| *v != "All") {
        return Err(crate::k8s_api::status_err(
            400,
            "BadRequest",
            &format!("Invalid dry run value: {bad:?}: supported values: \"All\""),
        ));
    }
    Ok(!vals.is_empty())
}

/// 在状态的副本上处理请求，副本随后丢掉。
pub fn run(req: &Req, st: &Shared, route: impl FnOnce(&Req, &Shared) -> Resp) -> Resp {
    let copy = st.lock().unwrap().dry_copy();
    let scratch: Shared = Arc::new(Mutex::new(copy));
    let _g = Guard(ACTIVE.with(|a| a.replace(true)));
    route(req, &scratch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str, q: &[(&str, &str)], body: &str) -> Req {
        Req {
            method: method.into(),
            path: path.into(),
            query: q
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.into(),
            ctype: "application/json".into(),
            ..Req::default()
        }
    }

    #[test]
    fn values_are_checked() {
        let p = "/api/v1/namespaces/default/configmaps";
        assert_eq!(requested(&req("POST", p, &[], "")).ok(), Some(false));
        assert_eq!(
            requested(&req("POST", p, &[("dryRun", "All")], "")).ok(),
            Some(true)
        );
        // GET 不看 dryRun
        assert_eq!(
            requested(&req("GET", p, &[("dryRun", "bogus")], "")).ok(),
            Some(false)
        );
        let e = requested(&req("PATCH", p, &[("dryRun", "bogus")], "")).unwrap_err();
        assert_eq!(e.code, 400);
        assert!(e.body.contains("Invalid dry run value"), "{}", e.body);
        // DELETE：DeleteOptions 在请求体里
        let d = format!("{p}/x");
        let body = r#"{"kind":"DeleteOptions","apiVersion":"v1","dryRun":["All"],"propagationPolicy":"Background"}"#;
        assert_eq!(requested(&req("DELETE", &d, &[], body)).ok(), Some(true));
        let bad = r#"{"dryRun":["Nope"]}"#;
        assert_eq!(
            requested(&req("DELETE", &d, &[], bad)).unwrap_err().code,
            400
        );
        assert_eq!(
            requested(&req(
                "DELETE",
                &d,
                &[],
                r#"{"propagationPolicy":"Foreground"}"#
            ))
            .ok(),
            Some(false)
        );
        // Eviction：deleteOptions.dryRun
        let ev = "/api/v1/namespaces/default/pods/p/eviction";
        let body = r#"{"apiVersion":"policy/v1","kind":"Eviction","metadata":{"name":"p"},"deleteOptions":{"dryRun":["All"]}}"#;
        assert_eq!(requested(&req("POST", ev, &[], body)).ok(), Some(true));
        // 代理：参数是后端的
        let px = "/api/v1/namespaces/default/services/web/proxy/x";
        assert_eq!(
            requested(&req("POST", px, &[("dryRun", "zzz")], "")).ok(),
            Some(false)
        );
    }

    fn call(
        st: &Shared,
        method: &str,
        path: &str,
        q: &[(&str, &str)],
        ctype: &str,
        body: &str,
    ) -> Resp {
        let mut r = req(method, path, q, body);
        r.ctype = ctype.into();
        r.raw = body.as_bytes().to_vec();
        crate::api::route(&r, st)
    }

    const CRD: &str = r#"{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition","metadata":{"name":"widgets.example.com"},"spec":{"group":"example.com","scope":"Namespaced","names":{"plural":"widgets","singular":"widget","kind":"Widget"},"versions":[{"name":"v1","served":true,"storage":true,"subresources":{"status":{}},"schema":{"openAPIV3Schema":{"type":"object","properties":{"spec":{"type":"object","properties":{"size":{"type":"integer","maximum":10}}},"status":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}}}]}}"#;

    /// 每种写操作 dry run 一遍：回答和真写一样（状态码、对象、校验和冲突），状态（持久化的快照、事件）一点没变。
    #[test]
    fn every_write_is_checked_and_nothing_changes() {
        let st = crate::new_state();
        let json = "application/json";
        let merge = "application/merge-patch+json";
        let ns = "/api/v1/namespaces/default";
        for (path, body) in [
            (
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
                CRD,
            ),
            (
                &format!("{ns}/configmaps") as &str,
                r#"{"metadata":{"name":"c"},"data":{"a":"1"}}"#,
            ),
            ("/api/v1/namespaces", r#"{"metadata":{"name":"n1"}}"#),
            (
                &format!("{ns}/pods"),
                r#"{"metadata":{"name":"p"},"spec":{"program":"1 ."}}"#,
            ),
            (
                "/apis/apps/v1/namespaces/default/deployments",
                r#"{"metadata":{"name":"d"},"spec":{"replicas":1,"template":{"metadata":{"labels":{"app":"d"}},"spec":{"program":"1 ."}}}}"#,
            ),
            (
                "/apis/example.com/v1/namespaces/default/widgets",
                r#"{"apiVersion":"example.com/v1","kind":"Widget","metadata":{"name":"w"},"spec":{"size":2}}"#,
            ),
        ] {
            let r = call(&st, "POST", path, &[], json, body);
            assert_eq!(r.code, 201, "{path}: {}", r.body);
        }
        // 这一轮加的状态：LoadBalancer 的地址池和分到地址的 Service、镜像容器的 Pod
        for (path, body) in [
            (
                "/api/v1/namespaces/kube-system/configmaps",
                r#"{"metadata":{"name":"akd-loadbalancer"},"data":{"addresses":"127.13.9.10-127.13.9.11"}}"#,
            ),
            (
                &format!("{ns}/services") as &str,
                r#"{"metadata":{"name":"lb"},"spec":{"type":"LoadBalancer","selector":{"app":"d"},"ports":[{"port":80}]}}"#,
            ),
            (
                &format!("{ns}/pods"),
                r#"{"metadata":{"name":"img"},"spec":{"containers":[{"name":"a","image":"localhost:5000/tools/hello:1.0"}]}}"#,
            ),
        ] {
            let r = call(&st, "POST", path, &[], json, body);
            assert_eq!(r.code, 201, "{path}: {}", r.body);
        }
        crate::k8s::reconcile(&mut st.lock().unwrap());
        {
            // 模型 harness 的持久状态：命名空间 n1 和 Pod default/p 的账本、执行记录、会话；
            // dry run 删掉命名空间或 Pod 时它们都不能少
            let mut s = st.lock().unwrap();
            let u = crate::hstore::Usage {
                calls: 1,
                input: 10,
                output: 5,
                ..Default::default()
            };
            let lim = crate::hstore::limits(&s);
            for (n, pod) in [("n1", "x"), ("default", "p")] {
                crate::hstore::charge(&mut s, n, pod, "anthropic", "m", &u);
                let step = crate::hstore::Step {
                    seq: 0,
                    ts: 0,
                    trace: String::new(),
                    task: 0,
                    kind: "ask".into(),
                    name: String::new(),
                    detail: String::new(),
                    input_tokens: 10,
                    output_tokens: 5,
                    cost: 0.0,
                    latency_ms: 1,
                    ok: true,
                };
                crate::hstore::record_step(&mut s, n, pod, step, &lim);
                s.model_sessions.insert(
                    (n.to_string(), pod.to_string(), "c".to_string()),
                    crate::hstore::Session::default(),
                );
            }
            assert!(s
                .services
                .values()
                .any(|v| v.lb.as_ref().is_some_and(|l| !l.ingress.is_empty())));
        }
        let before = {
            let s = st.lock().unwrap();
            (
                crate::persist::snapshot(&s),
                s.events.len(),
                s.tasks.len(),
                s.next_task,
            )
        };
        let dry = [("dryRun", "All")];
        let cm = format!("{ns}/configmaps");
        let cases: Vec<(&str, String, &[(&str, &str)], &str, &str, u16, &str)> = vec![
            (
                "POST",
                cm.clone(),
                &dry,
                json,
                r#"{"metadata":{"name":"c2"},"data":{"a":"1"}}"#,
                201,
                r#""name":"c2""#,
            ),
            (
                "POST",
                cm.clone(),
                &dry,
                json,
                r#"{"metadata":{"generateName":"g-"}}"#,
                201,
                r#""name":"g-"#,
            ),
            (
                "POST",
                cm.clone(),
                &dry,
                json,
                r#"{"metadata":{"name":"c"}}"#,
                409,
                "AlreadyExists",
            ),
            (
                "POST",
                cm.clone(),
                &[("dryRun", "All"), ("fieldValidation", "Strict")],
                json,
                r#"{"metadata":{"name":"c4"},"bogus":1}"#,
                400,
                "unknown field",
            ),
            (
                "POST",
                cm.clone(),
                &[("dryRun", "Bogus")],
                json,
                r#"{"metadata":{"name":"c5"}}"#,
                400,
                "Invalid dry run value",
            ),
            (
                "PUT",
                format!("{cm}/c"),
                &dry,
                json,
                r#"{"metadata":{"name":"c","resourceVersion":"1"},"data":{"a":"9"}}"#,
                409,
                "Conflict",
            ),
            (
                "PUT",
                format!("{cm}/c"),
                &dry,
                json,
                r#"{"metadata":{"name":"c","uid":"6b2c1e0a-935d-4f61-a407-3e9b51c82d70"},"data":{"a":"9"}}"#,
                409,
                "Precondition failed: UID",
            ),
            (
                "PUT",
                format!("{cm}/c"),
                &dry,
                json,
                r#"{"metadata":{"name":"c"},"data":{"a":"9"}}"#,
                200,
                r#""a":"9""#,
            ),
            (
                "PATCH",
                format!("{cm}/c"),
                &dry,
                merge,
                r#"{"data":{"a":"8"}}"#,
                200,
                r#""a":"8""#,
            ),
            (
                "PATCH",
                format!("{cm}/c3"),
                &[("dryRun", "All"), ("fieldManager", "me")],
                "application/apply-patch+yaml",
                r#"{"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"c3"},"data":{"x":"1"}}"#,
                201,
                r#""name":"c3""#,
            ),
            (
                "DELETE",
                format!("{cm}/c"),
                &[],
                json,
                r#"{"kind":"DeleteOptions","apiVersion":"v1","dryRun":["All"]}"#,
                200,
                r#""name":"c""#,
            ),
            (
                "DELETE",
                format!("{cm}/c"),
                &[],
                json,
                r#"{"dryRun":["All"],"preconditions":{"uid":"6b2c1e0a-935d-4f61-a407-3e9b51c82d70"}}"#,
                409,
                "Precondition failed",
            ),
            (
                "POST",
                format!("{ns}/pods"),
                &dry,
                json,
                r#"{"metadata":{"name":"p2"},"spec":{"program":"1 ."}}"#,
                201,
                r#""phase":"Pending""#,
            ),
            (
                "DELETE",
                format!("{ns}/pods/p"),
                &dry,
                json,
                "",
                200,
                r#""name":"p""#,
            ),
            (
                "POST",
                format!("{ns}/pods/p/eviction"),
                &[],
                json,
                r#"{"apiVersion":"policy/v1","kind":"Eviction","metadata":{"name":"p"},"deleteOptions":{"dryRun":["All"]}}"#,
                201,
                "Success",
            ),
            (
                "PUT",
                "/apis/apps/v1/namespaces/default/deployments/d/scale".into(),
                &dry,
                json,
                r#"{"spec":{"replicas":5}}"#,
                200,
                r#""replicas":5"#,
            ),
            (
                "DELETE",
                "/apis/apps/v1/namespaces/default/deployments/d".into(),
                &dry,
                json,
                "",
                200,
                r#""name":"d""#,
            ),
            (
                "DELETE",
                "/api/v1/namespaces/n1".into(),
                &dry,
                json,
                "",
                200,
                "Terminating",
            ),
            (
                "POST",
                format!("{ns}/serviceaccounts/default/token"),
                &dry,
                json,
                "{}",
                201,
                r#""token":"""#,
            ),
            (
                "POST",
                "/apis/example.com/v1/namespaces/default/widgets".into(),
                &dry,
                json,
                r#"{"apiVersion":"example.com/v1","kind":"Widget","metadata":{"name":"w2"},"spec":{"size":3}}"#,
                201,
                r#""name":"w2""#,
            ),
            (
                "POST",
                "/apis/example.com/v1/namespaces/default/widgets".into(),
                &dry,
                json,
                r#"{"apiVersion":"example.com/v1","kind":"Widget","metadata":{"name":"w3"},"spec":{"size":30}}"#,
                422,
                "Invalid",
            ),
            (
                "PATCH",
                "/apis/example.com/v1/namespaces/default/widgets/w/status".into(),
                &dry,
                merge,
                r#"{"status":{"ok":true}}"#,
                200,
                r#""ok":true"#,
            ),
            (
                "DELETE",
                "/apis/example.com/v1/namespaces/default/widgets/w".into(),
                &dry,
                json,
                "",
                200,
                r#""name":"w""#,
            ),
            (
                "POST",
                format!("{ns}/services"),
                &dry,
                json,
                r#"{"metadata":{"name":"lb2"},"spec":{"type":"LoadBalancer","selector":{"app":"d"},"ports":[{"port":81}]}}"#,
                201,
                r#""type":"LoadBalancer""#,
            ),
            (
                "PATCH",
                format!("{ns}/services/lb"),
                &dry,
                merge,
                r#"{"spec":{"loadBalancerIP":"127.13.9.11"}}"#,
                200,
                r#""loadBalancerIP":"127.13.9.11""#,
            ),
            (
                "DELETE",
                format!("{ns}/services/lb"),
                &dry,
                json,
                "",
                200,
                r#""name":"lb""#,
            ),
            (
                "POST",
                format!("{ns}/pods"),
                &dry,
                json,
                r#"{"metadata":{"name":"img2"},"spec":{"containers":[{"name":"a","image":"localhost:5000/tools/hello:1.0"}]}}"#,
                201,
                r#""image":"localhost:5000/tools/hello:1.0""#,
            ),
            (
                "DELETE",
                format!("{ns}/pods/img"),
                &dry,
                json,
                "",
                200,
                r#""name":"img""#,
            ),
            (
                "POST",
                "/apis/admissionregistration.k8s.io/v1/validatingwebhookconfigurations".into(),
                &dry,
                json,
                r#"{"metadata":{"name":"v"},"webhooks":[{"name":"v.example.com","clientConfig":{"url":"https://127.0.0.1:1/v"},"rules":[{"operations":["CREATE"],"apiGroups":[""],"apiVersions":["v1"],"resources":["configmaps"]}],"sideEffects":"None","admissionReviewVersions":["v1"]}]}"#,
                201,
                r#""name":"v""#,
            ),
            (
                "POST",
                "/apis/storage.k8s.io/v1/csidrivers".into(),
                &dry,
                json,
                r#"{"metadata":{"name":"fake.csi.example.com"},"spec":{"attachRequired":true}}"#,
                201,
                r#""name":"fake.csi.example.com""#,
            ),
            (
                "POST",
                "/apis/snapshot.storage.k8s.io/v1/namespaces/default/volumesnapshots".into(),
                &dry,
                json,
                r#"{"metadata":{"name":"s"},"spec":{"source":{"persistentVolumeClaimName":"data"}}}"#,
                201,
                r#""name":"s""#,
            ),
            (
                "DELETE",
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions/widgets.example.com"
                    .into(),
                &dry,
                json,
                "",
                200,
                "widgets.example.com",
            ),
        ];
        for (m, path, q, ctype, body, code, want) in cases {
            let r = call(&st, m, &path, q, ctype, body);
            assert_eq!(r.code, code, "{m} {path}: {}", r.body);
            assert!(
                r.body.contains(want),
                "{m} {path}: want {want} in {}",
                r.body
            );
            if code == 201 && m == "POST" && !path.ends_with("token") && !path.ends_with("eviction")
            {
                let j = Json::parse(&r.body).unwrap();
                let uid = j.at(&["metadata", "uid"]).and_then(Json::str).unwrap_or("");
                assert!(crate::uid::valid(uid), "{path}: uid {uid:?}");
            }
            let s = st.lock().unwrap();
            let now = (
                crate::persist::snapshot(&s),
                s.events.len(),
                s.tasks.len(),
                s.next_task,
            );
            assert!(now == before, "{m} {path} changed the state");
        }
        // 真写照常
        let r = call(&st, "DELETE", &format!("{cm}/c"), &[], json, "");
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(!st
            .lock()
            .unwrap()
            .configmaps
            .contains_key(&("default".to_string(), "c".to_string())));
    }

    #[test]
    fn flag_is_scoped_to_the_run() {
        let st = crate::new_state();
        assert!(!active());
        let inside = run(&Req::default(), &st, |_, _| {
            Resp::json(200, active().to_string())
        });
        assert_eq!(inside.body, "true");
        assert!(!active());
    }
}
