//! CBOR（RFC 8949，`application/cbor`）：kube-apiserver 1.32 起的另一种编码（client-go 的 `ClientsAllowCBOR` /
//! `ClientsPreferCBOR`）。
//!
//! 请求体是 `application/cbor`（或 server-side apply 的 `application/apply-patch+cbor`）时先解成 JSON 再照常处理；
//! `Accept` 里 `application/cbor` 排在 `application/json` 前面（或者只有它）时，JSON 的回答编码成 CBOR，前面带
//! 自描述的标签 55799（`d9 d9 f7`，和 kube-apiserver 一样）；只对资源的请求，发现文档和 OpenAPI 照旧是 JSON。对象是映射、列表是数组、字符串是文本串、整数是
//! 整数、别的数是 64 位浮点；解码时字节串当 base64 的字符串，标签去掉只留内容，半精度 / 单精度浮点、不定长的
//! 串和容器都认。限制：watch 的事件流照旧是 JSON（没有 `application/cbor-seq`）。
use crate::json::Json;

fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n < 24 {
        out.push(m | n as u8);
    } else if n <= 0xff {
        out.extend([m | 24, n as u8]);
    } else if n <= 0xffff {
        out.push(m | 25);
        out.extend((n as u16).to_be_bytes());
    } else if n <= 0xffff_ffff {
        out.push(m | 26);
        out.extend((n as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend(n.to_be_bytes());
    }
}

fn enc(j: &Json, out: &mut Vec<u8>) {
    match j {
        Json::Null => out.push(0xf6),
        Json::Bool(false) => out.push(0xf4),
        Json::Bool(true) => out.push(0xf5),
        Json::Num(x) => {
            if x.fract() == 0.0 && x.abs() < 9.0e15 {
                if *x >= 0.0 {
                    head(out, 0, *x as u64);
                } else {
                    head(out, 1, (-1.0 - *x) as u64);
                }
            } else {
                out.push(0xfb);
                out.extend(x.to_be_bytes());
            }
        }
        Json::Str(s) => {
            head(out, 3, s.len() as u64);
            out.extend(s.as_bytes());
        }
        Json::Arr(a) => {
            head(out, 4, a.len() as u64);
            for x in a {
                enc(x, out);
            }
        }
        Json::Obj(m) => {
            head(out, 5, m.len() as u64);
            for (k, v) in m {
                head(out, 3, k.len() as u64);
                out.extend(k.as_bytes());
                enc(v, out);
            }
        }
    }
}

/// JSON → CBOR（带自描述标签）
pub fn encode(j: &Json) -> Vec<u8> {
    let mut out = vec![0xd9, 0xd9, 0xf7];
    enc(j, &mut out);
    out
}

struct Dec<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

impl Dec<'_> {
    fn byte(&mut self) -> Result<u8, String> {
        let x = *self.b.get(self.i).ok_or("unexpected end of CBOR data")?;
        self.i += 1;
        Ok(x)
    }
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        if self.b.len() - self.i < n {
            return Err("unexpected end of CBOR data".into());
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }
    /// 头部的参数；None 是不定长
    fn arg(&mut self, info: u8) -> Result<Option<u64>, String> {
        Ok(Some(match info {
            0..=23 => info as u64,
            24 => self.byte()? as u64,
            25 => u16::from_be_bytes(self.take(2)?.try_into().unwrap()) as u64,
            26 => u32::from_be_bytes(self.take(4)?.try_into().unwrap()) as u64,
            27 => u64::from_be_bytes(self.take(8)?.try_into().unwrap()),
            31 => return Ok(None),
            _ => return Err(format!("invalid CBOR additional information {info}")),
        }))
    }
    fn string(&mut self, major: u8, info: u8) -> Result<Vec<u8>, String> {
        match self.arg(info)? {
            Some(n) => Ok(self.take(n as usize)?.to_vec()),
            None => {
                let mut out = Vec::new();
                loop {
                    let h = self.byte()?;
                    if h == 0xff {
                        return Ok(out);
                    }
                    if h >> 5 != major {
                        return Err("invalid chunk in indefinite-length CBOR string".into());
                    }
                    out.extend(self.string(major, h & 31)?);
                }
            }
        }
    }
    fn value(&mut self) -> Result<Json, String> {
        self.depth += 1;
        if self.depth > 200 {
            return Err("CBOR data is nested too deeply".into());
        }
        let h = self.byte()?;
        let (major, info) = (h >> 5, h & 31);
        let v = match major {
            0 => Json::Num(self.arg(info)?.ok_or("invalid CBOR integer")? as f64),
            1 => Json::Num(-1.0 - self.arg(info)?.ok_or("invalid CBOR integer")? as f64),
            2 => Json::Str(crate::json::b64_encode(&self.string(2, info)?)),
            3 => Json::Str(
                String::from_utf8(self.string(3, info)?)
                    .map_err(|_| "invalid UTF-8 in CBOR text string")?,
            ),
            4 => {
                let mut a = Vec::new();
                match self.arg(info)? {
                    Some(n) => {
                        for _ in 0..n {
                            a.push(self.value()?);
                        }
                    }
                    None => loop {
                        if self.b.get(self.i) == Some(&0xff) {
                            self.i += 1;
                            break;
                        }
                        a.push(self.value()?);
                    },
                }
                Json::Arr(a)
            }
            5 => {
                let mut m: Vec<(String, Json)> = Vec::new();
                let n = self.arg(info)?;
                let mut k = 0u64;
                loop {
                    match n {
                        Some(n) if k == n => break,
                        None if self.b.get(self.i) == Some(&0xff) => {
                            self.i += 1;
                            break;
                        }
                        _ => {}
                    }
                    let key = match self.value()? {
                        Json::Str(s) => s,
                        _ => return Err("CBOR map keys must be text strings".into()),
                    };
                    if m.iter().any(|(x, _)| *x == key) {
                        return Err(format!("duplicate key {key:?} in CBOR map"));
                    }
                    let v = self.value()?;
                    m.push((key, v));
                    k += 1;
                }
                Json::Obj(m)
            }
            6 => {
                self.arg(info)?;
                self.depth -= 1;
                return self.value();
            }
            _ => match info {
                20 => Json::Bool(false),
                21 => Json::Bool(true),
                22 | 23 => Json::Null,
                25 => {
                    let h = u16::from_be_bytes(self.take(2)?.try_into().unwrap());
                    Json::Num(half(h))
                }
                26 => Json::Num(f32::from_be_bytes(self.take(4)?.try_into().unwrap()) as f64),
                27 => Json::Num(f64::from_be_bytes(self.take(8)?.try_into().unwrap())),
                _ => return Err(format!("unsupported CBOR simple value {info}")),
            },
        };
        self.depth -= 1;
        Ok(v)
    }
}

