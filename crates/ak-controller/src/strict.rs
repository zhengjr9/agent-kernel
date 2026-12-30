//! `fieldValidation`（`Strict` / `Warn` / `Ignore`）的嵌套字段检查：所有内置类型的对象里出现 Kubernetes 本身
//! 也没有的字段（多半是拼错了）时，`Strict` 拒绝，和 kube-apiserver 一样报
//! `strict decoding error: unknown field "spec.containers[0].portz"`；`Warn`（没写 fieldValidation 时的默认）
//! 照常处理，每个字段回一条 `Warning: unknown field "…"`；`Ignore` 不查。
//!
//! 字段表是 Kubernetes 的 API 类型（下面的 [`TYPES`]，一个类型一行：`字段`、`字段:类型`、`字段:[]类型`（列表）、
//! `字段:{}类型`（映射）），加上 akd 自己的扩展（Pod 规格的 `program`、`caps`、`fuel`……）。Kubernetes 有、akd
//! 不支持的字段（`securityContext`、`initContainers`……）照旧接受并忽略，这样从别处拿来的清单不会因为这些字段
//! 被拒。没写类型的字段（`labels` 这样的映射、卷的各种来源、`status`）不往下查。
use crate::json::Json;
use crate::k8s_api::Kind;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Kubernetes 的 API 类型（只列字段名和要往下查的类型）
const TYPES: &[(&str, &str)] = &[
    ("ObjectMeta", "annotations creationTimestamp deletionGracePeriodSeconds deletionTimestamp finalizers generateName generation labels managedFields name namespace ownerReferences:[]OwnerReference resourceVersion selfLink uid"),
    ("OwnerReference", "apiVersion blockOwnerDeletion controller kind name uid"),
    ("LabelSelector", "matchExpressions:[]LabelSelectorRequirement matchLabels"),
    ("LabelSelectorRequirement", "key operator values"),
    // Pod
    ("PodSpec", "activeDeadlineSeconds affinity:Affinity automountServiceAccountToken containers:[]Container dnsConfig:PodDNSConfig dnsPolicy enableServiceLinks ephemeralContainers:[]Container hostAliases:[]HostAlias hostIPC hostNetwork hostPID hostUsers hostname hostnameOverride imagePullSecrets:[]LocalObjectReference initContainers:[]Container nodeName nodeSelector os:PodOS overhead preemptionPolicy priority priorityClassName readinessGates:[]PodReadinessGate resourceClaims resources:ResourceRequirements restartPolicy runtimeClassName schedulerName schedulingGates:[]PodSchedulingGate securityContext:PodSecurityContext serviceAccount serviceAccountName setHostnameAsFQDN shareProcessNamespace subdomain terminationGracePeriodSeconds tolerations:[]Toleration topologySpreadConstraints:[]TopologySpreadConstraint volumes:[]Volume program binary args caps fuel requireVmx agent env:[]EnvVar envFrom:[]EnvFromSource volumeMounts:[]VolumeMount runtimeHandler"),
    ("Container", "args command env:[]EnvVar envFrom:[]EnvFromSource image imagePullPolicy lifecycle:Lifecycle livenessProbe:Probe name ports:[]ContainerPort readinessProbe:Probe resizePolicy:[]ContainerResizePolicy resources:ResourceRequirements restartPolicy restartPolicyRules securityContext:SecurityContext startupProbe:Probe stdin stdinOnce targetContainerName terminationMessagePath terminationMessagePolicy tty volumeDevices:[]VolumeDevice volumeMounts:[]VolumeMount workingDir"),
    ("ContainerPort", "containerPort hostIP hostPort name protocol"),
    ("VolumeMount", "mountPath mountPropagation name readOnly recursiveReadOnly subPath subPathExpr"),
    ("VolumeDevice", "devicePath name"),
    ("ContainerResizePolicy", "resourceName restartPolicy"),
    ("EnvVar", "name value valueFrom:EnvVarSource"),
    ("EnvVarSource", "configMapKeyRef:KeySelector fieldRef:ObjectFieldSelector fileKeyRef resourceFieldRef:ResourceFieldSelector secretKeyRef:KeySelector"),
    ("KeySelector", "key name optional"),
    ("ObjectFieldSelector", "apiVersion fieldPath"),
    ("ResourceFieldSelector", "containerName divisor resource"),
    ("EnvFromSource", "configMapRef:OptionalRef prefix secretRef:OptionalRef"),
    ("OptionalRef", "name optional"),
    ("ResourceRequirements", "claims limits requests"),
    ("Probe", "exec:ExecAction failureThreshold grpc:GRPCAction httpGet:HTTPGetAction initialDelaySeconds periodSeconds successThreshold tcpSocket:TCPSocketAction terminationGracePeriodSeconds timeoutSeconds"),
    ("ExecAction", "command"),
    ("GRPCAction", "port service"),
    ("HTTPGetAction", "host httpHeaders:[]HTTPHeader path port scheme"),
    ("HTTPHeader", "name value"),
    ("TCPSocketAction", "host port"),
    ("Lifecycle", "postStart:LifecycleHandler preStop:LifecycleHandler stopSignal"),
    ("LifecycleHandler", "exec:ExecAction httpGet:HTTPGetAction sleep:SleepAction tcpSocket:TCPSocketAction"),
    ("SleepAction", "seconds"),
    ("SecurityContext", "allowPrivilegeEscalation appArmorProfile capabilities:Capabilities privileged procMount readOnlyRootFilesystem runAsGroup runAsNonRoot runAsUser seLinuxOptions seccompProfile windowsOptions"),
    ("Capabilities", "add drop"),
    ("PodSecurityContext", "appArmorProfile fsGroup fsGroupChangePolicy runAsGroup runAsNonRoot runAsUser seLinuxChangePolicy seLinuxOptions seccompProfile supplementalGroups supplementalGroupsPolicy sysctls windowsOptions"),
    ("Toleration", "effect key operator tolerationSeconds value"),
    ("TopologySpreadConstraint", "labelSelector:LabelSelector matchLabelKeys maxSkew minDomains nodeAffinityPolicy nodeTaintsPolicy topologyKey whenUnsatisfiable"),
    ("Affinity", "nodeAffinity:NodeAffinity podAffinity:PodAffinity podAntiAffinity:PodAffinity"),
    ("NodeAffinity", "preferredDuringSchedulingIgnoredDuringExecution:[]PreferredSchedulingTerm requiredDuringSchedulingIgnoredDuringExecution:NodeSelector"),
    ("PreferredSchedulingTerm", "preference:NodeSelectorTerm weight"),
    ("NodeSelector", "nodeSelectorTerms:[]NodeSelectorTerm"),
    ("NodeSelectorTerm", "matchExpressions:[]NodeSelectorRequirement matchFields:[]NodeSelectorRequirement"),
    ("NodeSelectorRequirement", "key operator values"),
    ("PodAffinity", "preferredDuringSchedulingIgnoredDuringExecution:[]WeightedPodAffinityTerm requiredDuringSchedulingIgnoredDuringExecution:[]PodAffinityTerm"),
    ("WeightedPodAffinityTerm", "podAffinityTerm:PodAffinityTerm weight"),
    ("PodAffinityTerm", "labelSelector:LabelSelector matchLabelKeys mismatchLabelKeys namespaceSelector:LabelSelector namespaces topologyKey"),
    ("PodDNSConfig", "nameservers options searches"),
    ("HostAlias", "hostnames ip"),
    ("LocalObjectReference", "name"),
    ("PodOS", "name"),
    ("PodReadinessGate", "conditionType"),
    ("PodSchedulingGate", "name"),
    ("Volume", "name awsElasticBlockStore azureDisk azureFile cephfs cinder configMap:ConfigMapVolumeSource csi downwardAPI emptyDir:EmptyDirVolumeSource ephemeral fc flexVolume flocker gcePersistentDisk gitRepo glusterfs hostPath:HostPathVolumeSource image iscsi nfs persistentVolumeClaim:PersistentVolumeClaimVolumeSource photonPersistentDisk portworxVolume projected quobyte rbd scaleIO secret:SecretVolumeSource storageos vsphereVolume"),
    ("ConfigMapVolumeSource", "defaultMode items:[]KeyToPath name optional"),
    ("SecretVolumeSource", "defaultMode items:[]KeyToPath optional secretName"),
    ("KeyToPath", "key mode path"),
    ("EmptyDirVolumeSource", "medium sizeLimit"),
    ("HostPathVolumeSource", "path type"),
    ("PersistentVolumeClaimVolumeSource", "claimName readOnly"),
    ("PodTemplateSpec", "metadata:ObjectMeta spec:PodSpec"),
    // 工作负载
    ("DeploymentSpec", "minReadySeconds paused progressDeadlineSeconds replicas revisionHistoryLimit selector:LabelSelector strategy:DeploymentStrategy template:PodTemplateSpec"),
    ("DeploymentStrategy", "rollingUpdate:RollingUpdateDeployment type"),
    ("RollingUpdateDeployment", "maxSurge maxUnavailable"),
    ("ReplicaSetSpec", "minReadySeconds replicas selector:LabelSelector template:PodTemplateSpec"),
    ("StatefulSetSpec", "minReadySeconds ordinals persistentVolumeClaimRetentionPolicy podManagementPolicy replicas revisionHistoryLimit selector:LabelSelector serviceName template:PodTemplateSpec updateStrategy:StatefulSetUpdateStrategy volumeClaimTemplates:[]PersistentVolumeClaimTemplate"),
    ("StatefulSetUpdateStrategy", "rollingUpdate:RollingUpdateStatefulSetStrategy type"),
    ("RollingUpdateStatefulSetStrategy", "maxUnavailable partition"),
    ("PersistentVolumeClaimTemplate", "apiVersion kind metadata:ObjectMeta spec:PersistentVolumeClaimSpec status"),
    ("DaemonSetSpec", "minReadySeconds revisionHistoryLimit selector:LabelSelector template:PodTemplateSpec updateStrategy:DaemonSetUpdateStrategy"),
    ("DaemonSetUpdateStrategy", "rollingUpdate:RollingUpdateDaemonSet type"),
    ("RollingUpdateDaemonSet", "maxSurge maxUnavailable"),
    ("JobSpec", "activeDeadlineSeconds backoffLimit backoffLimitPerIndex completionMode completions managedBy manualSelector maxFailedIndexes parallelism podFailurePolicy podReplacementPolicy selector:LabelSelector successPolicy suspend template:PodTemplateSpec ttlSecondsAfterFinished"),
    ("CronJobSpec", "concurrencyPolicy failedJobsHistoryLimit jobTemplate:JobTemplateSpec schedule startingDeadlineSeconds successfulJobsHistoryLimit suspend timeZone"),
    ("JobTemplateSpec", "metadata:ObjectMeta spec:JobSpec"),
    // 服务和网络
    ("ServiceSpec", "allocateLoadBalancerNodePorts clusterIP clusterIPs externalIPs externalName externalTrafficPolicy healthCheckNodePort internalTrafficPolicy ipFamilies ipFamilyPolicy loadBalancerClass loadBalancerIP loadBalancerSourceRanges ports:[]ServicePort publishNotReadyAddresses selector sessionAffinity sessionAffinityConfig:SessionAffinityConfig trafficDistribution type"),
    ("ServicePort", "appProtocol name nodePort port protocol targetPort"),
    ("SessionAffinityConfig", "clientIP:ClientIPConfig"),
    ("ClientIPConfig", "timeoutSeconds"),
    ("NetworkPolicySpec", "egress:[]NetworkPolicyEgressRule ingress:[]NetworkPolicyIngressRule podSelector:LabelSelector policyTypes"),
    ("NetworkPolicyIngressRule", "from:[]NetworkPolicyPeer ports:[]NetworkPolicyPort"),
    ("NetworkPolicyEgressRule", "ports:[]NetworkPolicyPort to:[]NetworkPolicyPeer"),
    ("NetworkPolicyPeer", "ipBlock:IPBlock namespaceSelector:LabelSelector podSelector:LabelSelector"),
    ("IPBlock", "cidr except"),
    ("NetworkPolicyPort", "endPort port protocol"),
    ("IngressSpec", "defaultBackend:IngressBackend ingressClassName rules:[]IngressRule tls:[]IngressTLS"),
    ("IngressBackend", "resource service:IngressServiceBackend"),
    ("IngressServiceBackend", "name port:ServiceBackendPort"),
    ("ServiceBackendPort", "name number"),
    ("IngressRule", "host http:HTTPIngressRuleValue"),
    ("HTTPIngressRuleValue", "paths:[]HTTPIngressPath"),
    ("HTTPIngressPath", "backend:IngressBackend path pathType"),
    ("IngressTLS", "hosts secretName"),
    ("IngressClassSpec", "controller parameters"),
    ("EndpointSubset", "addresses:[]EndpointAddress notReadyAddresses:[]EndpointAddress ports:[]EndpointPort"),
    ("EndpointAddress", "hostname ip nodeName targetRef"),
    ("EndpointPort", "appProtocol name port protocol"),
    ("Endpoint", "addresses conditions deprecatedTopology hints hostname nodeName targetRef zone"),
    // 存储
    ("PersistentVolumeClaimSpec", "accessModes dataSource dataSourceRef resources:VolumeResourceRequirements selector:LabelSelector storageClassName volumeAttributesClassName volumeMode volumeName"),
    ("VolumeResourceRequirements", "limits requests"),
    ("PersistentVolumeSpec", "accessModes awsElasticBlockStore azureDisk azureFile capacity cephfs cinder claimRef csi fc flexVolume flocker gcePersistentDisk glusterfs hostPath iscsi local mountOptions nfs nodeAffinity persistentVolumeReclaimPolicy photonPersistentDisk portworxVolume quobyte rbd scaleIO storageClassName storageos volumeAttributesClassName volumeMode vsphereVolume"),
    // 其他
    ("PodDisruptionBudgetSpec", "maxUnavailable minAvailable selector:LabelSelector unhealthyPodEvictionPolicy"),
    ("ResourceQuotaSpec", "hard scopeSelector scopes"),
    ("LimitRangeSpec", "limits:[]LimitRangeItem"),
    ("LimitRangeItem", "default defaultRequest max maxLimitRequestRatio min type"),
    ("PolicyRule", "apiGroups nonResourceURLs resourceNames resources verbs"),
    ("AggregationRule", "clusterRoleSelectors:[]LabelSelector"),
    ("RoleRef", "apiGroup kind name"),
    ("Subject", "apiGroup kind name namespace"),
    ("LeaseSpec", "acquireTime holderIdentity leaseDurationSeconds leaseTransitions preferredHolder renewTime strategy"),
    ("NamespaceSpec", "finalizers"),
    ("NodeSpec", "configSource externalID podCIDR podCIDRs providerID taints unschedulable"),
    ("CertificateSigningRequestSpec", "expirationSeconds extra groups request signerName uid usages username"),
];

