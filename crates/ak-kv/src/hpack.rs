//! HPACK（RFC 7541）：HTTP/2 头部的压缩。解码支持静态表、动态表（含大小更新）和哈夫曼编码；
//! 编码用静态表和动态表找完全相同的项或同名的项，字面值在哈夫曼编码更短时用哈夫曼编码。
//! 解码器和编码器各自维护一张动态表：解码器的表跟着对方的编码器，编码器的表跟着对方的解码器，
//! 所以每个头部块都必须按收到 / 发出的顺序处理。
use std::collections::VecDeque;
use std::sync::OnceLock;

/// RFC 7541 附录 A 的静态表（下标从 1 开始，这里第 0 个是第 1 项）
pub const STATIC: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];
/// RFC 7541 附录 B 的哈夫曼编码：每个字节的 (码, 位数)；EOS 是 30 个 1
pub const HUFFMAN: [(u32, u8); 256] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub &'static str);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "hpack: {}", self.0)
    }
}

/// 一项的大小：名字和值的字节数加 32（RFC 7541 4.1）
fn entry_size(n: &[u8], v: &[u8]) -> usize {
    n.len() + v.len() + 32
}

/// 动态表：新的在前（下标 62 是最新的一项）。
#[derive(Debug, Default)]
struct Table {
    ents: VecDeque<(Vec<u8>, Vec<u8>)>,
    size: usize,
    max: usize,
}

impl Table {
    fn new(max: usize) -> Table {
        Table {
            ents: VecDeque::new(),
            size: 0,
            max,
        }
    }
    fn evict(&mut self) {
        while self.size > self.max {
            let Some((n, v)) = self.ents.pop_back() else {
                break;
            };
            self.size -= entry_size(&n, &v);
        }
    }
    fn set_max(&mut self, max: usize) {
        self.max = max;
        self.evict();
    }
    fn add(&mut self, n: Vec<u8>, v: Vec<u8>) {
        let s = entry_size(&n, &v);
        if s > self.max {
            // 比整张表还大：表被清空，这一项也不进表（4.4）
            self.ents.clear();
            self.size = 0;
            return;
        }
        self.size += s;
        self.ents.push_front((n, v));
        self.evict();
    }
    /// 1 起的下标（静态表 1..=61，动态表 62..）
    fn get(&self, i: usize) -> Option<(&[u8], &[u8])> {
        if i == 0 {
            None
        } else if i <= STATIC.len() {
            let (n, v) = STATIC[i - 1];
            Some((n.as_bytes(), v.as_bytes()))
        } else {
            self.ents
                .get(i - STATIC.len() - 1)
                .map(|(n, v)| (n.as_slice(), v.as_slice()))
        }
    }
}

// ------------------------------------------------------------------ 整数和字符串

/// N 位前缀的整数（5.1）。返回值和用掉的字节数。
fn read_int(b: &[u8], n: u8) -> Result<(usize, usize), Error> {
    let first = *b.first().ok_or(Error("truncated integer"))?;
    let mask = ((1u16 << n) - 1) as u8;
    let mut v = (first & mask) as usize;
    if v < mask as usize {
        return Ok((v, 1));
    }
    let mut m = 0u32;
    let mut i = 1;
    loop {
        let c = *b.get(i).ok_or(Error("truncated integer"))?;
        i += 1;
        if m > 28 {
            return Err(Error("integer overflow"));
        }
        v = v
            .checked_add(((c & 0x7f) as usize) << m)
            .ok_or(Error("integer overflow"))?;
        m += 7;
        if c & 0x80 == 0 {
            return Ok((v, i));
        }
    }
}

/// 写 N 位前缀的整数；`flags` 是第一个字节里前缀以外的高位。
fn write_int(out: &mut Vec<u8>, flags: u8, n: u8, mut v: usize) {
    let mask = ((1u16 << n) - 1) as usize;
    if v < mask {
        out.push(flags | v as u8);
        return;
    }
    out.push(flags | mask as u8);
    v -= mask;
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// 哈夫曼解码用的树：每个节点两个孩子，叶子是 `-(符号 + 1)`，0 表示没有。
fn huffman_tree() -> &'static Vec<[i32; 2]> {
    static T: OnceLock<Vec<[i32; 2]>> = OnceLock::new();
    T.get_or_init(|| {
        let mut nodes: Vec<[i32; 2]> = vec![[0, 0]];
        let mut syms: Vec<(u32, u8, i32)> = HUFFMAN
            .iter()
            .enumerate()
            .map(|(s, &(c, l))| (c, l, s as i32))
            .collect();
        syms.push((0x3fff_ffff, 30, 256)); // EOS
        for (code, len, sym) in syms {
            let mut at = 0usize;
            for i in (0..len).rev() {
                let bit = ((code >> i) & 1) as usize;
                if i == 0 {
                    nodes[at][bit] = -(sym + 1);
                } else {
                    if nodes[at][bit] <= 0 {
                        nodes.push([0, 0]);
                        nodes[at][bit] = (nodes.len() - 1) as i32;
                    }
                    at = nodes[at][bit] as usize;
                }
            }
        }
        nodes
    })
}

