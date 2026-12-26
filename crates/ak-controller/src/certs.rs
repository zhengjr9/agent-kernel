//! CertificateSigningRequest（`certificates.k8s.io/v1`）和 `kubernetes.io/kube-apiserver-client` 签发者。
//!
//! - 创建：`spec.request` 是 base64 的 PEM（`CERTIFICATE REQUEST`），校验它的自签名（ECDSA P-256 / RSA，
//!   SHA-256）；`signerName`、`usages` 必填，`expirationSeconds` 不少于 600。`spec.username` / `groups`
//!   由服务端按发请求的用户填（请求体里写的会被覆盖，和 k8s 一样）。spec 创建后不能改。
//! - 批准 / 拒绝：`PUT …/certificatesigningrequests/{name}/approval`（`kubectl certificate approve|deny`），
//!   条件 `Approved` / `Denied` 互斥，已有的不能去掉。
//! - 签发：签发者是 `kubernetes.io/kube-apiserver-client`、akd 有 `--client-ca` 和 `--client-ca-key` 时，
//!   批准后马上用这个 CA 签发客户端证书放进 `status.certificate`（Subject 和公钥照抄请求，用途 clientAuth，
//!   有效期按 `expirationSeconds`，默认一年，往前倒 5 分钟防时钟误差），这张证书就能登录 akd。
//!   这个签发者只接受 `client auth`、`digital signature`、`key encipherment` 这几种用途，而且必须有
//!   `client auth`，否则批准后写 `Failed` 条件。别的签发者名字的请求只记录批准结果，不签发（等外部签发者）。
//! - 不做：批准时对 `signers` 资源的 `approve` 权限检查（只查 approval 子资源的 update 权限）、
//!   `status` 子资源（外部签发者写证书）、kubelet 用的两个签发者。
use crate::json::{self, Json, Obj};
use crate::state::Meta;

pub const CLIENT_SIGNER: &str = "kubernetes.io/kube-apiserver-client";

#[derive(Debug, Clone, PartialEq)]
pub struct Cond {
    pub kind: String,
    pub reason: String,
    pub message: String,
    pub time: u64,
}

#[derive(Debug, Clone)]
pub struct Csr {
    pub meta: Meta,
    /// 原样的 `spec.request`（base64 的 PEM）
    pub request: String,
    pub signer: String,
    pub usages: Vec<String>,
    pub expiration: Option<u64>,
    pub username: String,
    pub groups: Vec<String>,
    pub conditions: Vec<Cond>,
    /// base64 的 PEM 证书
    pub certificate: Option<String>,
    pub created: u64,
}

/// 签发用的 CA：证书（DER）和私钥（PKCS#8）。
pub struct Signer {
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
}

// ------------------------------------------------------------------ DER

pub(crate) fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let first = *b.get(1)? as usize;
    let (len, hdr) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let body = b.get(hdr..hdr + len)?;
    Some((tag, body, &b[hdr + len..]))
}

/// 整个 TLV（含标签和长度）和剩下的部分。
pub(crate) fn tlv_full(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let (_, _, rest) = tlv(b)?;
    Some((&b[..b.len() - rest.len()], rest))
}

pub(crate) fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    let n = body.len();
    if n < 0x80 {
        v.push(n as u8);
    } else if n < 0x100 {
        v.extend_from_slice(&[0x81, n as u8]);
    } else {
        v.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]);
    }
    v.extend_from_slice(body);
    v
}

pub(crate) fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    der(0x30, &parts.concat())
}

const ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const RSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];

pub(crate) fn pem_decode(text: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let a = text.find(&begin)? + begin.len();
    let b = text[a..].find(&end)? + a;
    let b64: String = text[a..b].chars().filter(|c| !c.is_whitespace()).collect();
    json::b64_decode(&b64)
}