/// 每种内置资源顶层要往下查的字段（顶层本身的未知字段按 OpenAPI 文档查，见 `k8s_api.rs`）
fn top(kind: Kind) -> &'static str {
    match kind {
        Kind::Pod => "spec:PodSpec",
        Kind::Deployment => "spec:DeploymentSpec",
        Kind::ReplicaSet => "spec:ReplicaSetSpec",
        Kind::StatefulSet => "spec:StatefulSetSpec",
        Kind::DaemonSet => "spec:DaemonSetSpec",
        Kind::Job => "spec:JobSpec",
        Kind::CronJob => "spec:CronJobSpec",
        Kind::Service => "spec:ServiceSpec",
        Kind::NetworkPolicy => "spec:NetworkPolicySpec",
        Kind::Ingress => "spec:IngressSpec",
        Kind::IngressClass => "spec:IngressClassSpec",
        Kind::Endpoints => "subsets:[]EndpointSubset",
        Kind::EndpointSlice => "endpoints:[]Endpoint ports:[]EndpointPort",
        Kind::PersistentVolumeClaim => "spec:PersistentVolumeClaimSpec",
        Kind::PersistentVolume => "spec:PersistentVolumeSpec",
        Kind::PodDisruptionBudget => "spec:PodDisruptionBudgetSpec",
        Kind::ResourceQuota => "spec:ResourceQuotaSpec",
        Kind::LimitRange => "spec:LimitRangeSpec",
        Kind::Role => "rules:[]PolicyRule",
        Kind::ClusterRole => "rules:[]PolicyRule aggregationRule:AggregationRule",
        Kind::RoleBinding | Kind::ClusterRoleBinding => "roleRef:RoleRef subjects:[]Subject",
        Kind::ServiceAccount => "imagePullSecrets:[]LocalObjectReference",
        Kind::Lease => "spec:LeaseSpec",
        Kind::Namespace => "spec:NamespaceSpec",
        Kind::Node => "spec:NodeSpec",
        Kind::CertificateSigningRequest => "spec:CertificateSigningRequestSpec",
        _ => "",
    }
}

