//! 最小的 DNS 报文编解码（RFC 1035：A 记录的查询和解析；集群 DNS 还能回答 SRV 和 PTR），
//! 内核、模拟节点和控制面的集群 DNS 共用。
use alloc::string::String;
use alloc::vec::Vec;

/// Service 的虚拟 IP 段 10.96.0.0/16（和控制面分配 ClusterIP 的范围一致）。
pub fn is_service_ip(ip: [u8; 4]) -> bool {
    ip[0] == 10 && ip[1] == 96
}

/// Pod 网络的地址：内核节点在 10.244.0.0/16，模拟节点在 127.10.0.0/16。
pub fn is_pod_ip(ip: [u8; 4]) -> bool {
    (ip[0] == 10 && ip[1] == 244) || (ip[0] == 127 && ip[1] == 10)
}

pub const TYPE_A: u16 = 1;
pub const TYPE_CNAME: u16 = 5;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;
pub const CLASS_IN: u16 = 1;
/// 响应码
pub const NOERROR: u8 = 0;
pub const SERVFAIL: u8 = 2;
pub const NXDOMAIN: u8 = 3;

/// 集群域名后缀。
pub const CLUSTER_DOMAIN: &str = "cluster.local";

/// 镜像容器的 `/etc/resolv.conf` 里的名字服务器（`dnsPolicy: ClusterFirst`）：和 NodeLocal DNSCache 一样是
/// 节点本地的链路本地地址。Linux 程序发往它的 53 端口的 UDP / TCP 查询由节点内核在 socket 层接住，
/// 经控制面链路交给集群 DNS（akd 的 `netsvc::answer`，相当于 CoreDNS），回答原样交回。
pub const NODE_DNS: [u8; 4] = [169, 254, 20, 10];
/// `dnsPolicy: Default` 的名字服务器：“节点的解析器”，查询原样转给集群 DNS 的上游（不答集群里的名字）。
pub const NODE_UPSTREAM_DNS: [u8; 4] = [169, 254, 20, 11];

/// 十六进制编码（线协议里传原始的 DNS 报文）
pub fn to_hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim().as_bytes();
    if s.len() % 2 != 0 {
        return None;
    }
    let v = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    s.chunks(2)
        .map(|p| Some(v(p[0])? << 4 | v(p[1])?))
        .collect()
}

fn push_name(out: &mut Vec<u8>, name: &str) -> Result<(), &'static str> {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("invalid domain name");
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Ok(())
}

/// 构造一个 A 记录查询（递归）。
pub fn query(id: u16, name: &str) -> Result<Vec<u8>, &'static str> {
    query_type(id, name, TYPE_A)
}

/// 构造一个指定类型的查询（`TYPE_AAAA` 查 IPv6 地址）。
pub fn query_type(id: u16, name: &str, ty: u16) -> Result<Vec<u8>, &'static str> {
    let mut q = Vec::with_capacity(32 + name.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00]); // RD
    q.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // QD=1
    push_name(&mut q, name)?;
    q.extend_from_slice(&ty.to_be_bytes());
    q.extend_from_slice(&CLASS_IN.to_be_bytes());
    Ok(q)
}

/// 给查询加上 EDNS（附加段里的 OPT 记录，声明能收 `size` 字节的 UDP 回答）。
/// 内核和模拟节点的解析器都用 1500 字节的缓冲区，声明 1232（DNS 的通行值），
/// 这样集群 DNS 不会把它们的回答截断成要改用 TCP 的 TC 回答。
pub fn with_edns(mut q: Vec<u8>, size: u16) -> Vec<u8> {
    if q.len() >= 12 {
        q[11] = 1; // ARCOUNT=1
        q.extend_from_slice(&[0, 0, 41]); // 根名字、类型 OPT
        q.extend_from_slice(&size.to_be_bytes());
        q.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // 扩展 RCODE / 版本 / 标志、RDLEN=0
    }
    q
}

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

/// 读一个（可能带压缩指针的）名字，返回 (名字, 名字之后的位置)。
fn read_name(b: &[u8], mut i: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut end = None;
    for _ in 0..64 {
        let len = *b.get(i)? as usize;
        if len == 0 {
            return Some((name, end.unwrap_or(i + 1)));
        }
        if len & 0xc0 == 0xc0 {
            let ptr = (u16_at(b, i)? & 0x3fff) as usize;
            end.get_or_insert(i + 2);
            i = ptr;
            continue;
        }
        let label = b.get(i + 1..i + 1 + len)?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(core::str::from_utf8(label).ok()?);
        i += 1 + len;
    }
    None
}

