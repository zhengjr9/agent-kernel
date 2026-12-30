//! kubectl 的 protobuf 请求体 → JSON。
//!
//! kubectl 的 typed 命令（`create serviceaccount`、`create token`、`create rolebinding`、
//! `create configmap` 等）用 protobuf 发请求体（`k8s\0` 信封 + runtime.Unknown）。这里只解码
//! 这些命令会发的几种对象，按 k8s 的 .proto 字段号转成 JSON，后面的处理和 JSON 请求完全一样。
//! 其他类型仍然返回 415，让用户改用 `apply`。
use crate::json::{self, Json};

#[derive(Debug, Clone, Copy)]
enum V<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

fn fields(mut b: &[u8]) -> Result<Vec<(u64, V<'_>)>, String> {
    fn varint(b: &mut &[u8]) -> Result<u64, String> {
        let mut v = 0u64;
        for i in 0..10 {
            let (&c, rest) = b.split_first().ok_or("truncated protobuf")?;
            *b = rest;
            v |= ((c & 0x7f) as u64) << (7 * i);
            if c & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("bad varint".into())
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        let key = varint(&mut b)?;
        match key & 7 {
            0 => out.push((key >> 3, V::Int(varint(&mut b)?))),
            1 => b = b.get(8..).ok_or("truncated protobuf")?,
            5 => b = b.get(4..).ok_or("truncated protobuf")?,
            2 => {
                let n = varint(&mut b)? as usize;
                let v = b.get(..n).ok_or("truncated protobuf")?;
                out.push((key >> 3, V::Bytes(v)));
                b = &b[n..];
            }
            w => return Err(format!("unsupported protobuf wire type {w}")),
        }
    }
    Ok(out)
}

/// 字段的解码方式。
#[derive(Clone, Copy)]
enum F {
    Str,
    Int,
    Bool,
    RepStr,
    MapStr,
    /// map<string, bytes>，值转成 base64（Secret.data）
    MapB64,
    /// bytes，转成 base64（CertificateSigningRequest.spec.request）
    B64,
    /// map<string, Quantity>（Quantity 是只有一个 string 字段的消息），值转成字符串（ResourceQuota.spec.hard）
    MapQty,
    Msg(&'static [(u64, &'static str, F)]),
    RepMsg(&'static [(u64, &'static str, F)]),
    /// 内嵌的消息，JSON 里字段直接放在外层（Go 的 `json:",inline"`，比如 IngressRule.ingressRuleValue）
    Inline(&'static [(u64, &'static str, F)]),
    /// resource.Quantity（只有一个 string 字段的消息），转成字符串
    Qty,
}

type Schema = &'static [(u64, &'static str, F)];

const META: Schema = &[
    (1, "name", F::Str),
    (2, "generateName", F::Str),
    (3, "namespace", F::Str),
    (11, "labels", F::MapStr),
    (12, "annotations", F::MapStr),
];
const SUBJECT: Schema = &[
    (1, "kind", F::Str),
    (2, "apiGroup", F::Str),
    (3, "name", F::Str),
    (4, "namespace", F::Str),
];
const ROLE_REF: Schema = &[
    (1, "apiGroup", F::Str),
    (2, "kind", F::Str),
    (3, "name", F::Str),
];
const RULE: Schema = &[
    (1, "verbs", F::RepStr),
    (2, "apiGroups", F::RepStr),
    (3, "resources", F::RepStr),
    (4, "resourceNames", F::RepStr),
    (5, "nonResourceURLs", F::RepStr),
];
const BOUND_REF: Schema = &[
    (1, "kind", F::Str),
    (2, "apiVersion", F::Str),
    (3, "name", F::Str),
    (4, "uid", F::Str),
];
const TOKEN_SPEC: Schema = &[
    (1, "audiences", F::RepStr),
    (3, "boundObjectRef", F::Msg(BOUND_REF)),
    (4, "expirationSeconds", F::Int),
];

