//! ServiceAccount：Pod 的身份。
//!
//! - 每个命名空间都隐含一个 `default` ServiceAccount；其他的用 `v1/ServiceAccount` 创建。
//! - Pod 的 `spec.serviceAccountName` 决定它的身份：用户名 `system:serviceaccount:<ns>:<名>`，
//!   组 `system:serviceaccounts`、`system:serviceaccounts:<ns>`、`system:authenticated`。
//!   RoleBinding / ClusterRoleBinding 的 subject 可以写 `{kind: ServiceAccount, name, namespace}`。
//! - Agent 在任务里用 `api` 工具（`caps: [api]`）以这个身份调用集群 API，RBAC 照常检查。
//! - `POST /api/v1/namespaces/{ns}/serviceaccounts/{名}/token`（TokenRequest）签发有期限的令牌，
//!   集群外的程序（比如 kubectl）可以拿它当 Bearer 令牌。令牌是 JWT（ES256，和 k8s 的格式一样：
//!   `iss`、`sub`、`aud`、`exp`、`kubernetes.io` 里的命名空间、ServiceAccount 和绑定的 Pod），签名密钥
//!   随状态持久化，所以控制面重启后旧令牌仍然有效；公钥在 `/openid/v1/jwks`，发现文档在
//!   `/.well-known/openid-configuration`，别的系统可以离线验证。ServiceAccount 删掉（或删了重建）、
//!   绑定的 Pod 删掉后，令牌立即失效。`aud` 里没有 API 服务器的受众时不能用来访问 API（TokenReview 可以按
//!   别的受众验证）。旧版本签发的 `aksa_` HMAC 令牌仍然认。
use crate::auth::User;
use crate::json::{self, Json, Obj};
use crate::k8s::{meta_json, rfc3339};
use crate::state::{unix_now, Meta, State};
use ring::hmac;
use ring::signature::{self, KeyPair};

/// 令牌的签发者和 API 服务器的受众（和 kubeadm 集群的默认值一样）
pub const ISSUER: &str = "https://kubernetes.default.svc.cluster.local";
pub const API_AUDIENCE: &str = "https://kubernetes.default.svc.cluster.local";

fn b64url(data: &[u8]) -> String {
    json::b64_encode(data)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut t = s.replace('-', "+").replace('_', "/");
    while t.len() % 4 != 0 {
        t.push('=');
    }
    json::b64_decode(&t)
}

/// ES256 签名密钥（PKCS#8）：第一次用时生成，随状态持久化。
pub fn ensure_jwt_key(s: &mut State) {
    if s.sa_jwt_key.is_empty() {
        let rng = ring::rand::SystemRandom::new();
        let k = signature::EcdsaKeyPair::generate_pkcs8(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .expect("generate ES256 key");
        s.sa_jwt_key = k.as_ref().to_vec();
    }
}

fn jwt_keypair(s: &State) -> Option<signature::EcdsaKeyPair> {
    signature::EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &s.sa_jwt_key,
        &ring::rand::SystemRandom::new(),
    )
    .ok()
}

fn kid(public: &[u8]) -> String {
    b64url(&ring::digest::digest(&ring::digest::SHA256, public).as_ref()[..12])
}

/// 签发 JWT 令牌，返回 (令牌, 过期时间)。`audiences` 为空时是 API 服务器；`pod` 是绑定的 Pod（名字, uid）。
pub fn issue_jwt(
    s: &mut State,
    ns: &str,
    name: &str,
    secs: u64,
    audiences: &[String],
    pod: Option<(String, String)>,
) -> Result<(String, u64), String> {
    let sa = lookup(s, ns, name).ok_or_else(|| format!("serviceaccounts \"{name}\" not found"))?;
    ensure_jwt_key(s);
    let kp = jwt_keypair(s).ok_or("service account signing key is unusable")?;
    let now = unix_now();
    let exp = now + secs.clamp(600, MAX_TOKEN_SECS);
    let aud: Vec<String> = if audiences.is_empty() {
        vec![API_AUDIENCE.to_string()]
    } else {
        audiences.to_vec()
    };
    let mut k8s = Obj::new().s("namespace", ns).raw(
        "serviceaccount",
        &Obj::new().s("name", name).s("uid", &sa.meta.uid).finish(),
    );
    if let Some((pn, pu)) = &pod {
        k8s = k8s.raw("pod", &Obj::new().s("name", pn).s("uid", pu).finish());
    }
    let header = Obj::new()
        .s("alg", "ES256")
        .s("kid", &kid(kp.public_key().as_ref()))
        .s("typ", "JWT")
        .finish();
    let claims = Obj::new()
        .raw("aud", &json::str_arr(&aud))
        .n("exp", exp)
        .n("iat", now)
        .n("nbf", now)
        .s("iss", ISSUER)
        .s("sub", &format!("system:serviceaccount:{ns}:{name}"))
        .raw("kubernetes.io", &k8s.finish())
        .finish();
    let signing_input = format!(
        "{}.{}",
        b64url(header.as_bytes()),
        b64url(claims.as_bytes())
    );
    let sig = kp
        .sign(&ring::rand::SystemRandom::new(), signing_input.as_bytes())
        .map_err(|_| "signing failed")?;
    Ok((format!("{signing_input}.{}", b64url(sig.as_ref())), exp))
}

