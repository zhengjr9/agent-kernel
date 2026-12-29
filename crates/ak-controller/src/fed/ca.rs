//! 联邦 CA：给每个成员集群的联邦网关签证书（双向 TLS）。
//!
//! - CA 是 ECDSA P-256 的自签名证书（basicConstraints CA:TRUE，keyUsage keyCertSign），第一次以
//!   `akd --federation` 启动时生成，存在联邦自己的 Secret `fed-system/fed-ca` 里（随状态持久化）；
//! - 成员集群加入后，联邦给它签一张证书：CN 是集群名，SAN 是 `<集群名>.gateway.fed.ak.agent` 和网关地址的 IP，
//!   extKeyUsage 同时有 serverAuth 和 clientAuth（同一张证书既当网关的服务端证书，也当它访问别的网关时的
//!   客户端证书），连同私钥和 CA 证书写进成员集群的 Secret `fed-system/fed-gateway`；
//! - 网关之间互相校验：服务端只收 CA 签的客户端证书（CN 就是调用方集群），客户端按
//!   `<目标集群>.gateway.fed.ak.agent` 校验服务端证书，所以 A 集群拿着自己的证书也冒充不了 B 集群的网关。
use crate::certs::{der, pem_decode, pem_encode, seq, tlv, tlv_full, utc_time};

const ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const CN: &[u8] = &[0x55, 0x04, 0x03];
const O: &[u8] = &[0x55, 0x04, 0x0a];

/// 网关证书的 DNS 名字。
pub fn gateway_name(cluster: &str) -> String {
    format!("{cluster}.gateway.fed.ak.agent")
}

fn rng() -> ring::rand::SystemRandom {
    ring::rand::SystemRandom::new()
}

fn new_key() -> Result<(Vec<u8>, Vec<u8>), String> {
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng())
        .map_err(|_| "key generation failed")?;
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng())
        .map_err(|_| "key generation failed")?;
    let mut bits = vec![0u8];
    bits.extend_from_slice(kp.public_key().as_ref());
    let spki = seq(&[
        seq(&[der(0x06, EC_PUBLIC_KEY), der(0x06, PRIME256V1)]),
        der(0x03, &bits),
    ]);
    Ok((pkcs8.as_ref().to_vec(), spki))
}

fn sign(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    use ring::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key, &rng())
        .map_err(|_| "federation CA key must be an ECDSA P-256 PKCS#8 key")?;
    Ok(kp
        .sign(&rng(), data)
        .map_err(|_| "signing failed")?
        .as_ref()
        .to_vec())
}

fn name(cn: &str, org: Option<&str>) -> Vec<u8> {
    let rdn = |oid: &[u8], v: &str| der(0x31, &seq(&[der(0x06, oid), der(0x0c, v.as_bytes())]));
    let mut parts = Vec::new();
    if let Some(o) = org {
        parts.push(rdn(O, o));
    }
    parts.push(rdn(CN, cn));
    seq(&parts)
}

fn serial() -> Result<Vec<u8>, String> {
    let mut s = [0u8; 16];
    ring::rand::SecureRandom::fill(&rng(), &mut s).map_err(|_| "no randomness")?;
    s[0] = (s[0] & 0x7f) | 0x01;
    Ok(der(0x02, &s))
}

fn ext(id: &[u8], critical: bool, value: Vec<u8>) -> Vec<u8> {
    let mut parts = vec![der(0x06, id)];
    if critical {
        parts.push(der(0x01, &[0xff]));
    }
    parts.push(der(0x04, &value));
    seq(&parts)
}

fn finish(tbs: Vec<u8>, key: &[u8]) -> Result<Vec<u8>, String> {
    let sig = sign(key, &tbs)?;
    let mut bits = vec![0u8];
    bits.extend_from_slice(&sig);
    Ok(seq(&[
        tbs,
        seq(&[der(0x06, ECDSA_SHA256)]),
        der(0x03, &bits),
    ]))
}

