//! 成员集群一侧的网关证书：私钥在成员集群里生成、不离开成员，联邦只签 CSR（证书签名请求）。
//!
//! 1. 加入联邦时联邦先写 Secret `fed-system/fed-gateway`（集群名、联邦名、CA 证书、网关地址、拓扑，还没有证书）；
//! 2. 成员的 akd 看到以后生成 ECDSA P-256 私钥，存在自己的 Secret `fed-system/fed-gateway-key` 里，
//!    把 PKCS#10 请求（CN 是集群名）写进 ConfigMap `fed-system/fed-gateway-csr`；
//! 3. 联邦读到请求，查 CN 是这个集群、签名对得上，给请求里的公钥签证书（SAN 由联邦按集群名和网关地址定），
//!    只把证书写回 `fed-gateway`；
//! 4. 轮换：证书过了有效期的 2/3，或者序列号出现在联邦下发的吊销列表（ConfigMap `fed-system/fed-revoked`）里，
//!    成员换一把新私钥（`next.key`）重新请求，新证书到了以后才换过去，旧私钥丢掉。
//!
//! 网关（`mcs.rs`）用这把私钥和联邦签的证书，拒绝序列号在吊销列表里的对方证书。
use super::{api, ca, GATEWAY_SECRET, NS};
use crate::json::{self, Json};
use crate::Shared;
use std::collections::BTreeMap;
use std::time::Duration;

pub const KEY_SECRET: &str = "fed-gateway-key";
pub const CSR_CONFIGMAP: &str = "fed-gateway-csr";
pub const REVOKED_CONFIGMAP: &str = "fed-revoked";

