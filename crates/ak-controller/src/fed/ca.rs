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
    let ca_cert = pem_decode(ca_cert_pem, "CERTIFICATE").ok_or("federation CA: no certificate")?;
    let ca_key = pem_decode(ca_key_pem, "PRIVATE KEY").ok_or("federation CA: no PKCS#8 key")?;
    let issuer = subject_of(&ca_cert).ok_or("federation CA certificate could not be parsed")?;
    let (key, spki) = new_key()?;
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
        seq(&[utc_time(now.saturating_sub(300)), utc_time(now + secs)]),
        name(cn, Some("ak federation gateway")),
        spki,
        der(0xa3, &exts),
    ]);
    let cert = finish(tbs, &ca_key)?;
    Ok((
        pem_encode(&cert, "CERTIFICATE"),
        pem_encode(&key, "PRIVATE KEY"),
    ))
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
}