/// 新的自签名 CA：返回 (证书 PEM, 私钥 PEM)。
pub fn generate_ca(cn: &str, now: u64) -> Result<(String, String), String> {
    let (key, spki) = new_key()?;
    let subject = name(cn, Some("ak federation"));
    let exts = seq(&[
        // basicConstraints：CA:TRUE
        ext(&[0x55, 0x1d, 0x13], true, seq(&[der(0x01, &[0xff])])),
        // keyUsage：keyCertSign、cRLSign
        ext(&[0x55, 0x1d, 0x0f], true, der(0x03, &[0x01, 0x06])),
    ]);
    let tbs = seq(&[
        der(0xa0, &der(0x02, &[2])),
        serial()?,
        seq(&[der(0x06, ECDSA_SHA256)]),
        subject.clone(),
        seq(&[
            utc_time(now.saturating_sub(300)),
            utc_time(now + 10 * 365 * 86400),
        ]),
        subject,
        spki,
        der(0xa3, &exts),
    ]);
    let cert = finish(tbs, &key)?;
    Ok((
        pem_encode(&cert, "CERTIFICATE"),
        pem_encode(&key, "PRIVATE KEY"),
    ))
}

/// 证书的 subject（整个 TLV）。
fn subject_of(cert: &[u8]) -> Option<Vec<u8>> {
    let (_, c, _) = tlv(cert)?;
    let (_, tbs, _) = tlv(c)?;
    let mut r = tbs;
    if r.first() == Some(&0xa0) {
        r = tlv(r)?.2;
    }
    r = tlv(r)?.2; // serial
    r = tlv(r)?.2; // signature
    r = tlv(r)?.2; // issuer
    r = tlv(r)?.2; // validity
    Some(tlv_full(r)?.0.to_vec())
}

/// 用 CA 给网关签一张证书：返回 (证书 PEM, 私钥 PEM)。
pub fn issue(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    cn: &str,
    dns: &[String],
    ips: &[[u8; 4]],
    now: u64,
    secs: u64,
) -> Result<(String, String), String> {
    let (key, spki) = new_key()?;
    let (cert, _) = issue_for(ca_cert_pem, ca_key_pem, cn, dns, ips, &spki, now, secs)?;
    Ok((cert, pem_encode(&key, "PRIVATE KEY")))
}

/// 新的 ECDSA P-256 私钥：(私钥 PEM（PKCS#8）, SubjectPublicKeyInfo 的 DER)。
pub fn new_key_pem() -> Result<(String, Vec<u8>), String> {
    let (key, spki) = new_key()?;
    Ok((pem_encode(&key, "PRIVATE KEY"), spki))
}

/// 私钥（PEM）对应的 SubjectPublicKeyInfo。
pub fn key_spki(key_pem: &str) -> Option<Vec<u8>> {
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    let key = pem_decode(key_pem, "PRIVATE KEY")?;
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &key, &rng()).ok()?;
    let mut bits = vec![0u8];
    bits.extend_from_slice(kp.public_key().as_ref());
    Some(seq(&[
        seq(&[der(0x06, EC_PUBLIC_KEY), der(0x06, PRIME256V1)]),
        der(0x03, &bits),
    ]))
}

/// PKCS#10 证书请求（PEM）：Subject 只有 CN，用 `key_pem` 自签名。SAN 不写，由联邦按集群名和网关地址定。
pub fn make_csr(key_pem: &str, cn: &str) -> Result<String, String> {
    let key = pem_decode(key_pem, "PRIVATE KEY").ok_or("no PKCS#8 key")?;
    let spki = key_spki(key_pem).ok_or("the key is not an ECDSA P-256 key")?;
    let cri = seq(&[der(0x02, &[0]), name(cn, None), spki, der(0xa0, &[])]);
    let sig = sign(&key, &cri)?;
    let mut bits = vec![0u8];
    bits.extend_from_slice(&sig);
    let csr = seq(&[cri, seq(&[der(0x06, ECDSA_SHA256)]), der(0x03, &bits)]);
    Ok(pem_encode(&csr, "CERTIFICATE REQUEST"))
}

