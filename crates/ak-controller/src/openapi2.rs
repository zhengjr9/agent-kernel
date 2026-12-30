//! OpenAPI v2（Swagger 2.0）文档：`GET /openapi/v2`。
//!
//! 由 OpenAPI v3 的各组版本文档（内置资源和 CRD 的，见 `openapi.rs`、`crd.rs`）合成一份：
//! `components.schemas` 变成 `definitions`（`$ref` 跟着改），`requestBody` 变成 `in: body` 的参数，
//! 响应的 `content` 变成 `schema`，查询参数的 `schema` 展开成 `type`；v2 没有的 `anyOf` / `oneOf` / `not`
//! 去掉（`x-kubernetes-int-or-string` 这类扩展留着），`nullable` 写成 `x-nullable`。
//!
//! 只有 JSON：只要 protobuf（`application/com.github.proto-openapi.spec.v2@v1.0+protobuf`）的请求回 406。
use crate::json::Json;
use crate::state::State;

const REF_V3: &str = "#/components/schemas/";
const REF_V2: &str = "#/definitions/";

fn schema(j: &Json) -> Json {
    match j {
        Json::Obj(m) => {
            let mut out = Vec::new();
            for (k, v) in m {
                match k.as_str() {
                    "anyOf" | "oneOf" | "not" => continue,
                    "nullable" => out.push(("x-nullable".to_string(), v.clone())),
                    "$ref" => out.push((
                        k.clone(),
                        match v {
                            Json::Str(r) => Json::Str(match r.strip_prefix(REF_V3) {
                                Some(n) => format!("{REF_V2}{n}"),
                                None => r.clone(),
                            }),
                            o => o.clone(),
                        },
                    )),
                    _ => out.push((k.clone(), schema(v))),
                }
            }
            Json::Obj(out)
        }
        Json::Arr(a) => Json::Arr(a.iter().map(schema).collect()),
        o => o.clone(),
    }
}

fn operation(op: &Json) -> Json {
    let Json::Obj(m) = op else {
        return op.clone();
    };
    let mut out = Vec::new();
    let mut params = Vec::new();
    let mut consumes = Vec::new();
    for (k, v) in m {
        match k.as_str() {
            "parameters" => {
                for p in v.arr().unwrap_or(&[]) {
                    let mut q: Vec<(String, Json)> = Vec::new();
                    for (pk, pv) in p.obj().unwrap_or(&[]) {
                        if pk == "schema" {
                            // 非 body 参数：schema 的内容直接放在参数上
                            for (sk, sv) in pv.obj().unwrap_or(&[]) {
                                q.push((sk.clone(), schema(sv)));
                            }
                        } else {
                            q.push((pk.clone(), pv.clone()));
                        }
                    }
                    params.push(Json::Obj(q));
                }
            }
            "requestBody" => {
                let content = v.get("content").and_then(Json::obj).unwrap_or(&[]);
                consumes.extend(content.iter().map(|(ct, _)| Json::Str(ct.clone())));
                let body_schema = content
                    .first()
                    .and_then(|(_, c)| c.get("schema"))
                    .map(schema)
                    .unwrap_or(Json::Obj(vec![("type".into(), Json::Str("object".into()))]));
                params.push(Json::Obj(vec![
                    ("name".into(), Json::Str("body".into())),
                    ("in".into(), Json::Str("body".into())),
                    (
                        "required".into(),
                        Json::Bool(v.get("required").and_then(Json::bool).unwrap_or(true)),
                    ),
                    ("schema".into(), body_schema),
                ]));
            }
            "responses" => {
                let mut rs = Vec::new();
                for (code, r) in v.obj().unwrap_or(&[]) {
                    let mut o = vec![(
                        "description".to_string(),
                        r.get("description")
                            .cloned()
                            .unwrap_or(Json::Str("OK".into())),
                    )];
                    if let Some(s) = r
                        .get("content")
                        .and_then(Json::obj)
                        .and_then(|c| c.first())
                        .and_then(|(_, c)| c.get("schema"))
                    {
                        o.push(("schema".into(), schema(s)));
                    }
                    rs.push((code.clone(), Json::Obj(o)));
                }
                out.push(("responses".into(), Json::Obj(rs)));
            }
            _ => out.push((k.clone(), v.clone())),
        }
    }
    if !consumes.is_empty() {
        out.push(("consumes".into(), Json::Arr(consumes)));
    }
    out.push((
        "produces".into(),
        Json::Arr(vec![
            Json::Str("application/json".into()),
            Json::Str("application/yaml".into()),
        ]),
    ));
    if !params.is_empty() {
        out.push(("parameters".into(), Json::Arr(params)));
    }
    Json::Obj(out)
}