pub(crate) fn pem_encode(der: &[u8], label: &str) -> String {
    let b = json::b64_encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// 解析并校验 CSR：返回 (Subject 的整个 TLV, SubjectPublicKeyInfo 的整个 TLV, CN, O…)。
pub fn parse_request(der_csr: &[u8]) -> Result<(Vec<u8>, Vec<u8>, String, Vec<String>), String> {
    let bad = || "spec.request: Invalid value: could not parse the certificate request".to_string();
    let (_, body, _) = tlv(der_csr).ok_or_else(bad)?;
    let (cri, rest) = tlv_full(body).ok_or_else(bad)?;
    let (_, alg, rest) = tlv(rest).ok_or_else(bad)?;
    let (_, sig, _) = tlv(rest).ok_or_else(bad)?;
    let (_, alg_oid, _) = tlv(alg).ok_or_else(bad)?;
    let (_, cri_body, _) = tlv(cri).ok_or_else(bad)?;
    let (_, _, r) = tlv(cri_body).ok_or_else(bad)?; // version
    let (subject, r) = tlv_full(r).ok_or_else(bad)?;
    let (spki, _) = tlv_full(r).ok_or_else(bad)?;
    let (_, spki_body, _) = tlv(spki).ok_or_else(bad)?;
    let (_, _, r) = tlv(spki_body).ok_or_else(bad)?; // algorithm
    let (_, key_bits, _) = tlv(r).ok_or_else(bad)?;
    let key = key_bits.get(1..).ok_or_else(bad)?;
    let sig = sig.get(1..).ok_or_else(bad)?;
    let algo: &dyn ring::signature::VerificationAlgorithm = match alg_oid {
        ECDSA_SHA256 => &ring::signature::ECDSA_P256_SHA256_ASN1,
        RSA_SHA256 => &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        _ => {
            return Err(
                "spec.request: Invalid value: only ECDSA P-256 and RSA requests signed with SHA-256 are supported"
                    .into(),
            )
        }
    };
    ring::signature::UnparsedPublicKey::new(algo, key)
        .verify(cri, sig)
        .map_err(|_| {
            "spec.request: Invalid value: the certificate request's signature does not verify"
                .to_string()
        })?;
    // Subject 的 CN 和 O：借 x509 的解析，包一层假的证书结构
    let fake_tbs = seq(&[
        der(0x02, &[1]),
        seq(&[]),
        seq(&[]),
        seq(&[]),
        subject.to_vec(),
    ]);
    let (cn, orgs) = crate::x509::subject(&seq(&[fake_tbs])).ok_or_else(bad)?;
    Ok((subject.to_vec(), spki.to_vec(), cn, orgs))
}

pub(crate) fn utc_time(t: u64) -> Vec<u8> {
    // rfc3339：2026-12-25T19:44:20Z → 261225194420Z
    let r = crate::k8s::rfc3339(t);
    let digits: String = r.chars().filter(|c| c.is_ascii_digit()).collect();
    let s = format!("{}Z", &digits[2..14]);
    der(0x17, s.as_bytes())
}

impl Signer {
    pub fn load(cert_pem: &str, key_pem: &str) -> Result<Signer, String> {
        let cert = pem_decode(cert_pem, "CERTIFICATE").ok_or("client CA: no CERTIFICATE in PEM")?;
        let key = pem_decode(key_pem, "PRIVATE KEY")
            .ok_or("client CA key: need a PKCS#8 PEM (-----BEGIN PRIVATE KEY-----)")?;
        let s = Signer { cert, key };
        s.sign(b"probe")?;
        Ok(s)
    }

    /// (签名算法 OID, 签名)
    fn sign(&self, data: &[u8]) -> Result<(&'static [u8], Vec<u8>), String> {
        let rng = ring::rand::SystemRandom::new();
        if let Ok(k) = ring::signature::EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &self.key,
            &rng,
        ) {
            let sig = k.sign(&rng, data).map_err(|_| "signing failed")?;
            return Ok((ECDSA_SHA256, sig.as_ref().to_vec()));
        }
        let k = ring::rsa::KeyPair::from_pkcs8(&self.key)
            .map_err(|_| "client CA key: only ECDSA P-256 or RSA keys are supported")?;
        let mut sig = vec![0u8; k.public().modulus_len()];
        k.sign(&ring::signature::RSA_PKCS1_SHA256, &rng, data, &mut sig)
            .map_err(|_| "signing failed")?;
        Ok((RSA_SHA256, sig))
    }

    fn issuer(&self) -> Option<Vec<u8>> {
        let (_, cert, _) = tlv(&self.cert)?;
        let (_, tbs, _) = tlv(cert)?;
        let mut r = tbs;
        if r.first() == Some(&0xa0) {
            r = tlv(r)?.2;
        }
        r = tlv(r)?.2; // serial
        r = tlv(r)?.2; // signature
        r = tlv(r)?.2; // issuer
        r = tlv(r)?.2; // validity
                       // CA 自己的 subject 就是签出来的证书的 issuer
        Some(tlv_full(r)?.0.to_vec())
    }

    /// 给 CSR 签一张客户端证书（DER）。
    pub fn issue(
        &self,
        subject: &[u8],
        spki: &[u8],
        now: u64,
        secs: u64,
    ) -> Result<Vec<u8>, String> {
        let issuer = self
            .issuer()
            .ok_or("client CA certificate could not be parsed")?;
        let mut serial = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut serial)
            .map_err(|_| "no randomness")?;
        serial[0] = (serial[0] & 0x7f) | 0x01;
        let alg_of = |oid: &[u8]| {
            if oid == RSA_SHA256 {
                seq(&[der(0x06, oid), der(0x05, &[])])
            } else {
                seq(&[der(0x06, oid)])
            }
        };
        // 先用 ECDSA / RSA 试签一下，知道签名算法
        let (oid, _) = self.sign(b"")?;
        let ext = |id: &[u8], critical: bool, value: Vec<u8>| {
            let mut parts = vec![der(0x06, id)];
            if critical {
                parts.push(der(0x01, &[0xff]));
            }
            parts.push(der(0x04, &value));
            seq(&parts)
        };
        let exts = seq(&[
            // keyUsage：digitalSignature、keyEncipherment
            ext(&[0x55, 0x1d, 0x0f], true, der(0x03, &[0x05, 0xa0])),
            // extKeyUsage：clientAuth
            ext(
                &[0x55, 0x1d, 0x25],
                false,
                seq(&[der(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02])]),
            ),
            // basicConstraints：不是 CA
            ext(&[0x55, 0x1d, 0x13], true, seq(&[])),
        ]);
        let tbs = seq(&[
            der(0xa0, &der(0x02, &[2])),
            der(0x02, &serial),
            alg_of(oid),
            issuer,
            seq(&[utc_time(now.saturating_sub(300)), utc_time(now + secs)]),
            subject.to_vec(),
            spki.to_vec(),
            der(0xa3, &exts),
        ]);
        let (oid, sig) = self.sign(&tbs)?;
        let mut bits = vec![0u8];
        bits.extend_from_slice(&sig);
        Ok(seq(&[tbs, alg_of(oid), der(0x03, &bits)]))
    }
}

