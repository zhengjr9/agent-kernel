//! 紧凑的二进制编码：变长整数（LEB128）和带长度前缀的字节串。副本之间的消息、WAL 记录和快照都用它，
//! 比 JSON 小、快，也不需要转义。
pub struct W {
    pub b: Vec<u8>,
}

impl Default for W {
    fn default() -> Self {
        Self::new()
    }
}

impl W {
    pub fn new() -> W {
        W {
            b: Vec::with_capacity(64),
        }
    }
    pub fn u(&mut self, mut v: u64) -> &mut Self {
        while v >= 0x80 {
            self.b.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.b.push(v as u8);
        self
    }
    pub fn i(&mut self, v: i64) -> &mut Self {
        // zigzag
        self.u(((v << 1) ^ (v >> 63)) as u64)
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u(v.len() as u64);
        self.b.extend_from_slice(v);
        self
    }
    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.b.push(v as u8);
        self
    }
}

pub struct R<'a> {
    pub b: &'a [u8],
    pub at: usize,
}

pub type Res<T> = Result<T, String>;

impl<'a> R<'a> {
    pub fn new(b: &'a [u8]) -> R<'a> {
        R { b, at: 0 }
    }
    pub fn done(&self) -> bool {
        self.at >= self.b.len()
    }
    pub fn u(&mut self) -> Res<u64> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let c = *self.b.get(self.at).ok_or("truncated varint")?;
            self.at += 1;
            if shift >= 64 {
                return Err("varint too long".into());
            }
            v |= ((c & 0x7f) as u64) << shift;
            if c & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
        }
    }
    pub fn i(&mut self) -> Res<i64> {
        let u = self.u()?;
        Ok(((u >> 1) as i64) ^ -((u & 1) as i64))
    }
    pub fn bytes(&mut self) -> Res<&'a [u8]> {
        let n = self.u()? as usize;
        let end = self.at.checked_add(n).ok_or("length overflow")?;
        let s = self.b.get(self.at..end).ok_or("truncated bytes")?;
        self.at = end;
        Ok(s)
    }
    pub fn vec(&mut self) -> Res<Vec<u8>> {
        Ok(self.bytes()?.to_vec())
    }
    pub fn bool(&mut self) -> Res<bool> {
        let c = *self.b.get(self.at).ok_or("truncated bool")?;
        self.at += 1;
        Ok(c != 0)
    }
}

/// CRC-32C（Castagnoli，和 etcd 的 WAL 一样）。x86 上有 SSE4.2 时用 CPU 的 crc32 指令。
pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_update(!0, data)
}

/// 接着算：`crc` 是上一段的中间值（开始时是 `!0`），结束时取反。
pub fn crc32c_update(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse4.2") {
            // SAFETY: 刚检查过 CPU 支持 SSE4.2
            return unsafe { crc32c_hw(crc, data) };
        }
    }
    crc32c_sw(crc, data)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_hw(crc: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    let mut c = crc as u64;
    let mut chunks = data.chunks_exact(8);
    for ch in &mut chunks {
        c = _mm_crc32_u64(c, u64::from_le_bytes(ch.try_into().unwrap()));
    }
    let mut c = c as u32;
    for &b in chunks.remainder() {
        c = _mm_crc32_u8(c, b);
    }
    c
}

fn crc32c_sw(crc: u32, data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0x82f6_3b78 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        t
    });
    let mut c = crc;
    for &b in data {
        c = t[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64(data: &[u8]) -> String {
    let mut o = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        o.push(B64[(n >> 18) as usize & 63] as char);
        o.push(B64[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        o.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    o
}

pub fn unb64(s: &str) -> Res<Vec<u8>> {
    let mut o = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return Err(format!("invalid base64 character {:?}", c as char)),
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            o.push((acc >> bits) as u8);
        }
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips() {
        let mut w = W::new();
        w.u(0)
            .u(127)
            .u(128)
            .u(u64::MAX)
            .i(-1)
            .i(i64::MIN)
            .bytes(b"abc")
            .bool(true);
        let mut r = R::new(&w.b);
        assert_eq!(r.u().unwrap(), 0);
        assert_eq!(r.u().unwrap(), 127);
        assert_eq!(r.u().unwrap(), 128);
        assert_eq!(r.u().unwrap(), u64::MAX);
        assert_eq!(r.i().unwrap(), -1);
        assert_eq!(r.i().unwrap(), i64::MIN);
        assert_eq!(r.bytes().unwrap(), b"abc");
        assert!(r.bool().unwrap());
        assert!(r.done());
        assert!(R::new(&[0x80]).u().is_err());
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            assert_eq!(unb64(&b64(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(!crc32c_sw(!0, b"123456789"), 0xe306_9283);
        let long: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        assert_eq!(crc32c(&long), !crc32c_sw(!0, &long));
    }
}
