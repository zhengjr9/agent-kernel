//! OpenAPI v3 文档（`/openapi/v3`、`/openapi/v3/api/v1`、`/openapi/v3/apis/{group}/{version}`）。
//!
//! kubectl 用它做三件事：
//! - `kubectl apply/create` 默认的字段校验：文档里每个资源的 PATCH 操作声明了 `fieldValidation`
//!   查询参数，kubectl 就把校验交给服务端（akd 按 `fieldValidation=Strict` 检查未知的顶层字段）；
//! - 第二次 `kubectl apply` 算 strategic merge patch：`env`、`volumes`、`volumeMounts`、`containers`
//!   声明了合并键（服务端在 `smp.rs` 里按键合并），其他列表声明成 atomic，kubectl 发完整的新列表；
//! - `kubectl explain`：字段说明。
//!
//! Pod 规格（也是各种工作负载的模板）的 schema 是完整写出来的，因为它和 k8s 的不一样
//! （`program`、`caps`、`fuel`……）；其他资源只写顶层结构，里面允许任意字段。
use crate::json::Obj;
use crate::k8s_api::Kind;

fn s(desc: &str) -> String {
    Obj::new()
        .s("type", "string")
        .s("description", desc)
        .finish()
}
fn int(desc: &str) -> String {
    Obj::new()
        .s("type", "integer")
        .s("format", "int64")
        .s("description", desc)
        .finish()
}
fn boolean(desc: &str) -> String {
    Obj::new()
        .s("type", "boolean")
        .s("description", desc)
        .finish()
}
fn map(desc: &str) -> String {
    Obj::new()
        .s("type", "object")
        .raw("additionalProperties", r#"{"type":"string"}"#)
        .s("description", desc)
        .finish()
}
fn strings(desc: &str) -> String {
    Obj::new()
        .s("type", "array")
        .raw("items", r#"{"type":"string"}"#)
        .s("description", desc)
        .s("x-kubernetes-list-type", "atomic")
        .finish()
}
fn free(desc: &str) -> String {
    Obj::new()
        .s("type", "object")
        .b("x-kubernetes-preserve-unknown-fields", true)
        .s("description", desc)
        .finish()
}
fn obj(desc: &str, props: &[(&str, String)]) -> String {
    let mut p = Obj::new();
    for (k, v) in props {
        p = p.raw(k, v);
    }
    Obj::new()
        .s("type", "object")
        .s("description", desc)
        .raw("properties", &p.finish())
        .finish()
}
/// 按键合并的对象列表：kubectl 算 strategic merge patch 时只发改动的元素
/// （删掉的元素发 `$patch: delete`，顺序用 `$setElementOrder`），服务端在 `smp.rs` 里按同样的键合并。
fn merge_list(desc: &str, key: &str, item: String) -> String {
    Obj::new()
        .s("type", "array")
        .raw("items", &item)
        .s(
            "description",
            &format!("{desc} (Items are identified by {key}.)"),
        )
        .s("x-kubernetes-list-type", "map")
        .raw("x-kubernetes-list-map-keys", &format!(r#"["{key}"]"#))
        .s("x-kubernetes-patch-strategy", "merge")
        .s("x-kubernetes-patch-merge-key", key)
        .finish()
}

fn atomic_list(desc: &str, item: String) -> String {
    Obj::new()
        .s("type", "array")
        .raw("items", &item)
        .s("description", desc)
        .s("x-kubernetes-list-type", "atomic")
        .finish()
}
fn reference(name: &str) -> String {
    Obj::new()
        .raw(
            "allOf",
            &format!(r##"[{{"$ref":"#/components/schemas/{name}"}}]"##),
        )
        .finish()
}

pub(crate) fn object_meta() -> String {
    obj(
        "Standard object metadata.",
        &[
            (
                "name",
                s("Name of the object, unique within its namespace."),
            ),
            ("generateName", s("Prefix for a generated name.")),
            (
                "namespace",
                s("Namespace of the object (default if empty)."),
            ),
            ("uid", s("Unique id set by the control plane.")),
            (
                "resourceVersion",
                s("Hash of the object's content; send it back for optimistic concurrency."),
            ),
            (
                "creationTimestamp",
                s("When the object was created (RFC 3339)."),
            ),
            (
                "deletionTimestamp",
                s("Set while the object is being deleted."),
            ),
            ("labels", map("Labels used by selectors.")),
            (
                "annotations",
                map("Free-form annotations (kubectl keeps last-applied-configuration here)."),
            ),
            (
                "ownerReferences",
                atomic_list(
                    "Objects that own this one (deleted together).",
                    free("An owner reference."),
                ),
            ),
        ],
    )
}

fn env_var() -> String {
    obj(
        "An environment variable; the agent reads it with env@.",
        &[
            ("name", s("Variable name.")),
            ("value", s("Literal value.")),
            (
                "valueFrom",
                free("configMapKeyRef or secretKeyRef: {name, key, optional}."),
            ),
        ],
    )
}

fn pod_spec() -> String {
    obj(
        "What the agent runs: an AgentScript program executed by the node kernel's agent.",
        &[
            ("program", s("AgentScript source of the agent (required unless binary is set).")),
            ("binary", s("Path of a static x86_64 ELF program inside one of the pod's volumes; the node kernel runs it as a ring-3 process instead of program.")),
            ("args", strings("Arguments of the binary (argv[1..]).")),
            ("caps", strings("Tool capabilities the program may use: kv, ask, notify, call, api, http.")),
            ("fuel", int("Instruction budget for one run (default 100000).")),
            ("requireVmx", boolean("Only schedule onto nodes with hardware virtualization.")),
            ("agent", free("Agent runtime settings: checkpoint (resume after rescheduling), maxString, memory {scope, shared, maxKeys, maxBytes}, budgets {tool: max calls}, approval [tools], approvalTimeoutSeconds.")),
            ("nodeName", s("Bind to this node (set by the scheduler once bound).")),
            ("nodeSelector", map("Node labels that must match (virt, l2, nested, vmx, kubernetes.io/hostname, ...).")),
            ("runtimeClassName", s("l2 runs the agent inside an L2 guest of the node kernel.")),
            ("priorityClassName", s("PriorityClass of the pod (scheduling order and preemption).")),
            ("priority", int("Filled in from the PriorityClass at admission.")),
            ("preemptionPolicy", s("PreemptLowerPriority or Never.")),
            ("tolerations", atomic_list("Taints this pod tolerates.", free("key, operator (Equal or Exists), value, effect, tolerationSeconds."))),
            ("affinity", free("nodeAffinity, podAffinity and podAntiAffinity: required / preferred terms.")),
            ("topologySpreadConstraints", atomic_list("How to spread matching pods across topology domains.", free("maxSkew, topologyKey, whenUnsatisfiable, labelSelector, minDomains."))),
            ("serviceAccountName", s("Identity used by the api tool (default: default).")),
            ("restartPolicy", s("Always Never: an agent run ends when the program ends.")),
            ("env", merge_list("Environment variables.", "name", env_var())),
            ("envFrom", atomic_list("Import every key of a ConfigMap or Secret.", free("configMapRef or secretRef, with an optional prefix."))),
            (
                "volumes",
                merge_list(
                    "Volumes the agent can mount: persistentVolumeClaim, hostPath, emptyDir, configMap, secret.",
                    "name",
                    obj(
                        "A volume.",
                        &[
                            ("name", s("Volume name, referenced by volumeMounts.")),
                            ("persistentVolumeClaim", free("{claimName, readOnly}")),
                            ("emptyDir", free("Scratch space that lives as long as the pod.")),
                            ("hostPath", free("{path, type}: a directory on the node's local disk (nodes with a disk only).")),
                            ("configMap", free("{name, optional}: keys become read-only files.")),
                            ("secret", free("{secretName, optional}: keys become read-only files.")),
                        ],
                    ),
                ),
            ),
            ("volumeMounts", merge_list("Where volumes appear for the file tools.", "mountPath", mount())),
            (
                "containers",
                merge_list(
                    "Always one container named agent (kubectl logs needs a container name).",
                    "name",
                    obj(
                        "The agent container.",
                        &[
                            ("name", s("Always agent.")),
                            ("image", s("Always agentscript.")),
                            ("env", merge_list("Same as the pod's env (kubectl set env edits this one).", "name", env_var())),
                            ("envFrom", atomic_list("Same as the pod's envFrom.", free("configMapRef or secretRef, with an optional prefix."))),
                            (
                                "ports",
                                merge_list(
                                    "Ports the agent serves (see Services).",
                                    "containerPort",
                                    obj(
                                        "A port.",
                                        &[
                                            ("containerPort", int("Port number.")),
                                            ("name", s("Port name.")),
                                            ("protocol", s("Always TCP.")),
                                        ],
                                    ),
                                ),
                            ),
                            ("volumeMounts", merge_list("Where volumes appear for the file tools.", "mountPath", mount())),
                            ("resources", resources()),
                            ("command", atomic_list("Not used (the workload is the pod's program).", s("An argument."))),
                            ("args", atomic_list("Not used.", s("An argument."))),
                            ("workingDir", s("Not used.")),
                            ("imagePullPolicy", s("Not used.")),
                            ("securityContext", free("Not used.")),
                            ("livenessProbe", free("Not used.")),
                            ("readinessProbe", free("Not used.")),
                        ],
                    ),
                ),
            ),
        ],
    )
}

fn mount() -> String {
    obj(
        "A volume mount.",
        &[
            ("name", s("Volume name.")),
            ("mountPath", s("Absolute path the file tools use.")),
            ("readOnly", boolean("Mount read-only.")),
        ],
    )
}

fn resources() -> String {
    obj(
        "Resource requests (scheduling) and limits (enforced on the node).",
        &[
            (
                "requests",
                map("cpu, memory: what the agent needs to be scheduled."),
            ),
            (
                "limits",
                map("memory caps the agent's working memory, cpu caps its fuel."),
            ),
        ],
    )
}

fn pod_template() -> String {
    obj(
        "Pod template.",
        &[
            (
                "metadata",
                reference("io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta"),
            ),
            ("spec", reference("io.ak.agent.v1.PodSpec")),
        ],
    )
}

/// 某个资源的 spec schema：带 Pod 模板的工作负载写出模板，其他的允许任意字段。
fn spec_for(k: Kind) -> String {
    match k {
        Kind::Pod => reference("io.ak.agent.v1.PodSpec"),
        Kind::Deployment | Kind::DaemonSet | Kind::StatefulSet | Kind::Job | Kind::ReplicaSet => {
            let mut props = vec![
                ("template", pod_template()),
                ("selector", free("Label selector.")),
            ];
            if matches!(k, Kind::Deployment | Kind::StatefulSet | Kind::ReplicaSet) {
                props.push(("replicas", int("Number of agent replicas.")));
            }
            let ios = |d: &str| {
                Obj::new()
                    .b("x-kubernetes-int-or-string", true)
                    .s("description", d)
                    .finish()
            };
            let rolling = |extra: &[(&str, String)]| {
                let mut v = vec![
                    (
                        "maxUnavailable",
                        ios("Pods that may be unavailable during the update."),
                    ),
                    ("maxSurge", ios("Extra pods during the update.")),
                ];
                v.extend(extra.iter().cloned());
                obj("Rolling update parameters.", &v)
            };
            match k {
                Kind::Deployment => {
                    props.push((
                        "strategy",
                        obj(
                            "Deployment update strategy.",
                            &[
                                ("type", s("RollingUpdate or Recreate.")),
                                ("rollingUpdate", rolling(&[])),
                            ],
                        ),
                    ));
                    props.push((
                        "minReadySeconds",
                        int("Seconds a serving pod must run to count as available."),
                    ));
                    props.push((
                        "progressDeadlineSeconds",
                        int("Seconds without progress before Progressing=False."),
                    ));
                    props.push(("paused", boolean("Hold rollouts (kubectl rollout pause).")));
                    props.push(("revisionHistoryLimit", int("Old ReplicaSets to keep.")));
                }
                Kind::DaemonSet | Kind::StatefulSet => {
                    let extra = if k == Kind::StatefulSet {
                        vec![(
                            "partition",
                            int("Ordinals below this stay on the current revision."),
                        )]
                    } else {
                        vec![]
                    };
                    props.push((
                        "updateStrategy",
                        obj(
                            "Update strategy.",
                            &[
                                ("type", s("RollingUpdate or OnDelete.")),
                                ("rollingUpdate", rolling(&extra)),
                            ],
                        ),
                    ));
                    props.push(("revisionHistoryLimit", int("ControllerRevisions to keep.")));
                }
                _ => {}
            }
            if k == Kind::StatefulSet {
                props.push(("serviceName", s("Governing headless service.")));
                props.push(("podManagementPolicy", s("OrderedReady or Parallel.")));
                props.push((
                    "persistentVolumeClaimRetentionPolicy",
                    obj(
                        "What happens to PVCs when the set is deleted or scaled down.",
                        &[
                            ("whenDeleted", s("Retain or Delete.")),
                            ("whenScaled", s("Retain or Delete.")),
                        ],
                    ),
                ));
                props.push((
                    "volumeClaimTemplates",
                    atomic_list(
                        "One PVC per ordinal.",
                        free("A PersistentVolumeClaim template."),
                    ),
                ));
            }
            if k == Kind::Job {
                props.push(("completions", int("Successful pods needed.")));
                props.push(("parallelism", int("Pods running at once.")));
                props.push(("backoffLimit", int("Failed pods allowed.")));
            }
            open_obj(&props)
        }
        Kind::CronJob => {
            let job = Obj::new()
                .s("type", "object")
                .b("x-kubernetes-preserve-unknown-fields", true)
                .raw(
                    "properties",
                    &Obj::new()
                        .raw("spec", &open_obj(&[("template", pod_template())]))
                        .finish(),
                )
                .finish();
            open_obj(&[
                (
                    "schedule",
                    s("Cron schedule (5 fields, @hourly…, @every 30s)."),
                ),
                (
                    "timeZone",
                    s("IANA time zone for the schedule (default UTC)."),
                ),
                ("suspend", boolean("Stop creating jobs.")),
                (
                    "startingDeadlineSeconds",
                    int("Do not start a run that is later than this many seconds past its scheduled time."),
                ),
                ("concurrencyPolicy", s("Allow, Forbid or Replace.")),
                ("successfulJobsHistoryLimit", int("Finished jobs to keep.")),
                ("failedJobsHistoryLimit", int("Failed jobs to keep.")),
                ("jobTemplate", job),
            ])
        }
        _ => free("Specification."),
    }
}

fn open_obj(props: &[(&str, String)]) -> String {
    let mut p = Obj::new();
    for (k, v) in props {
        p = p.raw(k, v);
    }
    Obj::new()
        .s("type", "object")
        .b("x-kubernetes-preserve-unknown-fields", true)
        .raw("properties", &p.finish())
        .finish()
}

fn schema_name(k: Kind) -> String {
    let pkg = match k.group() {
        "" => "core".to_string(),
        g => g.split('.').next().unwrap_or(g).to_string(),
    };
    format!("io.k8s.api.{pkg}.v1.{}", k.name())
}

fn gvk(k: Kind) -> String {
    format!(
        "[{}]",
        Obj::new()
            .s("group", k.group())
            .s("version", "v1")
            .s("kind", k.name())
            .finish()
    )
}

fn kind_schema(k: Kind) -> String {
    let desc = format!("{} (agent-kernel).", k.name());
    let mut props = vec![
        ("apiVersion", s("API version.")),
        ("kind", s("Kind.")),
        (
            "metadata",
            reference("io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta"),
        ),
    ];
    match k {
        Kind::ConfigMap => {
            props.push(("data", map("Keys and values.")));
            props.push(("binaryData", map("Base64 values.")));
            props.push(("immutable", boolean("Reject changes.")));
        }
        Kind::Secret => {
            props.push(("data", map("Base64-encoded values.")));
            props.push(("stringData", map("Plain values, encoded on write.")));
            props.push(("type", s("Secret type.")));
            props.push(("immutable", boolean("Reject changes.")));
        }
        Kind::Role | Kind::ClusterRole => {
            props.push((
                "rules",
                atomic_list(
                    "Policy rules.",
                    free("verbs, apiGroups, resources, resourceNames."),
                ),
            ));
            props.push(("aggregationRule", free("Not supported.")));
        }
        Kind::RoleBinding | Kind::ClusterRoleBinding => {
            props.push(("roleRef", free("{kind, name}")));
            props.push((
                "subjects",
                atomic_list(
                    "User, Group or ServiceAccount subjects.",
                    free("A subject."),
                ),
            ));
        }
        Kind::PriorityClass => {
            props.push((
                "value",
                int("Priority of pods that use this class (at most 1000000000 for user classes)."),
            ));
            props.push((
                "globalDefault",
                boolean("Use this class for pods that name none (only one may be default)."),
            ));
            props.push((
                "preemptionPolicy",
                s("PreemptLowerPriority (default) or Never."),
            ));
            props.push(("description", s("What the class is for.")));
        }
        Kind::StorageClass => {
            props.push(("provisioner", s("ak.agent/akd for dynamic volumes.")));
            props.push(("reclaimPolicy", s("Delete or Retain.")));
            props.push(("volumeBindingMode", s("Immediate or WaitForFirstConsumer.")));
            props.push(("allowVolumeExpansion", boolean("Volumes can grow.")));
            props.push(("parameters", map("Ignored.")));
        }
        Kind::Event => {
            for f in [
                "reason",
                "message",
                "type",
                "firstTimestamp",
                "lastTimestamp",
                "reportingComponent",
                "reportingInstance",
            ] {
                props.push((f, s("Event field.")));
            }
            props.push(("involvedObject", free("The object the event is about.")));
            props.push(("source", free("Who reported it.")));
            props.push(("count", int("How many times.")));
        }
        Kind::EventV1 => {
            for f in [
                "eventTime",
                "reportingController",
                "reportingInstance",
                "action",
                "reason",
                "note",
                "type",
            ] {
                props.push((f, s("Event field.")));
            }
            props.push(("regarding", free("The object the event is about.")));
            props.push((
                "series",
                free("{count, lastObservedTime} for repeated events."),
            ));
        }
        Kind::Lease => {
            props.push((
                "spec",
                free("holderIdentity, leaseDurationSeconds, renewTime."),
            ));
        }
        Kind::ServiceAccount => {
            props.push((
                "secrets",
                atomic_list("Not used.", free("A secret reference.")),
            ));
            props.push((
                "automountServiceAccountToken",
                boolean("Not used: agents use the api tool."),
            ));
        }
        _ => {
            props.push(("spec", spec_for(k)));
        }
    }
    props.push(("status", free("Status, set by the control plane.")));
    let mut p = Obj::new();
    for (key, v) in &props {
        p = p.raw(key, v);
    }
    Obj::new()
        .s("type", "object")
        .s("description", &desc)
        .raw("properties", &p.finish())
        .raw("x-kubernetes-group-version-kind", &gvk(k))
        .finish()
}

fn op(k: Kind, action: &str, params: bool) -> String {
    let mut o = Obj::new()
        .s("operationId", &format!("{action}{}", k.name()))
        .s("x-kubernetes-action", action)
        .raw(
            "x-kubernetes-group-version-kind",
            &Obj::new()
                .s("group", k.group())
                .s("version", "v1")
                .s("kind", k.name())
                .finish(),
        )
        .raw(
            "responses",
            &format!(
                r##"{{"200":{{"description":"OK","content":{{"application/json":{{"schema":{{"$ref":"#/components/schemas/{}"}}}}}}}}}}"##,
                schema_name(k)
            ),
        );
    if action == "patch" {
        // kubectl 看这里的 content type 决定能不能用 strategic merge patch
        let body = r#"{"schema":{"type":"object"}}"#;
        o = o.raw(
            "requestBody",
            &format!(
                r#"{{"required":true,"content":{{"application/json-patch+json":{body},"application/merge-patch+json":{body},"application/strategic-merge-patch+json":{body},"application/apply-patch+yaml":{body}}}}}"#
            ),
        );
    }
    if params {
        o = o.raw(
            "parameters",
            r#"[{"name":"fieldValidation","in":"query","schema":{"type":"string","uniqueItems":true},"description":"Ignore, Warn or Strict: what to do with unknown fields."},{"name":"fieldManager","in":"query","schema":{"type":"string","uniqueItems":true}},{"name":"dryRun","in":"query","schema":{"type":"string","uniqueItems":true}}]"#,
        );
    }
    o.finish()
}

/// authentication.k8s.io/v1：TokenReview 和 SelfSubjectReview（只能 create）。
fn authentication_doc() -> String {
    let review = |kind: &str, spec: &str| {
        Obj::new()
            .s("type", "object")
            .s("description", &format!("{kind}: authentication.k8s.io/v1"))
            .raw(
                "properties",
                &Obj::new()
                    .raw("apiVersion", &s("authentication.k8s.io/v1"))
                    .raw("kind", &s(kind))
                    .raw("metadata", r##"{"allOf":[{"$ref":"#/components/schemas/io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta"}]}"##)
                    .raw("spec", spec)
                    .raw("status", &free("Set by the server."))
                    .finish(),
            )
            .raw(
                "x-kubernetes-group-version-kind",
                &format!(r#"[{{"group":"authentication.k8s.io","version":"v1","kind":"{kind}"}}]"#),
            )
            .finish()
    };
    let token_spec = obj(
        "What to review.",
        &[
            ("token", s("The bearer token.")),
            (
                "audiences",
                atomic_list(
                    "Audiences the token must be valid for (empty: the API server).",
                    s("An audience."),
                ),
            ),
        ],
    );
    let post = |kind: &str| {
        format!(
            r##"{{"post":{{"operationId":"create{kind}","x-kubernetes-action":"post","x-kubernetes-group-version-kind":{{"group":"authentication.k8s.io","version":"v1","kind":"{kind}"}},"parameters":[{{"name":"fieldValidation","in":"query","schema":{{"type":"string","uniqueItems":true}}}},{{"name":"dryRun","in":"query","schema":{{"type":"string","uniqueItems":true}}}}],"responses":{{"201":{{"description":"Created","content":{{"application/json":{{"schema":{{"$ref":"#/components/schemas/io.k8s.api.authentication.v1.{kind}"}}}}}}}}}}}}}}"##
        )
    };
    Obj::new()
        .s("openapi", "3.0.0")
        .raw(
            "info",
            r#"{"title":"agent-kernel","version":"v1.30.0-agent-kernel"}"#,
        )
        .raw(
            "paths",
            &Obj::new()
                .raw(
                    "/apis/authentication.k8s.io/v1/tokenreviews",
                    &post("TokenReview"),
                )
                .raw(
                    "/apis/authentication.k8s.io/v1/selfsubjectreviews",
                    &post("SelfSubjectReview"),
                )
                .finish(),
        )
        .raw(
            "components",
            &Obj::new()
                .raw(
                    "schemas",
                    &Obj::new()
                        .raw(
                            "io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta",
                            &object_meta(),
                        )
                        .raw(
                            "io.k8s.api.authentication.v1.TokenReview",
                            &review("TokenReview", &token_spec),
                        )
                        .raw(
                            "io.k8s.api.authentication.v1.SelfSubjectReview",
                            &review("SelfSubjectReview", &free("Empty.")),
                        )
                        .finish(),
                )
                .finish(),
        )
        .finish()
}

/// `/openapi/v3/{api/v1|apis/g/v1}` 的文档；没有这个组版本时返回 None。
pub fn group_doc(gv: &str) -> Option<String> {
    if gv == "authentication.k8s.io/v1" {
        return Some(authentication_doc());
    }
    let kinds: Vec<Kind> = Kind::ALL
        .iter()
        .copied()
        .filter(|k| k.api() == gv)
        .collect();
    if kinds.is_empty() {
        return None;
    }
    let base = if gv == "v1" {
        "/api/v1".to_string()
    } else {
        format!("/apis/{gv}")
    };
    let mut paths = Obj::new();
    let mut schemas = Obj::new()
        .raw(
            "io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta",
            &object_meta(),
        )
        .raw("io.ak.agent.v1.PodSpec", &pod_spec());
    for k in kinds {
        let coll = if k.namespaced() {
            format!("{base}/namespaces/{{namespace}}/{}", k.plural())
        } else {
            format!("{base}/{}", k.plural())
        };
        let w = k.writable();
        let mut c = Obj::new().raw("get", &op(k, "list", false));
        if w {
            c = c.raw("post", &op(k, "post", true));
        }
        paths = paths.raw(&coll, &c.finish());
        let mut one = Obj::new().raw("get", &op(k, "get", false));
        if w {
            one = one
                .raw("put", &op(k, "put", true))
                .raw("patch", &op(k, "patch", true))
                .raw("delete", &op(k, "delete", false));
        }
        paths = paths.raw(&format!("{coll}/{{name}}"), &one.finish());
        schemas = schemas.raw(&schema_name(k), &kind_schema(k));
    }
    Some(
        Obj::new()
            .s("openapi", "3.0.0")
            .raw(
                "info",
                r#"{"title":"agent-kernel","version":"v1.30.0-agent-kernel"}"#,
            )
            .raw("paths", &paths.finish())
            .raw(
                "components",
                &Obj::new().raw("schemas", &schemas.finish()).finish(),
            )
            .finish(),
    )
}

/// 所有组版本（`/openapi/v3`）。
pub fn index() -> String {
    let mut gvs: Vec<&'static str> = Kind::ALL.iter().map(|k| k.api()).collect();
    gvs.push("authentication.k8s.io/v1");
    gvs.sort();
    gvs.dedup();
    let mut p = Obj::new();
    for gv in gvs {
        let path = if gv == "v1" {
            "api/v1".to_string()
        } else {
            format!("apis/{gv}")
        };
        let hash = group_doc(gv).map(|d| crate::json::fnv(&d)).unwrap_or(0);
        p = p.raw(
            &path,
            &Obj::new()
                .s(
                    "serverRelativeURL",
                    &format!("/openapi/v3/{path}?hash={hash:016X}"),
                )
                .finish(),
        );
    }
    Obj::new().raw("paths", &p.finish()).finish()
}

/// 路由：`/openapi/v3[/...]`。
pub fn serve(path: &str) -> Option<String> {
    let p = path.trim_end_matches('/');
    if p == "/openapi/v3" {
        return Some(index());
    }
    let rest = p.strip_prefix("/openapi/v3/")?;
    let gv = if rest == "api/v1" {
        "v1".to_string()
    } else {
        rest.strip_prefix("apis/")?.to_string()
    };
    group_doc(&gv)
}

/// 顶层字段（`fieldValidation=Strict` 时检查未知字段用）。
pub fn known_top_level(k: Kind) -> Vec<String> {
    let doc = kind_schema(k);
    crate::json::Json::parse(&doc)
        .ok()
        .and_then(|j| match j.get("properties") {
            Some(crate::json::Json::Obj(m)) => Some(m.iter().map(|(k, _)| k.clone()).collect()),
            _ => None,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Json;

    #[test]
    fn docs_parse_and_declare_field_validation() {
        let idx = Json::parse(&index()).unwrap();
        let api = idx
            .at(&["paths", "api/v1", "serverRelativeURL"])
            .and_then(Json::str)
            .unwrap();
        assert!(api.starts_with("/openapi/v3/api/v1?hash="));
        let doc = Json::parse(&serve("/openapi/v3/api/v1").unwrap()).unwrap();
        let patch = doc
            .at(&[
                "paths",
                "/api/v1/namespaces/{namespace}/pods/{name}",
                "patch",
            ])
            .unwrap();
        assert!(patch.to_string().contains("fieldValidation"));
        assert!(doc
            .at(&[
                "components",
                "schemas",
                "io.ak.agent.v1.PodSpec",
                "properties",
                "caps"
            ])
            .is_some());
        for gv in [
            "apps/v1",
            "batch/v1",
            "rbac.authorization.k8s.io/v1",
            "storage.k8s.io/v1",
        ] {
            assert!(Json::parse(&group_doc(gv).unwrap()).is_ok(), "{gv}");
        }
        assert!(known_top_level(Kind::ConfigMap).contains(&"data".to_string()));
    }
}