#[derive(Clone, Copy)]
enum Ty {
    Leaf,
    Obj(&'static str),
    List(&'static str),
    Map(&'static str),
}

type Fields = Vec<(&'static str, Ty)>;

fn parse_fields(s: &'static str) -> Fields {
    s.split_whitespace()
        .map(|f| match f.split_once(':') {
            None => (f, Ty::Leaf),
            Some((n, t)) => {
                let ty = if let Some(x) = t.strip_prefix("[]") {
                    Ty::List(x)
                } else if let Some(x) = t.strip_prefix("{}") {
                    Ty::Map(x)
                } else {
                    Ty::Obj(t)
                };
                (n, ty)
            }
        })
        .collect()
}

fn table() -> &'static HashMap<&'static str, Fields> {
    static T: OnceLock<HashMap<&'static str, Fields>> = OnceLock::new();
    T.get_or_init(|| TYPES.iter().map(|(n, f)| (*n, parse_fields(f))).collect())
}

fn walk(v: &Json, ty: &'static str, at: &str, out: &mut Vec<String>) {
    let Some(fields) = table().get(ty) else {
        return;
    };
    let Json::Obj(m) = v else {
        return;
    };
    for (k, x) in m {
        // strategic merge patch 的指令（$patch、$setElementOrder/…、$retainKeys）
        if k.starts_with('$') {
            continue;
        }
        match fields.iter().find(|(n, _)| *n == k) {
            None => out.push(format!("{at}{k}")),
            Some((_, t)) => descend(x, *t, &format!("{at}{k}"), out),
        }
    }
}

fn descend(x: &Json, t: Ty, at: &str, out: &mut Vec<String>) {
    match t {
        Ty::Leaf => {}
        Ty::Obj(n) => walk(x, n, &format!("{at}."), out),
        Ty::List(n) => {
            if let Json::Arr(items) = x {
                for (i, e) in items.iter().enumerate() {
                    walk(e, n, &format!("{at}[{i}]."), out);
                }
            }
        }
        Ty::Map(n) => {
            if let Json::Obj(m) = x {
                for (k, e) in m {
                    walk(e, n, &format!("{at}[{k}]."), out);
                }
            }
        }
    }
}

/// 请求体里 Kubernetes 也没有的嵌套字段（`spec.containers[0].portz` 这样的路径）。
pub fn unknown_fields(kind: Kind, body: &Json) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(m) = body.get("metadata") {
        walk(m, "ObjectMeta", "metadata.", &mut out);
    }
    for (name, t) in parse_fields(top(kind)) {
        if let Some(x) = body.get(name) {
            descend(x, t, name, &mut out);
        }
    }
    out
}

/// 请求的 `fieldValidation`：Strict、Warn（默认）或 Ignore
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Strict,
    Warn,
    Ignore,
}

pub fn mode(q: &std::collections::HashMap<String, String>) -> Result<Mode, String> {
    match q.get("fieldValidation").map(String::as_str) {
        None | Some("") | Some("Warn") => Ok(Mode::Warn),
        Some("Strict") => Ok(Mode::Strict),
        Some("Ignore") => Ok(Mode::Ignore),
        Some(o) => Err(format!(
            "fieldValidation {o:?} is invalid; valid values are Ignore, Warn and Strict"
        )),
    }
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

    #[test]
    fn deeper_types_and_other_kinds() {
        let pod = Json::parse(r#"{"spec":{"containers":[{"name":"a","livenessProbe":{"httpGet":{"path":"/","prot":1}},"securityContext":{"capabilities":{"ad":["X"]}},"env":[{"name":"x","valueFrom":{"secretKeyRef":{"nam":"s"}}}]}],"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"k","operater":"In"}]}]}}}}}"#).unwrap();
        assert_eq!(
            unknown_fields(Kind::Pod, &pod),
            [
                "spec.containers[0].livenessProbe.httpGet.prot",
                "spec.containers[0].securityContext.capabilities.ad",
                "spec.containers[0].env[0].valueFrom.secretKeyRef.nam",
                "spec.affinity.nodeAffinity.requiredDuringSchedulingIgnoredDuringExecution.nodeSelectorTerms[0].matchExpressions[0].operater"
            ]
        );
        let svc = Json::parse(r#"{"spec":{"ports":[{"port":80,"targetport":8080}],"selectr":{}}}"#)
            .unwrap();
        assert_eq!(
            unknown_fields(Kind::Service, &svc),
            ["spec.ports[0].targetport", "spec.selectr"]
        );
        let rb = Json::parse(r#"{"roleRef":{"kind":"Role","name":"r","apiGroup":"rbac.authorization.k8s.io"},"subjects":[{"kind":"User","nme":"bob"}]}"#).unwrap();
        assert_eq!(unknown_fields(Kind::RoleBinding, &rb), ["subjects[0].nme"]);
        let ing = Json::parse(r#"{"spec":{"rules":[{"http":{"paths":[{"path":"/","backend":{"service":{"name":"s","port":{"numbr":80}}}}]}}]}}"#).unwrap();
        assert_eq!(
            unknown_fields(Kind::Ingress, &ing),
            ["spec.rules[0].http.paths[0].backend.service.port.numbr"]
        );
        let q = |v: &str| {
            let mut m = std::collections::HashMap::new();
            m.insert("fieldValidation".to_string(), v.to_string());
            mode(&m)
        };
        assert_eq!(q("Strict"), Ok(Mode::Strict));
        assert_eq!(mode(&Default::default()), Ok(Mode::Warn));
        assert!(q("Bogus").is_err());
    }
}
