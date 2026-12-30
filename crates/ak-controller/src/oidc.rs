//! OpenID Connect 认证（相当于 kube-apiserver 的 `--oidc-*` 参数）：`Authorization: Bearer <ID 令牌>`，
//! 令牌是身份提供方签发的 JWT。
//!
//! - 发现：第一次用到时（和每 5 分钟、遇到不认识的 `kid` 时，最多 10 秒一次）取
//!   `<issuer>/.well-known/openid-configuration`，要求里面的 `issuer` 和配置的一样，再取 `jwks_uri` 的公钥。
//!   请求经 HTTPS，用 `--oidc-ca-file` 校验（没给时用系统根证书和 `--egress-ca`）。网络请求在拿状态锁之前做。
//! - 签名：`RS256`（默认）、`RS384`、`RS512`、`ES256`、`ES384`，`--oidc-signing-algs` 限定能用哪些；
//!   按 `kid` 找公钥（没有 kid 时逐个试）。
//! - 声明：`iss` 要和 `--oidc-issuer-url` 完全一样（不是这个签发者的 JWT 不归这里管，交给别的认证方式），
//!   `aud` 要包含 `--oidc-client-id`，`exp` 没过、`nbf` 已到（容许 60 秒误差），`--oidc-required-claim k=v`
//!   都要有。用户名取 `--oidc-username-claim`（默认 `sub`），前缀 `--oidc-username-prefix`（默认：声明不是
//!   `email` 时是 `<issuer>#`，`-` 表示不加）；用户名声明是 `email` 时 `email_verified` 写了 false 就拒绝。
//!   组取 `--oidc-groups-claim`（字符串或字符串数组），加 `--oidc-groups-prefix`；再加上 `system:authenticated`。
//! - 不做：结构化的 AuthenticationConfiguration（多个签发者、CEL 映射规则）、`distributed claims`。
use crate::auth::User;
use crate::json::Json;
use ring::signature;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Config {
    pub issuer: String,
    pub client_id: String,
    pub ca: Option<Vec<u8>>,
    pub username_claim: String,
    /// None：按默认规则
    pub username_prefix: Option<String>,
    pub groups_claim: Option<String>,
    pub groups_prefix: String,
    pub required: Vec<(String, String)>,
    pub algs: Vec<String>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            issuer: String::new(),
            client_id: String::new(),
            ca: None,
            username_claim: "sub".into(),
            username_prefix: None,
            groups_claim: None,
            groups_prefix: String::new(),
            required: vec![],
            algs: vec!["RS256".into()],
        }
    }
}

pub const ALGS: &[&str] = &["RS256", "RS384", "RS512", "ES256", "ES384"];

#[derive(Debug, Clone)]
enum Key {
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    /// 未压缩的点（0x04 ‖ x ‖ y）和曲线
    Ec {
        point: Vec<u8>,
        curve: String,
    },
}

#[derive(Debug, Clone)]
struct Jwk {
    kid: Option<String>,
    alg: Option<String>,
    key: Key,
}

struct Cache {
    keys: Vec<Jwk>,
    fetched: Option<Instant>,
    tried: Option<Instant>,
}

static CONFIG: Mutex<Option<Config>> = Mutex::new(None);
static CACHE: Mutex<Cache> = Mutex::new(Cache {
    keys: Vec::new(),
    fetched: None,
    tried: None,
});

pub fn configure(c: Config) -> Result<(), String> {
    if !c.issuer.starts_with("https://") {
        return Err("--oidc-issuer-url must be an https:// URL".into());
    }
    if c.client_id.is_empty() {
        return Err("--oidc-client-id is required with --oidc-issuer-url".into());
    }
    for a in &c.algs {
        if !ALGS.contains(&a.as_str()) {
            return Err(format!(
                "--oidc-signing-algs: unsupported algorithm {a:?} (supported: {})",
                ALGS.join(", ")
            ));
        }
    }
    *CONFIG.lock().unwrap() = Some(c);
    Ok(())
}

pub fn enabled() -> bool {
    CONFIG.lock().unwrap().is_some()
}