pub fn huffman_decode(b: &[u8]) -> Result<Vec<u8>, Error> {
    let t = huffman_tree();
    let mut out = Vec::with_capacity(b.len() * 8 / 5);
    let mut at = 0usize;
    // 从上一个符号结束起读了几位、是不是全是 1（结尾的填充必须是 EOS 的前缀，最多 7 位）
    let mut pad_bits = 0u32;
    let mut pad_ones = true;
    for &c in b {
        for i in (0..8).rev() {
            let bit = ((c >> i) & 1) as usize;
            pad_bits += 1;
            pad_ones &= bit == 1;
            let next = t[at][bit];
            if next < 0 {
                let sym = -next - 1;
                if sym == 256 {
                    return Err(Error("EOS in huffman string"));
                }
                out.push(sym as u8);
                at = 0;
                pad_bits = 0;
                pad_ones = true;
            } else if next == 0 {
                return Err(Error("invalid huffman code"));
            } else {
                at = next as usize;
            }
        }
    }
    if pad_bits > 7 || !pad_ones {
        return Err(Error("invalid huffman padding"));
    }
    Ok(out)
}

pub fn huffman_encode(s: &[u8], out: &mut Vec<u8>) {
    let mut acc: u64 = 0;
    let mut n: u32 = 0;
    for &c in s {
        let (code, len) = HUFFMAN[c as usize];
        acc = (acc << len) | code as u64;
        n += len as u32;
        while n >= 8 {
            n -= 8;
            out.push((acc >> n) as u8);
        }
    }
    if n > 0 {
        // 用 EOS 的高位（全 1）补齐
        out.push(((acc << (8 - n)) as u8) | (0xff >> n));
    }
}

fn huffman_len(s: &[u8]) -> usize {
    let bits: usize = s.iter().map(|&c| HUFFMAN[c as usize].1 as usize).sum();
    bits.div_ceil(8)
}

fn read_str(b: &[u8]) -> Result<(Vec<u8>, usize), Error> {
    let h = *b.first().ok_or(Error("truncated string"))? & 0x80 != 0;
    let (len, n) = read_int(b, 7)?;
    let end = n.checked_add(len).ok_or(Error("string too long"))?;
    let raw = b.get(n..end).ok_or(Error("truncated string"))?;
    let s = if h {
        huffman_decode(raw)?
    } else {
        raw.to_vec()
    };
    Ok((s, end))
}

fn write_str(out: &mut Vec<u8>, s: &[u8]) {
    let hl = huffman_len(s);
    if hl < s.len() {
        write_int(out, 0x80, 7, hl);
        huffman_encode(s, out);
    } else {
        write_int(out, 0, 7, s.len());
        out.extend_from_slice(s);
    }
}

// ------------------------------------------------------------------ 解码

pub struct Decoder {
    table: Table,
    /// 我们在 SETTINGS_HEADER_TABLE_SIZE 里告诉对方的上限：对方的大小更新不能超过它
    limit: usize,
}

impl Decoder {
    pub fn new(limit: usize) -> Decoder {
        Decoder {
            table: Table::new(limit),
            limit,
        }
    }

    pub fn table_size(&self) -> usize {
        self.table.size
    }

