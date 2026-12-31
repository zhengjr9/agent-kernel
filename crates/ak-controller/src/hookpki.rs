//! Hook 签名的证书链（X.509）和复制的信任配置。
//!
//! 除了按密钥名的 `--hook-keys`（HMAC / Ed25519，见 governance.rs），Hook 还可以用**证书**签名：
//! 集群的 CA（信任列表里的 X.509 CA 证书）给每个签名者签一张签名证书（Ed25519、ECDSA P-256 或 RSA 的公钥），
//! 注册时带上证书链（`chain=`，base64url 的 DER：签名证书在前，中间 CA 在后）和用签名证书的私钥做的签名
//! （`sig=x509:十六进制`，覆盖的内容和密钥签名一样是 `ak-hook-v1…` / `ak-hook-v2…`）。控制面校验：
//!
//! - 链：签名证书 → 链里的中间 CA（`basicConstraints` 的 `cA`，有 `keyUsage` 时要 `keyCertSign`）→ 信任列表里的 CA，
//!   每一张的签名（Ed25519、ECDSA P-256 SHA-256、RSA PKCS#1 SHA-256）、Issuer 和上一级的 Subject 一致；
//!   签名证书不能是 CA，有 `keyUsage` 时要 `digitalSignature`，有 `extKeyUsage` 时要 `codeSigning`（或 any）；
//!   不认识的关键（critical）扩展一律拒绝；链最多 4 张。
//! - 有效期：链上每一张（包括信任列表里的 CA）都要在有效期里。装上的 Hook 在链上最早的 `notAfter` 到了时卸载
//!   （审计 `hook.expired`）。
//! - 吊销：信任列表里的 CA 签的 CRL（X.509 v2 CRL，签名校验过）列出的序列号：链上的证书被吊销时不收，
//!   用它签的、已经装上的 Hook 马上卸载（审计 `hook.revoked`，节点上也卸）。
//! - 轮换：信任列表里可以同时有几个 CA（新旧 CA 并存，签名证书换成新 CA 签的以后再去掉旧 CA）；
//!   签名证书到期前换一张新的就行，旧证书签的 Hook 到期时卸载。去掉一个 CA 不卸载它签过的 Hook（和删掉密钥一样）。
//!
//! **信任配置复制**：`PUT /hooktrust`（`akctl hook trust set`）设的密钥表（和 `--hook-keys` 同样的格式）、
//! CA 证书和 CRL 存在状态里，随持久化保存、随高可用复制给每个副本，副本不用各自放一份密钥文件；
//! `GET /hooktrust` 看概要（不含 HMAC 密钥），`GET /hooktrust/crl` 是控制面分发的 CRL（PEM）。
//! `--hook-keys` 文件照旧是每个副本自己的（两边的密钥合在一起用，同名的按复制的那份）。
//!
//! 不做：CRL 只认信任列表里的 CA 签的（中间 CA 签的证书要按中间 CA 吊销时，把中间 CA 也放进信任列表）、
//! OCSP、名字约束和策略扩展、`pathLenConstraint`（链长只按最多 4 张）、CRL 的增量（delta CRL）和分区。
use crate::certs::{der, pem_decode, pem_encode, seq, tlv, tlv_full};
use crate::governance::HookKey;
use crate::json::{self, Json, Obj};

const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_RSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const OID_EC_PUBKEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
const EXT_BASIC: &[u8] = &[0x55, 0x1d, 0x13];
const EXT_KU: &[u8] = &[0x55, 0x1d, 0x0f];
const EXT_EKU: &[u8] = &[0x55, 0x1d, 0x25];
/// 认识、可以是关键扩展的：subjectKeyIdentifier、authorityKeyIdentifier、subjectAltName、CRL 号
const EXT_KNOWN: &[&[u8]] = &[
    &[0x55, 0x1d, 0x0e],
    &[0x55, 0x1d, 0x23],
    &[0x55, 0x1d, 0x11],
    &[0x55, 0x1d, 0x14],
];
const EKU_CODE_SIGNING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03];
const EKU_ANY: &[u8] = &[0x55, 0x1d, 0x25, 0x00];
/// keyUsage 的位（BIT STRING 里第一个字节的最高位是第 0 位）
const KU_DIGITAL_SIGNATURE: u16 = 0x8000;
const KU_CERT_SIGN: u16 = 0x0400;
const KU_CRL_SIGN: u16 = 0x0200;
/// 链最多几张（签名证书加中间 CA）
pub const MAX_CHAIN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyAlg {
    Ed25519,
    P256,
    Rsa,
}

/// 解析出来的证书（只有校验要用的部分）
#[derive(Debug, Clone, PartialEq)]
pub struct Cert {
    pub der: Vec<u8>,
    /// tbsCertificate 的整个 TLV（签名覆盖它）
    tbs: Vec<u8>,
    sig_alg: Vec<u8>,
    sig: Vec<u8>,
    /// 序列号（INTEGER 的内容，去掉前导 0）
    pub serial: Vec<u8>,
    /// Issuer / Subject 的整个 TLV（按字节比较）
    pub issuer: Vec<u8>,
    pub subject: Vec<u8>,
    pub cn: String,
    pub not_before: u64,
    pub not_after: u64,
    pub key_alg: KeyAlg,
    /// 公钥：Ed25519 的 32 字节、P-256 的未压缩点、RSA 的 RSAPublicKey DER
    pub key: Vec<u8>,
    pub ca: bool,
    pub key_usage: Option<u16>,
    pub eku: Option<Vec<Vec<u8>>>,
}

/// 解析出来的 CRL
#[derive(Debug, Clone, PartialEq)]
pub struct Crl {
    pub der: Vec<u8>,
    tbs: Vec<u8>,
    sig_alg: Vec<u8>,
    sig: Vec<u8>,
    pub issuer: Vec<u8>,
    pub this_update: u64,
    pub next_update: Option<u64>,
    /// 吊销的序列号（去掉前导 0）
    pub revoked: Vec<Vec<u8>>,
}

