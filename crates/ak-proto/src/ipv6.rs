//! IPv6 地址（no_std）：解析、按 RFC 5952 格式化、Pod 网络和 Service 的 IPv6 段。
//! 内核、模拟节点和控制面共用。
//!
//! 双栈的地址规划（和 IPv4 一一对应，不用另外分配）：
//! - Pod 网络 `fd00:10:244::/56`（ULA），每个节点一个 /64：节点编号 k 是 `fd00:10:244:k::/64`，
//!   节点自己是 `fd00:10:244:k::1`，节点上的 Pod `10.244.k.h` 对应 `fd00:10:244:k::h`；
//!   整个 /56 是一个二层网段（和 IPv4 的 10.244.0.0/16 一样，邻居发现直接找到别的节点上的 Pod）；
//! - Service 段 `fd00:10:96::/112`（ClusterIP，控制面分配）。
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Pod 网络的 IPv6 前缀 fd00:10:244::/56 的前 7 个字节。
pub const POD_PREFIX6: [u8; 7] = [0xfd, 0x00, 0x00, 0x10, 0x02, 0x44, 0x00];
pub const POD_CIDR6: &str = "fd00:10:244::/56";
/// Service 段 fd00:10:96::/112 的前 14 个字节。
pub const SERVICE_PREFIX6: [u8; 14] = [0xfd, 0, 0, 0x10, 0, 0x96, 0, 0, 0, 0, 0, 0, 0, 0];
pub const SERVICE_CIDR6: &str = "fd00:10:96::/112";

/// 解析 IPv6 地址（`::` 缩写、末尾可以是点分的 IPv4；允许外面带 `[...]`，不带区域 `%…`）。
pub fn parse_ipv6(s: &str) -> Option<[u8; 16]> {
    let s = s
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(s);
    if s.is_empty() || s.contains('%') || !s.contains(':') {
        return None;
    }
    // 拆成 `::` 前后两段
    let (head, tail, compressed) = match s.find("::") {
        Some(i) => {
            if s[i + 2..].contains("::") {
                return None;
            }
            (&s[..i], &s[i + 2..], true)
        }
        None => (s, "", false),
    };
    fn groups(part: &str, last: bool) -> Option<Vec<u16>> {
        let mut v = Vec::new();
        if part.is_empty() {
            return Some(v);
        }
        let items: Vec<&str> = part.split(':').collect();
        for (i, g) in items.iter().enumerate() {
            if last && i == items.len() - 1 && g.contains('.') {
                let a = crate::dns::parse_ipv4(g)?;
                v.push(u16::from_be_bytes([a[0], a[1]]));
                v.push(u16::from_be_bytes([a[2], a[3]]));
                continue;
            }
            if g.is_empty() || g.len() > 4 {
                return None;
            }
            v.push(u16::from_str_radix(g, 16).ok()?);
        }
        Some(v)
    }
    let h = groups(head, !compressed)?;
    let t = groups(tail, true)?;
    let n = h.len() + t.len();
    if (compressed && n > 7) || (!compressed && n != 8) {
        return None;
    }
    let mut all = h;
    all.resize(8 - t.len(), 0);
    all.extend_from_slice(&t);
    let mut o = [0u8; 16];
    for (i, g) in all.iter().enumerate() {
        o[2 * i..2 * i + 2].copy_from_slice(&g.to_be_bytes());
    }
    Some(o)
}

/// 按 RFC 5952 写成文本：小写、去掉前导零、最长的一串（至少两组）零写成 `::`。
pub fn fmt_ipv6(a: &[u8; 16]) -> String {
    let g: Vec<u16> = (0..8)
        .map(|i| u16::from_be_bytes([a[2 * i], a[2 * i + 1]]))
        .collect();
    // 最长的零串（一样长时取前面的）
    let (mut best, mut best_len) = (8, 0);
    let mut i = 0;
    while i < 8 {
        if g[i] == 0 {
            let j = (i..8).find(|&j| g[j] != 0).unwrap_or(8);
            if j - i > best_len {
                best = i;
                best_len = j - i;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    let part = |r: &[u16]| {
        r.iter()
            .map(|x| format!("{x:x}"))
            .collect::<Vec<_>>()
            .join(":")
    };
    if best_len < 2 {
        return part(&g);
    }
    format!("{}::{}", part(&g[..best]), part(&g[best + best_len..]))
}

/// 规范化一个 IPv6 文本（比较前用；不是 IPv6 时返回 None）。
pub fn canonical(s: &str) -> Option<String> {
    parse_ipv6(s).map(|a| fmt_ipv6(&a))
}

/// IPv4 或 IPv6。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpAddr {
    V4([u8; 4]),
    V6([u8; 16]),
}

impl IpAddr {
    /// `10.0.0.1`、`fd00::1`、`[fd00::1]`
    pub fn parse(s: &str) -> Option<IpAddr> {
        crate::dns::parse_ipv4(s)
            .map(IpAddr::V4)
            .or_else(|| parse_ipv6(s).map(IpAddr::V6))
    }
    pub fn text(&self) -> String {
        match self {
            IpAddr::V4(a) => format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]),
            IpAddr::V6(a) => fmt_ipv6(a),
        }
    }
    /// `主机:端口` 里的主机写法：IPv6 带方括号
    pub fn host(&self) -> String {
        match self {
            IpAddr::V4(_) => self.text(),
            IpAddr::V6(a) => format!("[{}]", fmt_ipv6(a)),
        }
    }
    pub fn is_v6(&self) -> bool {
        matches!(self, IpAddr::V6(_))
    }
}

