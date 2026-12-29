//! 增量检查点：和上一次发的状态比，只发变了的部分。
//!
//! 检查点是一个 JSON 对象（虚拟机的 pc、燃料、栈、命名值、输出……）。增量按顶层的字段比：没变的字段只写
//! 名字，变了的字段再按公共前缀、公共后缀只带中间那段（输出变长、栈顶换了一个值时都很小），新的字段整个带上。
//! `CKPT` 带 `state=` 是整份；带 `base=<上次的 seq> blen=<上次的长度> mid=<增量> sum=<新状态的 FNV-1a>` 是增量。
//! 控制面手里那一份对不上（不是这个 seq、长度不对、校验和不对）就不用它，留着原来那个检查点（更早，但照样能
//! 接着跑）；节点每隔几次发一次整份，对不上的很快就补上。节点发之前自己拼一遍，拼不回原样就发整份。
use alloc::string::String;
use alloc::vec::Vec;

/// 增量：(公共前缀长, 公共后缀长, 中间新的部分)。前缀和后缀按字节算，落在 UTF-8 字符边界上。
pub fn diff<'a>(old: &str, new: &'a str) -> (usize, usize, &'a str) {
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let mut pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    while !new.is_char_boundary(pre) {
        pre -= 1;
    }
    let max_suf = a.len().min(b.len()) - pre;
    let mut suf = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(max_suf)
        .take_while(|(x, y)| x == y)
        .count();
    while !new.is_char_boundary(b.len() - suf) || !old.is_char_boundary(a.len() - suf) {
        suf -= 1;
    }
    (pre, suf, &new[pre..b.len() - suf])
}

/// 按增量从旧的拼出新的；前缀、后缀超出旧的长度时是 None
pub fn apply(old: &str, pre: usize, suf: usize, mid: &str) -> Option<String> {
    if pre.checked_add(suf)? > old.len()
        || !old.is_char_boundary(pre)
        || !old.is_char_boundary(old.len() - suf)
    {
        return None;
    }
    let mut s = String::with_capacity(pre + mid.len() + suf);
    s.push_str(&old[..pre]);
    s.push_str(mid);
    s.push_str(&old[old.len() - suf..]);
    Some(s)
}