/// 吊销列表：成员里 ConfigMap `fed-system/fed-revoked` 的 `serials`（一行一个十六进制序列号）
pub fn revoked(s: &crate::state::State) -> Vec<String> {
    s.configmaps
        .get(&(NS.to_string(), REVOKED_CONFIGMAP.to_string()))
        .and_then(|c| c.data.iter().find(|(k, _)| k == "serials"))
        .map(|(_, v)| {
            v.lines()
                .map(|l| l.trim().to_ascii_lowercase())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn secret(s: &crate::state::State, name: &str) -> Option<BTreeMap<String, String>> {
    s.secrets
        .get(&(NS.to_string(), name.to_string()))
        .map(|x| x.data.iter().cloned().collect())
}

/// 网关证书配的私钥：联邦签的证书的公钥是哪把私钥的。老的联邦把私钥直接写在 `fed-gateway` 里，也认。
pub fn key_for(s: &crate::state::State, cert_pem: &str) -> Option<String> {
    let gw = secret(s, GATEWAY_SECRET)?;
    if let Some(k) = gw.get("tls.key").filter(|k| !k.is_empty()) {
        return Some(k.clone());
    }
    let (_, _, _, spki) = ca::cert_info(cert_pem)?;
    let keys = secret(s, KEY_SECRET)?;
    ["tls.key", "next.key"]
        .iter()
        .filter_map(|k| keys.get(*k))
        .find(|k| ca::key_spki(k).as_deref() == Some(spki.as_slice()))
        .cloned()
}

/// 证书该换了吗：过了有效期的 2/3，或者被吊销了
pub fn needs_rotation(cert_pem: &str, revoked: &[String], now: u64) -> bool {
    match ca::cert_info(cert_pem) {
        Some((serial, nb, na, _)) => {
            revoked.contains(&serial) || now >= nb + (na.saturating_sub(nb)) * 2 / 3
        }
        None => true,
    }
}

pub fn start(st: Shared) {
    std::thread::spawn(move || {
        let mut last_err = String::new();
        loop {
            std::thread::sleep(Duration::from_millis(700));
            if !st.lock().unwrap().is_leader() {
                continue;
            }
            match step(&st) {
                Ok(()) => last_err.clear(),
                Err(e) if e != last_err => {
                    eprintln!("[fed-member] gateway certificate: {e}");
                    last_err = e;
                }
                Err(_) => {}
            }
        }
    });
}

fn write(st: &Shared, kind: &str, name: &str, data: &[(&str, String)]) -> Result<(), String> {
    let plural = if kind == "Secret" {
        "secrets"
    } else {
        "configmaps"
    };
    let enc = |v: &str| {
        if kind == "Secret" {
            Json::Str(json::b64_encode(v.as_bytes()))
        } else {
            Json::Str(v.to_string())
        }
    };
    let body = Json::Obj(vec![
        ("apiVersion".into(), Json::Str("v1".into())),
        ("kind".into(), Json::Str(kind.into())),
        (
            "metadata".into(),
            Json::Obj(vec![
                ("name".into(), Json::Str(name.into())),
                ("namespace".into(), Json::Str(NS.into())),
            ]),
        ),
        (
            "data".into(),
            Json::Obj(data.iter().map(|(k, v)| (k.to_string(), enc(v))).collect()),
        ),
    ])
    .to_string();
    let path = format!("/api/v1/namespaces/{NS}/{plural}/{name}");
    let (code, b) = api(st, "PUT", &path, &body);
    let (code, b) = if code == 404 {
        api(
            st,
            "POST",
            &format!("/api/v1/namespaces/{NS}/{plural}"),
            &body,
        )
    } else {
        (code, b)
    };
    if code >= 300 {
        return Err(format!("write {NS}/{name}: HTTP {code}: {b}"));
    }
    Ok(())
}

fn step(st: &Shared) -> Result<(), String> {
    let (gw, keys, csr, revoked) = {
        let s = st.lock().unwrap();
        let csr = s
            .configmaps
            .get(&(NS.to_string(), CSR_CONFIGMAP.to_string()))
            .and_then(|c| c.data.iter().find(|(k, _)| k == "csr.pem"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        (
            secret(&s, GATEWAY_SECRET),
            secret(&s, KEY_SECRET).unwrap_or_default(),
            csr,
            revoked(&s),
        )
    };
    // 还没加入联邦，或者老的联邦自己发私钥：什么都不做
    let Some(gw) = gw else { return Ok(()) };
    let cluster = gw.get("cluster").cloned().unwrap_or_default();
    if cluster.is_empty() || gw.get("tls.key").is_some_and(|k| !k.is_empty()) {
        return Ok(());
    }
    let cert = gw.get("tls.crt").cloned().unwrap_or_default();
    let cur = keys.get("tls.key").cloned().unwrap_or_default();
    let next = keys.get("next.key").cloned().unwrap_or_default();
    let spki_of_cert = ca::cert_info(&cert).map(|c| c.3);
    let now = crate::state::unix_now();
    // 新证书到了：换成新私钥
    if !next.is_empty() && spki_of_cert.is_some() && ca::key_spki(&next) == spki_of_cert {
        write(st, "Secret", KEY_SECRET, &[("tls.key", next)])?;
        eprintln!("[fed-member] switched to the new gateway key (certificate rotated)");
        return Ok(());
    }
    // 要请求的是哪把私钥的证书
    let want_key = if cur.is_empty() {
        let (k, _) = ca::new_key_pem()?;
        write(st, "Secret", KEY_SECRET, &[("tls.key", k.clone())])?;
        eprintln!("[fed-member] generated the gateway key for cluster {cluster}");
        k
    } else if spki_of_cert.is_some() && ca::key_spki(&cur) == spki_of_cert {
        if !needs_rotation(&cert, &revoked, now) {
            return Ok(());
        }
        if next.is_empty() {
            let (k, _) = ca::new_key_pem()?;
            write(
                st,
                "Secret",
                KEY_SECRET,
                &[("tls.key", cur.clone()), ("next.key", k.clone())],
            )?;
            eprintln!("[fed-member] rotating the gateway key (certificate expiring or revoked)");
            k
        } else {
            next
        }
    } else if !next.is_empty() {
        next
    } else {
        // 证书不是这把私钥的（还没签、或者签的是以前的）：请求这把的
        cur
    };
    let pem = ca::make_csr(&want_key, &cluster)?;
    // 同一把私钥的请求不用重写（签名每次不一样）
    let same = crate::certs::pem_decode(&csr, "CERTIFICATE REQUEST")
        .and_then(|d| crate::certs::parse_request(&d).ok())
        .is_some_and(|(_, spki, cn, _)| cn == cluster && Some(spki) == ca::key_spki(&want_key));
    if !same {
        write(
            st,
            "ConfigMap",
            CSR_CONFIGMAP,
            &[("csr.pem", pem), ("cluster", cluster.clone())],
        )?;
        eprintln!("[fed-member] requested a gateway certificate for cluster {cluster}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_point_and_revocation() {
        let now = 1_767_000_000;
        let (ca_crt, ca_key) = ca::generate_ca("t", now).unwrap();
        let (_, spki) = ca::new_key_pem().unwrap();
        // 有效期 900 秒（notBefore 往前倒了 90 秒）：总长 990 秒，从 notBefore 起过了 660 秒该换
        let (crt, serial) =
            ca::issue_for(&ca_crt, &ca_key, "m1", &[], &[], &spki, now, 900).unwrap();
        assert!(!needs_rotation(&crt, &[], now));
        assert!(!needs_rotation(&crt, &[], now + 569));
        assert!(needs_rotation(&crt, &[], now + 570));
        assert!(needs_rotation(&crt, &[serial], now));
        assert!(needs_rotation("not a certificate", &[], now));
    }
}