/// `主机:端口` 拆开，IPv6 写成 `[地址]:端口`。没有端口时 port 是 None。
pub fn split_host_port(s: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        return match after.strip_prefix(':') {
            Some(p) => Some((host, Some(p))),
            None if after.is_empty() => Some((host, None)),
            None => None,
        };
    }
    // 没有方括号、冒号不止一个：整个是 IPv6 地址，没有端口
    if s.matches(':').count() > 1 {
        return Some((s, None));
    }
    Some(match s.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (s, None),
    })
}

/// Pod 网络的 IPv6 地址（fd00:10:244::/56）。
pub fn is_pod_ip6(a: &[u8; 16]) -> bool {
    a[..7] == POD_PREFIX6
}

/// Service 段的 IPv6 地址（fd00:10:96::/112）。
pub fn is_service_ip6(a: &[u8; 16]) -> bool {
    a[..14] == SERVICE_PREFIX6
}

/// `10.244.k.h` 对应的 `fd00:10:244:k::h`；不是内核 Pod 网络（10.244.0.0/16）的地址时返回 None
/// （模拟节点的 127.10.0.0/16 没有 IPv6）。
pub fn pod6_of_v4(v4: [u8; 4]) -> Option<[u8; 16]> {
    if v4[0] != 10 || v4[1] != 244 {
        return None;
    }
    let mut o = [0u8; 16];
    o[..7].copy_from_slice(&POD_PREFIX6);
    o[7] = v4[2];
    o[15] = v4[3];
    Some(o)
}

/// 反过来：`fd00:10:244:k::h` → `10.244.k.h`（只认这种一一对应的地址）。
pub fn v4_of_pod6(a: &[u8; 16]) -> Option<[u8; 4]> {
    (is_pod_ip6(a) && a[8..15].iter().all(|b| *b == 0)).then(|| [10, 244, a[7], a[15]])
}

/// 文本形式的 [`pod6_of_v4`]。
pub fn pod6_text(v4: &str) -> Option<String> {
    pod6_of_v4(crate::dns::parse_ipv4(v4)?).map(|a| fmt_ipv6(&a))
}

/// Pod 的 MAC：`0a:58` 加上 IPv4 地址（和 Kubernetes 的 bridge CNI 一样，按地址算，集群里不会重复）。
/// 本地管理的单播地址。
pub fn pod_mac(v4: [u8; 4]) -> [u8; 6] {
    [0x0a, 0x58, v4[0], v4[1], v4[2], v4[3]]
}

/// 由 MAC 算出的链路本地地址（EUI-64，fe80::/64）。
pub fn link_local(mac: [u8; 6]) -> [u8; 16] {
    let mut o = [0u8; 16];
    o[0] = 0xfe;
    o[1] = 0x80;
    o[8] = mac[0] ^ 0x02;
    o[9] = mac[1];
    o[10] = mac[2];
    o[11] = 0xff;
    o[12] = 0xfe;
    o[13] = mac[3];
    o[14] = mac[4];
    o[15] = mac[5];
    o
}

/// `fd00::/8` → (地址, 前缀长度)
pub fn parse_cidr6(s: &str) -> Option<([u8; 16], u8)> {
    let (ip, len) = s.split_once('/')?;
    let a = parse_ipv6(ip)?;
    let len: u8 = len.parse().ok().filter(|l| *l <= 128)?;
    Some((a, len))
}