/// 验证 JWT 令牌：签名、签发者、有效期、受众（`audiences` 里任意一个在 `aud` 里），ServiceAccount 和
/// 绑定的 Pod 还在。返回用户和令牌的受众。
pub fn verify_jwt(s: &State, token: &str, audiences: &[&str]) -> Option<(User, Vec<String>)> {
    let mut parts = token.split('.');
    let (h, c, sig) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || s.sa_jwt_key.is_empty() {
        return None;
    }
    let header = Json::parse(&String::from_utf8(b64url_decode(h)?).ok()?).ok()?;
    if header.get("alg").and_then(Json::str) != Some("ES256") {
        return None;
    }
    let kp = jwt_keypair(s)?;
    let public = signature::UnparsedPublicKey::new(
        &signature::ECDSA_P256_SHA256_FIXED,
        kp.public_key().as_ref(),
    );
    public
        .verify(format!("{h}.{c}").as_bytes(), &b64url_decode(sig)?)
        .ok()?;
    let claims = Json::parse(&String::from_utf8(b64url_decode(c)?).ok()?).ok()?;
    let now = unix_now();
    if claims.get("iss").and_then(Json::str) != Some(ISSUER)
        || claims.get("exp").and_then(Json::u64)? < now
        || claims.get("nbf").and_then(Json::u64).unwrap_or(0) > now + 60
    {
        return None;
    }
    let aud: Vec<String> = claims
        .get("aud")
        .and_then(Json::arr)?
        .iter()
        .filter_map(|a| a.str().map(String::from))
        .collect();
    if !audiences.iter().any(|a| aud.iter().any(|x| x == a)) {
        return None;
    }
    let k = claims.get("kubernetes.io")?;
    let ns = k.get("namespace").and_then(Json::str)?;
    let name = k.at(&["serviceaccount", "name"]).and_then(Json::str)?;
    let uid = k.at(&["serviceaccount", "uid"]).and_then(Json::str)?;
    // 绑定按存储的 uid 比较：删掉重建的同名 ServiceAccount / Pod 不认旧令牌。
    // 升级前签发的令牌里是 `sa-<序号>` / `pod-<编号>`，序号和编号也是每次创建都不同的，照样认
    let sa = lookup(s, ns, name)?;
    if uid != sa.meta.uid && uid != format!("sa-{}", sa.seq) {
        return None;
    }
    if let Some(p) = k.get("pod") {
        let pn = p.get("name").and_then(Json::str)?;
        let pu = p.get("uid").and_then(Json::str)?;
        let id = s.find_pod(ns, pn)?;
        if pu != s.tasks[&id].meta.uid && pu != format!("pod-{id}") {
            return None;
        }
    }
    Some((user_of(ns, name), aud))
}