fn bad(what: &str) -> String {
    format!("could not parse the {what}")
}

/// 去掉 INTEGER 的前导 0
fn strip_int(b: &[u8]) -> Vec<u8> {
    let mut i = 0;
    while i + 1 < b.len() && b[i] == 0 {
        i += 1;
    }
    b[i..].to_vec()
}

pub fn serial_hex(serial: &[u8]) -> String {
    ak_proto::hex_encode(serial)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// UTCTime（`YYMMDDHHMMSSZ`）或 GeneralizedTime（`YYYYMMDDHHMMSSZ`）→ Unix 秒
fn parse_time(tag: u8, body: &[u8]) -> Option<u64> {
    let s = core::str::from_utf8(body).ok()?.strip_suffix('Z')?;
    let (y, rest) = match tag {
        0x17 if s.len() == 12 => {
            let yy: i64 = s[..2].parse().ok()?;
            (if yy < 50 { 2000 + yy } else { 1900 + yy }, &s[2..])
        }
        0x18 if s.len() == 14 => (s[..4].parse().ok()?, &s[4..]),
        _ => return None,
    };
    if !rest.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n = |i: usize| rest[i..i + 2].parse::<u32>().ok();
    let (mo, d, h, mi, se) = (n(0)?, n(2)?, n(4)?, n(6)?, n(8)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    let t = days * 86_400 + (h * 3600 + mi * 60 + se) as i64;
    u64::try_from(t).ok()
}

/// Unix 秒 → 证书里的时间（2050 年以前 UTCTime，以后 GeneralizedTime，和 RFC 5280 一样）
pub fn time_der(t: u64) -> Vec<u8> {
    let r = crate::k8s::rfc3339(t);
    let digits: String = r.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits[..4].parse::<u32>().unwrap_or(0) < 2050 {
        der(0x17, format!("{}Z", &digits[2..14]).as_bytes())
    } else {
        der(0x18, format!("{}Z", &digits[..14]).as_bytes())
    }
}

/// Name 里的 CN（没有时空）
fn name_cn(name: &[u8]) -> String {
    let Some((_, mut rdns, _)) = tlv(name) else {
        return String::new();
    };
    while let Some((_, set, rest)) = tlv(rdns) {
        let mut atvs = set;
        while let Some((_, atv, r2)) = tlv(atvs) {
            if let Some((_, oid, r3)) = tlv(atv) {
                if oid == OID_CN {
                    if let Some((_, v, _)) = tlv(r3) {
                        return String::from_utf8_lossy(v).into_owned();
                    }
                }
            }
            atvs = r2;
        }
        rdns = rest;
    }
    String::new()
}

/// AlgorithmIdentifier 里的 OID（和参数）
fn alg_oid(alg: &[u8]) -> Option<(&[u8], &[u8])> {
    let (_, body, _) = tlv(alg)?;
    let (t, oid, params) = tlv(body)?;
    (t == 0x06).then_some((oid, params))
}

/// SubjectPublicKeyInfo → (算法, 公钥)
fn parse_spki(spki: &[u8]) -> Result<(KeyAlg, Vec<u8>), String> {
    let (_, body, _) = tlv(spki).ok_or_else(|| bad("public key"))?;
    let (alg, rest) = tlv_full(body).ok_or_else(|| bad("public key"))?;
    let (_, bits, _) = tlv(rest).ok_or_else(|| bad("public key"))?;
    let key = bits.get(1..).ok_or_else(|| bad("public key"))?.to_vec();
    let (oid, params) = alg_oid(alg).ok_or_else(|| bad("public key"))?;
    let alg = match oid {
        OID_ED25519 if key.len() == 32 => KeyAlg::Ed25519,
        OID_EC_PUBKEY => match tlv(params) {
            Some((0x06, OID_P256, _)) => KeyAlg::P256,
            _ => return Err("only the P-256 curve is supported for EC keys".into()),
        },
        OID_RSA => KeyAlg::Rsa,
        _ => return Err("unsupported public key (want Ed25519, ECDSA P-256 or RSA)".into()),
    };
    Ok((alg, key))
}

/// 用 `key` 校验 `msg` 上的签名（`sig_alg` 是证书 / CRL 的签名算法 OID；None 是按公钥算法定：
/// Hook 本身的签名）
fn verify_sig(key_alg: KeyAlg, key: &[u8], sig_alg: Option<&[u8]>, msg: &[u8], sig: &[u8]) -> bool {
    use ring::signature as rs;
    let algo: &dyn rs::VerificationAlgorithm = match (key_alg, sig_alg) {
        (KeyAlg::Ed25519, None | Some(OID_ED25519)) => &rs::ED25519,
        (KeyAlg::P256, None | Some(OID_ECDSA_SHA256)) => &rs::ECDSA_P256_SHA256_ASN1,
        (KeyAlg::Rsa, None | Some(OID_RSA_SHA256)) => &rs::RSA_PKCS1_2048_8192_SHA256,
        _ => return false,
    };
    rs::UnparsedPublicKey::new(algo, key)
        .verify(msg, sig)
        .is_ok()
}

fn bit_string_u16(b: &[u8]) -> u16 {
    let hi = b.get(1).copied().unwrap_or(0) as u16;
    let lo = b.get(2).copied().unwrap_or(0) as u16;
    (hi << 8) | lo
}

pub fn parse_cert(der_bytes: &[u8]) -> Result<Cert, String> {
    let b = || bad("certificate");
    let (t, body, _) = tlv(der_bytes).ok_or_else(b)?;
    if t != 0x30 {
        return Err(b());
    }
    let (tbs, rest) = tlv_full(body).ok_or_else(b)?;
    let (alg, rest) = tlv_full(rest).ok_or_else(b)?;
    let (_, sigbits, _) = tlv(rest).ok_or_else(b)?;
    let sig = sigbits.get(1..).ok_or_else(b)?.to_vec();
    let (sig_oid, _) = alg_oid(alg).ok_or_else(b)?;
    let (_, mut r, _) = tlv(tbs).ok_or_else(b)?;
    if r.first() == Some(&0xa0) {
        r = tlv(r).ok_or_else(b)?.2;
    }
    let (t, serial, r) = tlv(r).ok_or_else(b)?;
    if t != 0x02 {
        return Err(b());
    }
    let (_, _, r) = tlv(r).ok_or_else(b)?; // signature
    let (issuer, r) = tlv_full(r).ok_or_else(b)?;
    let (_, validity, r) = tlv(r).ok_or_else(b)?;
    let (t1, nb, vr) = tlv(validity).ok_or_else(b)?;
    let (t2, na, _) = tlv(vr).ok_or_else(b)?;
    let not_before = parse_time(t1, nb).ok_or_else(|| bad("certificate's notBefore"))?;
    let not_after = parse_time(t2, na).ok_or_else(|| bad("certificate's notAfter"))?;
    let (subject, r) = tlv_full(r).ok_or_else(b)?;
    let (spki, mut r) = tlv_full(r).ok_or_else(b)?;
    let (key_alg, key) = parse_spki(spki)?;
    let mut ca = false;
    let mut key_usage = None;
    let mut eku = None;
    while let Some((t, v, rest)) = tlv(r) {
        r = rest;
        if t != 0xa3 {
            continue; // issuerUniqueID / subjectUniqueID
        }
        let (_, mut exts, _) = tlv(v).ok_or_else(b)?;
        while let Some((_, ext, rest)) = tlv(exts) {
            exts = rest;
            let (_, oid, er) = tlv(ext).ok_or_else(b)?;
            let (mut t, mut val, mut er) = tlv(er).ok_or_else(b)?;
            let mut critical = false;
            if t == 0x01 {
                critical = val.first().is_some_and(|x| *x != 0);
                (t, val, er) = tlv(er).ok_or_else(b)?;
            }
            let _ = (t, er);
            match oid {
                EXT_BASIC => {
                    let (_, bc, _) = tlv(val).ok_or_else(b)?;
                    if let Some((0x01, v, _)) = tlv(bc) {
                        ca = v.first().is_some_and(|x| *x != 0);
                    }
                }
                EXT_KU => {
                    let (_, bits, _) = tlv(val).ok_or_else(b)?;
                    key_usage = Some(bit_string_u16(&[&[0], bits].concat()[1..]));
                }
                EXT_EKU => {
                    let (_, mut list, _) = tlv(val).ok_or_else(b)?;
                    let mut v = Vec::new();
                    while let Some((_, oid, rest)) = tlv(list) {
                        v.push(oid.to_vec());
                        list = rest;
                    }
                    eku = Some(v);
                }
                o if EXT_KNOWN.contains(&o) => {}
                _ if critical => {
                    return Err(format!(
                        "certificate has an unknown critical extension {}",
                        ak_proto::hex_encode(oid)
                    ))
                }
                _ => {}
            }
        }
    }
    Ok(Cert {
        der: der_bytes.to_vec(),
        tbs: tbs.to_vec(),
        sig_alg: sig_oid.to_vec(),
        sig,
        serial: strip_int(serial),
        issuer: issuer.to_vec(),
        subject: subject.to_vec(),
        cn: name_cn(subject),
        not_before,
        not_after,
        key_alg,
        key,
        ca,
        key_usage,
        eku,
    })
}

impl Cert {
    /// `self` 签了 `c`（Issuer 和 Subject 一致、签名对）
    fn signed(&self, c: &[u8], c_issuer: &[u8], sig_alg: &[u8], tbs: &[u8], sig: &[u8]) -> bool {
        let _ = c;
        self.subject == c_issuer && verify_sig(self.key_alg, &self.key, Some(sig_alg), tbs, sig)
    }
    fn issued(&self, c: &Cert) -> bool {
        self.signed(&c.der, &c.issuer, &c.sig_alg, &c.tbs, &c.sig)
    }
    fn can_sign_certs(&self) -> bool {
        self.ca && self.key_usage.is_none_or(|k| k & KU_CERT_SIGN != 0)
    }
    /// 证书 DER 的 SHA-256（前 16 个十六进制字符，Hook 的签名者里记它是哪个 CA）
    pub fn fingerprint(&self) -> String {
        let d = ring::digest::digest(&ring::digest::SHA256, &self.der);
        ak_proto::hex_encode(&d.as_ref()[..8])
    }
    /// 用这张证书的公钥校验 Hook 的签名
    pub fn verify_message(&self, msg: &[u8], sig: &[u8]) -> bool {
        verify_sig(self.key_alg, &self.key, None, msg, sig)
    }
}

pub fn parse_crl(der_bytes: &[u8]) -> Result<Crl, String> {
    let b = || bad("CRL");
    let (_, body, _) = tlv(der_bytes).ok_or_else(b)?;
    let (tbs, rest) = tlv_full(body).ok_or_else(b)?;
    let (alg, rest) = tlv_full(rest).ok_or_else(b)?;
    let (_, sigbits, _) = tlv(rest).ok_or_else(b)?;
    let sig = sigbits.get(1..).ok_or_else(b)?.to_vec();
    let (sig_oid, _) = alg_oid(alg).ok_or_else(b)?;
    let (_, mut r, _) = tlv(tbs).ok_or_else(b)?;
    if r.first() == Some(&0x02) {
        r = tlv(r).ok_or_else(b)?.2; // version
    }
    let (_, _, r) = tlv(r).ok_or_else(b)?; // signature
    let (issuer, r) = tlv_full(r).ok_or_else(b)?;
    let (t, tu, mut r) = tlv(r).ok_or_else(b)?;
    let this_update = parse_time(t, tu).ok_or_else(|| bad("CRL's thisUpdate"))?;
    let mut next_update = None;
    if let Some((t @ (0x17 | 0x18), nu, rest)) = tlv(r) {
        next_update = Some(parse_time(t, nu).ok_or_else(|| bad("CRL's nextUpdate"))?);
        r = rest;
    }
    let mut revoked = Vec::new();
    if let Some((0x30, mut list, _)) = tlv(r) {
        while let Some((_, entry, rest)) = tlv(list) {
            let (t, serial, _) = tlv(entry).ok_or_else(b)?;
            if t != 0x02 {
                return Err(b());
            }
            revoked.push(strip_int(serial));
            list = rest;
        }
    }
    Ok(Crl {
        der: der_bytes.to_vec(),
        tbs: tbs.to_vec(),
        sig_alg: sig_oid.to_vec(),
        sig,
        issuer: issuer.to_vec(),
        this_update,
        next_update,
        revoked,
    })
}

/// PEM 里所有的 `label` 块（DER）
pub fn pem_all(text: &str, label: &str) -> Vec<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(&begin) {
        let chunk = &rest[i..];
        match pem_decode(chunk, label) {
            Some(d) => out.push(d),
            None => break,
        }
        let end = format!("-----END {label}-----");
        match chunk.find(&end) {
            Some(j) => rest = &chunk[j + end.len()..],
            None => break,
        }
    }
    out
}

// ------------------------------------------------------------------ 信任配置

/// 复制的信任配置：密钥表（和 `--hook-keys` 同样的格式）、CA 证书（PEM）、CRL（PEM）
#[derive(Debug, Clone, Default)]
pub struct Trust {
    pub keys_text: String,
    pub ca_pem: String,
    pub crl_pem: String,
    /// 改了几次（每次 PUT 加一）、最后一次改的时间、谁改的
    pub generation: u64,
    pub updated: u64,
    pub by: String,
    // 解析出来的（不持久化，读回来时重新解析）
    pub keys: Vec<HookKey>,
    pub cas: Vec<Cert>,
    pub crls: Vec<Crl>,
}

impl Trust {
    /// 解析并检查：CA 证书要是 CA，自签的要验得过自己的签名；CRL 要由其中一个 CA 签（能签 CRL）
    pub fn build(keys_text: &str, ca_pem: &str, crl_pem: &str) -> Result<Trust, String> {
        let keys = crate::governance::parse_keys(keys_text).map_err(|e| format!("keys: {e}"))?;
        let mut cas = Vec::new();
        for d in pem_all(ca_pem, "CERTIFICATE") {
            let c = parse_cert(&d).map_err(|e| format!("CA: {e}"))?;
            if !c.can_sign_certs() {
                return Err(format!(
                    "CA {:?}: not a CA certificate (basicConstraints cA / keyCertSign)",
                    c.cn
                ));
            }
            if c.issuer == c.subject && !c.issued(&c) {
                return Err(format!("CA {:?}: its self-signature does not verify", c.cn));
            }
            cas.push(c);
        }
        if !ca_pem.trim().is_empty() && cas.is_empty() {
            return Err("CA: no CERTIFICATE in the PEM".into());
        }
        let mut crls = Vec::new();
        for d in pem_all(crl_pem, "X509 CRL") {
            let l = parse_crl(&d).map_err(|e| format!("CRL: {e}"))?;
            let ok = cas.iter().any(|a| {
                a.subject == l.issuer
                    && a.key_usage.is_none_or(|k| k & KU_CRL_SIGN != 0)
                    && verify_sig(a.key_alg, &a.key, Some(&l.sig_alg), &l.tbs, &l.sig)
            });
            if !ok {
                return Err(format!(
                    "CRL from {:?} is not signed by a CA in the trust list",
                    name_cn(&l.issuer)
                ));
            }
            crls.push(l);
        }
        if !crl_pem.trim().is_empty() && crls.is_empty() {
            return Err("CRL: no X509 CRL in the PEM".into());
        }
        Ok(Trust {
            keys_text: keys_text.to_string(),
            ca_pem: ca_pem.to_string(),
            crl_pem: crl_pem.to_string(),
            keys,
            cas,
            crls,
            ..Trust::default()
        })
    }

    /// `issuer` 这个 CA 的 CRL 吊销了 `serial`
    pub fn revoked(&self, issuer: &[u8], serial: &[u8]) -> bool {
        self.crls
            .iter()
            .any(|l| l.issuer == issuer && l.revoked.iter().any(|s| s == serial))
    }

    fn ca_by_fp(&self, fp: &str) -> Option<&Cert> {
        self.cas.iter().find(|c| c.fingerprint() == fp)
    }
}

/// 证书签的 Hook 的签名者：`cert:<CN> serial=<十六进制> chain=<中间 CA 的序列号,…> notAfter=<秒> ca=<指纹>`
/// （CN 里的空格写成 `%20`），覆盖注册者身份的后面再加 ` as 用户`
pub struct CertSigner {
    pub cn: String,
    pub serials: Vec<String>,
    pub not_after: u64,
    pub ca: String,
}

pub fn signer_text(s: &CertSigner) -> String {
    format!(
        "cert:{} serial={} chain={} notAfter={} ca={}",
        s.cn.replace('%', "%25").replace(' ', "%20"),
        s.serials.first().map(String::as_str).unwrap_or(""),
        s.serials.get(1..).unwrap_or(&[]).join(","),
        s.not_after,
        s.ca
    )
}

pub fn parse_signer(text: &str) -> Option<CertSigner> {
    let rest = text.strip_prefix("cert:")?;
    let mut f = rest.split(' ');
    let cn = f.next()?.replace("%20", " ").replace("%25", "%");
    let mut s = CertSigner {
        cn,
        serials: Vec::new(),
        not_after: 0,
        ca: String::new(),
    };
    for x in f {
        if let Some(v) = x.strip_prefix("serial=") {
            s.serials.insert(0, v.to_string());
        } else if let Some(v) = x.strip_prefix("chain=") {
            s.serials
                .extend(v.split(',').filter(|x| !x.is_empty()).map(String::from));
        } else if let Some(v) = x.strip_prefix("notAfter=") {
            s.not_after = v.parse().ok()?;
        } else if let Some(v) = x.strip_prefix("ca=") {
            s.ca = v.to_string();
        }
    }
    Some(s)
}

/// 校验证书链和签名：`chain` 是签名证书在前、中间 CA 在后的 DER，`sig` 是十六进制的签名。
/// 先按覆盖身份的 v2，再按 v1。返回记在 Hook 上的签名者
pub fn verify_hook_cert(
    trust: &Trust,
    chain: &[Vec<u8>],
    sig_hex: &str,
    v1: &str,
    v2: &str,
    user: &str,
    now: u64,
) -> Result<String, String> {
    if trust.cas.is_empty() {
        return Err("no hook-signing CA is configured (akctl hook trust set --ca)".into());
    }
    if chain.is_empty() || chain.len() > MAX_CHAIN {
        return Err(format!(
            "the certificate chain must have 1 to {MAX_CHAIN} certificates"
        ));
    }
    let certs: Vec<Cert> = chain
        .iter()
        .map(|d| parse_cert(d))
        .collect::<Result<_, _>>()?;
    let leaf = &certs[0];
    if leaf.ca {
        return Err(format!(
            "certificate {:?} is a CA certificate; sign hooks with a signer certificate it issued",
            leaf.cn
        ));
    }
    if leaf
        .key_usage
        .is_some_and(|k| k & KU_DIGITAL_SIGNATURE == 0)
    {
        return Err(format!(
            "certificate {:?} does not allow digitalSignature",
            leaf.cn
        ));
    }
    if let Some(e) = &leaf.eku {
        if !e.iter().any(|o| o == EKU_CODE_SIGNING || o == EKU_ANY) {
            return Err(format!(
                "certificate {:?}: extKeyUsage has no codeSigning",
                leaf.cn
            ));
        }
    }
    // 建链：一级一级往上找签发者（链里的中间 CA 或者信任列表里的 CA）
    let mut cur = leaf;
    let mut not_after = u64::MAX;
    let mut serials = Vec::new();
    let mut anchor = None;
    for _ in 0..MAX_CHAIN {
        if now < cur.not_before || now > cur.not_after {
            return Err(format!(
                "certificate {:?} (serial {}) is not valid now (valid {} .. {})",
                cur.cn,
                serial_hex(&cur.serial),
                crate::k8s::rfc3339(cur.not_before),
                crate::k8s::rfc3339(cur.not_after)
            ));
        }
        not_after = not_after.min(cur.not_after);
        serials.push(serial_hex(&cur.serial));
        if trust.revoked(&cur.issuer, &cur.serial) {
            return Err(format!(
                "certificate {:?} (serial {}) is revoked",
                cur.cn,
                serial_hex(&cur.serial)
            ));
        }
        if let Some(a) = trust.cas.iter().find(|a| a.issued(cur)) {
            if now < a.not_before || now > a.not_after {
                return Err(format!("CA {:?} is not valid now", a.cn));
            }
            not_after = not_after.min(a.not_after);
            anchor = Some(a);
            break;
        }
        match certs[1..]
            .iter()
            .find(|c| c.can_sign_certs() && c.issued(cur))
        {
            Some(next) => cur = next,
            None => {
                return Err(format!(
                "certificate {:?} is not issued by a trusted CA (or a CA certificate in the chain)",
                cur.cn
            ))
            }
        }
    }
    let anchor = anchor.ok_or("the certificate chain is too long")?;
    let sig = ak_proto::hex_decode(sig_hex).ok_or("signature is not hex")?;
    let signer = CertSigner {
        cn: leaf.cn.clone(),
        serials,
        not_after,
        ca: anchor.fingerprint(),
    };
    if leaf.verify_message(v2.as_bytes(), &sig) {
        return Ok(format!("{} as {user}", signer_text(&signer)));
    }
    if leaf.verify_message(v1.as_bytes(), &sig) {
        return Ok(signer_text(&signer));
    }
    Err(format!(
        "bad signature for certificate {:?} (serial {})",
        leaf.cn, signer.serials[0]
    ))
}

/// 装上的、证书签的 Hook 现在还该不该在：(该卸载, 原因)
pub fn check_signer(trust: &Trust, signer: &str, now: u64) -> Option<(&'static str, String)> {
    let s = parse_signer(signer)?;
    if now > s.not_after {
        return Some((
            "hook.expired",
            format!(
                "certificate {:?} (serial {}) or its CA expired at {}",
                s.cn,
                s.serials.first().map(String::as_str).unwrap_or(""),
                crate::k8s::rfc3339(s.not_after)
            ),
        ));
    }
    let ca = trust.ca_by_fp(&s.ca)?;
    // 链上最后一张由信任列表里的 CA 签，查这个 CA 的 CRL（前面几张由中间 CA 签，中间 CA 的 CRL 不认）
    let serial = s.serials.last()?;
    let raw = ak_proto::hex_decode(serial).unwrap_or_default();
    if trust.revoked(&ca.subject, &raw) {
        return Some((
            "hook.revoked",
            format!(
                "certificate serial {serial} in the chain of {:?} is revoked by the CRL",
                s.cn
            ),
        ));
    }
    None
}

// ------------------------------------------------------------------ 签发（akctl 用）

fn alg_id(oid: &[u8]) -> Vec<u8> {
    if oid == OID_RSA_SHA256 {
        seq(&[der(0x06, oid), der(0x05, &[])])
    } else {
        seq(&[der(0x06, oid)])
    }
}

/// 签名用的私钥（PKCS#8：Ed25519 或 ECDSA P-256）
pub enum SignKey {
    Ed25519(ring::signature::Ed25519KeyPair),
    P256(ring::signature::EcdsaKeyPair),
}

impl SignKey {
    pub fn from_pkcs8(der_key: &[u8]) -> Result<SignKey, String> {
        if let Ok(k) = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(der_key) {
            return Ok(SignKey::Ed25519(k));
        }
        ring::signature::EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            der_key,
            &ring::rand::SystemRandom::new(),
        )
        .map(SignKey::P256)
        .map_err(|_| "need an Ed25519 or ECDSA P-256 private key in PKCS#8".to_string())
    }
    /// PEM（`PRIVATE KEY`）
    pub fn from_pem(text: &str) -> Result<SignKey, String> {
        let d = pem_decode(text, "PRIVATE KEY").ok_or("no PRIVATE KEY (PKCS#8) in the PEM")?;
        SignKey::from_pkcs8(&d)
    }
    /// 新的 Ed25519 密钥：(PKCS#8 DER, 密钥)
    pub fn generate() -> Result<(Vec<u8>, SignKey), String> {
        let pk = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .map_err(|_| "key generation failed")?;
        let k = SignKey::from_pkcs8(pk.as_ref())?;
        Ok((pk.as_ref().to_vec(), k))
    }
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            SignKey::Ed25519(k) => Ok(k.sign(msg).as_ref().to_vec()),
            SignKey::P256(k) => k
                .sign(&ring::rand::SystemRandom::new(), msg)
                .map(|s| s.as_ref().to_vec())
                .map_err(|_| "signing failed".into()),
        }
    }
    fn sig_oid(&self) -> &'static [u8] {
        match self {
            SignKey::Ed25519(_) => OID_ED25519,
            SignKey::P256(_) => OID_ECDSA_SHA256,
        }
    }
    /// SubjectPublicKeyInfo
    pub fn spki(&self) -> Vec<u8> {
        use ring::signature::KeyPair;
        match self {
            SignKey::Ed25519(k) => seq(&[
                seq(&[der(0x06, OID_ED25519)]),
                der(0x03, &[&[0u8][..], k.public_key().as_ref()].concat()),
            ]),
            SignKey::P256(k) => seq(&[
                seq(&[der(0x06, OID_EC_PUBKEY), der(0x06, OID_P256)]),
                der(0x03, &[&[0u8][..], k.public_key().as_ref()].concat()),
            ]),
        }
    }
}