/// tbsCertificate 里 serial 之后的部分：(serial 的内容, validity 的内容, subjectPublicKeyInfo 的整个 TLV)
fn cert_fields(cert: &[u8]) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let (_, c, _) = tlv(cert)?;
    let (_, tbs, _) = tlv(c)?;
    let mut r = tbs;
    if r.first() == Some(&0xa0) {
        r = tlv(r)?.2;
    }
    let (_, serial, r) = tlv(r)?;
    let r = tlv(r)?.2; // signature
    let r = tlv(r)?.2; // issuer
    let (_, validity, r) = tlv(r)?;
    let r = tlv(r)?.2; // subject
    let (spki, _) = tlv_full(r)?;
    Some((serial.to_vec(), validity.to_vec(), spki.to_vec()))
}

fn hexs(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 证书（DER）的序列号，十六进制
pub fn cert_serial(der_cert: &[u8]) -> Option<String> {
    cert_fields(der_cert).map(|f| hexs(&f.0))
}

/// UTCTime / GeneralizedTime → Unix 时间
fn parse_time(tag: u8, v: &[u8]) -> Option<u64> {
    let t = std::str::from_utf8(v).ok()?.strip_suffix('Z')?;
    let (y, rest) = match tag {
        0x17 => {
            let yy: i64 = t.get(..2)?.parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, t.get(2..)?)
        }
        0x18 => (t.get(..4)?.parse().ok()?, t.get(4..)?),
        _ => return None,
    };
    let n = |i: usize| -> Option<i64> { rest.get(i..i + 2)?.parse().ok() };
    let (mo, d, h, mi, se) = (n(0)?, n(2)?, n(4)?, n(6)?, n(8)?);
    // 公历日期 → 天数（Howard Hinnant 的 days_from_civil）
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + se).ok()
}

/// 证书（PEM）的 (序列号, notBefore, notAfter, SubjectPublicKeyInfo)
pub fn cert_info(cert_pem: &str) -> Option<(String, u64, u64, Vec<u8>)> {
    let c = pem_decode(cert_pem, "CERTIFICATE")?;
    let (serial, validity, spki) = cert_fields(&c)?;
    let (t1, v1, r) = tlv(&validity)?;
    let (t2, v2, _) = tlv(r)?;
    Some((
        hexs(&serial),
        parse_time(t1, v1)?,
        parse_time(t2, v2)?,
        spki,
    ))
}

/// 用 CA 给 `spki` 这个公钥签一张网关证书（私钥不经过联邦）：返回 (证书 PEM, 序列号)。
#[allow(clippy::too_many_arguments)]
pub fn issue_for(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    cn: &str,
    dns: &[String],
    ips: &[[u8; 4]],
    spki: &[u8],
    now: u64,
    secs: u64,
) -> Result<(String, String), String> {
    let ca_cert = pem_decode(ca_cert_pem, "CERTIFICATE").ok_or("federation CA: no certificate")?;
    let ca_key = pem_decode(ca_key_pem, "PRIVATE KEY").ok_or("federation CA: no PKCS#8 key")?;
    let issuer = subject_of(&ca_cert).ok_or("federation CA certificate could not be parsed")?;
    let spki = spki.to_vec();
    // notBefore 往前倒一点防时钟误差：一般 5 分钟，有效期很短的证书按十分之一（轮换按有效期的 2/3 算）
    let back = 300.min(secs / 10);
    let mut san = Vec::new();
    for d in dns {
        san.push(der(0x82, d.as_bytes()));
    }
    for ip in ips {
        san.push(der(0x87, ip));
    }
    let exts = seq(&[
        // keyUsage：digitalSignature
        ext(&[0x55, 0x1d, 0x0f], true, der(0x03, &[0x07, 0x80])),
        // extKeyUsage：serverAuth、clientAuth
        ext(
            &[0x55, 0x1d, 0x25],
            false,
            seq(&[
                der(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]),
                der(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02]),
            ]),
        ),
        ext(&[0x55, 0x1d, 0x13], true, seq(&[])),
        // subjectAltName
        ext(&[0x55, 0x1d, 0x11], false, seq(&san)),
    ]);
    let tbs = seq(&[
        der(0xa0, &der(0x02, &[2])),
        serial()?,
        seq(&[der(0x06, ECDSA_SHA256)]),
        issuer,
        seq(&[utc_time(now.saturating_sub(back)), utc_time(now + secs)]),
        name(cn, Some("ak federation gateway")),
        spki,
        der(0xa3, &exts),
    ]);
    let cert = finish(tbs, &ca_key)?;
    let serial = cert_serial(&cert).unwrap_or_default();
    Ok((pem_encode(&cert, "CERTIFICATE"), serial))
}