// ------------------------------------------------------------------ 对象

const CLIENT_USAGES: [&str; 3] = ["client auth", "digital signature", "key encipherment"];
const USAGES: [&str; 16] = [
    "signing",
    "digital signature",
    "content commitment",
    "key encipherment",
    "key agreement",
    "data encipherment",
    "cert sign",
    "crl sign",
    "encipher only",
    "decipher only",
    "any",
    "server auth",
    "client auth",
    "code signing",
    "email protection",
    "s/mime",
];

pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<Csr, String> {
    let spec = j.get("spec").ok_or("spec is required")?;
    let request = spec
        .get("request")
        .and_then(Json::str)
        .ok_or("spec.request: Required value")?
        .to_string();
    let pem = json::b64_decode(request.trim())
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or("spec.request: Invalid value: must be base64-encoded PEM")?;
    let d = pem_decode(&pem, "CERTIFICATE REQUEST")
        .or_else(|| pem_decode(&pem, "NEW CERTIFICATE REQUEST"))
        .ok_or("spec.request: Invalid value: PEM block type must be CERTIFICATE REQUEST")?;
    parse_request(&d)?;
    let signer = spec
        .get("signerName")
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    if signer.is_empty() {
        return Err("spec.signerName: Required value".into());
    }
    if !signer.contains('/') {
        return Err(format!(
            "spec.signerName: Invalid value: {signer:?}: must be a fully qualified domain and path of the form 'example.com/signer-name'"
        ));
    }
    if signer == "kubernetes.io/legacy-unknown" {
        return Err(format!(
            "spec.signerName: Invalid value: {signer:?}: the legacy signerName is not allowed via this API version"
        ));
    }
    let usages: Vec<String> = spec
        .get("usages")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect();
    if usages.is_empty() {
        return Err("spec.usages: Required value".into());
    }
    if let Some(u) = usages.iter().find(|u| !USAGES.contains(&u.as_str())) {
        return Err(format!("spec.usages: Unsupported value: {u:?}"));
    }
    let expiration = spec.get("expirationSeconds").and_then(Json::u64);
    if expiration.is_some_and(|e| e < 600) {
        return Err("spec.expirationSeconds: Invalid value: may not specify a duration less than 600 seconds (10 minutes)".into());
    }
    Ok(Csr {
        meta,
        request,
        signer,
        usages,
        expiration,
        username: String::new(),
        groups: Vec::new(),
        conditions: Vec::new(),
        certificate: None,
        created: now,
    })
}