/// Subject / Issuer：只有一个 CN
pub fn name_der(cn: &str) -> Vec<u8> {
    seq(&[der(
        0x31,
        &seq(&[der(0x06, OID_CN), der(0x0c, cn.as_bytes())]),
    )])
}

fn random_serial() -> Result<Vec<u8>, String> {
    let mut serial = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut serial)
        .map_err(|_| "no randomness")?;
    serial[0] = (serial[0] & 0x7f) | 0x01;
    Ok(serial.to_vec())
}

fn ext(id: &[u8], critical: bool, value: Vec<u8>) -> Vec<u8> {
    let mut parts = vec![der(0x06, id)];
    if critical {
        parts.push(der(0x01, &[0xff]));
    }
    parts.push(der(0x04, &value));
    seq(&parts)
}

/// 签一张证书：`ca` 为真时是 CA 证书（keyCertSign、cRLSign），否则是签名证书（digitalSignature、codeSigning）。
/// `issuer` 是签发者的 Subject（自签时就是 `subject`）。返回 DER
#[allow(clippy::too_many_arguments)]
pub fn issue_cert(
    issuer_key: &SignKey,
    issuer: &[u8],
    subject: &[u8],
    spki: &[u8],
    ca: bool,
    not_before: u64,
    not_after: u64,
) -> Result<Vec<u8>, String> {
    let exts = if ca {
        seq(&[
            ext(EXT_BASIC, true, seq(&[der(0x01, &[0xff])])),
            // keyCertSign、cRLSign
            ext(EXT_KU, true, der(0x03, &[0x01, 0x06])),
        ])
    } else {
        seq(&[
            ext(EXT_BASIC, true, seq(&[])),
            // digitalSignature
            ext(EXT_KU, true, der(0x03, &[0x07, 0x80])),
            ext(EXT_EKU, false, seq(&[der(0x06, EKU_CODE_SIGNING)])),
        ])
    };
    let oid = issuer_key.sig_oid();
    let tbs = seq(&[
        der(0xa0, &der(0x02, &[2])),
        der(0x02, &random_serial()?),
        alg_id(oid),
        issuer.to_vec(),
        seq(&[time_der(not_before), time_der(not_after)]),
        subject.to_vec(),
        spki.to_vec(),
        der(0xa3, &exts),
    ]);
    let sig = issuer_key.sign(&tbs)?;
    Ok(seq(&[
        tbs,
        alg_id(oid),
        der(0x03, &[&[0u8][..], &sig].concat()),
    ]))
}