/// 双向 TLS 的服务端配置：证书和私钥是自己的，只收 `ca` 签的客户端证书。
pub fn server_config(
    cert_pem: &str,
    key_pem: &str,
    ca_pem: &str,
) -> Result<std::sync::Arc<rustls::ServerConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| format!("gateway certificate: {e}"))?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| format!("gateway key: {e}"))?;
    let roots = roots(ca_pem)?;
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let v = rustls::server::WebPkiClientVerifier::builder_with_provider(
        std::sync::Arc::new(roots),
        provider.clone(),
    )
    .build()
    .map_err(|e| format!("federation CA: {e}"))?;
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_client_cert_verifier(v)
        .with_single_cert(certs, key)
        .map_err(|e| format!("gateway certificate/key: {e}"))?;
    Ok(std::sync::Arc::new(cfg))
}

fn roots(ca_pem: &str) -> Result<rustls::RootCertStore, String> {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
        let c = c.map_err(|e| format!("CA certificate: {e}"))?;
        roots.add(c).map_err(|e| format!("CA certificate: {e}"))?;
    }
    if roots.is_empty() {
        return Err("no CA certificate".into());
    }
    Ok(roots)
}

/// 客户端配置：按 `ca` 校验服务端；带上客户端证书时做双向 TLS。
pub fn client_config(
    ca_pem: Option<&str>,
    client: Option<(&str, &str)>,
) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let roots = match ca_pem {
        Some(ca) => roots(ca)?,
        None => {
            let mut r = rustls::RootCertStore::empty();
            r.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            r
        }
    };
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let b = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots);
    let cfg = match client {
        None => b.with_no_client_auth(),
        Some((cert, key)) => {
            let certs: Vec<CertificateDer<'static>> =
                CertificateDer::pem_slice_iter(cert.as_bytes())
                    .collect::<Result<_, _>>()
                    .map_err(|e| format!("client certificate: {e}"))?;
            let key = PrivateKeyDer::from_pem_slice(key.as_bytes())
                .map_err(|e| format!("client key: {e}"))?;
            b.with_client_auth_cert(certs, key)
                .map_err(|e| format!("client certificate/key: {e}"))?
        }
    };
    Ok(std::sync::Arc::new(cfg))
}