const INT_OR_STR: Schema = &[
    (1, "type", F::Int),
    (2, "intVal", F::Int),
    (3, "strVal", F::Str),
];
const SERVICE_PORT: Schema = &[
    (1, "name", F::Str),
    (2, "protocol", F::Str),
    (3, "port", F::Int),
    (4, "targetPort", F::Msg(INT_OR_STR)),
    (5, "nodePort", F::Int),
];
const SERVICE_SPEC: Schema = &[
    (1, "ports", F::RepMsg(SERVICE_PORT)),
    (2, "selector", F::MapStr),
    (3, "clusterIP", F::Str),
    (4, "type", F::Str),
    (10, "externalName", F::Str),
];

const SERVICE_BACKEND_PORT: Schema = &[(1, "name", F::Str), (2, "number", F::Int)];
const INGRESS_BACKEND: Schema = &[(
    4,
    "service",
    F::Msg(&[
        (1, "name", F::Str),
        (2, "port", F::Msg(SERVICE_BACKEND_PORT)),
    ]),
)];
const INGRESS_PATH: Schema = &[
    (1, "path", F::Str),
    (2, "backend", F::Msg(INGRESS_BACKEND)),
    (3, "pathType", F::Str),
];
const INGRESS_RULE: Schema = &[
    (1, "host", F::Str),
    (
        2,
        "ingressRuleValue",
        F::Inline(&[(1, "http", F::Msg(&[(1, "paths", F::RepMsg(INGRESS_PATH))]))]),
    ),
];
const INGRESS_SPEC: Schema = &[
    (1, "defaultBackend", F::Msg(INGRESS_BACKEND)),
    (
        2,
        "tls",
        F::RepMsg(&[(1, "hosts", F::RepStr), (2, "secretName", F::Str)]),
    ),
    (3, "rules", F::RepMsg(INGRESS_RULE)),
    (4, "ingressClassName", F::Str),
];

const LABEL_SELECTOR: Schema = &[
    (1, "matchLabels", F::MapStr),
    (
        2,
        "matchExpressions",
        F::RepMsg(&[
            (1, "key", F::Str),
            (2, "operator", F::Str),
            (3, "values", F::RepStr),
        ]),
    ),
];

// ---- 工作负载（`kubectl create deployment|job|cronjob --image` 发 protobuf）：Pod 模板里常见的字段
const ENV_VAR: Schema = &[(1, "name", F::Str), (2, "value", F::Str)];
const CONTAINER_PORT: Schema = &[
    (1, "name", F::Str),
    (2, "hostPort", F::Int),
    (3, "containerPort", F::Int),
    (4, "protocol", F::Str),
];
const RESOURCES: Schema = &[(1, "limits", F::MapQty), (2, "requests", F::MapQty)];
const VOLUME_MOUNT: Schema = &[
    (1, "name", F::Str),
    (2, "readOnly", F::Bool),
    (3, "mountPath", F::Str),
    (4, "subPath", F::Str),
];
const CONTAINER: Schema = &[
    (1, "name", F::Str),
    (2, "image", F::Str),
    (3, "command", F::RepStr),
    (4, "args", F::RepStr),
    (5, "workingDir", F::Str),
    (6, "ports", F::RepMsg(CONTAINER_PORT)),
    (7, "env", F::RepMsg(ENV_VAR)),
    (8, "resources", F::Msg(RESOURCES)),
    (9, "volumeMounts", F::RepMsg(VOLUME_MOUNT)),
    (14, "imagePullPolicy", F::Str),
    (16, "stdin", F::Bool),
    (18, "tty", F::Bool),
];
const POD_SPEC: Schema = &[
    (2, "containers", F::RepMsg(CONTAINER)),
    (3, "restartPolicy", F::Str),
    (4, "terminationGracePeriodSeconds", F::Int),
    (7, "nodeSelector", F::MapStr),
    (8, "serviceAccountName", F::Str),
    (10, "nodeName", F::Str),
    (15, "imagePullSecrets", F::RepMsg(&[(1, "name", F::Str)])),
    (21, "automountServiceAccountToken", F::Bool),
    (24, "priorityClassName", F::Str),
];
const POD_TEMPLATE: Schema = &[(1, "metadata", F::Msg(META)), (2, "spec", F::Msg(POD_SPEC))];
const JOB_SPEC: Schema = &[
    (1, "parallelism", F::Int),
    (2, "completions", F::Int),
    (3, "activeDeadlineSeconds", F::Int),
    (4, "selector", F::Msg(LABEL_SELECTOR)),
    (6, "template", F::Msg(POD_TEMPLATE)),
    (7, "backoffLimit", F::Int),
    (8, "ttlSecondsAfterFinished", F::Int),
];

