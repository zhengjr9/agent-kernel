//! zlib / DEFLATE 解压（RFC 1950 / 1951），只给 SPDY 的头部块用（`portforward.rs`）。
//!
//! SPDY 每个方向的头部块共用一个 zlib 流（带预设字典），每块以 sync flush 结束。这里每次把到目前为止
//! 收到的压缩数据从头解一遍，返回完整解出的块的输出（头部块很小，一个连接也就几十个）。
//! 写法照 zlib 自带的 puff.c：按码长逐位解 Huffman 码，简单、慢一点，够用。

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    cnt: u32,
}

#[derive(Debug)]
struct Eof;

impl Bits<'_> {
    fn need(&mut self, n: u32) -> Result<u32, Eof> {
        let mut v = self.bit;
        while self.cnt < n {
            let b = *self.data.get(self.pos).ok_or(Eof)?;
            self.pos += 1;
            v |= (b as u32) << self.cnt;
            self.cnt += 8;
        }
        self.bit = v >> n;
        self.cnt -= n;
        Ok(v & ((1u32 << n) - 1))
    }
    fn align(&mut self) {
        self.bit = 0;
        self.cnt = 0;
    }
    fn at_end(&self) -> bool {
        self.pos >= self.data.len()
    }
}

struct Huff {
    count: [u16; 16],
    symbol: Vec<u16>,
}

