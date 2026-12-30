//! `fieldValidation=Strict`（kubectl apply / create 默认）的嵌套字段检查：Pod 规格、工作负载的 Pod 模板、
//! metadata 里出现 Kubernetes 本身也没有的字段（多半是拼错了）时拒绝，和 kube-apiserver 一样报
//! `strict decoding error: unknown field "spec.containers[0].portz"`。
//!
//! 字段表是 Kubernetes 的 API 字段加上 akd 自己的扩展（`program`、`caps`、`fuel`……）。
//! Kubernetes 有、akd 不支持的字段（`securityContext`、`initContainers`……）照旧接受并忽略，
//! 这样从别处拿来的清单不会因为这些字段被拒。没有列在这里的对象（选择器、亲和性、探针……）不往下查。
use crate::json::Json;
use crate::k8s_api::Kind;

const META: &[&str] = &[
    "annotations",
    "creationTimestamp",
    "deletionGracePeriodSeconds",
    "deletionTimestamp",
    "finalizers",
    "generateName",
    "generation",
    "labels",
    "managedFields",
    "name",
    "namespace",
    "ownerReferences",
    "resourceVersion",
    "selfLink",
    "uid",
];

const POD_SPEC: &[&str] = &[
    // Kubernetes
    "activeDeadlineSeconds",
    "affinity",
    "automountServiceAccountToken",
    "containers",
    "dnsConfig",
    "dnsPolicy",
    "enableServiceLinks",
    "ephemeralContainers",
    "hostAliases",
    "hostIPC",
    "hostNetwork",
    "hostPID",
    "hostUsers",
    "hostname",
    "hostnameOverride",
    "imagePullSecrets",
    "initContainers",
    "nodeName",
    "nodeSelector",
    "os",
    "overhead",
    "preemptionPolicy",
    "priority",
    "priorityClassName",
    "readinessGates",
    "resourceClaims",
    "resources",
    "restartPolicy",
    "runtimeClassName",
    "schedulerName",
    "schedulingGates",
    "securityContext",
    "serviceAccount",
    "serviceAccountName",
    "setHostnameAsFQDN",
    "shareProcessNamespace",
    "subdomain",
    "terminationGracePeriodSeconds",
    "tolerations",
    "topologySpreadConstraints",
    "volumes",
    // akd：工作负载是 AgentScript，或者节点内核上的用户态 ELF 程序（binary + args）
    "program",
    "binary",
    "args",
    "caps",
    "fuel",
    "requireVmx",
    "agent",
    "env",
    "envFrom",
    "volumeMounts",
    // RuntimeClass 准入后记下的 handler（runtimeclass.rs）
    "runtimeHandler",
];

const CONTAINER: &[&str] = &[
    "args",
    "command",
    "env",
    "envFrom",
    "image",
    "imagePullPolicy",
    "lifecycle",
    "livenessProbe",
    "name",
    "ports",
    "readinessProbe",
    "resizePolicy",
    "resources",
    "restartPolicy",
    "securityContext",
    "startupProbe",
    "stdin",
    "stdinOnce",
    "terminationMessagePath",
    "terminationMessagePolicy",
    "tty",
    "volumeDevices",
    "volumeMounts",
    "workingDir",
];

const PORT: &[&str] = &["containerPort", "hostIP", "hostPort", "name", "protocol"];
const MOUNT: &[&str] = &[
    "mountPath",
    "mountPropagation",
    "name",
    "readOnly",
    "recursiveReadOnly",
    "subPath",
    "subPathExpr",
];
const ENV: &[&str] = &["name", "value", "valueFrom"];
const RESOURCES: &[&str] = &["claims", "limits", "requests"];
const VOLUME: &[&str] = &[
    "name",
    "awsElasticBlockStore",
    "azureDisk",
    "azureFile",
    "cephfs",
    "cinder",
    "configMap",
    "csi",
    "downwardAPI",
    "emptyDir",
    "ephemeral",
    "fc",
    "flexVolume",
    "flocker",
    "gcePersistentDisk",
    "gitRepo",
    "glusterfs",
    "hostPath",
    "image",
    "iscsi",
    "nfs",
    "persistentVolumeClaim",
    "photonPersistentDisk",
    "portworxVolume",
    "projected",
    "quobyte",
    "rbd",
    "scaleIO",
    "secret",
    "storageos",
    "vsphereVolume",
];
const TEMPLATE: &[&str] = &["metadata", "spec"];

const DEPLOYMENT: &[&str] = &[
    "minReadySeconds",
    "paused",
    "progressDeadlineSeconds",
    "replicas",
    "revisionHistoryLimit",
    "selector",
    "strategy",
    "template",
];
const REPLICASET: &[&str] = &["minReadySeconds", "replicas", "selector", "template"];
const STATEFULSET: &[&str] = &[
    "minReadySeconds",
    "ordinals",
    "persistentVolumeClaimRetentionPolicy",
    "podManagementPolicy",
    "replicas",
    "revisionHistoryLimit",
    "selector",
    "serviceName",
    "template",
    "updateStrategy",
    "volumeClaimTemplates",
];
const DAEMONSET: &[&str] = &[
    "minReadySeconds",
    "revisionHistoryLimit",
    "selector",
    "template",
    "updateStrategy",
];
const JOB: &[&str] = &[
    "activeDeadlineSeconds",
    "backoffLimit",
    "backoffLimitPerIndex",
    "completionMode",
    "completions",
    "managedBy",
    "manualSelector",
    "maxFailedIndexes",
    "parallelism",
    "podFailurePolicy",
    "podReplacementPolicy",
    "selector",
    "successPolicy",
    "suspend",
    "template",
    "ttlSecondsAfterFinished",
];
const CRONJOB: &[&str] = &[
    "concurrencyPolicy",
    "failedJobsHistoryLimit",
    "jobTemplate",
    "schedule",
    "startingDeadlineSeconds",
    "successfulJobsHistoryLimit",
    "suspend",
    "timeZone",
];
const JOB_TEMPLATE: &[&str] = &["metadata", "spec"];