/// metav1.DeleteOptions（DELETE 的请求体、Eviction 的 deleteOptions）
// autoscaling/v2 的 HorizontalPodAutoscaler（`kubectl autoscale` 发的）
const HPA_TARGET: Schema = &[
    (1, "type", F::Str),
    (2, "value", F::Qty),
    (3, "averageValue", F::Qty),
    (4, "averageUtilization", F::Int),
];
const HPA_METRIC_ID: Schema = &[(1, "name", F::Str), (2, "selector", F::Msg(LABEL_SELECTOR))];
const HPA_POLICY: Schema = &[
    (1, "type", F::Str),
    (2, "value", F::Int),
    (3, "periodSeconds", F::Int),
];
const HPA_RULES: Schema = &[
    (1, "selectPolicy", F::Str),
    (2, "policies", F::RepMsg(HPA_POLICY)),
    (3, "stabilizationWindowSeconds", F::Int),
];
const XREF: Schema = &[
    (1, "kind", F::Str),
    (2, "name", F::Str),
    (3, "apiVersion", F::Str),
];
const HPA_METRIC: Schema = &[
    (1, "type", F::Str),
    (
        2,
        "object",
        F::Msg(&[
            (1, "describedObject", F::Msg(XREF)),
            (2, "target", F::Msg(HPA_TARGET)),
            (3, "metric", F::Msg(HPA_METRIC_ID)),
        ]),
    ),
    (
        3,
        "pods",
        F::Msg(&[
            (1, "metric", F::Msg(HPA_METRIC_ID)),
            (2, "target", F::Msg(HPA_TARGET)),
        ]),
    ),
    (
        4,
        "resource",
        F::Msg(&[(1, "name", F::Str), (2, "target", F::Msg(HPA_TARGET))]),
    ),
    (
        5,
        "external",
        F::Msg(&[
            (1, "metric", F::Msg(HPA_METRIC_ID)),
            (2, "target", F::Msg(HPA_TARGET)),
        ]),
    ),
    (
        7,
        "containerResource",
        F::Msg(&[
            (1, "name", F::Str),
            (2, "target", F::Msg(HPA_TARGET)),
            (3, "container", F::Str),
        ]),
    ),
];
const HPA_SPEC: Schema = &[
    (1, "scaleTargetRef", F::Msg(XREF)),
    (2, "minReplicas", F::Int),
    (3, "maxReplicas", F::Int),
    (4, "metrics", F::RepMsg(HPA_METRIC)),
    (
        5,
        "behavior",
        F::Msg(&[
            (1, "scaleUp", F::Msg(HPA_RULES)),
            (2, "scaleDown", F::Msg(HPA_RULES)),
        ]),
    ),
];
const DELETE_OPTIONS: Schema = &[
    (1, "gracePeriodSeconds", F::Int),
    (
        2,
        "preconditions",
        F::Msg(&[(1, "uid", F::Str), (2, "resourceVersion", F::Str)]),
    ),
    (3, "orphanDependents", F::Bool),
    (4, "propagationPolicy", F::Str),
    (5, "dryRun", F::RepStr),
];