fn has(c: &Csr, kind: &str) -> bool {
    c.conditions.iter().any(|x| x.kind == kind)
}

/// `…/approval`：按请求体里的 Approved / Denied 条件更新，批准时签发。
pub fn approve(c: &mut Csr, body: &Json, signer: Option<&Signer>, now: u64) -> Result<(), String> {
    let mut new: Vec<Cond> = Vec::new();
    for x in body
        .at(&["status", "conditions"])
        .and_then(Json::arr)
        .unwrap_or(&[])
    {
        let kind = x.get("type").and_then(Json::str).unwrap_or("").to_string();
        if !matches!(kind.as_str(), "Approved" | "Denied" | "Failed") {
            return Err(format!(
                "status.conditions[].type: Unsupported value: {kind:?}"
            ));
        }
        if x.get("status").and_then(Json::str).unwrap_or("True") != "True" {
            return Err(format!(
                "status.conditions[].status: Unsupported value: only \"True\" is allowed for {kind}"
            ));
        }
        let old = c.conditions.iter().find(|o| o.kind == kind);
        new.push(Cond {
            reason: x
                .get("reason")
                .and_then(Json::str)
                .unwrap_or("")
                .to_string(),
            message: x
                .get("message")
                .and_then(Json::str)
                .unwrap_or("")
                .to_string(),
            time: old.map(|o| o.time).unwrap_or(now),
            kind,
        });
    }
    let approved = new.iter().any(|x| x.kind == "Approved");
    let denied = new.iter().any(|x| x.kind == "Denied");
    if approved && denied {
        return Err("status.conditions: Invalid value: Approved and Denied conditions are mutually exclusive".into());
    }
    for k in ["Approved", "Denied"] {
        if has(c, k) && !new.iter().any(|x| x.kind == k) {
            return Err(format!(
                "status.conditions: Forbidden: updates may not remove a condition of type {k:?}"
            ));
        }
    }
    // Failed 是签发者写的，approval 里不能动
    new.retain(|x| x.kind != "Failed");
    new.extend(c.conditions.iter().filter(|x| x.kind == "Failed").cloned());
    c.conditions = new;
    if approved && c.certificate.is_none() && !has(c, "Failed") && c.signer == CLIENT_SIGNER {
        if let Some(sg) = signer {
            sign(c, sg, now);
        }
    }
    Ok(())
}

fn sign(c: &mut Csr, sg: &Signer, now: u64) {
    let fail = |c: &mut Csr, msg: String| {
        c.conditions.push(Cond {
            kind: "Failed".into(),
            reason: "SignerValidationFailure".into(),
            message: msg,
            time: now,
        })
    };
    if let Some(u) = c
        .usages
        .iter()
        .find(|u| !CLIENT_USAGES.contains(&u.as_str()))
    {
        return fail(c, format!("invalid usage for client certificate: {u}"));
    }
    if !c.usages.iter().any(|u| u == "client auth") {
        return fail(c, "missing required usages: client auth".into());
    }
    let d = json::b64_decode(c.request.trim())
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|p| {
            pem_decode(&p, "CERTIFICATE REQUEST")
                .or_else(|| pem_decode(&p, "NEW CERTIFICATE REQUEST"))
        });
    let Some(Ok((subject, spki, _, _))) = d.map(|d| parse_request(&d)) else {
        return fail(c, "could not parse the certificate request".into());
    };
    let secs = c.expiration.unwrap_or(365 * 86400);
    match sg.issue(&subject, &spki, now, secs) {
        Ok(cert) => {
            c.certificate = Some(json::b64_encode(
                pem_encode(&cert, "CERTIFICATE").as_bytes(),
            ))
        }
        Err(e) => fail(c, e),
    }
}

pub fn condition_text(c: &Csr) -> String {
    let mut v: Vec<&str> = c.conditions.iter().map(|x| x.kind.as_str()).collect();
    if v.is_empty() {
        return "Pending".into();
    }
    if c.certificate.is_some() {
        v.push("Issued");
    }
    v.join(",")
}