fn b64url(s: &str) -> Option<Vec<u8>> {
    let mut t: String = s.trim_end_matches('=').replace('-', "+").replace('_', "/");
    while t.len() % 4 != 0 {
        t.push('=');
    }
    crate::json::b64_decode(&t)
}

fn parse_jwks(text: &str) -> Result<Vec<Jwk>, String> {
    let j = Json::parse(text).map_err(|e| format!("jwks: {e}"))?;
    let mut out = Vec::new();
    for k in j.get("keys").and_then(Json::arr).unwrap_or_default() {
        let s = |f: &str| k.get(f).and_then(Json::str);
        if s("use").is_some_and(|u| u != "sig") {
            continue;
        }
        let key = match s("kty") {
            Some("RSA") => {
                let (Some(n), Some(e)) = (s("n").and_then(b64url), s("e").and_then(b64url)) else {
                    continue;
                };
                Key::Rsa { n, e }
            }
            Some("EC") => {
                let (Some(x), Some(y)) = (s("x").and_then(b64url), s("y").and_then(b64url)) else {
                    continue;
                };
                let mut point = vec![4u8];
                point.extend(x);
                point.extend(y);
                Key::Ec {
                    point,
                    curve: s("crv").unwrap_or("").to_string(),
                }
            }
            _ => continue,
        };
        out.push(Jwk {
            kid: s("kid").map(String::from),
            alg: s("alg").map(String::from),
            key,
        });
    }
    if out.is_empty() {
        return Err("jwks: no usable signing keys".into());
    }
    Ok(out)
}

/// 取发现文档和公钥
fn fetch(c: &Config) -> Result<Vec<Jwk>, String> {
    let t = Duration::from_secs(10);
    let url = format!(
        "{}/.well-known/openid-configuration",
        c.issuer.trim_end_matches('/')
    );
    let d = crate::httpc::get(&url, c.ca.as_deref(), t)?;
    let d = Json::parse(&d).map_err(|e| format!("openid-configuration: {e}"))?;
    let iss = d.get("issuer").and_then(Json::str).unwrap_or("");
    if iss != c.issuer {
        return Err(format!(
            "oidc: issuer did not match the issuer returned by provider, expected {:?} got {iss:?}",
            c.issuer
        ));
    }
    let jwks = d
        .get("jwks_uri")
        .and_then(Json::str)
        .ok_or("openid-configuration has no jwks_uri")?;
    parse_jwks(&crate::httpc::get(jwks, c.ca.as_deref(), t)?)
}

/// 需要时（没取过、过了 5 分钟、或者 `force` 且离上次超过 10 秒）重新取公钥
fn keys(c: &Config, force: bool) -> Vec<Jwk> {
    let need = {
        let g = CACHE.lock().unwrap();
        let stale = g
            .fetched
            .is_none_or(|t| t.elapsed() > Duration::from_secs(300));
        let may = g
            .tried
            .is_none_or(|t| t.elapsed() > Duration::from_secs(10));
        (stale || force) && may
    };
    if need {
        CACHE.lock().unwrap().tried = Some(Instant::now());
        match fetch(c) {
            Ok(k) => {
                let mut g = CACHE.lock().unwrap();
                g.keys = k;
                g.fetched = Some(Instant::now());
            }
            Err(e) => eprintln!("[oidc] {e}"),
        }
    }
    CACHE.lock().unwrap().keys.clone()
}

fn verify_sig(alg: &str, key: &Key, msg: &[u8], sig: &[u8]) -> bool {
    match (alg, key) {
        ("RS256" | "RS384" | "RS512", Key::Rsa { n, e }) => {
            let params = match alg {
                "RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
                "RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
                _ => &signature::RSA_PKCS1_2048_8192_SHA512,
            };
            signature::RsaPublicKeyComponents { n, e }
                .verify(params, msg, sig)
                .is_ok()
        }
        ("ES256", Key::Ec { point, curve }) if curve == "P-256" => {
            signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                .verify(msg, sig)
                .is_ok()
        }
        ("ES384", Key::Ec { point, curve }) if curve == "P-384" => {
            signature::UnparsedPublicKey::new(&signature::ECDSA_P384_SHA384_FIXED, point)
                .verify(msg, sig)
                .is_ok()
        }
        _ => false,
    }
}