    /// 解一个完整的头部块（HEADERS 加上所有 CONTINUATION 的内容）。
    pub fn decode(&mut self, b: &[u8]) -> Result<Vec<(String, String)>, Error> {
        let mut out = Vec::new();
        let mut i = 0;
        let mut first = true;
        while i < b.len() {
            let c = b[i];
            if c & 0x80 != 0 {
                // 6.1 索引的项
                let (idx, n) = read_int(&b[i..], 7)?;
                i += n;
                let (name, value) = self.table.get(idx).ok_or(Error("invalid index"))?;
                out.push((lossy(name), lossy(value)));
            } else if c & 0xe0 == 0x20 {
                // 6.3 动态表大小更新：只能出现在块的开头
                if !first {
                    return Err(Error("table size update not at start of block"));
                }
                let (size, n) = read_int(&b[i..], 5)?;
                i += n;
                if size > self.limit {
                    return Err(Error("table size update over the limit"));
                }
                self.table.set_max(size);
                continue;
            } else {
                // 6.2 字面值：01 增量索引（6 位前缀），0000 不索引、0001 永不索引（4 位前缀）
                let indexing = c & 0xc0 == 0x40;
                let prefix = if indexing { 6 } else { 4 };
                let (idx, n) = read_int(&b[i..], prefix)?;
                i += n;
                let name = if idx == 0 {
                    let (s, n) = read_str(&b[i..])?;
                    i += n;
                    s
                } else {
                    self.table
                        .get(idx)
                        .ok_or(Error("invalid name index"))?
                        .0
                        .to_vec()
                };
                let (value, n) = read_str(&b[i..])?;
                i += n;
                out.push((lossy(&name), lossy(&value)));
                if indexing {
                    self.table.add(name, value);
                }
            }
            first = false;
        }
        Ok(out)
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

// ------------------------------------------------------------------ 编码

pub struct Encoder {
    table: Table,
    /// 下一个块开头要发的大小更新
    pending: Option<usize>,
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder::new()
    }
}

impl Encoder {
    pub fn new() -> Encoder {
        Encoder {
            table: Table::new(4096),
            pending: None,
        }
    }

    /// 对方的 SETTINGS_HEADER_TABLE_SIZE：我们的表不超过它（最多用 4096）
    pub fn set_limit(&mut self, limit: usize) {
        let max = limit.min(4096);
        if max != self.table.max {
            self.table.set_max(max);
            self.pending = Some(max);
        }
    }