/// 签一份 CRL（X.509 v2）：`serials` 是十六进制的序列号
pub fn issue_crl(
    ca_key: &SignKey,
    ca_subject: &[u8],
    serials: &[String],
    now: u64,
    next: u64,
) -> Result<Vec<u8>, String> {
    let oid = ca_key.sig_oid();
    let mut entries = Vec::new();
    for s in serials {
        let mut raw = ak_proto::hex_decode(s).ok_or_else(|| format!("serial {s:?} is not hex"))?;
        if raw.first().is_some_and(|b| b & 0x80 != 0) {
            raw.insert(0, 0);
        }
        entries.push(seq(&[der(0x02, &raw), time_der(now)]));
    }
    let mut parts = vec![
        der(0x02, &[1]),
        alg_id(oid),
        ca_subject.to_vec(),
        time_der(now),
        time_der(next),
    ];
    if !entries.is_empty() {
        parts.push(seq(&entries));
    }
    let tbs = seq(&parts);
    let sig = ca_key.sign(&tbs)?;
    Ok(seq(&[
        tbs,
        alg_id(oid),
        der(0x03, &[&[0u8][..], &sig].concat()),
    ]))
}

pub fn cert_pem(d: &[u8]) -> String {
    pem_encode(d, "CERTIFICATE")
}
pub fn crl_pem(d: &[u8]) -> String {
    pem_encode(d, "X509 CRL")
}
pub fn key_pem(d: &[u8]) -> String {
    pem_encode(d, "PRIVATE KEY")
}