pub fn duration_text(c: &Csr) -> String {
    match c.expiration {
        None => "<none>".into(),
        Some(s) if s % 86400 == 0 => format!("{}d", s / 86400),
        Some(s) if s % 3600 == 0 => format!("{}h", s / 3600),
        Some(s) if s % 60 == 0 => format!("{}m", s / 60),
        Some(s) => format!("{s}s"),
    }
}

fn conds_json(c: &Csr) -> String {
    json::arr(c.conditions.iter().map(|x| {
        Obj::new()
            .s("type", &x.kind)
            .s("status", "True")
            .s("reason", &x.reason)
            .s("message", &x.message)
            .s("lastUpdateTime", &crate::k8s::rfc3339(x.time))
            .s("lastTransitionTime", &crate::k8s::rfc3339(x.time))
            .finish()
    }))
}

pub fn to_json(c: &Csr) -> String {
    let mut spec = Obj::new()
        .s("request", &c.request)
        .s("signerName", &c.signer)
        .raw("usages", &json::str_arr(&c.usages))
        .s("username", &c.username)
        .raw("groups", &json::str_arr(&c.groups));
    if let Some(e) = c.expiration {
        spec = spec.n("expirationSeconds", e);
    }
    let mut status = Obj::new();
    if !c.conditions.is_empty() {
        status = status.raw("conditions", &conds_json(c));
    }
    if let Some(cert) = &c.certificate {
        status = status.s("certificate", cert);
    }
    Obj::new()
        .s("apiVersion", "certificates.k8s.io/v1")
        .s("kind", "CertificateSigningRequest")
        .raw(
            "metadata",
            &crate::k8s::meta_json(&c.meta, &format!("csr-{}", c.meta.name), c.created),
        )
        .raw("spec", &spec.finish())
        .raw("status", &status.finish())
        .finish()
}

pub fn persist_json(s: &crate::state::State) -> String {
    json::arr(s.csrs.values().map(elem_json))
}

/// 一个 CSR 在状态快照里的样子
pub fn elem_json(c: &Csr) -> String {
    {
        Obj::new()
            .raw("meta", &crate::persist::meta_obj_pub(&c.meta))
            .s("request", &c.request)
            .s("signer", &c.signer)
            .raw("usages", &json::str_arr(&c.usages))
            .raw(
                "expiration",
                &c.expiration.map(|e| e.to_string()).unwrap_or("null".into()),
            )
            .s("username", &c.username)
            .raw("groups", &json::str_arr(&c.groups))
            .raw(
                "conditions",
                &json::arr(c.conditions.iter().map(|x| {
                    Obj::new()
                        .s("type", &x.kind)
                        .s("reason", &x.reason)
                        .s("message", &x.message)
                        .n("time", x.time)
                        .finish()
                })),
            )
            .raw(
                "certificate",
                &c.certificate
                    .as_deref()
                    .map(json::esc)
                    .unwrap_or("null".into()),
            )
            .n("created", c.created)
            .finish()
    }
}

pub fn restore(s: &mut crate::state::State, j: &Json) -> Result<(), String> {
    for x in j.get("csrs").and_then(Json::arr).unwrap_or(&[]) {
        restore_elem(s, x)?;
    }
    Ok(())
}

/// 从快照里的一个对象恢复一个 CSR
pub fn restore_elem(s: &mut crate::state::State, x: &Json) -> Result<(), String> {
    let strs = |x: Option<&Json>| -> Vec<String> {
        x.and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|v| v.str().map(String::from))
            .collect()
    };
    {
        let g = |k: &str| x.get(k).and_then(Json::str).unwrap_or("").to_string();
        let c = Csr {
            meta: crate::persist::meta_from_pub(x.get("meta"))?,
            request: g("request"),
            signer: g("signer"),
            usages: strs(x.get("usages")),
            expiration: x.get("expiration").and_then(Json::u64),
            username: g("username"),
            groups: strs(x.get("groups")),
            conditions: x
                .get("conditions")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .map(|c| Cond {
                    kind: c.get("type").and_then(Json::str).unwrap_or("").into(),
                    reason: c.get("reason").and_then(Json::str).unwrap_or("").into(),
                    message: c.get("message").and_then(Json::str).unwrap_or("").into(),
                    time: c.get("time").and_then(Json::u64).unwrap_or(0),
                })
                .collect(),
            certificate: x.get("certificate").and_then(Json::str).map(String::from),
            created: x.get("created").and_then(Json::u64).unwrap_or(0),
        };
        s.csrs.insert(c.meta.name.clone(), c);
    }
    Ok(())
}