fn schema(kind: &str) -> Option<Schema> {
    Some(match kind {
        "DeleteOptions" => DELETE_OPTIONS,
        "Eviction" => &[
            (1, "metadata", F::Msg(META)),
            (2, "deleteOptions", F::Msg(DELETE_OPTIONS)),
        ],
        "CertificateSigningRequest" => &[
            (1, "metadata", F::Msg(META)),
            (
                2,
                "spec",
                F::Msg(&[
                    (1, "request", F::B64),
                    (2, "username", F::Str),
                    (4, "groups", F::RepStr),
                    (5, "usages", F::RepStr),
                    (7, "signerName", F::Str),
                    (8, "expirationSeconds", F::Int),
                ]),
            ),
            (
                3,
                "status",
                F::Msg(&[
                    (
                        1,
                        "conditions",
                        F::RepMsg(&[
                            (1, "type", F::Str),
                            (2, "reason", F::Str),
                            (3, "message", F::Str),
                            (6, "status", F::Str),
                        ]),
                    ),
                    (2, "certificate", F::B64),
                ]),
            ),
        ],
        "PodDisruptionBudget" => &[
            (1, "metadata", F::Msg(META)),
            (
                2,
                "spec",
                F::Msg(&[
                    (1, "minAvailable", F::Msg(INT_OR_STR)),
                    (2, "selector", F::Msg(LABEL_SELECTOR)),
                    (3, "maxUnavailable", F::Msg(INT_OR_STR)),
                    (4, "unhealthyPodEvictionPolicy", F::Str),
                ]),
            ),
        ],
        "ServiceAccount" | "Namespace" => &[(1, "metadata", F::Msg(META))],
        "ResourceQuota" => &[
            (1, "metadata", F::Msg(META)),
            (2, "spec", F::Msg(&[(1, "hard", F::MapQty)])),
        ],
        "TokenRequest" => &[
            (1, "metadata", F::Msg(META)),
            (2, "spec", F::Msg(TOKEN_SPEC)),
        ],
        "RoleBinding" | "ClusterRoleBinding" => &[
            (1, "metadata", F::Msg(META)),
            (2, "subjects", F::RepMsg(SUBJECT)),
            (3, "roleRef", F::Msg(ROLE_REF)),
        ],
        "Role" | "ClusterRole" => &[(1, "metadata", F::Msg(META)), (2, "rules", F::RepMsg(RULE))],
        "ConfigMap" => &[
            (1, "metadata", F::Msg(META)),
            (2, "data", F::MapStr),
            (4, "immutable", F::Bool),
        ],
        "Secret" => &[
            (1, "metadata", F::Msg(META)),
            (2, "data", F::MapB64),
            (3, "type", F::Str),
            (4, "stringData", F::MapStr),
            (5, "immutable", F::Bool),
        ],
        "Service" => &[
            (1, "metadata", F::Msg(META)),
            (2, "spec", F::Msg(SERVICE_SPEC)),
        ],
        "Ingress" => &[
            (1, "metadata", F::Msg(META)),
            (2, "spec", F::Msg(INGRESS_SPEC)),
        ],
        "Deployment" => &[
            (1, "metadata", F::Msg(META)),
            (
                2,
                "spec",
                F::Msg(&[
                    (1, "replicas", F::Int),
                    (2, "selector", F::Msg(LABEL_SELECTOR)),
                    (3, "template", F::Msg(POD_TEMPLATE)),
                    (5, "minReadySeconds", F::Int),
                    (6, "revisionHistoryLimit", F::Int),
                    (7, "paused", F::Bool),
                    (9, "progressDeadlineSeconds", F::Int),
                ]),
            ),
        ],
        "Job" => &[(1, "metadata", F::Msg(META)), (2, "spec", F::Msg(JOB_SPEC))],
        "CronJob" => &[
            (1, "metadata", F::Msg(META)),
            (
                2,
                "spec",
                F::Msg(&[
                    (1, "schedule", F::Str),
                    (3, "concurrencyPolicy", F::Str),
                    (4, "suspend", F::Bool),
                    (
                        5,
                        "jobTemplate",
                        F::Msg(&[(1, "metadata", F::Msg(META)), (2, "spec", F::Msg(JOB_SPEC))]),
                    ),
                    (6, "successfulJobsHistoryLimit", F::Int),
                    (7, "failedJobsHistoryLimit", F::Int),
                    (8, "timeZone", F::Str),
                ]),
            ),
        ],
        "Pod" => &[(1, "metadata", F::Msg(META)), (2, "spec", F::Msg(POD_SPEC))],
        "HorizontalPodAutoscaler" => {
            &[(1, "metadata", F::Msg(META)), (2, "spec", F::Msg(HPA_SPEC))]
        }
        _ => return None,
    })
}