// ------------------------------------------------------------------ 状态里的信任配置

/// 持久化（复制）的样子
pub fn trust_json(t: &Trust) -> String {
    Obj::new()
        .s("keys", &t.keys_text)
        .s("ca", &t.ca_pem)
        .s("crl", &t.crl_pem)
        .n("generation", t.generation)
        .n("updated", t.updated)
        .s("by", &t.by)
        .finish()
}

pub fn restore_trust(j: &Json) -> Trust {
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let mut t = match Trust::build(&g("keys"), &g("ca"), &g("crl")) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[hooktrust] the replicated trust configuration does not parse: {e}");
            Trust {
                keys_text: g("keys"),
                ca_pem: g("ca"),
                crl_pem: g("crl"),
                ..Trust::default()
            }
        }
    };
    t.generation = n("generation");
    t.updated = n("updated");
    t.by = g("by");
    t
}

/// `GET /hooktrust`：概要（不含 HMAC 密钥）
pub fn summary_json(t: &Trust) -> String {
    let keys = json::arr(t.keys.iter().map(|k| {
        Obj::new()
            .s("name", &k.name)
            .s(
                "kind",
                match k.kind {
                    crate::governance::KeyKind::Hmac(_) => "hmac-sha256",
                    crate::governance::KeyKind::Ed25519(_) => "ed25519",
                },
            )
            .b("revoked", k.revoked)
            .b("identity", k.identity)
            .finish()
    }));
    let cas = json::arr(t.cas.iter().map(|c| {
        Obj::new()
            .s("subject", &c.cn)
            .s("serial", &serial_hex(&c.serial))
            .s("fingerprint", &c.fingerprint())
            .s("notBefore", &crate::k8s::rfc3339(c.not_before))
            .s("notAfter", &crate::k8s::rfc3339(c.not_after))
            .finish()
    }));
    let crls = json::arr(t.crls.iter().map(|l| {
        Obj::new()
            .s("issuer", &name_cn(&l.issuer))
            .s("thisUpdate", &crate::k8s::rfc3339(l.this_update))
            .s(
                "nextUpdate",
                &l.next_update.map(crate::k8s::rfc3339).unwrap_or_default(),
            )
            .raw(
                "revoked",
                &json::str_arr(&l.revoked.iter().map(|s| serial_hex(s)).collect::<Vec<_>>()),
            )
            .finish()
    }));
    Obj::new()
        .n("generation", t.generation)
        .s("updated", &crate::k8s::rfc3339(t.updated))
        .s("by", &t.by)
        .raw("keys", &keys)
        .raw("cas", &cas)
        .raw("crls", &crls)
        .finish()
}