/// `/openid/v1/jwks`：验证令牌用的公钥。
pub fn jwks(s: &mut State) -> String {
    ensure_jwt_key(s);
    let Some(kp) = jwt_keypair(s) else {
        return r#"{"keys":[]}"#.into();
    };
    let pk = kp.public_key().as_ref();
    // 未压缩的点：0x04 || X(32) || Y(32)
    let key = Obj::new()
        .s("kty", "EC")
        .s("crv", "P-256")
        .s("alg", "ES256")
        .s("use", "sig")
        .s("kid", &kid(pk))
        .s("x", &b64url(&pk[1..33]))
        .s("y", &b64url(&pk[33..65]))
        .finish();
    format!(r#"{{"keys":[{key}]}}"#)
}

/// `/.well-known/openid-configuration`
pub fn openid_configuration() -> String {
    Obj::new()
        .s("issuer", ISSUER)
        .s("jwks_uri", &format!("{ISSUER}/openid/v1/jwks"))
        .raw("response_types_supported", r#"["id_token"]"#)
        .raw("subject_types_supported", r#"["public"]"#)
        .raw("id_token_signing_alg_values_supported", r#"["ES256"]"#)
        .finish()
}

pub const DEFAULT: &str = "default";
const TOKEN_PREFIX: &str = "aksa_";
pub const MAX_TOKEN_SECS: u64 = 7 * 24 * 3600;
pub const DEFAULT_TOKEN_SECS: u64 = 3600;

#[derive(Debug, Clone)]
pub struct ServiceAccount {
    pub meta: Meta,
    pub created: u64,
    /// 创建序号（每次创建都不同）。现在令牌里绑的是 `meta.uid`；旧版本签发的令牌（`aksa_` 和
    /// uid 写成 `sa-<序号>` 的 JWT）按它认，删了重建的同名 ServiceAccount 两种都不认
    pub seq: u64,
    /// `automountServiceAccountToken`：false 时这个账号的 Pod 默认不挂令牌（Pod 自己写了的以 Pod 为准）
    pub automount: Option<bool>,
}

pub fn sa_json(sa: &ServiceAccount) -> String {
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "ServiceAccount")
        .raw("metadata", &meta_json(&sa.meta, sa.created))
        .raw(
            "automountServiceAccountToken",
            match sa.automount {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            },
        )
        .finish()
}

/// 某个命名空间里的 ServiceAccount（`default` 总是存在）。
pub fn lookup(s: &State, ns: &str, name: &str) -> Option<ServiceAccount> {
    if let Some(sa) = s.serviceaccounts.get(&(ns.to_string(), name.to_string())) {
        return Some(sa.clone());
    }
    // 隐含的 default：uid 从命名空间的 uid 推出来（命名空间删掉重建就变）
    (name == DEFAULT).then(|| ServiceAccount {
        meta: Meta {
            name: DEFAULT.into(),
            namespace: ns.into(),
            labels: vec![],
            owner: None,
            uid: crate::uid::derived(&[&crate::uid::namespace(s, ns), "ServiceAccount", DEFAULT]),
            owner_uid: String::new(),
        },
        created: 0,
        seq: 0,
        automount: None,
    })
}

pub fn user_of(ns: &str, name: &str) -> User {
    User {
        name: format!("system:serviceaccount:{ns}:{name}"),
        groups: vec![
            "system:serviceaccounts".into(),
            format!("system:serviceaccounts:{ns}"),
            "system:authenticated".into(),
        ],
    }
}

fn key(s: &State) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, &s.sa_key)
}

/// 控制面的签名密钥：第一次用时随机生成（随状态持久化）。
pub fn ensure_key(s: &mut State) {
    if s.sa_key.is_empty() {
        let mut k = vec![0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut k)
            .expect("system random");
        s.sa_key = k;
    }
}

/// 签发令牌，返回 (令牌, 过期时间)。
pub fn issue(s: &mut State, ns: &str, name: &str, secs: u64) -> Result<(String, u64), String> {
    let sa = lookup(s, ns, name).ok_or_else(|| format!("serviceaccounts \"{name}\" not found"))?;
    ensure_key(s);
    let exp = unix_now() + secs.clamp(60, MAX_TOKEN_SECS);
    let payload = format!("{ns}\n{name}\n{exp}\n{}", sa.seq);
    let sig = hmac::sign(&key(s), payload.as_bytes());
    Ok((
        format!(
            "{TOKEN_PREFIX}{}.{}",
            ak_proto::hex_encode(payload.as_bytes()),
            ak_proto::hex_encode(sig.as_ref())
        ),
        exp,
    ))
}

/// 校验 ServiceAccount 令牌（访问 API 用）：JWT（受众要有 API 服务器），或者旧的 `aksa_` 令牌。
pub fn verify(s: &State, token: &str) -> Option<User> {
    if !token.starts_with(TOKEN_PREFIX) {
        return verify_jwt(s, token, &[API_AUDIENCE, "https://kubernetes.default.svc"])
            .map(|(u, _)| u);
    }
    verify_legacy(s, token)
}

/// 旧版本签发的 `aksa_` 令牌（HMAC-SHA256）：签名对、没过期、ServiceAccount 还在且是签发时那一个。
fn verify_legacy(s: &State, token: &str) -> Option<User> {
    let rest = token.strip_prefix(TOKEN_PREFIX)?;
    if s.sa_key.is_empty() {
        return None;
    }
    let (p, sig) = rest.split_once('.')?;
    let payload = ak_proto::hex_decode(p)?;
    let sig = ak_proto::hex_decode(sig)?;
    hmac::verify(&key(s), &payload, &sig).ok()?;
    let text = String::from_utf8(payload).ok()?;
    let mut it = text.split('\n');
    let (ns, name, exp, uid) = (it.next()?, it.next()?, it.next()?, it.next()?);
    if exp.parse::<u64>().ok()? < unix_now() {
        return None;
    }
    let sa = lookup(s, ns, name)?;
    if sa.seq.to_string() != uid {
        return None;
    }
    Some(user_of(ns, name))
}

pub fn token_request_json(
    ns: &str,
    name: &str,
    token: &str,
    exp: u64,
    audiences: &[String],
) -> String {
    Obj::new()
        .s("apiVersion", "authentication.k8s.io/v1")
        .s("kind", "TokenRequest")
        .raw(
            "metadata",
            &Obj::new().s("name", name).s("namespace", ns).finish(),
        )
        .raw(
            "spec",
            &Obj::new()
                .n("expirationSeconds", exp.saturating_sub(unix_now()))
                .raw(
                    "audiences",
                    &if audiences.is_empty() {
                        json::str_arr(&[String::from(API_AUDIENCE)])
                    } else {
                        json::str_arr(audiences)
                    },
                )
                .finish(),
        )
        .raw(
            "status",
            &Obj::new()
                .s("token", token)
                .s("expirationTimestamp", &rfc3339(exp))
                .finish(),
        )
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_sign_verify_and_revoke() {
        let st = crate::new_state();
        let mut s = st.lock().unwrap();
        let (tok, _) = issue(&mut s, "default", "default", 600).unwrap();
        assert_eq!(
            verify(&s, &tok).unwrap().name,
            "system:serviceaccount:default:default"
        );
        // 改一位就失效
        let mut bad = tok.clone();
        let last = bad.pop().unwrap();
        bad.push(if last == '0' { '1' } else { '0' });
        assert!(verify(&s, &bad).is_none());
        assert!(issue(&mut s, "default", "nope", 600).is_err());
        // 删了重建的同名 ServiceAccount 不认旧令牌
        let meta = Meta {
            name: "bot".into(),
            namespace: "default".into(),
            labels: vec![],
            owner: None,
            ..Default::default()
        };
        s.serviceaccounts.insert(
            ("default".into(), "bot".into()),
            ServiceAccount {
                meta: Meta {
                    uid: crate::uid::new(),
                    ..meta.clone()
                },
                created: 100,
                seq: 1,
                automount: None,
            },
        );
        let (t2, _) = issue(&mut s, "default", "bot", 600).unwrap();
        assert!(verify(&s, &t2).is_some());
        s.serviceaccounts.insert(
            ("default".into(), "bot".into()),
            ServiceAccount {
                meta: Meta {
                    uid: crate::uid::new(),
                    ..meta
                },
                created: 100,
                seq: 2,
                automount: None,
            },
        );
        assert!(verify(&s, &t2).is_none());
    }

    #[test]
    fn jwt_audiences_pods_and_jwks() {
        let st = crate::new_state();
        let mut s = st.lock().unwrap();
        let (tok, _) = issue_jwt(&mut s, "default", "default", 600, &[], None).unwrap();
        assert_eq!(tok.matches('.').count(), 2);
        // 默认受众是 API 服务器，verify（API 认证）认它
        assert_eq!(
            verify(&s, &tok).unwrap().name,
            "system:serviceaccount:default:default"
        );
        // 别的受众的令牌不能拿来调 API
        let (vault, _) =
            issue_jwt(&mut s, "default", "default", 600, &["vault".into()], None).unwrap();
        assert!(verify(&s, &vault).is_none());
        let (_, aud) = verify_jwt(&s, &vault, &["vault"]).unwrap();
        assert_eq!(aud, vec!["vault".to_string()]);
        assert!(verify_jwt(&s, &vault, &["other"]).is_none());
        // 改了载荷就失效
        let parts: Vec<&str> = tok.split('.').collect();
        let forged = format!("{}.{}x.{}", parts[0], parts[1], parts[2]);
        assert!(verify(&s, &forged).is_none());
        // 绑定的 Pod 不在了，令牌失效
        let (bound, _) = issue_jwt(
            &mut s,
            "default",
            "default",
            600,
            &[],
            Some(("p".into(), "pod-999".into())),
        )
        .unwrap();
        assert!(verify(&s, &bound).is_none());
        // 绑在 Pod 上：按 Pod 的 uid 认，删掉重建的同名 Pod 不认
        let id = s
            .create_pod(
                Meta {
                    name: "p".into(),
                    namespace: "default".into(),
                    ..Default::default()
                },
                crate::state::TaskSpec::default(),
            )
            .unwrap();
        let pu = s.tasks[&id].meta.uid.clone();
        assert!(crate::uid::valid(&pu));
        let (bound, _) = issue_jwt(
            &mut s,
            "default",
            "default",
            600,
            &[],
            Some(("p".into(), pu)),
        )
        .unwrap();
        // 升级前签发的令牌（uid 写成 pod-<编号>）对这个 Pod 也认
        let (legacy, _) = issue_jwt(
            &mut s,
            "default",
            "default",
            600,
            &[],
            Some(("p".into(), format!("pod-{id}"))),
        )
        .unwrap();
        assert!(verify(&s, &bound).is_some() && verify(&s, &legacy).is_some());
        s.delete_pod(id);
        s.create_pod(
            Meta {
                name: "p".into(),
                namespace: "default".into(),
                ..Default::default()
            },
            crate::state::TaskSpec::default(),
        )
        .unwrap();
        assert!(verify(&s, &bound).is_none() && verify(&s, &legacy).is_none());
        // 公钥文档里有签名用的 kid
        let kid = Json::parse(&String::from_utf8(b64url_decode(parts[0]).unwrap()).unwrap())
            .unwrap()
            .get("kid")
            .and_then(Json::str)
            .unwrap()
            .to_string();
        assert!(jwks(&mut s).contains(&kid));
    }

    fn req(method: &str, path: &str, body: &str) -> crate::api::Req {
        crate::api::Req {
            method: method.into(),
            path: path.into(),
            body: body.into(),
            raw: body.as_bytes().to_vec(),
            ctype: "application/json".into(),
            user: Some(User::admin()),
            ..Default::default()
        }
    }

    #[test]
    fn serviceaccount_rbac_and_token_request() {
        use crate::api::{call_as, route};
        let st = crate::new_state();
        crate::auth::bootstrap(&mut st.lock().unwrap());
        let r = route(
            &req(
                "POST",
                "/api/v1/namespaces/default/serviceaccounts",
                r#"{"metadata":{"name":"bot"}}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let r = route(
            &req(
                "POST",
                "/apis/rbac.authorization.k8s.io/v1/namespaces/default/rolebindings",
                r#"{"metadata":{"name":"bot-view"},"roleRef":{"kind":"ClusterRole","name":"view"},"subjects":[{"kind":"ServiceAccount","name":"bot"}]}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        assert!(r.body.contains(r#""namespace":"default""#), "{}", r.body);
        // 列表里能看到隐含的 default 和新建的 bot
        let r = route(
            &req("GET", "/api/v1/namespaces/default/serviceaccounts", ""),
            &st,
        );
        assert!(r.body.contains(r#""name":"bot""#) && r.body.contains(r#""name":"default""#));

        let bot = user_of("default", "bot");
        let (c, _) = call_as(
            &st,
            bot.clone(),
            req("GET", "/api/v1/namespaces/default/pods", ""),
        );
        assert_eq!(c, 200);
        let (c, b) = call_as(
            &st,
            bot.clone(),
            req("DELETE", "/api/v1/namespaces/default/pods/x", ""),
        );
        assert_eq!(c, 403, "{b}");
        assert!(b.contains("system:serviceaccount:default:bot"));
        // 别的命名空间不行，default 账号也不行
        let (c, _) = call_as(&st, bot, req("GET", "/api/v1/namespaces/other/pods", ""));
        assert_eq!(c, 403);
        let (c, _) = call_as(
            &st,
            user_of("default", "default"),
            req("GET", "/api/v1/namespaces/default/pods", ""),
        );
        assert_eq!(c, 403);

        // TokenRequest
        let r = route(
            &req(
                "POST",
                "/api/v1/namespaces/default/serviceaccounts/bot/token",
                r#"{"spec":{"expirationSeconds":120}}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let tok = crate::json::Json::parse(&r.body)
            .unwrap()
            .at(&["status", "token"])
            .and_then(crate::json::Json::str)
            .unwrap()
            .to_string();
        let s = st.lock().unwrap();
        assert_eq!(
            verify(&s, &tok).unwrap().name,
            "system:serviceaccount:default:bot"
        );
        drop(s);
        // 删掉 ServiceAccount，令牌立即失效
        let r = route(
            &req(
                "DELETE",
                "/api/v1/namespaces/default/serviceaccounts/bot",
                "",
            ),
            &st,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(verify(&st.lock().unwrap(), &tok).is_none());
    }
}
