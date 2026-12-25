//! 客户端证书认证（`akd --client-ca FILE`，和 kube-apiserver 的 `--client-ca-file` 一样）：
//! HTTPS 握手时请求客户端证书，证书链由 rustls 按这个 CA 校验（过期、签名、用途 clientAuth）；
//! 证书的 Subject 里 CN 是用户名，每个 O 是一个组，再加上 `system:authenticated`。
//! 不带证书的连接照常用令牌认证；同一个请求既有有效令牌又有证书时以令牌为准。
//! 证书不是这个 CA 签的，握手直接失败（和 k8s 一样）。
//!
//! 这里只解析 Subject：DER 的 Certificate → tbsCertificate → 跳过 version、serialNumber、
//! signature、issuer、validity → subject（RDNSequence）。
use crate::auth::User;

/// 读一个 DER 的 TLV：返回 (标签, 内容, 剩下的部分)。
fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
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

/// 证书的 Subject：(CN, [O…])。
pub fn subject(der: &[u8]) -> Option<(String, Vec<String>)> {
    let (_, cert, _) = tlv(der)?;
    let (_, tbs, _) = tlv(cert)?;
    let mut rest = tbs;
    // [0] version（可选）
    if rest.first() == Some(&0xa0) {
        rest = tlv(rest)?.2;
    }
    // serialNumber、signature、issuer、validity
    for _ in 0..4 {
        rest = tlv(rest)?.2;
    }
    let (tag, mut name, _) = tlv(rest)?;
    if tag != 0x30 {
        return None;
    }
    let mut cn = String::new();
    let mut orgs = Vec::new();
    while !name.is_empty() {
        let (_, set, more) = tlv(name)?;
        name = more;
        let mut set = set;
        while !set.is_empty() {
            let (_, atv, more) = tlv(set)?;
            set = more;
            let (_, oid, val) = tlv(atv)?;
            let (_, v, _) = tlv(val)?;
            let v = String::from_utf8_lossy(v).into_owned();
            match oid {
                [0x55, 0x04, 0x03] => cn = v,
                [0x55, 0x04, 0x0a] => orgs.push(v),
                _ => {}
            }
        }
    }
    Some((cn, orgs))
}

/// 校验过的客户端证书 → 用户。CN 为空的证书不认。
pub fn user(der: &[u8]) -> Option<User> {
    let (cn, mut groups) = subject(der)?;
    if cn.is_empty() {
        return None;
    }
    groups.push("system:authenticated".into());
    Some(User { name: cn, groups })
}

thread_local! {
    /// 这个连接（每个连接一个线程）握手时出示的、校验通过的客户端证书对应的用户。
    pub static CLIENT: std::cell::RefCell<Option<User>> = const { std::cell::RefCell::new(None) };
}

pub fn current() -> Option<User> {
    CLIENT.with(|c| c.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn der(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        if body.len() < 0x80 {
            v.push(body.len() as u8);
        } else {
            v.push(0x82);
            v.extend_from_slice(&(body.len() as u16).to_be_bytes());
        }
        v.extend_from_slice(body);
        v
    }

    fn rdn(oid: &[u8], val: &str) -> Vec<u8> {
        der(
            0x31,
            &der(0x30, &[der(0x06, oid), der(0x0c, val.as_bytes())].concat()),
        )
    }

    #[test]
    fn reads_cn_and_orgs() {
        let subj = der(
            0x30,
            &[
                rdn(&[0x55, 4, 0x0a], "devs"),
                rdn(&[0x55, 4, 0x0a], "ops"),
                rdn(&[0x55, 4, 3], "jane"),
            ]
            .concat(),
        );
        let tbs = der(
            0x30,
            &[
                der(0xa0, &der(0x02, &[2])),
                der(0x02, &[1, 2, 3]),
                der(0x30, &der(0x06, &[0x2a, 0x86, 0x48])),
                der(0x30, &rdn(&[0x55, 4, 3], "ca")),
                der(
                    0x30,
                    &[der(0x17, b"250101000000Z"), der(0x17, b"350101000000Z")].concat(),
                ),
                subj,
                der(0x30, &[0; 200]),
            ]
            .concat(),
        );
        let cert = der(0x30, &[tbs, der(0x30, &[]), der(0x03, &[0])].concat());
        let u = user(&cert).unwrap();
        assert_eq!(u.name, "jane");
        assert_eq!(u.groups, ["devs", "ops", "system:authenticated"]);
        assert!(subject(&[0x30, 0x05, 1]).is_none());
    }
}