    /// 编一组头部。`index` 为假的项（比如每次都不一样的 grpc-message）不进动态表。
    pub fn encode(&mut self, headers: &[(&str, &str, bool)], out: &mut Vec<u8>) {
        if let Some(s) = self.pending.take() {
            write_int(out, 0x20, 5, s);
        }
        for &(name, value, index) in headers {
            let (n, v) = (name.as_bytes(), value.as_bytes());
            let mut name_idx = 0;
            let mut full = 0;
            for (i, &(sn, sv)) in STATIC.iter().enumerate() {
                if sn.as_bytes() == n {
                    if name_idx == 0 {
                        name_idx = i + 1;
                    }
                    if sv.as_bytes() == v {
                        full = i + 1;
                        break;
                    }
                }
            }
            if full == 0 {
                for (i, (dn, dv)) in self.table.ents.iter().enumerate() {
                    if dn.as_slice() == n {
                        if name_idx == 0 {
                            name_idx = STATIC.len() + 1 + i;
                        }
                        if dv.as_slice() == v {
                            full = STATIC.len() + 1 + i;
                            break;
                        }
                    }
                }
            }
            if full != 0 {
                write_int(out, 0x80, 7, full);
                continue;
            }
            if index {
                write_int(out, 0x40, 6, name_idx);
            } else {
                write_int(out, 0x00, 4, name_idx);
            }
            if name_idx == 0 {
                write_str(out, n);
            }
            write_str(out, v);
            if index {
                self.table.add(n.to_vec(), v.to_vec());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dehex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    fn dyn_table(d: &Decoder) -> Vec<(String, String)> {
        d.table
            .ents
            .iter()
            .map(|(n, v)| (lossy(n), lossy(v)))
            .collect()
    }

    /// 一组连续的块：(编码, 解出的头部, 之后的动态表, 表的大小)
    type Series<'a> = [(
        &'a str,
        &'a [(&'a str, &'a str)],
        &'a [(&'a str, &'a str)],
        usize,
    )];

    fn series(limit: usize, s: &Series) {
        let mut d = Decoder::new(limit);
        for (hex, want, table, size) in s {
            assert_eq!(d.decode(&dehex(hex)).unwrap(), pairs(want));
            assert_eq!(dyn_table(&d), pairs(table));
            assert_eq!(d.table_size(), *size);
        }
    }

    #[test]
    fn integers_c1() {
        // C.1.1：10 用 5 位前缀；C.1.2：1337 用 5 位前缀；C.1.3：42 在字节边界上
        let mut o = Vec::new();
        write_int(&mut o, 0, 5, 10);
        assert_eq!(o, [0x0a]);
        o.clear();
        write_int(&mut o, 0, 5, 1337);
        assert_eq!(o, [0x1f, 0x9a, 0x0a]);
        assert_eq!(read_int(&o, 5).unwrap(), (1337, 3));
        o.clear();
        write_int(&mut o, 0, 8, 42);
        assert_eq!(o, [0x2a]);
        assert!(read_int(&[0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], 5).is_err());
    }

    #[test]
    fn literals_c2() {
        // C.2.1 带索引的字面值，C.2.2 不索引，C.2.3 永不索引，C.2.4 索引的项
        let mut d = Decoder::new(4096);
        let h = d
            .decode(&dehex(
                "400a 6375 7374 6f6d 2d6b 6579 0d63 7573 746f 6d2d 6865 6164 6572",
            ))
            .unwrap();
        assert_eq!(h, pairs(&[("custom-key", "custom-header")]));
        assert_eq!(d.table_size(), 55);
        let mut d = Decoder::new(4096);
        let h = d
            .decode(&dehex("040c 2f73 616d 706c 652f 7061 7468"))
            .unwrap();
        assert_eq!(h, pairs(&[(":path", "/sample/path")]));
        assert_eq!(d.table_size(), 0);
        let h = d
            .decode(&dehex("1008 7061 7373 776f 7264 0673 6563 7265 74"))
            .unwrap();
        assert_eq!(h, pairs(&[("password", "secret")]));
        assert_eq!(d.table_size(), 0);
        assert_eq!(d.decode(&[0x82]).unwrap(), pairs(&[(":method", "GET")]));
    }

    #[test]
    fn requests_c3_without_huffman() {
        series(
            4096,
            &[
                (
                    "8286 8441 0f77 7777 2e65 7861 6d70 6c65 2e63 6f6d",
                    &[
                        (":method", "GET"),
                        (":scheme", "http"),
                        (":path", "/"),
                        (":authority", "www.example.com"),
                    ],
                    &[(":authority", "www.example.com")],
                    57,
                ),
                (
                    "8286 84be 5808 6e6f 2d63 6163 6865",
                    &[
                        (":method", "GET"),
                        (":scheme", "http"),
                        (":path", "/"),
                        (":authority", "www.example.com"),
                        ("cache-control", "no-cache"),
                    ],
                    &[
                        ("cache-control", "no-cache"),
                        (":authority", "www.example.com"),
                    ],
                    110,
                ),
                (
                    "8287 85bf 400a 6375 7374 6f6d 2d6b 6579 0c63 7573 746f 6d2d 7661 6c75 65",
                    &[
                        (":method", "GET"),
                        (":scheme", "https"),
                        (":path", "/index.html"),
                        (":authority", "www.example.com"),
                        ("custom-key", "custom-value"),
                    ],
                    &[
                        ("custom-key", "custom-value"),
                        ("cache-control", "no-cache"),
                        (":authority", "www.example.com"),
                    ],
                    164,
                ),
            ],
        );
    }

    #[test]
    fn requests_c4_with_huffman() {
        series(
            4096,
            &[
                (
                    "8286 8441 8cf1 e3c2 e5f2 3a6b a0ab 90f4 ff",
                    &[
                        (":method", "GET"),
                        (":scheme", "http"),
                        (":path", "/"),
                        (":authority", "www.example.com"),
                    ],
                    &[(":authority", "www.example.com")],
                    57,
                ),
                (
                    "8286 84be 5886 a8eb 1064 9cbf",
                    &[
                        (":method", "GET"),
                        (":scheme", "http"),
                        (":path", "/"),
                        (":authority", "www.example.com"),
                        ("cache-control", "no-cache"),
                    ],
                    &[
                        ("cache-control", "no-cache"),
                        (":authority", "www.example.com"),
                    ],
                    110,
                ),
                (
                    "8287 85bf 4088 25a8 49e9 5ba9 7d7f 8925 a849 e95b b8e8 b4bf",
                    &[
                        (":method", "GET"),
                        (":scheme", "https"),
                        (":path", "/index.html"),
                        (":authority", "www.example.com"),
                        ("custom-key", "custom-value"),
                    ],
                    &[
                        ("custom-key", "custom-value"),
                        ("cache-control", "no-cache"),
                        (":authority", "www.example.com"),
                    ],
                    164,
                ),
            ],
        );
    }

    const R1: &[(&str, &str)] = &[
        (":status", "302"),
        ("cache-control", "private"),
        ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
        ("location", "https://www.example.com"),
    ];
    const T1: &[(&str, &str)] = &[
        ("location", "https://www.example.com"),
        ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
        ("cache-control", "private"),
        (":status", "302"),
    ];
    const R2: &[(&str, &str)] = &[
        (":status", "307"),
        ("cache-control", "private"),
        ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
        ("location", "https://www.example.com"),
    ];
    const T2: &[(&str, &str)] = &[
        (":status", "307"),
        ("location", "https://www.example.com"),
        ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
        ("cache-control", "private"),
    ];
    const R3: &[(&str, &str)] = &[
        (":status", "200"),
        ("cache-control", "private"),
        ("date", "Mon, 21 Oct 2013 20:13:22 GMT"),
        ("location", "https://www.example.com"),
        ("content-encoding", "gzip"),
        (
            "set-cookie",
            "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
        ),
    ];
    const T3: &[(&str, &str)] = &[
        (
            "set-cookie",
            "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
        ),
        ("content-encoding", "gzip"),
        ("date", "Mon, 21 Oct 2013 20:13:22 GMT"),
    ];

    #[test]
    fn responses_c5_without_huffman_evictions() {
        series(
            256,
            &[
                ("4803 3330 3258 0770 7269 7661 7465 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133 2032 303a 3133 3a32 3120 474d 546e 1768 7474 7073 3a2f 2f77 7777 2e65 7861 6d70 6c65 2e63 6f6d", R1, T1, 222),
                ("4803 3330 37c1 c0bf", R2, T2, 222),
                ("88c1 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133 2032 303a 3133 3a32 3220 474d 54c0 5a04 677a 6970 7738 666f 6f3d 4153 444a 4b48 514b 425a 584f 5157 454f 5049 5541 5851 5745 4f49 553b 206d 6178 2d61 6765 3d33 3630 303b 2076 6572 7369 6f6e 3d31", R3, T3, 215),
            ],
        );
    }

    #[test]
    fn responses_c6_with_huffman_evictions() {
        series(
            256,
            &[
                ("4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 9504 0b81 66e0 82a6 2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 e9ae 82ae 43d3", R1, T1, 222),
                ("4883 640e ffc1 c0bf", R2, T2, 222),
                ("88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d 1bff c05a 839b d9ab 77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b 3960 d5af 2708 7f36 72c1 ab27 0fb5 291f 9587 3160 65c0 03ed 4ee5 b106 3d50 07", R3, T3, 215),
            ],
        );
    }

    #[test]
    fn huffman_roundtrip_and_bad_input() {
        for s in [
            "www.example.com",
            "no-cache",
            "custom-key",
            "",
            "\u{0}\u{ff}é~",
        ] {
            let mut o = Vec::new();
            huffman_encode(s.as_bytes(), &mut o);
            assert_eq!(huffman_decode(&o).unwrap(), s.as_bytes());
            assert_eq!(o.len(), huffman_len(s.as_bytes()));
        }
        let mut o = Vec::new();
        huffman_encode(b"www.example.com", &mut o);
        assert_eq!(o, dehex("f1e3 c2e5 f23a 6ba0 ab90 f4ff"));
        // 'a' 是 5 位的 00011：后面 3 位 1 是合法的填充，3 位 0 不是；填充不能超过 7 位
        assert_eq!(huffman_decode(&[0x1f]).unwrap(), b"a");
        assert!(huffman_decode(&[0x18]).is_err());
        assert!(huffman_decode(&[0xff, 0xff]).is_err());
    }

    #[test]
    fn encoder_decoder_roundtrip_with_dynamic_table() {
        let mut e = Encoder::new();
        let mut d = Decoder::new(4096);
        let hs = [
            (":status", "200", true),
            ("content-type", "application/grpc", true),
            ("grpc-status", "0", true),
            ("grpc-message", "etcdserver: key is not provided", false),
        ];
        let mut first = Vec::new();
        e.encode(&hs, &mut first);
        let mut second = Vec::new();
        e.encode(&hs, &mut second);
        assert!(second.len() < first.len());
        let want: Vec<(String, String)> = hs
            .iter()
            .map(|(a, b, _)| (a.to_string(), b.to_string()))
            .collect();
        assert_eq!(d.decode(&first).unwrap(), want);
        assert_eq!(d.decode(&second).unwrap(), want);
        // 对方把表改小：下一个块开头带大小更新
        e.set_limit(0);
        let mut third = Vec::new();
        e.encode(&hs, &mut third);
        assert_eq!(third[0], 0x20);
        assert_eq!(d.decode(&third).unwrap(), want);
        assert_eq!(d.table_size(), 0);
    }
}