fn text(v: V<'_>) -> Result<String, String> {
    match v {
        V::Bytes(b) => {
            String::from_utf8(b.to_vec()).map_err(|_| "protobuf string is not UTF-8".into())
        }
        V::Int(_) => Err("expected a string in protobuf".into()),
    }
}

fn bytes(v: V<'_>) -> Result<&[u8], String> {
    match v {
        V::Bytes(b) => Ok(b),
        V::Int(_) => Err("expected bytes in protobuf".into()),
    }
}

fn map_entry(v: V<'_>) -> Result<(String, &[u8]), String> {
    let mut k = String::new();
    let mut val: &[u8] = &[];
    for (n, x) in fields(bytes(v)?)? {
        match n {
            1 => k = text(x)?,
            2 => val = bytes(x)?,
            _ => {}
        }
    }
    Ok((k, val))
}

fn decode(b: &[u8], s: Schema) -> Result<Json, String> {
    let fs = fields(b)?;
    let mut out: Vec<(String, Json)> = Vec::new();
    for &(num, name, f) in s {
        let vals: Vec<V> = fs
            .iter()
            .filter(|(n, _)| *n == num)
            .map(|(_, v)| *v)
            .collect();
        if vals.is_empty() {
            continue;
        }
        let last = *vals.last().unwrap();
        let j = match f {
            // k8s 的 protobuf 会把空字符串也编码进去；空值等于没写
            F::Str => match text(last)? {
                t if t.is_empty() => continue,
                t => Json::Str(t),
            },
            F::Int => match last {
                V::Int(i) => Json::Num(i as f64),
                V::Bytes(_) => return Err(format!("{name}: expected an integer")),
            },
            F::Bool => Json::Bool(matches!(last, V::Int(i) if i != 0)),
            F::RepStr => Json::Arr(
                vals.into_iter()
                    .map(|v| text(v).map(Json::Str))
                    .collect::<Result<_, _>>()?,
            ),
            F::MapStr => Json::Obj(
                vals.into_iter()
                    .map(|v| {
                        let (k, val) = map_entry(v)?;
                        Ok((k, Json::Str(String::from_utf8_lossy(val).into_owned())))
                    })
                    .collect::<Result<_, String>>()?,
            ),
            F::B64 => Json::Str(json::b64_encode(bytes(last)?)),
            F::MapB64 => Json::Obj(
                vals.into_iter()
                    .map(|v| {
                        let (k, val) = map_entry(v)?;
                        Ok((k, Json::Str(json::b64_encode(val))))
                    })
                    .collect::<Result<_, String>>()?,
            ),
            F::MapQty => Json::Obj(
                vals.into_iter()
                    .map(|v| {
                        let (k, val) = map_entry(v)?;
                        let q = fields(val)?
                            .into_iter()
                            .find(|(n, _)| *n == 1)
                            .and_then(|(_, v)| match v {
                                V::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
                                _ => None,
                            })
                            .unwrap_or_default();
                        Ok((k, Json::Str(q)))
                    })
                    .collect::<Result<_, String>>()?,
            ),
            F::Qty => match fields(bytes(last)?)?
                .into_iter()
                .find(|(n, _)| *n == 1)
                .map(|(_, v)| text(v))
                .transpose()?
            {
                Some(q) if !q.is_empty() => Json::Str(q),
                _ => continue,
            },
            F::Msg(sub) => decode(bytes(last)?, sub)?,
            F::Inline(sub) => {
                if let Json::Obj(inner) = decode(bytes(last)?, sub)? {
                    out.extend(inner);
                }
                continue;
            }
            F::RepMsg(sub) => Json::Arr(
                vals.into_iter()
                    .map(|v| decode(bytes(v)?, sub))
                    .collect::<Result<_, _>>()?,
            ),
        };
        out.push((name.to_string(), j));
    }
    Ok(Json::Obj(out))
}