pub fn in_cidr6(ip: &[u8; 16], (net, len): ([u8; 16], u8)) -> bool {
    let a = u128::from_be_bytes(*ip);
    let n = u128::from_be_bytes(net);
    let mask = if len == 0 {
        0
    } else {
        u128::MAX << (128 - len)
    };
    a & mask == n & mask
}

/// 回环地址：127.0.0.0/8 和 ::1。Pod 发往这些地址的流量只到它自己（每个 Pod 自己的回环）。
pub fn is_loopback(a: &IpAddr) -> bool {
    match a {
        IpAddr::V4(v) => v[0] == 127 && !(v[1] == 10),
        IpAddr::V6(v) => {
            *v == {
                let mut l = [0u8; 16];
                l[15] = 1;
                l
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format() {
        let a = parse_ipv6("fd00:10:244:3::7").unwrap();
        assert_eq!(a[..8], [0xfd, 0, 0, 0x10, 2, 0x44, 0, 3]);
        assert_eq!(a[15], 7);
        assert_eq!(fmt_ipv6(&a), "fd00:10:244:3::7");
        assert_eq!(fmt_ipv6(&parse_ipv6("::").unwrap()), "::");
        assert_eq!(fmt_ipv6(&parse_ipv6("::1").unwrap()), "::1");
        assert_eq!(fmt_ipv6(&parse_ipv6("[FE80::0:0:1]").unwrap()), "fe80::1");
        assert_eq!(
            fmt_ipv6(&parse_ipv6("2001:db8:0:0:1:0:0:1").unwrap()),
            "2001:db8::1:0:0:1"
        );
        assert_eq!(
            fmt_ipv6(&parse_ipv6("2001:db8:1:1:1:1:0:1").unwrap()),
            "2001:db8:1:1:1:1:0:1"
        );
        assert_eq!(
            fmt_ipv6(&parse_ipv6("::ffff:10.1.2.3").unwrap()),
            "::ffff:a01:203"
        );
        for bad in [
            "",
            "1.2.3.4",
            "1::2::3",
            "12345::",
            "1:2:3:4:5:6:7",
            "1:2:3:4:5:6:7:8:9",
            "fe80::1%eth0",
        ] {
            assert!(parse_ipv6(bad).is_none(), "{bad}");
        }
        assert_eq!(
            canonical("FD00:0010:0244:0003:0000:0000:0000:0007").as_deref(),
            Some("fd00:10:244:3::7")
        );
    }

    #[test]
    fn pod_and_service_ranges() {
        let p = pod6_of_v4([10, 244, 3, 7]).unwrap();
        assert_eq!(fmt_ipv6(&p), "fd00:10:244:3::7");
        assert!(is_pod_ip6(&p));
        assert_eq!(v4_of_pod6(&p), Some([10, 244, 3, 7]));
        assert!(pod6_of_v4([127, 10, 1, 2]).is_none());
        assert_eq!(
            pod6_text("10.244.12.1").as_deref(),
            Some("fd00:10:244:c::1")
        );
        let s = parse_ipv6("fd00:10:96::a").unwrap();
        assert!(is_service_ip6(&s) && !is_pod_ip6(&s));
        assert!(in_cidr6(&p, parse_cidr6(POD_CIDR6).unwrap()));
        assert!(!in_cidr6(&s, parse_cidr6(POD_CIDR6).unwrap()));
        assert!(in_cidr6(&s, parse_cidr6("::/0").unwrap()));
        assert_eq!(pod_mac([10, 244, 3, 7]), [0x0a, 0x58, 10, 244, 3, 7]);
        assert_eq!(
            fmt_ipv6(&link_local([0x0a, 0x58, 10, 244, 3, 7])),
            "fe80::858:aff:fef4:307"
        );
        assert!(is_loopback(&IpAddr::parse("::1").unwrap()));
        assert!(is_loopback(&IpAddr::parse("127.0.0.1").unwrap()));
        assert!(!is_loopback(&IpAddr::parse("127.10.1.2").unwrap()));
    }

    #[test]
    fn host_port() {
        assert_eq!(
            split_host_port("[fd00::1]:80"),
            Some(("fd00::1", Some("80")))
        );
        assert_eq!(split_host_port("[fd00::1]"), Some(("fd00::1", None)));
        assert_eq!(split_host_port("fd00::1"), Some(("fd00::1", None)));
        assert_eq!(split_host_port("web:80"), Some(("web", Some("80"))));
        assert_eq!(split_host_port("web"), Some(("web", None)));
        assert_eq!(IpAddr::parse("[fd00::1]").unwrap().host(), "[fd00::1]");
        assert_eq!(IpAddr::parse("10.0.0.1").unwrap().host(), "10.0.0.1");
    }
}
