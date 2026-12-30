//! 值的二进制编码：L2 沙箱的 guest 和 L1 之间用它传工具参数和结果（小端，长度前缀）。
//!
//! 标签：0 整数（8 字节）、1 字符串（4 字节长度 + UTF-8）、2 浮点（8 字节）、
//! 3 列表（4 字节个数 + 元素）、4 映射（4 字节个数 + 键值对）、5 布尔（1 字节）、6 null。前两种和以前的格式一样。
//! 执行令牌只在一个虚拟机里有意义，按字符串（`<xt N>`）传。
use crate::value::Value;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

const MAX_DEPTH: usize = 64;

pub fn put_u32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_le_bytes());
}

pub fn put_str(o: &mut Vec<u8>, s: &str) {
    put_u32(o, s.len() as u32);
    o.extend_from_slice(s.as_bytes());
}

pub fn put_val(o: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Int(n) => {
            o.push(0);
            o.extend_from_slice(&n.to_le_bytes());
        }
        Value::Str(s) => {
            o.push(1);
            put_str(o, s);
        }
        Value::Float(f) => {
            o.push(2);
            o.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        Value::List(l) => {
            o.push(3);
            put_u32(o, l.len() as u32);
            for x in l.items() {
                put_val(o, x);
            }
        }
        Value::Map(m) => {
            o.push(4);
            put_u32(o, m.len() as u32);
            for (k, x) in m.items() {
                put_str(o, k);
                put_val(o, x);
            }
        }
        Value::Bool(b) => {
            o.push(5);
            o.push(*b as u8);
        }
        Value::Null => o.push(6),
        Value::Xt(_) => {
            o.push(1);
            put_str(o, &alloc::string::ToString::to_string(v));
        }
    }
}

/// 读游标
pub struct Rd<'a>(pub &'a [u8]);

impl Rd<'_> {
    pub fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    pub fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| {
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            u64::from_le_bytes(a)
        })
    }
    pub fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        self.take(n)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
    pub fn val(&mut self) -> Option<Value> {
        self.val_at(0)
    }
    fn val_at(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.u8()? {
            0 => Some(Value::Int(self.u64()? as i64)),
            1 => Some(Value::Str(self.str()?)),
            2 => Some(Value::Float(f64::from_bits(self.u64()?))),
            3 => {
                let n = self.u32()? as usize;
                // 每个元素至少 5 字节：个数不可能比剩下的字节还多
                if n > self.0.len() {
                    return None;
                }
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(self.val_at(depth + 1)?);
                }
                Some(Value::list(v))
            }
            4 => {
                let n = self.u32()? as usize;
                if n > self.0.len() {
                    return None;
                }
                let mut m = BTreeMap::new();
                for _ in 0..n {
                    let k = self.str()?;
                    m.insert(k, self.val_at(depth + 1)?);
                }
                Some(Value::map(m))
            }
            5 => Some(Value::Bool(self.u8()? != 0)),
            6 => Some(Value::Null),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let v = Value::list(alloc::vec![
            Value::Int(-5),
            Value::Float(2.5),
            Value::str("hé"),
            Value::map_of(&[("k", Value::list(alloc::vec![Value::Int(1)]))]),
            Value::Bool(true),
            Value::Null,
        ]);
        let mut o = Vec::new();
        put_val(&mut o, &v);
        assert_eq!(Rd(&o).val(), Some(v));
        assert_eq!(Rd(&[3, 255, 255, 255, 255]).val(), None);
    }
}
