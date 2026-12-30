//! 节点（内核内置 agent）与控制面之间的线协议。
//!
//! 一行一条消息：`VERB k=v k=v ...\n`。值里不能有空格和换行，
//! 任意文本（程序、输出、提示词）一律十六进制编码，保证 no_std 端解析简单可靠。
//!
//! 节点 → 控制面：
//! - `HELLO node=<名> cpus=<n> mem_mb=<n> vmx=<on|off|unsupported|locked> nested=<0|1> virt=<vmx|svm|none> l2=<pass|fail|skip> arch=x86_64 caps=<a,b> ver=<v> [ip=<IPv4，有网卡时>] [token=<引导令牌>]`
//! - `CALL task=<id> svc=<Service 名> req=<hex>`（任务调用另一个 Agent 服务，结果用 ANSWER 返回）
//! - `API task=<id> method=<GET|POST|…> path=<hex> body=<hex>`（任务用 api 工具以 Pod 的 ServiceAccount 身份调集群 API，结果用 ANSWER 返回）
//! - `FILE task=<id> op=<read|write|delete|list> path=<hex> data=<hex>`（任务读写挂载的卷，结果用 ANSWER 返回）
//! - `HTTP task=<id> mode=<service|egress> method=<…> url=<hex> body=<hex> [ip=<ClusterIP>]`（http 工具发往 ClusterIP 的请求、`https://` 出站，由控制面处理；ANSWER 的 text 是 `状态码\n响应体`）
//! - `HB node=<名> busy=<0|1> free_mb=<n> done=<n>`
//! - `ASK task=<id> prompt=<hex>`            （任务调用 ask 工具，由控制面回答）
//! - `RESULT task=<id> status=<ok|err> fuel=<n> out=<hex>`
//!
//! 控制面 → 节点：
//! - `WELCOME node=<名> [dns=<集群 DNS 的 UDP 端口>]`
//! - `RUN task=<id> fuel=<n> caps=<a,b> prog=<hex>`
//! - `ANSWER task=<id> text=<hex>` 或 `ANSWER task=<id> error=<hex>`
//! - `PING`
//! - `RESYNC`（请节点重新发 HELLO，比如控制面重启后）
//! - `REJECT reason=<..>`（引导令牌不对）
#![no_std]
extern crate alloc;

pub mod akfs;
pub mod akfs2;
// base64（`file64@` / `file64!` 的二进制文件）
pub mod b64;
pub mod dns;
pub mod policy;
// 双栈：IPv6 地址、Pod 网络和 Service 的 IPv6 段
pub mod ipv6;
// 增量检查点（CKPT 的 base= blen= mid= sum=）
pub mod delta;

use alloc::string::String;
use alloc::vec::Vec;

pub const VERSION: &str = "0.1";

/// Pod 网络的名字（`podnet=l2/<名字>` 的后半段）：小写字母、数字和 `-`，最多 32 个字符。
pub fn valid_net_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// 解析后的一行消息，字段借用自原始行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg<'a> {
    pub verb: &'a str,
    pub fields: Vec<(&'a str, &'a str)>,
}

impl<'a> Msg<'a> {
    pub fn parse(line: &'a str) -> Option<Msg<'a>> {
        let line = line.trim_end_matches(['\r', '\n']).trim();
        if line.is_empty() {
            return None;
        }
        let mut parts = line.split(' ').filter(|p| !p.is_empty());
        let verb = parts.next()?;
        if !verb.bytes().all(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let mut fields = Vec::new();
        for p in parts {
            let (k, v) = p.split_once('=')?;
            fields.push((k, v));
        }
        Some(Msg { verb, fields })
    }

    pub fn get(&self, key: &str) -> Option<&'a str> {
        self.fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.parse().ok()
    }

    /// 取十六进制字段并解码为 UTF-8 文本。
    pub fn get_text(&self, key: &str) -> Option<String> {
        let bytes = hex_decode(self.get(key)?)?;
        String::from_utf8(bytes).ok()
    }
}

/// 消息构造器：`Line::new("RUN").kv("task", "3").text("prog", src).finish()`
pub struct Line(String);

impl Line {
    pub fn new(verb: &str) -> Line {
        Line(String::from(verb))
    }
    /// 普通字段：值中的空格、换行、等号会被替换成 `_`，防止破坏格式。
    pub fn kv(mut self, k: &str, v: &str) -> Line {
        self.0.push(' ');
        self.0.push_str(k);
        self.0.push('=');
        for c in v.chars() {
            self.0.push(if c.is_whitespace() || c == '=' {
                '_'
            } else {
                c
            });
        }
        self
    }
    pub fn num(self, k: &str, v: u64) -> Line {
        let mut buf = [0u8; 20];
        let s = fmt_u64(v, &mut buf);
        self.kv(k, s)
    }
    /// 任意文本字段（十六进制编码）。
    pub fn text(mut self, k: &str, v: &str) -> Line {
        self.0.push(' ');
        self.0.push_str(k);
        self.0.push('=');
        hex_encode_into(v.as_bytes(), &mut self.0);
        self
    }
    pub fn finish(mut self) -> String {
        self.0.push('\n');
        self.0
    }
}

fn fmt_u64(mut v: u64, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    if v == 0 {
        i -= 1;
        buf[i] = b'0';
    }
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    core::str::from_utf8(&buf[i..]).unwrap()
}

const HEX: &[u8; 16] = b"0123456789abcdef";

pub fn hex_encode_into(data: &[u8], out: &mut String) {
    for b in data {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
}

pub fn hex_encode(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    hex_encode_into(data, &mut s);
    s
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    fn nib(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    b.chunks(2)
        .map(|p| Some(nib(p[0])? << 4 | nib(p[1])?))
        .collect()
}

/// 逗号分隔列表，`-` 或空表示空集。
pub fn split_list(s: &str) -> impl Iterator<Item = &str> {
    s.split(',').filter(|x| !x.is_empty() && *x != "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let l = Line::new("RUN")
            .num("task", 42)
            .kv("caps", "kv,ask")
            .text("prog", "1 2 + .\n")
            .finish();
        let m = Msg::parse(&l).unwrap();
        assert_eq!(m.verb, "RUN");
        assert_eq!(m.get_u64("task"), Some(42));
        assert_eq!(m.get_text("prog").as_deref(), Some("1 2 + .\n"));
        assert_eq!(split_list(m.get("caps").unwrap()).count(), 2);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Msg::parse("hello world").is_none());
        assert!(Msg::parse("RUN novalue").is_none());
        assert!(Msg::parse("   ").is_none());
        assert_eq!(hex_decode("zz"), None);
    }

    #[test]
    fn sanitizes_values() {
        let l = Line::new("HELLO").kv("node", "a b=c").finish();
        assert_eq!(l, "HELLO node=a_b_c\n");
    }
}