fn construct(lengths: &[u8]) -> Huff {
    let mut count = [0u16; 16];
    for &l in lengths {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut offs = [0u16; 16];
    for i in 1..15 {
        offs[i + 1] = offs[i] + count[i];
    }
    let mut symbol = vec![0u16; lengths.len()];
    for (s, &l) in lengths.iter().enumerate() {
        if l != 0 {
            symbol[offs[l as usize] as usize] = s as u16;
            offs[l as usize] += 1;
        }
    }
    Huff { count, symbol }
}

fn decode(b: &mut Bits, h: &Huff) -> Result<Result<u16, String>, Eof> {
    let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
    for len in 1..16 {
        code |= b.need(1)? as i32;
        let count = h.count[len] as i32;
        if code - count < first {
            return Ok(Ok(h.symbol[(index + (code - first)) as usize]));
        }
        index += count;
        first += count;
        first <<= 1;
        code <<= 1;
    }
    Ok(Err("invalid huffman code".into()))
}

const LBASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEXT: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DBASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DEXT: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn codes(
    b: &mut Bits,
    out: &mut Vec<u8>,
    lit: &Huff,
    dist: &Huff,
) -> Result<Result<(), String>, Eof> {
    loop {
        let sym = match decode(b, lit)? {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        if sym < 256 {
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(Ok(()));
        } else {
            let i = (sym - 257) as usize;
            if i >= 29 {
                return Ok(Err("bad length symbol".into()));
            }
            let len = LBASE[i] as usize + b.need(LEXT[i] as u32)? as usize;
            let d = match decode(b, dist)? {
                Ok(d) => d as usize,
                Err(e) => return Ok(Err(e)),
            };
            if d >= 30 {
                return Ok(Err("bad distance symbol".into()));
            }
            let dist = DBASE[d] as usize + b.need(DEXT[d] as u32)? as usize;
            if dist > out.len() {
                return Ok(Err("distance too far back".into()));
            }
            let start = out.len() - dist;
            for k in 0..len {
                let c = out[start + k];
                out.push(c);
            }
        }
    }
}

fn fixed() -> (Huff, Huff) {
    let mut l = [0u8; 288];
    for (i, v) in l.iter_mut().enumerate() {
        *v = match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    (construct(&l), construct(&[5u8; 30]))
}

fn dynamic(b: &mut Bits) -> Result<Result<(Huff, Huff), String>, Eof> {
    let nlen = b.need(5)? as usize + 257;
    let ndist = b.need(5)? as usize + 1;
    let ncode = b.need(4)? as usize + 4;
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut lengths = [0u8; 320];
    for &o in ORDER.iter().take(ncode) {
        lengths[o] = b.need(3)? as u8;
    }
    let lencode = construct(&lengths[..19]);
    let mut lengths = [0u8; 320];
    let mut i = 0;
    while i < nlen + ndist {
        let sym = match decode(b, &lencode)? {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        if sym < 16 {
            lengths[i] = sym as u8;
            i += 1;
        } else {
            let (val, rep) = match sym {
                16 => {
                    if i == 0 {
                        return Ok(Err("repeat with no previous length".into()));
                    }
                    (lengths[i - 1], 3 + b.need(2)? as usize)
                }
                17 => (0, 3 + b.need(3)? as usize),
                _ => (0, 11 + b.need(7)? as usize),
            };
            if i + rep > nlen + ndist {
                return Ok(Err("too many lengths".into()));
            }
            for _ in 0..rep {
                lengths[i] = val;
                i += 1;
            }
        }
    }
    Ok(Ok((
        construct(&lengths[..nlen]),
        construct(&lengths[nlen..nlen + ndist]),
    )))
}

/// 解一个（可能还没结束的）zlib 流：返回到最后一个完整的块为止解出的数据。
/// 流里声明了预设字典时用 `dict`（字典的 Adler-32 要对得上）。
pub fn zlib_partial(data: &[u8], dict: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 2 {
        return Ok(Vec::new());
    }
    let (cmf, flg) = (data[0], data[1]);
    if cmf & 0x0f != 8 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 {
        return Err("not a zlib stream".into());
    }
    let mut start = 2;
    let mut out = Vec::new();
    if flg & 0x20 != 0 {
        let Some(id) = data.get(2..6) else {
            return Ok(Vec::new());
        };
        if u32::from_be_bytes([id[0], id[1], id[2], id[3]]) != adler32(dict) {
            return Err("zlib stream wants a different preset dictionary".into());
        }
        out.extend_from_slice(dict);
        start = 6;
    }
    let pre = out.len();
    let mut b = Bits {
        data: &data[start..],
        pos: 0,
        bit: 0,
        cnt: 0,
    };
    let mut good = out.len();
    loop {
        if b.at_end() && b.cnt < 8 {
            break;
        }
        let r: Result<Result<bool, String>, Eof> = (|| {
            let last = b.need(1)? == 1;
            let ty = b.need(2)?;
            let r = match ty {
                0 => {
                    b.align();
                    let mut hdr = [0u8; 4];
                    for h in hdr.iter_mut() {
                        *h = *b.data.get(b.pos).ok_or(Eof)?;
                        b.pos += 1;
                    }
                    let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                    if len != !u16::from_le_bytes([hdr[2], hdr[3]]) as usize {
                        return Ok(Err("stored block length mismatch".into()));
                    }
                    let chunk = b.data.get(b.pos..b.pos + len).ok_or(Eof)?;
                    out.extend_from_slice(chunk);
                    b.pos += len;
                    Ok(())
                }
                1 => {
                    let (l, d) = fixed();
                    codes(&mut b, &mut out, &l, &d)?
                }
                2 => match dynamic(&mut b)? {
                    Ok((l, d)) => codes(&mut b, &mut out, &l, &d)?,
                    Err(e) => Err(e),
                },
                _ => Err("invalid block type".into()),
            };
            Ok(r.map(|()| last))
        })();
        match r {
            Err(Eof) => {
                out.truncate(good);
                break;
            }
            Ok(Err(e)) => return Err(e),
            Ok(Ok(last)) => {
                good = out.len();
                if last {
                    break;
                }
            }
        }
    }
    out.truncate(good);
    Ok(out.split_off(pre))
}

/// 解一个完整的 raw DEFLATE 流（gzip 里装的那种，OCI 镜像的层用它）：返回解出的数据和用掉的输入字节数。
/// 输出超过 `max` 字节时报错（防解压炸弹）。
pub fn inflate(data: &[u8], max: usize) -> Result<(Vec<u8>, usize), String> {
    let mut b = Bits {
        data,
        pos: 0,
        bit: 0,
        cnt: 0,
    };
    let mut out = Vec::with_capacity(data.len().saturating_mul(3).min(max));
    loop {
        let r: Result<Result<bool, String>, Eof> = (|| {
            let last = b.need(1)? == 1;
            let ty = b.need(2)?;
            let r = match ty {
                0 => {
                    b.align();
                    let mut hdr = [0u8; 4];
                    for h in hdr.iter_mut() {
                        *h = *b.data.get(b.pos).ok_or(Eof)?;
                        b.pos += 1;
                    }
                    let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                    if len != !u16::from_le_bytes([hdr[2], hdr[3]]) as usize {
                        return Ok(Err("stored block length mismatch".into()));
                    }
                    let chunk = b.data.get(b.pos..b.pos + len).ok_or(Eof)?;
                    out.extend_from_slice(chunk);
                    b.pos += len;
                    Ok(())
                }
                1 => {
                    let (l, d) = fixed();
                    codes(&mut b, &mut out, &l, &d)?
                }
                2 => match dynamic(&mut b)? {
                    Ok((l, d)) => codes(&mut b, &mut out, &l, &d)?,
                    Err(e) => Err(e),
                },
                _ => Err("invalid block type".into()),
            };
            Ok(r.map(|()| last))
        })();
        match r {
            Err(Eof) => return Err("truncated deflate stream".into()),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(last)) => {
                if out.len() > max {
                    return Err(format!("decompressed data is larger than {max} bytes"));
                }
                if last {
                    return Ok((out, b.pos));
                }
            }
        }
    }
}

pub fn adler32(d: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for c in d.chunks(5552) {
        for &x in c {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn spdy_header_blocks_with_dictionary() {
        // Python zlib（level 9、SPDY 字典）压的两个头部块，各以 Z_SYNC_FLUSH 结束
        let a = hex("78f9e3c6a7c202e50e703a2b294a4dcc452a4a1221a5721138035818581800000000ffff");
        let b = hex("02d28c182a5953415102000000ffff");
        let d = crate::portforward::DICT;
        assert_eq!(d.len(), 1423);
        assert_eq!(adler32(d), 0xe3c6a7c2);
        let one = zlib_partial(&a, d).unwrap();
        let want1 = b"\0\0\0\x02\0\0\0\x0astreamtype\0\0\0\x04data\0\0\0\x04port\0\0\0\x048080";
        assert_eq!(one, want1.to_vec());
        let mut both = a.clone();
        both.extend_from_slice(&b);
        let two = zlib_partial(&both, d).unwrap();
        assert_eq!(&two[..one.len()], &one[..]);
        assert_eq!(
            &two[one.len()..],
            b"\0\0\0\x01\0\0\0\x0astreamtype\0\0\0\x05error"
        );
        // 只收到一半：只返回完整的块
        assert_eq!(zlib_partial(&both[..a.len() + 4], d).unwrap(), one);
    }
}
