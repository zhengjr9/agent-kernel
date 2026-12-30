//! 字段选择器（`fieldSelector`）能用的字段：和 kube-apiserver 每种资源注册的字段一样
//! （`metadata.name`、`metadata.namespace` 每种都有，其余见 `supported`），别的字段回 400
//! `field label not supported`。字段的值按 Kubernetes 的写法取：没写的字段用默认值
//! （Pod 的 `spec.restartPolicy` 是 `Always`、`spec.hostNetwork` 是 `false`、ReplicaSet 的
//! `status.replicas` 是 `0`……），`status.successful` 是 Job 的 `status.succeeded`，Event 的
//! `source` 是 `source.component`、`reportingComponent` 是 `reportingController`。
use crate::json::Json;
use crate::k8s_api::Kind;

/// `metadata.name` / `metadata.namespace` 以外能用的字段
pub fn supported(kind: Kind) -> &'static [&'static str] {
    const EVENT: &[&str] = &[
        "involvedObject.kind",
        "involvedObject.namespace",
        "involvedObject.name",
        "involvedObject.uid",
        "involvedObject.apiVersion",
        "involvedObject.resourceVersion",
        "involvedObject.fieldPath",
        "reason",
        "reportingComponent",
        "source",
        "type",
    ];
    match kind {
        Kind::Pod => &[
            "spec.nodeName",
            "spec.restartPolicy",
            "spec.schedulerName",
            "spec.serviceAccountName",
            "spec.hostNetwork",
            "status.phase",
            "status.podIP",
            "status.nominatedNodeName",
        ],
        Kind::Event => EVENT,
        Kind::EventV1 => &[
            "regarding.kind",
            "regarding.namespace",
            "regarding.name",
            "regarding.uid",
            "regarding.apiVersion",
            "regarding.resourceVersion",
            "regarding.fieldPath",
            "reason",
            "reportingController",
            "type",
            // v1 Event 的写法（同一批事件）
            "involvedObject.kind",
            "involvedObject.namespace",
            "involvedObject.name",
            "involvedObject.uid",
            "involvedObject.apiVersion",
            "involvedObject.resourceVersion",
            "involvedObject.fieldPath",
            "reportingComponent",
            "source",
        ],
        Kind::Secret => &["type"],
        Kind::Namespace => &["status.phase"],
        Kind::Node => &["spec.unschedulable"],
        Kind::ReplicaSet => &["status.replicas"],
        Kind::Job => &["status.successful"],
        Kind::Service => &["spec.clusterIP", "spec.type"],
        Kind::CertificateSigningRequest => &["spec.signerName"],
        _ => &[],
    }
}

/// 这个字段能不能用；不能时是 Kubernetes 的错误消息
pub fn check(kind: Kind, field: &str) -> Result<(), String> {
    if field == "metadata.name" || field == "metadata.namespace" || supported(kind).contains(&field)
    {
        Ok(())
    } else {
        Err(format!("field label not supported: {field}"))
    }
}

fn text(j: Option<&Json>) -> Option<String> {
    match j? {
        Json::Str(s) => Some(s.clone()),
        Json::Bool(b) => Some(b.to_string()),
        Json::Num(n) if n.fract() == 0.0 => Some((*n as i64).to_string()),
        Json::Num(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 对象（API 回答的 JSON）里字段的值
pub fn value(kind: Kind, j: &Json, field: &str) -> String {
    let at = |p: &str| text(j.at(&p.split('.').collect::<Vec<_>>()));
    let or = |p: &str, d: &str| at(p).filter(|v| !v.is_empty()).unwrap_or_else(|| d.into());
    match (kind, field) {
        (Kind::Pod, "spec.restartPolicy") => or(field, "Always"),
        (Kind::Pod, "spec.schedulerName") => or(field, "default-scheduler"),
        (Kind::Pod, "spec.hostNetwork") | (Kind::Node, "spec.unschedulable") => or(field, "false"),
        (Kind::ReplicaSet, "status.replicas") => or(field, "0"),
        (Kind::Job, "status.successful") => or("status.succeeded", "0"),
        (Kind::Service, "spec.type") => or(field, "ClusterIP"),
        (Kind::Event, "source") => or("source.component", ""),
        (Kind::Event, "reportingComponent") => or("reportingController", ""),
        (Kind::EventV1, f) => {
            if let Some(r) = f.strip_prefix("involvedObject.") {
                or(&format!("regarding.{r}"), "")
            } else if f == "source" {
                at("deprecatedSource.component")
                    .filter(|v| !v.is_empty())
                    .or_else(|| at("reportingController"))
                    .unwrap_or_default()
            } else if f == "reportingComponent" {
                or("reportingController", "")
            } else {
                or(f, "")
            }
        }
        _ => or(field, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_renamed_fields() {
        let p = Json::parse(r#"{"spec":{"nodeName":"n1"},"status":{"phase":"Running"}}"#).unwrap();
        assert_eq!(value(Kind::Pod, &p, "spec.restartPolicy"), "Always");
        assert_eq!(value(Kind::Pod, &p, "spec.hostNetwork"), "false");
        assert_eq!(value(Kind::Pod, &p, "spec.nodeName"), "n1");
        let job = Json::parse(r#"{"status":{"succeeded":2}}"#).unwrap();
        assert_eq!(value(Kind::Job, &job, "status.successful"), "2");
        let ev = Json::parse(r#"{"regarding":{"name":"p"},"reportingController":"akd"}"#).unwrap();
        assert_eq!(value(Kind::EventV1, &ev, "involvedObject.name"), "p");
        assert_eq!(value(Kind::EventV1, &ev, "source"), "akd");
        assert!(check(Kind::Pod, "status.phase").is_ok());
        assert_eq!(
            check(Kind::ConfigMap, "data.x").unwrap_err(),
            "field label not supported: data.x"
        );
    }
}
