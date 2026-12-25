//! NetworkPolicy 出站白名单的线上写法（控制面算好随 RUN 下发，节点连接之前检查）：
//! 逗号分隔，每项是 `网段[!例外网段…]:端口`，端口是 `*`、`80` 或 `8000-8100`。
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
    }
}