/// `Authorization` 请求头 → 用户。不是这个签发者的令牌返回 None（交给别的认证方式）。
pub fn authenticate(auth: Option<&str>) -> Option<User> {
    let c = CONFIG.lock().unwrap().clone()?;
    let tok = auth?.strip_prefix("Bearer ")?.trim();
    match verify(&c, tok, crate::state::unix_now()) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("[oidc] rejected token: {e}");
            None
        }
    }
}

/// Ok(None)：不是这个签发者的 JWT；Err：是，但验证不过
fn verify(c: &Config, tok: &str, now: u64) -> Result<Option<User>, String> {
    let mut parts = tok.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Ok(None);
    };
    let Some(claims) = b64url(p)
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| Json::parse(&t).ok())
    else {
        return Ok(None);
    };
    if claims.get("iss").and_then(Json::str) != Some(c.issuer.as_str()) {
        return Ok(None);
    }
    let header = b64url(h)
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| Json::parse(&t).ok())
        .ok_or("malformed JWT header")?;
    let alg = header.get("alg").and_then(Json::str).unwrap_or("");
    if !c.algs.iter().any(|a| a == alg) {
        return Err(format!("oidc: unsupported signing algorithm {alg:?}"));
    }
    let kid = header.get("kid").and_then(Json::str);
    let sig = b64url(s).ok_or("malformed JWT signature")?;
    let msg = format!("{h}.{p}");
    let check = |keys: &[Jwk]| {
        keys.iter()
            .filter(|k| kid.is_none() || k.kid.as_deref() == kid)
            .filter(|k| k.alg.as_deref().is_none_or(|a| a == alg))
            .any(|k| verify_sig(alg, &k.key, msg.as_bytes(), &sig))
    };
    if !check(&keys(c, false)) && !check(&keys(c, true)) {
        return Err("oidc: failed to verify signature: no matching key".into());
    }
    // 受众
    let aud_ok = match claims.get("aud") {
        Some(Json::Str(a)) => *a == c.client_id,
        Some(Json::Arr(a)) => a.iter().any(|x| x.str() == Some(c.client_id.as_str())),
        _ => false,
    };
    if !aud_ok {
        return Err(format!(
            "oidc: expected audience {:?} got {}",
            c.client_id,
            claims.get("aud").map(|a| a.to_string()).unwrap_or_default()
        ));
    }
    let num = |k: &str| claims.get(k).and_then(Json::f64).map(|f| f as u64);
    match num("exp") {
        Some(exp) if exp > now => {}
        Some(_) => return Err("oidc: token is expired".into()),
        None => return Err("oidc: token has no exp claim".into()),
    }
    if num("nbf").is_some_and(|nbf| nbf > now + 60) {
        return Err("oidc: token is not valid yet".into());
    }
    for (k, v) in &c.required {
        if claims.get(k).and_then(Json::str) != Some(v.as_str()) {
            return Err(format!("oidc: required claim {k} not present or not {v:?}"));
        }
    }
    let name = claims
        .get(&c.username_claim)
        .and_then(Json::str)
        .ok_or(format!("oidc: claim {:?} not present", c.username_claim))?;
    if c.username_claim == "email"
        && claims.get("email_verified").and_then(Json::bool) == Some(false)
    {
        return Err("oidc: email not verified".into());
    }
    let prefix = match c.username_prefix.as_deref() {
        Some("-") => String::new(),
        Some(p) => p.to_string(),
        None if c.username_claim == "email" => String::new(),
        None => format!("{}#", c.issuer),
    };
    let mut groups: Vec<String> = match c.groups_claim.as_ref().and_then(|g| claims.get(g)) {
        Some(Json::Str(g)) => vec![g.clone()],
        Some(Json::Arr(a)) => a.iter().filter_map(|x| x.str().map(String::from)).collect(),
        Some(_) => return Err("oidc: groups claim is not a string or a list of strings".into()),
        None => vec![],
    };
    for g in &mut groups {
        *g = format!("{}{g}", c.groups_prefix);
    }
    groups.push("system:authenticated".into());
    Ok(Some(User {
        name: format!("{prefix}{name}"),
        groups,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair};

    fn b64e(b: &[u8]) -> String {
        crate::json::b64_encode(b)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_")
    }

    #[test]
    fn es256_tokens_are_verified() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8.as_ref(),
            &rng,
        )
        .unwrap();
        let pt = kp.public_key().as_ref();
        let jwks = format!(
            r#"{{"keys":[{{"kty":"EC","crv":"P-256","kid":"k1","use":"sig","x":"{}","y":"{}"}}]}}"#,
            b64e(&pt[1..33]),
            b64e(&pt[33..])
        );
        {
            let mut g = CACHE.lock().unwrap();
            g.keys = parse_jwks(&jwks).unwrap();
            g.fetched = Some(Instant::now());
            g.tried = Some(Instant::now());
        }
        let c = Config {
            issuer: "https://issuer.test".into(),
            client_id: "akd".into(),
            groups_claim: Some("groups".into()),
            groups_prefix: "oidc:".into(),
            required: vec![("tenant".into(), "a".into())],
            algs: vec!["ES256".into()],
            ..Default::default()
        };
        let sign = |claims: &str| {
            let h = b64e(br#"{"alg":"ES256","kid":"k1"}"#);
            let p = b64e(claims.as_bytes());
            let sig = kp.sign(&rng, format!("{h}.{p}").as_bytes()).unwrap();
            format!("{h}.{p}.{}", b64e(sig.as_ref()))
        };
        let now = 1_000_000;
        let ok = sign(
            r#"{"iss":"https://issuer.test","aud":["akd","x"],"sub":"u1","exp":1000100,"groups":["dev"],"tenant":"a"}"#,
        );
        let u = verify(&c, &ok, now).unwrap().unwrap();
        assert_eq!(u.name, "https://issuer.test#u1");
        assert_eq!(u.groups, vec!["oidc:dev", "system:authenticated"]);
        // 过期、受众不对、缺必需的声明
        let exp = sign(
            r#"{"iss":"https://issuer.test","aud":"akd","sub":"u1","exp":999999,"tenant":"a"}"#,
        );
        assert!(verify(&c, &exp, now).unwrap_err().contains("expired"));
        let aud = sign(
            r#"{"iss":"https://issuer.test","aud":"other","sub":"u1","exp":1000100,"tenant":"a"}"#,
        );
        assert!(verify(&c, &aud, now).unwrap_err().contains("audience"));
        let req = sign(r#"{"iss":"https://issuer.test","aud":"akd","sub":"u1","exp":1000100}"#);
        assert!(verify(&c, &req, now)
            .unwrap_err()
            .contains("required claim"));
        // 别的签发者：不归这里管
        let other = sign(r#"{"iss":"https://other","aud":"akd","sub":"u1","exp":1000100}"#);
        assert!(verify(&c, &other, now).unwrap().is_none());
        // 签名被改过
        // （改签名中间的一个字符：最后一个字符里有几位是 base64 的填充位，改了可能还是同一个签名）
        let at = ok.rfind('.').unwrap() + 5;
        let mut bad = ok.clone();
        let c5 = if &ok[at..=at] == "A" { "B" } else { "A" };
        bad.replace_range(at..=at, c5);
        assert!(verify(&c, &bad, now).is_err());
        // email 声明，没有前缀
        let c2 = Config {
            username_claim: "email".into(),
            required: vec![],
            ..c.clone()
        };
        let em = sign(
            r#"{"iss":"https://issuer.test","aud":"akd","email":"j@x.io","email_verified":true,"exp":1000100}"#,
        );
        assert_eq!(verify(&c2, &em, now).unwrap().unwrap().name, "j@x.io");
        let unv = sign(
            r#"{"iss":"https://issuer.test","aud":"akd","email":"j@x.io","email_verified":false,"exp":1000100}"#,
        );
        assert!(verify(&c2, &unv, now).unwrap_err().contains("not verified"));
    }
}