/// 证书的 CN（对端集群名）。
pub fn peer_cn(der_cert: &[u8]) -> Option<String> {
    crate::x509::subject(der_cert).map(|(cn, _)| cn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// 用生成的 CA 和证书真的做一次双向 TLS 握手；别的 CA 签的客户端证书被拒绝。
    #[test]
    fn mutual_tls_with_generated_certificates() {
        let now = crate::state::unix_now();
        let (ca, ca_key) = generate_ca("ak-fed test CA", now).unwrap();
        let (rogue, rogue_key) = generate_ca("rogue CA", now).unwrap();
        let (a_crt, a_key) = issue(
            &ca,
            &ca_key,
            "m1",
            &[gateway_name("m1")],
            &[[127, 0, 0, 1]],
            now,
            3600,
        )
        .unwrap();
        let (b_crt, b_key) =
            issue(&ca, &ca_key, "m2", &[gateway_name("m2")], &[], now, 3600).unwrap();
        let (r_crt, r_key) = issue(
            &rogue,
            &rogue_key,
            "m2",
            &[gateway_name("m2")],
            &[],
            now,
            3600,
        )
        .unwrap();
        let srv = server_config(&a_crt, &a_key, &ca).unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..3 {
                let (tcp, _) = l.accept().unwrap();
                let conn = rustls::ServerConnection::new(srv.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut buf = [0u8; 5];
                if tls.read_exact(&mut buf).is_ok() {
                    let cn = tls
                        .conn
                        .peer_certificates()
                        .and_then(|c| c.first())
                        .and_then(|c| peer_cn(c.as_ref()));
                    seen.push(cn.unwrap_or_default());
                    let _ = tls.write_all(b"ok");
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                } else {
                    seen.push("refused".into());
                }
            }
            seen
        });
        let talk =
            |cfg: std::sync::Arc<rustls::ClientConfig>, sni: &str| -> Result<String, String> {
                let sn = rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap();
                let mut conn = rustls::ClientConnection::new(cfg, sn).unwrap();
                let mut tcp = std::net::TcpStream::connect(addr).unwrap();
                let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
                tls.write_all(b"hello").map_err(|e| e.to_string())?;
                let mut out = String::new();
                tls.read_to_string(&mut out).map_err(|e| e.to_string())?;
                Ok(out)
            };
        let good = client_config(Some(&ca), Some((&b_crt, &b_key))).unwrap();
        assert_eq!(talk(good.clone(), &gateway_name("m1")).unwrap(), "ok");
        // 服务端证书是 m1 的：按 m3 的名字校验通不过
        assert!(talk(good, &gateway_name("m3")).is_err());
        let bad = client_config(Some(&ca), Some((&r_crt, &r_key))).unwrap();
        assert!(talk(bad, &gateway_name("m1")).is_err());
        let seen = h.join().unwrap();
        assert_eq!(seen[0], "m2");
        assert_eq!(seen[2], "refused", "{seen:?}");
    }

    #[test]
    fn csr_signed_without_the_private_key() {
        let now = 1_767_000_000;
        let (ca, ca_key) = generate_ca("ak-fed test CA", now).unwrap();
        // 成员自己生成私钥和 CSR，联邦只拿到 CSR
        let (key, spki) = new_key_pem().unwrap();
        assert_eq!(key_spki(&key).as_deref(), Some(spki.as_slice()));
        let csr = make_csr(&key, "m1").unwrap();
        let der_csr = pem_decode(&csr, "CERTIFICATE REQUEST").unwrap();
        let (_, req_spki, cn, _) = crate::certs::parse_request(&der_csr).unwrap();
        assert_eq!(cn, "m1");
        assert_eq!(req_spki, spki);
        let (crt, serial) = issue_for(
            &ca,
            &ca_key,
            "m1",
            &[gateway_name("m1")],
            &[],
            &req_spki,
            now,
            90,
        )
        .unwrap();
        let (sn, nb, na, cert_spki) = cert_info(&crt).unwrap();
        assert_eq!(sn, serial);
        assert_eq!(cert_spki, spki);
        assert_eq!((nb, na), (now - 9, now + 90));
        // 证书和成员自己的私钥能配成双向 TLS 的服务端
        server_config(&crt, &key, &ca).unwrap();
        // 另一把私钥配不上
        let (other, _) = new_key_pem().unwrap();
        assert_ne!(key_spki(&other).unwrap(), cert_spki);
        assert_eq!(parse_time(0x17, b"261231235959Z"), Some(1_798_761_599));
        assert_eq!(parse_time(0x18, b"20500101000000Z"), Some(2_524_608_000));
    }
}
