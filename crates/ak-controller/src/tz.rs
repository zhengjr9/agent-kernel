//! 时区：读系统的 IANA 时区数据库（TZif 文件，`$ZONEINFO` 或 /usr/share/zoneinfo），
//! 给 CronJob 的 `spec.timeZone` 用。
//!
//! 支持 TZif v1/v2/v3（v2 起用 64 位那一段）和文件末尾的 POSIX TZ 规则
//! （`EST5EDT,M3.2.0,M11.1.0` 这种），最后一个转换点之后按规则算。
//! `UTC`、`Etc/UTC` 不用读文件。
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq)]
pub struct Zone {
    pub name: String,
    /// 转换时刻（UTC 秒）和之后用的类型下标
    trans: Vec<(i64, usize)>,
    /// (UTC 偏移秒, 是否夏令时)
    types: Vec<(i32, bool)>,
    /// 第一个转换点之前用的类型
    first: usize,
    rule: Option<Rule>,
}

#[derive(Debug, Clone, PartialEq)]
struct Rule {
    std_off: i32,
    /// 夏令时：(偏移, 开始, 结束)
    dst: Option<(i32, When, When)>,
}

/// `Mm.w.d/time`、`Jn/time`、`n/time`；time 是当地时间的秒
#[derive(Debug, Clone, Copy, PartialEq)]
enum When {
    M { m: u32, w: u32, d: u32, t: i32 },
    J { n: u32, t: i32 },
    Z { n: u32, t: i32 },
}

static CACHE: Mutex<Option<HashMap<String, Zone>>> = Mutex::new(None);

/// 按名字找时区（有缓存）。名字要像 `Asia/Tokyo` 这样，不能有 `..`。
pub fn load(name: &str) -> Result<Zone, String> {
    if name.is_empty() {
        return Ok(Zone::utc("UTC"));
    }
    if matches!(
        name,
        "UTC" | "Etc/UTC" | "Etc/UCT" | "UCT" | "Zulu" | "Etc/Zulu"
    ) {
        return Ok(Zone::utc(name));
    }
    let ok = name.split('/').all(|p| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-+".contains(c))
    });
    if !ok || name.starts_with('/') {
        return Err(format!("unknown time zone {name}"));
    }
    if let Some(z) = CACHE.lock().unwrap().as_ref().and_then(|c| c.get(name)) {
        return Ok(z.clone());
    }
    let dirs: Vec<String> = std::env::var("ZONEINFO")
        .ok()
        .into_iter()
        .chain([
            "/usr/share/zoneinfo".to_string(),
            "/usr/lib/zoneinfo".to_string(),
            "/etc/zoneinfo".to_string(),
        ])
        .collect();
    for d in dirs {
        if let Ok(b) = std::fs::read(format!("{d}/{name}")) {
            let z = parse(name, &b)?;
            CACHE
                .lock()
                .unwrap()
                .get_or_insert_with(HashMap::new)
                .insert(name.to_string(), z.clone());
            return Ok(z);
        }
    }
    Err(format!("unknown time zone {name}"))
}

impl Zone {
    pub fn utc(name: &str) -> Zone {
        Zone {
            name: name.into(),
            trans: vec![],
            types: vec![(0, false)],
            first: 0,
            rule: None,
        }
    }

    /// 固定偏移（测试和 POSIX 规则用）：`EST5EDT,M3.2.0,M11.1.0` 这种字符串。
    pub fn from_posix(name: &str, rule: &str) -> Option<Zone> {
        Some(Zone {
            name: name.into(),
            trans: vec![],
            types: vec![(0, false)],
            first: 0,
            rule: Some(posix(rule)?),
        })
    }

    /// UTC 秒 `t` 时的 UTC 偏移（秒）。
    pub fn offset(&self, t: i64) -> i32 {
        match self.trans.binary_search_by_key(&t, |x| x.0) {
            Ok(i) => self.types[self.trans[i].1].0,
            Err(0) if self.trans.is_empty() && self.rule.is_some() => {
                self.rule.as_ref().unwrap().offset(t)
            }
            Err(0) => self.types[self.first].0,
            Err(i) if i < self.trans.len() || self.rule.is_none() => {
                self.types[self.trans[i - 1].1].0
            }
            Err(_) => self.rule.as_ref().unwrap().offset(t),
        }
    }
}