/// JSON 对象的顶层字段：(带引号的名字, 值的原文)。不是对象、括号或引号不配对时是 None。
pub fn members(s: &str) -> Option<Vec<(&str, &str)>> {
    let b = s.as_bytes();
    if b.first() != Some(&b'{') || b.last() != Some(&b'}') {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 1;
    let end = b.len() - 1;
    let skip_str = |mut j: usize| -> Option<usize> {
        // b[j] 是开头的引号，返回结尾引号后面的位置
        j += 1;
        while j < end {
            match b[j] {
                b'\\' => j += 2,
                b'"' => return Some(j + 1),
                _ => j += 1,
            }
        }
        None
    };
    while i < end {
        if b[i] != b'"' {
            return None;
        }
        let k_end = skip_str(i)?;
        if b.get(k_end) != Some(&b':') {
            return None;
        }
        let v0 = k_end + 1;
        let mut j = v0;
        let mut depth = 0i32;
        while j < end {
            match b[j] {
                b'"' => {
                    j = skip_str(j)?;
                    continue;
                }
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth -= 1,
                b',' if depth == 0 => break,
                _ => {}
            }
            j += 1;
        }
        if depth != 0 || j == v0 {
            return None;
        }
        out.push((&s[i..k_end], &s[v0..j]));
        i = if j < end { j + 1 } else { j };
    }
    Some(out)
}

/// 两个 JSON 对象（检查点）之间的增量：按新对象的字段顺序，每个字段一项——
/// `=名字\n`（没变）、`~名字\n前缀 后缀 长度\n中间`（变了）、`+名字\n长度\n值`（新的）。不是对象时是 None。
pub fn diff_obj(old: &str, new: &str) -> Option<String> {
    use core::fmt::Write;
    let (a, b) = (members(old)?, members(new)?);
    let mut d = String::new();
    for (k, v) in &b {
        match a.iter().find(|(ka, _)| ka == k) {
            Some((_, ov)) if ov == v => {
                let _ = write!(d, "={k}\n");
            }
            Some((_, ov)) => {
                let (p, s, m) = diff(ov, v);
                let _ = write!(d, "~{k}\n{p} {s} {}\n{m}", m.len());
            }
            None => {
                let _ = write!(d, "+{k}\n{}\n{v}", v.len());
            }
        }
    }
    Some(d)
}

/// 按 [`diff_obj`] 的增量从旧对象拼出新对象
pub fn apply_obj(old: &str, delta: &str) -> Option<String> {
    let a = members(old)?;
    let mut out = String::from("{");
    let mut rest = delta;
    let mut first = true;
    while !rest.is_empty() {
        let (head, tail) = rest.split_once('\n')?;
        let (op, k) = head.split_at(1.min(head.len()));
        let old_v = || a.iter().find(|(ka, _)| *ka == k).map(|(_, v)| *v);
        let (v, next): (String, &str) = match op {
            "=" => (String::from(old_v()?), tail),
            "~" => {
                let (nums, tail) = tail.split_once('\n')?;
                let mut it = nums.split(' ').map(|x| x.parse::<usize>().ok());
                let (p, s, n) = (it.next()??, it.next()??, it.next()??);
                let m = tail.get(..n)?;
                (apply(old_v()?, p, s, m)?, &tail[n..])
            }
            "+" => {
                let (n, tail) = tail.split_once('\n')?;
                let n: usize = n.parse().ok()?;
                (String::from(tail.get(..n)?), &tail[n..])
            }
            _ => return None,
        };
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(k);
        out.push(':');
        out.push_str(&v);
        rest = next;
    }
    out.push('}');
    Some(out)
}

/// FNV-1a（64 位）：校验拼出来的状态
pub fn fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_and_apply() {
        for (a, b) in [
            ("abcdef", "abXYef"),
            ("abc", "abc"),
            ("", "new"),
            ("old", ""),
            ("aaaa", "aaaaaa"),
            ("aaaaaa", "aaaa"),
            ("héllo wörld", "héllo wørld"),
            ("prefix-tail", "prefix-more-tail"),
        ] {
            let (p, s, m) = diff(a, b);
            assert_eq!(apply(a, p, s, m).as_deref(), Some(b), "{a:?} -> {b:?}");
            assert!(p + s <= a.len().min(b.len()));
        }
        let (p, s, m) = diff("0123456789", "0123x56789");
        assert_eq!((p, s, m), (4, 5, "x"));
        assert_eq!(apply("short", 4, 4, ""), None);
        assert_ne!(fnv64("a"), fnv64("b"));
    }

    #[test]
    fn object_deltas() {
        let old = r#"{"calls":3,"fuel":120,"out":"line one\nline \"two\"","stack":[1,{"a":[2,3]},"x,y"],"v":1}"#;
        let new = r#"{"calls":4,"fuel":180,"out":"line one\nline \"two\"\nthree","stack":[1,{"a":[2,3]},"x,y",5],"new":true,"v":1}"#;
        let m = members(old).unwrap();
        assert_eq!(m.len(), 5);
        assert_eq!(m[3], (r#""stack""#, r#"[1,{"a":[2,3]},"x,y"]"#));
        let d = diff_obj(old, new).unwrap();
        assert_eq!(apply_obj(old, &d).as_deref(), Some(new));
        assert!(d.contains("=\"v\"\n"));
        assert!(
            !d.contains("line one"),
            "unchanged prefixes are not sent: {d}"
        );
        // 字段少了也行；不是对象不行
        let fewer = r#"{"v":2}"#;
        assert_eq!(
            apply_obj(old, &diff_obj(old, fewer).unwrap()).as_deref(),
            Some(fewer)
        );
        assert!(members("[1]").is_none() && members(r#"{"a":"#).is_none());
        assert_eq!(members("{}").unwrap().len(), 0);
        assert_eq!(apply_obj(old, "~\"nope\"\n0 0 0\n"), None);
    }
}