fn fields(j: &Json) -> &[(String, Json)] {
    match j {
        Json::Obj(m) => m,
        _ => &[],
    }
}

fn check(j: &Json, known: &[&str], at: &str, out: &mut Vec<String>) {
    for (k, _) in fields(j) {
        // strategic merge patch 的指令（$patch、$setElementOrder/…、$retainKeys）
        if k.starts_with('$') {
            continue;
        }
        if !known.contains(&k.as_str()) {
            out.push(format!("{at}{k}"));
        }
    }
}

fn list(j: Option<&Json>, known: &[&str], at: &str, out: &mut Vec<String>) {
    if let Some(Json::Arr(items)) = j {
        for (i, x) in items.iter().enumerate() {
            check(x, known, &format!("{at}[{i}]."), out);
        }
    }
}

fn container(c: &Json, at: &str, out: &mut Vec<String>) {
    check(c, CONTAINER, at, out);
    list(c.get("ports"), PORT, &format!("{at}ports"), out);
    list(
        c.get("volumeMounts"),
        MOUNT,
        &format!("{at}volumeMounts"),
        out,
    );
    list(c.get("env"), ENV, &format!("{at}env"), out);
    if let Some(r) = c.get("resources") {
        check(r, RESOURCES, &format!("{at}resources."), out);
    }
}

fn pod_spec(spec: &Json, at: &str, out: &mut Vec<String>) {
    check(spec, POD_SPEC, at, out);
    for key in ["containers", "initContainers"] {
        if let Some(Json::Arr(cs)) = spec.get(key) {
            for (i, c) in cs.iter().enumerate() {
                container(c, &format!("{at}{key}[{i}]."), out);
            }
        }
    }
    list(spec.get("volumes"), VOLUME, &format!("{at}volumes"), out);
    list(
        spec.get("volumeMounts"),
        MOUNT,
        &format!("{at}volumeMounts"),
        out,
    );
    list(spec.get("env"), ENV, &format!("{at}env"), out);
    if let Some(r) = spec.get("resources") {
        check(r, RESOURCES, &format!("{at}resources."), out);
    }
}

fn template(t: &Json, at: &str, out: &mut Vec<String>) {
    check(t, TEMPLATE, at, out);
    if let Some(m) = t.get("metadata") {
        check(m, META, &format!("{at}metadata."), out);
    }
    if let Some(s) = t.get("spec") {
        pod_spec(s, &format!("{at}spec."), out);
    }
}

/// 请求体里 Kubernetes 也没有的嵌套字段（`spec.containers[0].portz` 这样的路径）。
pub fn unknown_fields(kind: Kind, body: &Json) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(m) = body.get("metadata") {
        check(m, META, "metadata.", &mut out);
    }
    let Some(spec) = body.get("spec") else {
        return out;
    };
    let workload = |known: &[&str], out: &mut Vec<String>| {
        check(spec, known, "spec.", out);
        if let Some(t) = spec.get("template") {
            template(t, "spec.template.", out);
        }
    };
    match kind {
        Kind::Pod => pod_spec(spec, "spec.", &mut out),
        Kind::Deployment => workload(DEPLOYMENT, &mut out),
        Kind::ReplicaSet => workload(REPLICASET, &mut out),
        Kind::StatefulSet => workload(STATEFULSET, &mut out),
        Kind::DaemonSet => workload(DAEMONSET, &mut out),
        Kind::Job => workload(JOB, &mut out),
        Kind::CronJob => {
            check(spec, CRONJOB, "spec.", &mut out);
            if let Some(jt) = spec.get("jobTemplate") {
                check(jt, JOB_TEMPLATE, "spec.jobTemplate.", &mut out);
                if let Some(js) = jt.get("spec") {
                    check(js, JOB, "spec.jobTemplate.spec.", &mut out);
                    if let Some(t) = js.get("template") {
                        template(t, "spec.jobTemplate.spec.template.", &mut out);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_typos_and_keeps_real_fields() {
        let j = Json::parse(
            r#"{"metadata":{"name":"x","labelz":{}},"spec":{"replicas":1,"template":{"spec":{
                "program":"x","securityContext":{},"containers":[{"name":"agent","portz":[],
                "ports":[{"containerPort":1,"hostPort":2,"protcol":"TCP"}]}]}}}}"#,
        )
        .unwrap();
        assert_eq!(
            unknown_fields(Kind::Deployment, &j),
            [
                "metadata.labelz",
                "spec.template.spec.containers[0].portz",
                "spec.template.spec.containers[0].ports[0].protcol"
            ]
        );
        let ok = Json::parse(r#"{"spec":{"initContainers":[{"name":"i","image":"x"}],"hostNetwork":true,"$setElementOrder/containers":[]}}"#).unwrap();
        assert!(unknown_fields(Kind::Pod, &ok).is_empty());
    }
}