impl Rule {
    fn offset(&self, t: i64) -> i32 {
        let Some((dst_off, start, end)) = self.dst else {
            return self.std_off;
        };
        // 规则里的时间是当地时间：开始按标准时间算，结束按夏令时算
        let year = crate::workloads::civil((t + self.std_off as i64).max(0) as u64).0 as i64;
        let s = start.utc(year, self.std_off);
        let e = end.utc(year, dst_off);
        let in_dst = if s < e {
            t >= s && t < e
        } else {
            t >= s || t < e
        };
        if in_dst {
            dst_off
        } else {
            self.std_off
        }
    }
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn month_len(y: i64, m: u32) -> u32 {
    match m {
        2 if leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl When {
    /// 这一年里这个时刻的 UTC 秒；`off` 是那一刻生效的偏移
    fn utc(self, y: i64, off: i32) -> i64 {
        let (day, t) = match self {
            When::M { m, w, d, t } => {
                let first = days_from_civil(y, m, 1);
                let wd_first = (first + 4).rem_euclid(7) as u32; // 1970-01-01 周四
                let mut day = 1 + (d + 7 - wd_first) % 7;
                day += (w - 1) * 7;
                while day > month_len(y, m) {
                    day -= 7;
                }
                (days_from_civil(y, m, day), t)
            }
            // Jn：1–365，不算 2 月 29
            When::J { n, t } => {
                let mut d = n as i64 - 1;
                if leap(y) && n >= 60 {
                    d += 1;
                }
                (days_from_civil(y, 1, 1) + d, t)
            }
            When::Z { n, t } => (days_from_civil(y, 1, 1) + n as i64, t),
        };
        day * 86400 + t as i64 - off as i64
    }
}

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl Cur<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let s = self
            .b
            .get(self.p..self.p + n)
            .ok_or("truncated TZif file")?;
        self.p += n;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
}

/// 解析 TZif 文件。
pub fn parse(name: &str, b: &[u8]) -> Result<Zone, String> {
    let bad = |m: &str| format!("time zone {name}: {m}");
    let mut c = Cur { b, p: 0 };
    let header = |c: &mut Cur| -> Result<(u8, [usize; 6]), String> {
        let h = c.take(20)?;
        if &h[..4] != b"TZif" {
            return Err("not a TZif file".into());
        }
        let v = h[4];
        let mut n = [0usize; 6];
        for x in &mut n {
            *x = c.u32()? as usize;
        }
        Ok((v, n))
    };
    let (ver, n) = header(&mut c).map_err(|e| bad(&e))?;
    // n = isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt
    let body = |c: &mut Cur,
                n: [usize; 6],
                tsize: usize|
     -> Result<(Vec<(i64, usize)>, Vec<(i32, bool)>), String> {
        let [isut, isstd, leapc, timec, typec, charc] = n;
        let mut times = Vec::with_capacity(timec);
        for _ in 0..timec {
            let t = c.take(tsize)?;
            times.push(if tsize == 8 {
                i64::from_be_bytes(t.try_into().unwrap())
            } else {
                i32::from_be_bytes(t.try_into().unwrap()) as i64
            });
        }
        let idx = c.take(timec)?.to_vec();
        let mut types = Vec::with_capacity(typec);
        for _ in 0..typec {
            let t = c.take(6)?;
            types.push((i32::from_be_bytes(t[..4].try_into().unwrap()), t[4] != 0));
        }
        c.take(charc)?;
        c.take(leapc * (tsize + 4))?;
        c.take(isstd)?;
        c.take(isut)?;
        if types.is_empty() {
            return Err("no local time types".into());
        }
        let trans = times
            .into_iter()
            .zip(idx)
            .map(|(t, i)| (t, (i as usize).min(types.len() - 1)))
            .collect();
        Ok((trans, types))
    };
    let (trans, types, rule) = if ver >= b'2' {
        body(&mut c, n, 4).map_err(|e| bad(&e))?;
        let (_, n2) = header(&mut c).map_err(|e| bad(&e))?;
        let (trans, types) = body(&mut c, n2, 8).map_err(|e| bad(&e))?;
        // 尾部：\nPOSIX TZ\n
        let rest = &b[c.p..];
        let footer = std::str::from_utf8(rest).unwrap_or("").trim_matches('\n');
        let rule = if footer.is_empty() {
            None
        } else {
            posix(footer)
        };
        (trans, types, rule)
    } else {
        let (trans, types) = body(&mut c, n, 4).map_err(|e| bad(&e))?;
        (trans, types, None)
    };
    // 第一个转换点之前用 0 号类型（RFC 8536）
    let first = 0;
    Ok(Zone {
        name: name.into(),
        trans,
        types,
        first,
        rule,
    })
}

/// POSIX TZ 字符串，比如 `JST-9`、`EST5EDT,M3.2.0,M11.1.0`、`<+0330>-3:30`。
fn posix(s: &str) -> Option<Rule> {
    let b = s.as_bytes();
    let mut p = 0;
    let name = |p: &mut usize| -> Option<()> {
        if b.get(*p) == Some(&b'<') {
            *p += s[*p..].find('>')? + 1;
        } else {
            let st = *p;
            while *p < b.len() && b[*p].is_ascii_alphabetic() {
                *p += 1;
            }
            if *p - st < 3 {
                return None;
            }
        }
        Some(())
    };
    // [+-]hh[:mm[:ss]]
    let hms = |p: &mut usize, signed: bool| -> Option<i32> {
        let mut sign = 1;
        if signed && *p < b.len() && (b[*p] == b'+' || b[*p] == b'-') {
            if b[*p] == b'-' {
                sign = -1;
            }
            *p += 1;
        }
        let mut parts = [0i32; 3];
        for (i, part) in parts.iter_mut().enumerate() {
            if i > 0 {
                if b.get(*p) != Some(&b':') {
                    break;
                }
                *p += 1;
            }
            let st = *p;
            while *p < b.len() && b[*p].is_ascii_digit() {
                *p += 1;
            }
            if st == *p {
                return None;
            }
            *part = s[st..*p].parse().ok()?;
        }
        Some(sign * (parts[0] * 3600 + parts[1] * 60 + parts[2]))
    };
    name(&mut p)?;
    // POSIX 的偏移是“当地时间加多少等于 UTC”，和 UTC 偏移符号相反
    let std_off = -hms(&mut p, true)?;
    if p == b.len() {
        return Some(Rule { std_off, dst: None });
    }
    name(&mut p)?;
    let dst_off = if p < b.len() && b[p] != b',' {
        -hms(&mut p, true)?
    } else {
        std_off + 3600
    };
    let when = |p: &mut usize| -> Option<When> {
        if b.get(*p) != Some(&b',') {
            return None;
        }
        *p += 1;
        let num = |p: &mut usize| -> Option<u32> {
            let st = *p;
            while *p < b.len() && b[*p].is_ascii_digit() {
                *p += 1;
            }
            s[st..*p].parse().ok()
        };
        let kind = b.get(*p).copied()?;
        let w = if kind == b'M' {
            *p += 1;
            let m = num(p)?;
            (b.get(*p) == Some(&b'.')).then_some(())?;
            *p += 1;
            let w = num(p)?;
            (b.get(*p) == Some(&b'.')).then_some(())?;
            *p += 1;
            let d = num(p)?;
            if !(1..=12).contains(&m) || !(1..=5).contains(&w) || d > 6 {
                return None;
            }
            When::M { m, w, d, t: 7200 }
        } else if kind == b'J' {
            *p += 1;
            When::J {
                n: num(p)?,
                t: 7200,
            }
        } else {
            When::Z {
                n: num(p)?,
                t: 7200,
            }
        };
        let t = if b.get(*p) == Some(&b'/') {
            *p += 1;
            hms(p, true)?
        } else {
            7200
        };
        Some(match w {
            When::M { m, w, d, .. } => When::M { m, w, d, t },
            When::J { n, .. } => When::J { n, t },
            When::Z { n, .. } => When::Z { n, t },
        })
    };
    let start = when(&mut p)?;
    let end = when(&mut p)?;
    Some(Rule {
        std_off,
        dst: Some((dst_off, start, end)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_rules() {
        let ny = posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        // 2026-03-08 是 3 月第二个周日：美东 2:00 EST = 07:00 UTC 开始夏令时
        let start = days_from_civil(2026, 3, 8) * 86400 + 7 * 3600;
        assert_eq!(ny.offset(start - 1), -5 * 3600);
        assert_eq!(ny.offset(start), -4 * 3600);
        // 2026-11-01 是 11 月第一个周日：2:00 EDT = 06:00 UTC 结束
        let end = days_from_civil(2026, 11, 1) * 86400 + 6 * 3600;
        assert_eq!(ny.offset(end - 1), -4 * 3600);
        assert_eq!(ny.offset(end), -5 * 3600);
        assert_eq!(posix("JST-9").unwrap().offset(0), 9 * 3600);
        assert_eq!(posix("<+0330>-3:30").unwrap().offset(0), 3 * 3600 + 1800);
        // 南半球：夏令时跨年
        let syd = posix("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!(syd.offset(days_from_civil(2026, 1, 15) * 86400), 11 * 3600);
        assert_eq!(syd.offset(days_from_civil(2026, 7, 15) * 86400), 10 * 3600);
        assert!(posix("X1").is_none());
    }

    #[test]
    fn tzif_v2_with_footer() {
        // 手工构造：一个转换点（1970 后切到 +9），尾部规则 JST-9
        fn hdr(v: u8, n: [u32; 6]) -> Vec<u8> {
            let mut h = b"TZif".to_vec();
            h.push(v);
            h.extend_from_slice(&[0; 15]);
            for x in n {
                h.extend_from_slice(&x.to_be_bytes());
            }
            h
        }
        let types = [[0, 0, 0, 0, 0, 4], [0, 0, 0x7e, 0x90, 0, 0]]; // UTC、+9h
        let mut f = hdr(b'2', [0, 0, 0, 1, 2, 8]);
        f.extend_from_slice(&100i32.to_be_bytes());
        f.push(1);
        for t in types {
            f.extend_from_slice(&t);
        }
        f.extend_from_slice(b"JST\0UTC\0");
        f.extend(hdr(b'2', [0, 0, 0, 1, 2, 8]));
        f.extend_from_slice(&100i64.to_be_bytes());
        f.push(1);
        for t in types {
            f.extend_from_slice(&t);
        }
        f.extend_from_slice(b"JST\0UTC\0");
        f.extend_from_slice(b"\nJST-9\n");
        let z = parse("Test/Tokyo", &f).unwrap();
        assert_eq!(z.offset(50), 0, "before the first transition");
        assert_eq!(z.offset(100), 9 * 3600);
        assert_eq!(z.offset(2_000_000_000), 9 * 3600, "footer rule");
        assert!(load("../etc/passwd").is_err());
        assert!(load("No/Such_Zone").is_err());
        assert_eq!(load("UTC").unwrap().offset(123), 0);
    }

    #[test]
    fn system_zoneinfo_if_present() {
        // 有系统时区库时（CI 和容器镜像都有）检查东京和纽约
        if let Ok(tokyo) = load("Asia/Tokyo") {
            assert_eq!(tokyo.offset(1_798_000_000), 9 * 3600);
        }
        if let Ok(ny) = load("America/New_York") {
            let jul = days_from_civil(2026, 7, 1) * 86400;
            let jan = days_from_civil(2027, 1, 15) * 86400;
            assert_eq!(ny.offset(jul), -4 * 3600);
            assert_eq!(ny.offset(jan), -5 * 3600);
            // 很远的将来靠尾部规则
            let far = days_from_civil(2090, 7, 1) * 86400;
            assert_eq!(ny.offset(far), -4 * 3600);
        }
    }
}
