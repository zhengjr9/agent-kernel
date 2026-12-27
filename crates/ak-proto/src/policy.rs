//! NetworkPolicy 出站白名单的线上写法（控制面算好随 RUN 下发，节点连接之前检查）：
//! 逗号分隔，每项是 `网段[!例外网段…]:端口`，端口是 `*`、`80` 或 `8000-8100`。
//! IPv6 的网段写在方括号里：`[fd00:10:244::/56!fd00:10:244:3::/64]:8080`（IPv4 的检查不认这种项，反之亦然）。
use crate::dns::parse_ipv4;

pub fn parse_cidr(s: &str) -> Option<(u32, u8)> {
    let (ip, len) = s.split_once('/')?;
    let a = parse_ipv4(ip)?;
    let len: u8 = len.parse().ok().filter(|l| *l <= 32)?;
    Some((u32::from_be_bytes(a), len))
}

pub fn in_cidr(ip: u32, (net, len): (u32, u8)) -> bool {
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    ip & mask == net & mask
}

/// 一项是否放行到 `ip:port` 的连接。
pub fn entry_allows(entry: &str, ip: u32, port: u16) -> bool {
    let Some((nets, ports)) = entry.rsplit_once(':') else {
        return false;
    };
    let port_ok = ports == "*"
        || match ports.split_once('-') {
            Some((a, b)) => match (a.parse::<u16>(), b.parse::<u16>()) {
                (Ok(a), Ok(b)) => (a..=b).contains(&port),
                _ => false,
            },
            None => ports.parse::<u16>().ok() == Some(port),
        };
    let mut parts = nets.split('!');
    let net_ok = parts
        .next()
        .and_then(parse_cidr)
        .is_some_and(|c| in_cidr(ip, c))
        && parts.all(|e| parse_cidr(e).is_some_and(|c| !in_cidr(ip, c)));
    port_ok && net_ok
}

fn port_ok(ports: &str, port: u16) -> bool {
    ports == "*"
        || match ports.split_once('-') {
            Some((a, b)) => match (a.parse::<u16>(), b.parse::<u16>()) {
                (Ok(a), Ok(b)) => (a..=b).contains(&port),
                _ => false,
            },
            None => ports.parse::<u16>().ok() == Some(port),
        }
}

/// IPv6 的一项（`[网段!例外…]:端口`）是否放行到 `ip:port` 的连接。
pub fn entry_allows6(entry: &str, ip: &[u8; 16], port: u16) -> bool {
    let Some(rest) = entry.strip_prefix('[') else {
        return false;
    };
    let Some((nets, ports)) = rest.rsplit_once("]:") else {
        return false;
    };
    let mut parts = nets.split('!');
    let net_ok = parts
        .next()
        .and_then(crate::ipv6::parse_cidr6)
        .is_some_and(|c| crate::ipv6::in_cidr6(ip, c))
        && parts
            .all(|e| crate::ipv6::parse_cidr6(e).is_some_and(|c| !crate::ipv6::in_cidr6(ip, c)));
    port_ok(ports, port) && net_ok
}

/// IPv6 地址的白名单检查。
pub fn allows6(list: &str, ip: &[u8; 16], port: u16) -> bool {
    list.split(',')
        .filter(|e| !e.is_empty())
        .any(|e| entry_allows6(e, ip, port))
}

/// 按地址族检查。
pub fn allows_addr(list: &str, ip: &crate::ipv6::IpAddr, port: u16) -> bool {
    match ip {
        crate::ipv6::IpAddr::V4(a) => allows(list, *a, port),
        crate::ipv6::IpAddr::V6(a) => allows6(list, a, port),
    }
}

/// 整个白名单是否放行（`list` 是逗号分隔的若干项）。
pub fn allows(list: &str, ip: [u8; 4], port: u16) -> bool {
    let ip = u32::from_be_bytes(ip);
    list.split(',')
        .filter(|e| !e.is_empty())
        .any(|e| entry_allows(e, ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries() {
        let ip = |x: &str| u32::from_be_bytes(parse_ipv4(x).unwrap());
        assert!(entry_allows(
            "10.0.2.0/24!10.0.2.9/32:8080",
            ip("10.0.2.2"),
            8080
        ));
        assert!(!entry_allows(
            "10.0.2.0/24!10.0.2.9/32:8080",
            ip("10.0.2.9"),
            8080
        ));
        assert!(entry_allows("0.0.0.0/0:*", ip("8.8.8.8"), 1));
        assert!(entry_allows("10.0.0.0/8:8000-8100", ip("10.1.2.3"), 8080));
        assert!(!allows("", [1, 1, 1, 1], 80));
        assert!(allows("1.1.1.1/32:80,10.0.0.0/8:*", [10, 2, 3, 4], 9));
        let v6 = |x: &str| crate::ipv6::parse_ipv6(x).unwrap();
        let list = "10.0.0.0/8:*,[fd00:10:244::/56!fd00:10:244:3::/64]:8080";
        assert!(allows6(list, &v6("fd00:10:244:2::5"), 8080));
        assert!(!allows6(list, &v6("fd00:10:244:3::5"), 8080));
        assert!(!allows6(list, &v6("fd00:10:244:2::5"), 80));
        assert!(!allows6(list, &v6("2001:db8::1"), 8080));
        // 两种地址族互不相干
        assert!(!allows("[::/0]:*", [10, 0, 0, 1], 1));
        assert!(allows6("[::/0]:*", &v6("2001:db8::1"), 1));
        assert!(!allows6("0.0.0.0/0:*", &v6("2001:db8::1"), 1));
    }
}