fn half(h: u16) -> f64 {
    let exp = (h >> 10) & 0x1f;
    let mant = (h & 0x3ff) as f64;
    let v = match exp {
        0 => mant * 2f64.powi(-24),
        31 => {
            if mant == 0.0 {
                f64::INFINITY
            } else {
                f64::NAN
            }
        }
        e => (mant + 1024.0) * 2f64.powi(e as i32 - 25),
    };
    if h & 0x8000 != 0 {
        -v
    } else {
        v
    }
}

/// CBOR → JSON（一个值，后面不能有多余的字节）
pub fn decode(b: &[u8]) -> Result<Json, String> {
    let mut d = Dec { b, i: 0, depth: 0 };
    let v = d.value()?;
    if d.i != b.len() {
        return Err("trailing data after CBOR value".into());
    }
    Ok(v)
}

/// `Accept` 要 CBOR（`application/cbor` 在 `application/json` 前面，或者只有它）
pub fn wanted(accept: &str) -> bool {
    let a = accept.to_ascii_lowercase();
    match (a.find("application/cbor"), a.find("application/json")) {
        (Some(c), Some(j)) => c < j,
        (Some(_), None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_known_bytes() {
        let j = Json::parse(r#"{"a":1,"b":[true,null,-2,1.5,"x"],"c":{"d":1000000}}"#).unwrap();
        let b = encode(&j);
        assert_eq!(&b[..3], &[0xd9, 0xd9, 0xf7]);
        assert_eq!(decode(&b).unwrap(), j);
        // RFC 8949 附录 A 的例子
        assert_eq!(decode(&[0x19, 0x03, 0xe8]).unwrap(), Json::Num(1000.0));
        assert_eq!(decode(&[0x39, 0x03, 0xe7]).unwrap(), Json::Num(-1000.0));
        assert_eq!(decode(&[0xf9, 0x3c, 0x00]).unwrap(), Json::Num(1.0));
        assert_eq!(decode(&[0xf9, 0xc4, 0x00]).unwrap(), Json::Num(-4.0));
        assert_eq!(
            decode(&[0x7f, 0x65, b's', b't', b'r', b'e', b'a', 0x64, b'm', b'i', b'n', b'g', 0xff])
                .unwrap(),
            Json::Str("streaming".into())
        );
        assert_eq!(
            decode(&[0xbf, 0x61, b'a', 0x01, 0x61, b'b', 0x9f, 0x02, 0x03, 0xff, 0xff]).unwrap(),
            Json::parse(r#"{"a":1,"b":[2,3]}"#).unwrap()
        );
        assert_eq!(decode(&[0x43, 1, 2, 3]).unwrap(), Json::Str("AQID".into()));
        assert!(decode(&[0xa2, 0x61, b'a', 1, 0x61, b'a', 2]).is_err());
        assert!(decode(&[0x01, 0x02]).is_err());
        assert!(wanted("application/cbor, application/json"));
        assert!(!wanted("application/json, application/cbor"));
        assert!(!wanted("application/json"));
    }
}