/// 查询报文里的问题：(id, 名字, 类型)。
pub fn parse_query(b: &[u8]) -> Option<(u16, String, u16)> {
    if b.len() < 12 || u16_at(b, 4)? != 1 {
        return None;
    }
    let (name, at) = read_name(b, 12)?;
    Some((u16_at(b, 0)?, name, u16_at(b, at)?))
}

/// 给查询构造响应：`rcode` 响应码，`answers` 是 A 记录（TTL 秒）。
pub fn response(q: &[u8], rcode: u8, answers: &[[u8; 4]], ttl: u32) -> Option<Vec<u8>> {
    let (_, _, _) = parse_query(q)?;
    // 问题部分原样带回
    let (_, qend) = read_name(q, 12)?;
    let qend = qend + 4;
    let mut r = Vec::with_capacity(qend + answers.len() * 16);
    r.extend_from_slice(q.get(..2)?);
    r.push(0x84 | (q[2] & 0x01)); // QR、AA，保留 RD
    r.push(0x80 | (rcode & 0x0f)); // RA
    r.extend_from_slice(&[0, 1]);
    r.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    r.extend_from_slice(&[0, 0, 0, 0]);
    r.extend_from_slice(q.get(12..qend)?);
    for a in answers {
        r.extend_from_slice(&[0xc0, 12]); // 指向问题里的名字
        r.extend_from_slice(&TYPE_A.to_be_bytes());
        r.extend_from_slice(&CLASS_IN.to_be_bytes());
        r.extend_from_slice(&ttl.to_be_bytes());
        r.extend_from_slice(&[0, 4]);
        r.extend_from_slice(a);
    }
    Some(r)
}

/// 一条应答记录。
#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    A([u8; 4]),
    Ptr(String),
    /// 问题里的名字是这个名字的别名（ExternalName Service）
    Cname(String),
    /// 挂在别的名字下面的 A 记录（CNAME 链的目标）
    NamedA(String, [u8; 4]),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
    /// IPv6 地址（AAAA）
    Aaaa([u8; 16]),
    /// 挂在别的名字下面的 AAAA 记录（CNAME 链的目标）
    NamedAaaa(String, [u8; 16]),
}

/// 给查询构造响应：应答记录都挂在问题里的名字下面，`additional` 是附加的 A 记录（SRV 的目标地址）。
pub fn response_records(
    q: &[u8],
    rcode: u8,
    answers: &[Record],
    additional: &[(String, [u8; 4])],
    ttl: u32,
) -> Option<Vec<u8>> {
    let (_, qend) = read_name(q, 12)?;
    let qend = qend + 4;
    let mut r = Vec::with_capacity(qend + answers.len() * 32);
    r.extend_from_slice(q.get(..2)?);
    r.push(0x84 | (q[2] & 0x01));
    r.push(0x80 | (rcode & 0x0f));
    r.extend_from_slice(&[0, 1]);
    r.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    r.extend_from_slice(&[0, 0]);
    r.extend_from_slice(&(additional.len() as u16).to_be_bytes());
    r.extend_from_slice(q.get(12..qend)?);
    let rr = |r: &mut Vec<u8>, ty: u16, data: &[u8]| {
        r.extend_from_slice(&ty.to_be_bytes());
        r.extend_from_slice(&CLASS_IN.to_be_bytes());
        r.extend_from_slice(&ttl.to_be_bytes());
        r.extend_from_slice(&(data.len() as u16).to_be_bytes());
        r.extend_from_slice(data);
    };
    for a in answers {
        if let Record::NamedA(owner, _) | Record::NamedAaaa(owner, _) = a {
            push_name(&mut r, owner).ok()?;
        } else {
            r.extend_from_slice(&[0xc0, 12]);
        }
        let mut data = Vec::new();
        let ty = match a {
            Record::Cname(target) => {
                push_name(&mut data, target).ok()?;
                TYPE_CNAME
            }
            Record::NamedA(_, ip) => {
                data.extend_from_slice(ip);
                TYPE_A
            }
            Record::A(ip) => {
                data.extend_from_slice(ip);
                TYPE_A
            }
            Record::Ptr(name) => {
                push_name(&mut data, name).ok()?;
                TYPE_PTR
            }
            Record::Srv {
                priority,
                weight,
                port,
                target,
            } => {
                data.extend_from_slice(&priority.to_be_bytes());
                data.extend_from_slice(&weight.to_be_bytes());
                data.extend_from_slice(&port.to_be_bytes());
                push_name(&mut data, target).ok()?;
                TYPE_SRV
            }
            Record::Aaaa(ip) | Record::NamedAaaa(_, ip) => {
                data.extend_from_slice(ip);
                TYPE_AAAA
            }
        };
        rr(&mut r, ty, &data);
    }
    for (name, ip) in additional {
        push_name(&mut r, name).ok()?;
        rr(&mut r, TYPE_A, ip);
    }
    Some(r)
}