/// `PUT /hooktrust` 的请求体：`{"keys": 文本, "ca": PEM, "crl": PEM}`，没写的字段不变
pub fn update(cur: &Trust, body: &Json, user: &str, now: u64) -> Result<Trust, String> {
    let pick = |k: &str, old: &str| -> String {
        body.get(k)
            .and_then(Json::str)
            .map(String::from)
            .unwrap_or_else(|| old.to_string())
    };
    let keys = pick("keys", &cur.keys_text);
    let ca = pick("ca", &cur.ca_pem);
    let crl = pick("crl", &cur.crl_pem);
    let mut t = Trust::build(&keys, &ca, &crl)?;
    t.generation = cur.generation + 1;
    t.updated = now;
    t.by = user.to_string();
    Ok(t)
}

/// 两边的密钥合在一起：`--hook-keys` 文件（本副本的）和复制的密钥表；同名的按复制的那份
pub fn effective_keys(file: &[HookKey], trust: &Trust) -> Vec<HookKey> {
    let mut out: Vec<HookKey> = file
        .iter()
        .filter(|k| !trust.keys.iter().any(|t| t.name == k.name))
        .cloned()
        .collect();
    out.extend(trust.keys.iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_790_000_000; // 2026 年

    struct Ca {
        key: SignKey,
        subject: Vec<u8>,
        cert: Vec<u8>,
    }

    fn ca(cn: &str, nb: u64, na: u64) -> Ca {
        let (_, key) = SignKey::generate().unwrap();
        let subject = name_der(cn);
        let cert = issue_cert(&key, &subject, &subject, &key.spki(), true, nb, na).unwrap();
        Ca { key, subject, cert }
    }

    fn signer(by: &Ca, cn: &str, ca: bool, nb: u64, na: u64) -> (SignKey, Vec<u8>) {
        let (_, key) = SignKey::generate().unwrap();
        let cert =
            issue_cert(&by.key, &by.subject, &name_der(cn), &key.spki(), ca, nb, na).unwrap();
        (key, cert)
    }

    fn trust(cas: &[&Ca], crl: &str) -> Trust {
        let pem: String = cas.iter().map(|c| cert_pem(&c.cert)).collect();
        Trust::build("", &pem, crl).unwrap()
    }

    #[test]
    fn times_roundtrip() {
        for t in [0u64, 951_782_400, NOW, 2_524_608_000, 4_102_444_800] {
            let d = time_der(t);
            let (tag, body, _) = tlv(&d).unwrap();
            assert_eq!(parse_time(tag, body), Some(t), "{t}");
        }
        assert_eq!(parse_time(0x17, b"991231235959Z"), Some(946_684_799));
    }

    #[test]
    fn chain_signature_expiry_and_revocation() {
        let root = ca("cluster-ca", NOW - 1000, NOW + 100_000);
        let (k, cert) = signer(&root, "alice signer", false, NOW - 100, NOW + 5000);
        let leaf = parse_cert(&cert).unwrap();
        assert_eq!(leaf.cn, "alice signer");
        assert!(!leaf.ca && leaf.eku.is_some());
        let t = trust(&[&root], "");
        let (v1, v2) = ("ak-hook-v1\nmsg", "ak-hook-v2\nalice\nmsg");
        let sig = ak_proto::hex_encode(&k.sign(v1.as_bytes()).unwrap());
        let s = verify_hook_cert(&t, &[cert.clone()], &sig, v1, v2, "alice", NOW).unwrap();
        let p = parse_signer(&s).unwrap();
        assert_eq!((p.cn.as_str(), p.not_after), ("alice signer", NOW + 5000));
        assert_eq!(p.ca, parse_cert(&root.cert).unwrap().fingerprint());
        assert!(check_signer(&t, &s, NOW).is_none());
        // v2（覆盖身份）
        let sig2 = ak_proto::hex_encode(&k.sign(v2.as_bytes()).unwrap());
        assert!(
            verify_hook_cert(&t, &[cert.clone()], &sig2, v1, v2, "alice", NOW)
                .unwrap()
                .ends_with(" as alice")
        );
        // 签错了、过期了、还没生效、不是信任的 CA 签的
        assert!(verify_hook_cert(&t, &[cert.clone()], &sig, "x", "y", "alice", NOW).is_err());
        assert!(
            verify_hook_cert(&t, &[cert.clone()], &sig, v1, v2, "alice", NOW + 6000)
                .unwrap_err()
                .contains("not valid now")
        );
        assert!(check_signer(&t, &s, NOW + 6000).is_some_and(|(k, _)| k == "hook.expired"));
        let other = ca("other-ca", NOW - 1000, NOW + 100_000);
        let (k2, cert2) = signer(&other, "mallory", false, NOW - 100, NOW + 5000);
        let sig3 = ak_proto::hex_encode(&k2.sign(v1.as_bytes()).unwrap());
        assert!(verify_hook_cert(&t, &[cert2], &sig3, v1, v2, "m", NOW)
            .unwrap_err()
            .contains("not issued by a trusted CA"));
        // CA 证书本身不能直接签 Hook
        assert!(verify_hook_cert(&t, &[root.cert.clone()], &sig, v1, v2, "a", NOW).is_err());
        // 中间 CA：信任列表里的 CA → 中间 CA → 签名证书
        let (ik, icert) = signer(&root, "team-ca", true, NOW - 100, NOW + 3000);
        let inter = Ca {
            key: ik,
            subject: name_der("team-ca"),
            cert: icert.clone(),
        };
        let (k3, cert3) = signer(&inter, "bob", false, NOW - 100, NOW + 9000);
        let sig4 = ak_proto::hex_encode(&k3.sign(v1.as_bytes()).unwrap());
        let s3 =
            verify_hook_cert(&t, &[cert3.clone(), icert.clone()], &sig4, v1, v2, "b", NOW).unwrap();
        // 链上最早的 notAfter（中间 CA 的）
        assert_eq!(parse_signer(&s3).unwrap().not_after, NOW + 3000);
        assert!(verify_hook_cert(&t, &[cert3.clone()], &sig4, v1, v2, "b", NOW).is_err());
        // CRL：吊销 alice 的证书和中间 CA
        let crl = issue_crl(
            &root.key,
            &root.subject,
            &[
                serial_hex(&leaf.serial),
                serial_hex(&parse_cert(&icert).unwrap().serial),
            ],
            NOW,
            NOW + 86_400,
        )
        .unwrap();
        let t2 = trust(&[&root], &crl_pem(&crl));
        assert_eq!(t2.crls[0].revoked.len(), 2);
        assert!(
            verify_hook_cert(&t2, &[cert.clone()], &sig, v1, v2, "alice", NOW)
                .unwrap_err()
                .contains("revoked")
        );
        assert!(check_signer(&t2, &s, NOW).is_some_and(|(k, _)| k == "hook.revoked"));
        assert!(check_signer(&t2, &s3, NOW).is_some_and(|(k, _)| k == "hook.revoked"));
        assert!(verify_hook_cert(&t2, &[cert3, icert], &sig4, v1, v2, "b", NOW).is_err());
        // 不是信任的 CA 签的 CRL 不收
        let bad_crl = issue_crl(&other.key, &root.subject, &[], NOW, NOW + 10).unwrap();
        assert!(Trust::build("", &cert_pem(&root.cert), &crl_pem(&bad_crl)).is_err());
        // 轮换：新旧 CA 并存时两边签的都收
        let new_root = ca("cluster-ca-2", NOW - 10, NOW + 100_000);
        let (k5, cert5) = signer(&new_root, "alice-2", false, NOW - 10, NOW + 5000);
        let both = trust(&[&root, &new_root], "");
        let sig5 = ak_proto::hex_encode(&k5.sign(v1.as_bytes()).unwrap());
        assert!(verify_hook_cert(&both, &[cert5.clone()], &sig5, v1, v2, "a", NOW).is_ok());
        assert!(verify_hook_cert(&both, &[cert.clone()], &sig, v1, v2, "a", NOW).is_ok());
        assert!(verify_hook_cert(&t, &[cert5], &sig5, v1, v2, "a", NOW).is_err());
        // 不是 CA 的证书不能放进信任列表
        assert!(Trust::build("", &cert_pem(&cert), "").is_err());
    }

    #[test]
    fn ecdsa_keys_and_json() {
        let pk = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &ring::rand::SystemRandom::new(),
        )
        .unwrap();
        let k = SignKey::from_pkcs8(pk.as_ref()).unwrap();
        let subject = name_der("ec-ca");
        let cert = issue_cert(&k, &subject, &subject, &k.spki(), true, NOW - 5, NOW + 50).unwrap();
        let c = parse_cert(&cert).unwrap();
        assert_eq!(c.key_alg, KeyAlg::P256);
        let t = Trust::build("a hmac 00ff", &cert_pem(&cert), "").unwrap();
        let back = restore_trust(&Json::parse(&trust_json(&t)).unwrap());
        assert_eq!(back.cas.len(), 1);
        assert_eq!(back.keys[0].name, "a");
        let sum = summary_json(&back);
        assert!(sum.contains("ec-ca") && !sum.contains("00ff"), "{sum}");
    }
}