/// 所有组版本合成的 v2 文档
pub fn document(s: &State) -> String {
    let index = crate::crd::openapi(s, "/openapi/v3")
        .and_then(|i| Json::parse(&i).ok())
        .unwrap_or(Json::Null);
    let mut paths: Vec<(String, Json)> = Vec::new();
    let mut defs: Vec<(String, Json)> = Vec::new();
    for (gv, _) in index.get("paths").and_then(Json::obj).unwrap_or(&[]) {
        let p = format!("/openapi/v3/{gv}");
        let Some(doc) = crate::crd::openapi(s, &p)
            .or_else(|| crate::openapi::serve(&p))
            .and_then(|d| Json::parse(&d).ok())
        else {
            continue;
        };
        for (path, item) in doc.get("paths").and_then(Json::obj).unwrap_or(&[]) {
            if paths.iter().any(|(p, _)| p == path) {
                continue;
            }
            let ops = item
                .obj()
                .unwrap_or(&[])
                .iter()
                .map(|(m, op)| (m.clone(), operation(op)))
                .collect();
            paths.push((path.clone(), Json::Obj(ops)));
        }
        for (name, sch) in doc
            .at(&["components", "schemas"])
            .and_then(Json::obj)
            .unwrap_or(&[])
        {
            if !defs.iter().any(|(n, _)| n == name) {
                defs.push((name.clone(), schema(sch)));
            }
        }
    }
    Json::Obj(vec![
        ("swagger".into(), Json::Str("2.0".into())),
        (
            "info".into(),
            Json::Obj(vec![
                ("title".into(), Json::Str("agent-kernel".into())),
                ("version".into(), Json::Str("v1.30.0-agent-kernel".into())),
            ]),
        ),
        ("paths".into(), Json::Obj(paths)),
        ("definitions".into(), Json::Obj(defs)),
    ])
    .to_string()
}

/// 客户端只接受 protobuf（老的 kubectl / client-go 的 OpenAPISchema）
pub fn wants_protobuf_only(accept: &str) -> bool {
    accept.contains("protobuf") && !accept.contains("json") && !accept.contains("*/*")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_v3_to_v2() {
        let s = State::default();
        let d = Json::parse(&document(&s)).unwrap();
        assert_eq!(d.get("swagger").and_then(Json::str), Some("2.0"));
        let defs = d.get("definitions").and_then(Json::obj).unwrap();
        assert!(defs.iter().any(|(n, _)| n.ends_with(".Deployment")));
        let text = d.to_string();
        assert!(!text.contains("#/components/schemas/"));
        assert!(!text.contains("\"requestBody\""));
        let patch = d
            .at(&[
                "paths",
                "/apis/apps/v1/namespaces/{namespace}/deployments/{name}",
                "patch",
            ])
            .unwrap();
        assert!(patch
            .get("consumes")
            .unwrap()
            .to_string()
            .contains("application/strategic-merge-patch+json"));
        assert!(patch
            .get("parameters")
            .unwrap()
            .to_string()
            .contains(r#""in":"body""#));
        assert!(wants_protobuf_only(
            "application/com.github.proto-openapi.spec.v2@v1.0+protobuf"
        ));
        assert!(!wants_protobuf_only("application/json"));
    }
}