/// 响应里所有记录（应答、权威、附加）最小的 TTL；没有记录时返回 None。上游的结果缓存这么久。
pub fn min_ttl(b: &[u8]) -> Option<u32> {
    let qd = u16_at(b, 4)?;
    let total = u16_at(b, 6)? as usize + u16_at(b, 8)? as usize + u16_at(b, 10)? as usize;
    let mut i = 12;
    for _ in 0..qd {
        i = read_name(b, i)?.1 + 4;
    }
    let mut min: Option<u32> = None;
    for _ in 0..total {
        let (_, j) = read_name(b, i)?;
        let ttl = u32::from_be_bytes([
            *b.get(j + 4)?,
            *b.get(j + 5)?,
            *b.get(j + 6)?,
            *b.get(j + 7)?,
        ]);
        let len = u16_at(b, j + 8)? as usize;
        min = Some(min.map_or(ttl, |m| m.min(ttl)));
        i = j + 10 + len;
    }
    min
}

/// 解析响应：Ok(地址列表)，或 Err(响应码 / 格式错误)。只认 id 对得上的响应。
pub fn parse_response(b: &[u8], id: u16) -> Result<Vec<[u8; 4]>, &'static str> {
    if b.len() < 12 || u16_at(b, 0) != Some(id) || b[2] & 0x80 == 0 {
        return Err("bad DNS response");
    }
    match b[3] & 0x0f {
        NOERROR => {}
        NXDOMAIN => return Err("no such host"),
        _ => return Err("DNS server failure"),
    }
    let qd = u16_at(b, 4).unwrap_or(0);
    let an = u16_at(b, 6).unwrap_or(0);
    let mut i = 12;
    for _ in 0..qd {
        i = read_name(b, i).ok_or("bad DNS response")?.1 + 4;
    }
    let mut out = Vec::new();
    for _ in 0..an {
        let (_, j) = read_name(b, i).ok_or("bad DNS response")?;
        let ty = u16_at(b, j).ok_or("bad DNS response")?;
        let len = u16_at(b, j + 8).ok_or("bad DNS response")? as usize;
        let data = b.get(j + 10..j + 10 + len).ok_or("bad DNS response")?;
        if ty == TYPE_A && len == 4 {
            out.push([data[0], data[1], data[2], data[3]]);
        }
        i = j + 10 + len;
    }
    if out.is_empty() {
        return Err("no such host");
    }
    Ok(out)
}

/// 解析 AAAA 查询的响应：Ok(IPv6 地址列表)，或 Err(响应码 / 格式错误 / 没有 AAAA 记录)。
pub fn parse_response6(b: &[u8], id: u16) -> Result<Vec<[u8; 16]>, &'static str> {
    if b.len() < 12 || u16_at(b, 0) != Some(id) || b[2] & 0x80 == 0 {
        return Err("bad DNS response");
    }
    match b[3] & 0x0f {
        NOERROR => {}
        NXDOMAIN => return Err("no such host"),
        _ => return Err("DNS server failure"),
    }
    let qd = u16_at(b, 4).unwrap_or(0);
    let an = u16_at(b, 6).unwrap_or(0);
    let mut i = 12;
    for _ in 0..qd {
        i = read_name(b, i).ok_or("bad DNS response")?.1 + 4;
    }
    let mut out = Vec::new();
    for _ in 0..an {
        let (_, j) = read_name(b, i).ok_or("bad DNS response")?;
        let ty = u16_at(b, j).ok_or("bad DNS response")?;
        let len = u16_at(b, j + 8).ok_or("bad DNS response")? as usize;
        let data = b.get(j + 10..j + 10 + len).ok_or("bad DNS response")?;
        if ty == TYPE_AAAA && len == 16 {
            let mut a = [0u8; 16];
            a.copy_from_slice(data);
            out.push(a);
        }
        i = j + 10 + len;
    }
    if out.is_empty() {
        return Err("no IPv6 address");
    }
    Ok(out)
}

