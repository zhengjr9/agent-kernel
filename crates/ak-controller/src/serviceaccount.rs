//! ServiceAccount：Pod 的身份。
//!
//! - 每个命名空间都隐含一个 `default` ServiceAccount；其他的用 `v1/ServiceAccount` 创建。
//! - Pod 的 `spec.serviceAccountName` 决定它的身份：用户名 `system:serviceaccount:<ns>:<名>`，
//!   组 `system:serviceaccounts`、`system:serviceaccounts:<ns>`、`system:authenticated`。
//!   RoleBinding / ClusterRoleBinding 的 subject 可以写 `{kind: ServiceAccount, name, namespace}`。
//! - Agent 在任务里用 `api` 工具（`caps: [api]`）以这个身份调用集群 API，RBAC 照常检查。
//! - `POST /api/v1/namespaces/{ns}/serviceaccounts/{名}/token`（TokenRequest）签发有期限的令牌，
//!   集群外的程序（比如 kubectl）可以拿它当 Bearer 令牌。令牌用控制面的密钥做 HMAC-SHA256 签名，
//!   密钥随状态持久化，所以控制面重启后旧令牌仍然有效；ServiceAccount 删掉（或删了重建）后，
//!   它签发过的令牌立即失效。
use crate::auth::User;
use crate::json::{self, Obj};
use crate::k8s::{meta_json, rfc3339};
use crate::state::{unix_now, Meta, State};
use ring::hmac;

pub const DEFAULT: &str = "default";
const TOKEN_PREFIX: &str = "aksa_";
pub const MAX_TOKEN_SECS: u64 = 7 * 24 * 3600;
pub const DEFAULT_TOKEN_SECS: u64 = 3600;

#[derive(Debug, Clone)]
pub struct ServiceAccount {
    pub meta: Meta,
    pub created: u64,
    /// 每次创建都不同（删了重建的同名 ServiceAccount 不认旧令牌）
    pub uid: u64,
}

pub fn sa_json(sa: &ServiceAccount) -> String {
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "ServiceAccount")
        .raw(
            "metadata",
            &meta_json(&sa.meta, &format!("sa-{}", sa.uid), sa.created),
        )
        .finish()
}

/// 某个命名空间里的 ServiceAccount（`default` 总是存在）。
pub fn lookup(s: &State, ns: &str, name: &str) -> Option<ServiceAccount> {
    if let Some(sa) = s.serviceaccounts.get(&(ns.to_string(), name.to_string())) {
        return Some(sa.clone());
    }
    (name == DEFAULT).then(|| ServiceAccount {
        meta: Meta {
            name: DEFAULT.into(),
            namespace: ns.into(),
            labels: vec![],
            owner: None,
        },
        created: 0,
        uid: 0,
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
    let payload = format!("{ns}\n{name}\n{exp}\n{}", sa.uid);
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

/// 校验 ServiceAccount 令牌：签名对、没过期、ServiceAccount 还在且是签发时那一个。
pub fn verify(s: &State, token: &str) -> Option<User> {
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
    if sa.uid.to_string() != uid {
        return None;
    }
    Some(user_of(ns, name))
}

pub fn token_request_json(ns: &str, name: &str, token: &str, exp: u64) -> String {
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
                .raw("audiences", &json::str_arr(&[]))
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
        };
        s.serviceaccounts.insert(
            ("default".into(), "bot".into()),
            ServiceAccount {
                meta: meta.clone(),
                created: 100,
                uid: 1,
            },
        );
        let (t2, _) = issue(&mut s, "default", "bot", 600).unwrap();
        assert!(verify(&s, &t2).is_some());
        s.serviceaccounts.insert(
            ("default".into(), "bot".into()),
            ServiceAccount {
                meta,
                created: 100,
                uid: 2,
            },
        );
        assert!(verify(&s, &t2).is_none());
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
