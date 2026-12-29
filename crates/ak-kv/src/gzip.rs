//! gRPC 的 gzip 压缩（`grpc-encoding: gzip`）：RFC 1952 的 gzip 包着 RFC 1951 的 DEFLATE。
//!
//! 解压照 zlib 的 puff.c（和 ak-controller 的 `inflate.rs` 同一份写法，akv 不依赖 ak-controller，所以
//! 在这里放一份）；压缩是固定 Huffman 码加 LZ77（32 KiB 窗口、哈希链），压缩率比 zlib 的默认级别差一些，
//! 但任何 gzip 的解压都认。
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

/// CRC-32（IEEE，gzip 的尾巴用）
pub fn crc32(d: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &x in d {
        c ^= x as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// 解一个 gzip 成员（RFC 1952）：校验 CRC 和长度。输出超过 `max` 字节时报错。
pub fn gunzip(d: &[u8], max: usize) -> Result<Vec<u8>, String> {
    if d.len() < 18 || d[0] != 0x1f || d[1] != 0x8b || d[2] != 8 {
        return Err("not a gzip stream".into());
    }
    let flg = d[3];
    let mut p = 10;
    if flg & 4 != 0 {
        let xlen = u16::from_le_bytes([
            *d.get(p).ok_or("truncated")?,
            *d.get(p + 1).ok_or("truncated")?,
        ]) as usize;
        p += 2 + xlen;
    }
    for bit in [8u8, 16] {
        if flg & bit != 0 {
            while *d.get(p).ok_or("truncated gzip header")? != 0 {
                p += 1;
            }
            p += 1;
        }
    }
    if flg & 2 != 0 {
        p += 2;
    }
    let (out, used) = inflate(d.get(p..).ok_or("truncated gzip header")?, max)?;
    let t = p + used;
    let tail = d.get(t..t + 8).ok_or("truncated gzip trailer")?;
    let crc = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
    let len = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
    if crc != crc32(&out) || len != out.len() as u32 {
        return Err("gzip checksum mismatch".into());
    }
    Ok(out)
}

struct BitW {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitW {
    fn put(&mut self, v: u32, bits: u32) {
        self.acc |= (v as u64) << self.n;
        self.n += bits;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    /// Huffman 码从高位起写（DEFLATE 的码是按位反过来放的）
    fn code(&mut self, code: u32, len: u32) {
        let mut r = 0;
        for i in 0..len {
            r |= ((code >> i) & 1) << (len - 1 - i);
        }
        self.put(r, len);
    }
    fn flush(&mut self) {
        if self.n > 0 {
            self.out.push(self.acc as u8);
        }
        self.acc = 0;
        self.n = 0;
    }
}

fn lit(w: &mut BitW, sym: u32) {
    match sym {
        0..=143 => w.code(0x30 + sym, 8),
        144..=255 => w.code(0x190 + sym - 144, 9),
        256..=279 => w.code(sym - 256, 7),
        _ => w.code(0xc0 + sym - 280, 8),
    }
}

/// raw DEFLATE：一个固定 Huffman 码的块，LZ77 找最长 258 字节、最远 32 KiB 的重复。
pub fn deflate(d: &[u8]) -> Vec<u8> {
    let mut w = BitW {
        out: Vec::with_capacity(d.len() / 2 + 16),
        acc: 0,
        n: 0,
    };
    w.put(1, 1); // 最后一块
    w.put(1, 2); // 固定 Huffman 码
    const HBITS: u32 = 15;
    let mut head = vec![usize::MAX; 1 << HBITS];
    let mut prev = vec![usize::MAX; 1 << 15];
    let hash = |i: usize| -> usize {
        let v = (d[i] as u32) << 16 | (d[i + 1] as u32) << 8 | d[i + 2] as u32;
        (v.wrapping_mul(0x9E37_79B1) >> (32 - HBITS)) as usize
    };
    let mut i = 0;
    while i < d.len() {
        let (mut best, mut dist) = (0usize, 0usize);
        if i + 3 <= d.len() {
            let h = hash(i);
            let mut cand = head[h];
            let mut chain = 64;
            while cand != usize::MAX && i - cand <= 32768 && chain > 0 {
                let max = (d.len() - i).min(258);
                let mut l = 0;
                while l < max && d[cand + l] == d[i + l] {
                    l += 1;
                }
                if l > best {
                    best = l;
                    dist = i - cand;
                    if l == max {
                        break;
                    }
                }
                cand = prev[cand & 0x7fff];
                chain -= 1;
            }
            prev[i & 0x7fff] = head[h];
            head[h] = i;
        }
        if best >= 3 {
            let li = LBASE.iter().rposition(|&b| b as usize <= best).unwrap();
            lit(&mut w, 257 + li as u32);
            w.put((best - LBASE[li] as usize) as u32, LEXT[li] as u32);
            let di = DBASE.iter().rposition(|&b| b as usize <= dist).unwrap();
            w.code(di as u32, 5);
            w.put((dist - DBASE[di] as usize) as u32, DEXT[di] as u32);
            // 匹配里面的位置也进哈希表
            for k in i + 1..(i + best).min(d.len().saturating_sub(2)) {
                let h = hash(k);
                prev[k & 0x7fff] = head[h];
                head[h] = k;
            }
            i += best;
        } else {
            lit(&mut w, d[i] as u32);
            i += 1;
        }
    }
    lit(&mut w, 256);
    w.flush();
    w.out
}

/// gzip 一段数据（RFC 1952 的头和尾）
pub fn gzip(d: &[u8]) -> Vec<u8> {
    let mut o = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    o.extend_from_slice(&deflate(d));
    o.extend_from_slice(&crc32(d).to_le_bytes());
    o.extend_from_slice(&(d.len() as u32).to_le_bytes());
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_round_trips() {
        let mut big = Vec::new();
        for i in 0..20000u32 {
            big.extend_from_slice(format!("key-{} value {} ", i % 97, i * 7).as_bytes());
        }
        for d in [
            b"".to_vec(),
            b"a".to_vec(),
            b"abcabcabcabcabcabc".to_vec(),
            vec![0u8; 100000],
            big,
        ] {
            let z = gzip(&d);
            assert_eq!(gunzip(&z, 64 << 20).unwrap(), d);
        }
        let z = gzip(&vec![7u8; 100000]);
        assert!(z.len() < 2000, "compressed {}", z.len());
    }

    #[test]
    fn gunzip_python_stream() {
        // python3 -c 'import gzip,sys; sys.stdout.buffer.write(gzip.compress(b"hello hello hello", mtime=0))' | xxd -p
        let z = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xcb, 0x48, 0xcd, 0xc9,
            0xc9, 0x57, 0xc8, 0x40, 0x90, 0x00, 0x80, 0x88, 0xf9, 0xe5, 0x11, 0x00, 0x00, 0x00,
        ];
        assert_eq!(gunzip(&z, 1000).unwrap(), b"hello hello hello");
        assert!(gunzip(&z[..20], 1000).is_err());
    }
}