/// 解开 `k8s\0` 信封，返回 (kind, 原始对象字节)。
pub fn envelope(body: &[u8]) -> Result<(String, String, &[u8]), String> {
    let rest = body
        .strip_prefix(b"k8s\0")
        .ok_or("protobuf body without the k8s envelope")?;
    let (mut api_version, mut kind, mut raw) = (String::new(), String::new(), &[][..]);
    for (n, v) in fields(rest)? {
        match n {
            1 => {
                for (m, x) in fields(bytes(v)?)? {
                    match m {
                        1 => api_version = text(x)?,
                        2 => kind = text(x)?,
                        _ => {}
                    }
                }
            }
            2 => raw = bytes(v)?,
            _ => {}
        }
    }
    Ok((api_version, kind, raw))
}

/// protobuf 请求体转成 JSON 文本；不认识的类型返回 None。
/// 请求体里的 kind（TypeMeta），解不出来时 None。
pub fn kind_of(body: &[u8]) -> Option<String> {
    envelope(body).ok().map(|(_, k, _)| k)
}

pub fn to_json(body: &[u8]) -> Option<Result<String, String>> {
    let (api_version, kind, raw) = match envelope(body) {
        Ok(e) => e,
        Err(e) => return Some(Err(e)),
    };
    let Some(s) = schema(&kind) else {
        // 这里没有手写的解码：按 Kubernetes 的消息表通用地解（pbx.rs），表里也没有时 None
        if !crate::pbx::known(&api_version, &kind) {
            return None;
        }
        return Some(crate::pbx::decode_envelope(body));
    };
    Some(decode(raw, s).map(|j| {
        let mut obj = vec![
            ("apiVersion".to_string(), Json::Str(api_version)),
            ("kind".to_string(), Json::Str(kind)),
        ];
        if let Json::Obj(rest) = j {
            obj.extend(rest);
        }
        Json::Obj(obj).to_string()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ld(field: u64, b: &[u8]) -> Vec<u8> {
        let mut v = vec![(field << 3 | 2) as u8];
        let mut n = b.len();
        loop {
            let c = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                v.push(c);
                break;
            }
            v.push(c | 0x80);
        }
        v.extend_from_slice(b);
        v
    }

    #[test]
    fn rolebinding_and_token_request() {
        let meta = ld(1, b"ci-view");
        let subj = [
            ld(1, b"ServiceAccount"),
            ld(3, b"ci-bot"),
            ld(4, b"default"),
        ]
        .concat();
        let rr = [
            ld(1, b"rbac.authorization.k8s.io"),
            ld(2, b"ClusterRole"),
            ld(3, b"view"),
        ]
        .concat();
        let obj = [ld(1, &meta), ld(2, &subj), ld(3, &rr)].concat();
        let tm = [
            ld(1, b"rbac.authorization.k8s.io/v1"),
            ld(2, b"RoleBinding"),
        ]
        .concat();
        let body = [b"k8s\0".to_vec(), ld(1, &tm), ld(2, &obj)].concat();
        let j = Json::parse(&to_json(&body).unwrap().unwrap()).unwrap();
        assert_eq!(j.at(&["roleRef", "name"]).and_then(Json::str), Some("view"));
        assert_eq!(
            j.at(&["metadata", "name"]).and_then(Json::str),
            Some("ci-view")
        );
        let s = &j.get("subjects").and_then(Json::arr).unwrap()[0];
        assert_eq!(s.get("namespace").and_then(Json::str), Some("default"));

        // TokenRequest：expirationSeconds 是 varint（字段 4）
        let spec = [ld(1, b"https://x"), vec![4 << 3, 0xd8, 0x04]].concat(); // 600
        let tm = [ld(1, b"authentication.k8s.io/v1"), ld(2, b"TokenRequest")].concat();
        let body = [b"k8s\0".to_vec(), ld(1, &tm), ld(2, &ld(2, &spec))].concat();
        let j = Json::parse(&to_json(&body).unwrap().unwrap()).unwrap();
        assert_eq!(
            j.at(&["spec", "expirationSeconds"]).and_then(Json::u64),
            Some(600)
        );

        // DeleteOptions（kubectl drain 的 DELETE、Eviction）：preconditions 和 dryRun
        let opts = [ld(2, &ld(1, b"u-1")), ld(4, b"Background"), ld(5, b"All")].concat();
        let tm = [ld(1, b"v1"), ld(2, b"DeleteOptions")].concat();
        let body = [b"k8s\0".to_vec(), ld(1, &tm), ld(2, &opts)].concat();
        let j = Json::parse(&to_json(&body).unwrap().unwrap()).unwrap();
        assert_eq!(
            j.at(&["preconditions", "uid"]).and_then(Json::str),
            Some("u-1")
        );
        assert_eq!(
            j.get("dryRun").map(|d| d.to_string()),
            Some(r#"["All"]"#.into())
        );
        let tm = [ld(1, b"policy/v1"), ld(2, b"Eviction")].concat();
        let ev = [ld(1, &ld(1, b"p")), ld(2, &opts)].concat();
        let body = [b"k8s\0".to_vec(), ld(1, &tm), ld(2, &ev)].concat();
        let j = Json::parse(&to_json(&body).unwrap().unwrap()).unwrap();
        assert_eq!(
            j.at(&["deleteOptions", "propagationPolicy"])
                .and_then(Json::str),
            Some("Background")
        );

        // Secret.data 是 bytes，转成 base64
        let entry = [ld(1, b"k"), ld(2, b"hi")].concat();
        let tm = [ld(1, b"v1"), ld(2, b"Secret")].concat();
        let body = [b"k8s\0".to_vec(), ld(1, &tm), ld(2, &ld(2, &entry))].concat();
        let j = Json::parse(&to_json(&body).unwrap().unwrap()).unwrap();
        assert_eq!(j.at(&["data", "k"]).and_then(Json::str), Some("aGk="));

        // 这里没有手写解码的内置类型按消息表解（pbx.rs）
        let tm = [ld(1, b"apps/v1"), ld(2, b"StatefulSet")].concat();
        let body = [b"k8s\0".to_vec(), ld(1, &tm), ld(2, &ld(1, &ld(1, b"db")))].concat();
        let j = Json::parse(&to_json(&body).unwrap().unwrap()).unwrap();
        assert_eq!(j.at(&["metadata", "name"]).and_then(Json::str), Some("db"));
        // 不认识的类型
        let tm = [ld(1, b"example.com/v1"), ld(2, b"Widget")].concat();
        let body = [b"k8s\0".to_vec(), ld(1, &tm), ld(2, b"")].concat();
        assert!(to_json(&body).is_none());

        // kubectl create deployment --image：Pod 模板里的容器（镜像、命令、空的 resources）
        let c = [
            ld(1, b"box"),
            ld(2, b"registry.local/box:1"),
            ld(3, b"sh"),
            ld(3, b"-c"),
            ld(3, b"echo hi"),
            ld(8, b""),
            ld(14, b"IfNotPresent"),
        ]
        .concat();
        let labels = ld(11, &[ld(1, b"app"), ld(2, b"web")].concat());
        let tpl = [ld(1, &labels), ld(2, &ld(2, &c))].concat();
        let spec = [
            vec![1 << 3, 2],
            ld(2, &ld(1, &[ld(1, b"app"), ld(2, b"web")].concat())),
            ld(3, &tpl),
        ]
        .concat();
        let tm = [ld(1, b"apps/v1"), ld(2, b"Deployment")].concat();
        let body = [
            b"k8s\0".to_vec(),
            ld(1, &tm),
            ld(2, &[ld(1, &ld(1, b"web")), ld(2, &spec)].concat()),
        ]
        .concat();
        let j = Json::parse(&to_json(&body).unwrap().unwrap()).unwrap();
        assert_eq!(j.at(&["spec", "replicas"]).and_then(Json::u64), Some(2));
        assert_eq!(
            j.at(&["spec", "selector", "matchLabels", "app"])
                .and_then(Json::str),
            Some("web")
        );
        let c = &j
            .at(&["spec", "template", "spec", "containers"])
            .and_then(Json::arr)
            .unwrap()[0];
        assert_eq!(
            c.get("image").and_then(Json::str),
            Some("registry.local/box:1")
        );
        assert_eq!(
            c.get("command").map(|x| x.to_string()),
            Some(r#"["sh","-c","echo hi"]"#.into())
        );
    }
}