/// `a.b.c.d` → 字节
pub fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut o = [0u8; 4];
    let mut n = 0;
    for p in s.split('.') {
        if n == 4 || p.is_empty() || p.len() > 3 {
            return None;
        }
        o[n] = p.parse().ok()?;
        n += 1;
    }
    (n == 4).then_some(o)
}

/// Pod 里的名字按 k8s 的 search 规则依次尝试：`web` → `web.<ns>.svc.cluster.local`；
/// `web.other` → `web.other.svc.cluster.local`，不行再按原样；`x.svc` → `x.svc.cluster.local`；
/// 其他（`www.example.com`）按原样。
pub fn candidates(name: &str, ns: &str) -> Vec<String> {
    let n = name.trim_end_matches('.');
    match n.matches('.').count() {
        0 => alloc::vec![alloc::format!("{n}.{ns}.svc.{CLUSTER_DOMAIN}")],
        _ if n.ends_with(".svc") => alloc::vec![alloc::format!("{n}.{CLUSTER_DOMAIN}")],
        1 => alloc::vec![alloc::format!("{n}.svc.{CLUSTER_DOMAIN}"), n.into()],
        _ => alloc::vec![n.into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_response_roundtrip() {
        let q = query(0x1234, "web.default.svc.cluster.local").unwrap();
        let (id, name, ty) = parse_query(&q).unwrap();
        assert_eq!(
            (id, name.as_str(), ty),
            (0x1234, "web.default.svc.cluster.local", TYPE_A)
        );
        let r = response(&q, NOERROR, &[[10, 96, 0, 10]], 5).unwrap();
        assert_eq!(
            parse_response(&r, 0x1234).unwrap(),
            alloc::vec![[10, 96, 0, 10]]
        );
        let r = response_records(
            &q,
            NOERROR,
            &[
                Record::Srv {
                    priority: 0,
                    weight: 100,
                    port: 80,
                    target: "web.default.svc.cluster.local".into(),
                },
                Record::A([10, 96, 0, 11]),
            ],
            &[("web.default.svc.cluster.local".into(), [10, 96, 0, 10])],
            7,
        )
        .unwrap();
        // 只认 A 记录：SRV 跳过，A 读出来
        assert_eq!(
            parse_response(&r, 0x1234).unwrap(),
            alloc::vec![[10, 96, 0, 11]]
        );
        assert_eq!(min_ttl(&r), Some(7));
        let r = response(&q, NXDOMAIN, &[], 5).unwrap();
        assert_eq!(parse_response(&r, 0x1234), Err("no such host"));
        assert!(parse_response(&r, 0x9999).is_err());
        assert_eq!(
            candidates("web", "default"),
            ["web.default.svc.cluster.local"]
        );
        assert_eq!(
            candidates("example.com", "default"),
            ["example.com.svc.cluster.local", "example.com"]
        );
        assert_eq!(
            candidates("www.example.com", "default"),
            ["www.example.com"]
        );
        assert_eq!(parse_ipv4("10.96.0.10"), Some([10, 96, 0, 10]));
        // AAAA：查询带类型 28，回答里只读 AAAA 记录
        let q6 = query_type(7, "web.default.svc.cluster.local", TYPE_AAAA).unwrap();
        assert_eq!(parse_query(&q6).unwrap().2, TYPE_AAAA);
        let v6 = crate::ipv6::parse_ipv6("fd00:10:96::a").unwrap();
        let r6 = response_records(&q6, NOERROR, &[Record::Aaaa(v6)], &[], 5).unwrap();
        assert_eq!(parse_response6(&r6, 7).unwrap(), alloc::vec![v6]);
        assert!(parse_response(&r6, 7).is_err());
        let empty = response(&q6, NOERROR, &[], 5).unwrap();
        assert_eq!(parse_response6(&empty, 7), Err("no IPv6 address"));
        assert!(is_service_ip([10, 96, 1, 2]));
        assert_eq!(to_hex(&[0, 0xab, 0x10]), "00ab10");
        assert_eq!(from_hex("00AB10"), Some(alloc::vec![0, 0xab, 0x10]));
        assert_eq!(from_hex("0"), None);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex(&to_hex(&q)).unwrap(), q);
    }
}
