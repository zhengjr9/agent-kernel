//! 根文件系统归档（`AKROOT01`）：控制面把镜像的各层叠好（处理完 whiteout）以后写成这一个文件，
//! 按内容寻址（文件的 SHA-256 就是它的名字），经链路分块送到节点；节点内核校验摘要后解成内存文件系统。
//!
//! 格式（小端）：
//! ```text
//! "AKROOT01"  u32 项数
//! 每项：u8 类型（0 目录 1 文件 2 符号链接 3 硬链接）u32 权限位 u32 uid u32 gid u64 mtime
//!       u32 路径长 路径（不带开头的 `/`）u32 链接长 链接（符号链接的目标 / 硬链接指向的路径）
//!       u64 数据长 数据（只有文件有）
//! ```
//! 父目录总在子项前面（控制面按路径排序后写出），硬链接指向的文件在它前面。
use alloc::string::String;
use alloc::vec::Vec;

pub const MAGIC: &[u8; 8] = b"AKROOT01";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    Hardlink,
}

impl Kind {
    fn code(self) -> u8 {
        match self {
            Kind::Dir => 0,
            Kind::File => 1,
            Kind::Symlink => 2,
            Kind::Hardlink => 3,
        }
    }
    fn from(c: u8) -> Option<Kind> {
        Some(match c {
            0 => Kind::Dir,
            1 => Kind::File,
            2 => Kind::Symlink,
            3 => Kind::Hardlink,
            _ => return None,
        })
    }
}

/// 归档里的一项（读出来时数据借用归档本身）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry<'a> {
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub path: &'a str,
    pub link: &'a str,
    pub data: &'a [u8],
}

/// 写归档。
pub struct Writer {
    out: Vec<u8>,
    count: u32,
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer {
    pub fn new() -> Writer {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&0u32.to_le_bytes());
        Writer { out, count: 0 }
    }

    pub fn push(&mut self, e: &Entry) {
        let o = &mut self.out;
        o.push(e.kind.code());
        o.extend_from_slice(&e.mode.to_le_bytes());
        o.extend_from_slice(&e.uid.to_le_bytes());
        o.extend_from_slice(&e.gid.to_le_bytes());
        o.extend_from_slice(&e.mtime.to_le_bytes());
        let path = e.path.trim_start_matches('/');
        o.extend_from_slice(&(path.len() as u32).to_le_bytes());
        o.extend_from_slice(path.as_bytes());
        o.extend_from_slice(&(e.link.len() as u32).to_le_bytes());
        o.extend_from_slice(e.link.as_bytes());
        o.extend_from_slice(&(e.data.len() as u64).to_le_bytes());
        o.extend_from_slice(e.data);
        self.count += 1;
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.out[8..12].copy_from_slice(&self.count.to_le_bytes());
        self.out
    }
}

/// 读归档：逐项返回；格式不对时返回错误。
pub fn entries(b: &[u8]) -> Result<Vec<Entry<'_>>, String> {
    if b.len() < 12 || &b[..8] != MAGIC {
        return Err("not a root filesystem archive".into());
    }
    let n = u32::from_le_bytes([b[8], b[9], b[10], b[11]]) as usize;
    let mut p = 12usize;
    let mut out = Vec::with_capacity(n.min(1 << 16));
    let trunc = || String::from("truncated root filesystem archive");
    let take = |p: &mut usize, k: usize| -> Result<&[u8], String> {
        let s = b
            .get(*p..p.checked_add(k).ok_or_else(trunc)?)
            .ok_or_else(trunc)?;
        *p += k;
        Ok(s)
    };
    let u32_ = |p: &mut usize| -> Result<u32, String> {
        let s = take(p, 4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };
    let u64_ = |p: &mut usize| -> Result<u64, String> {
        let s = take(p, 8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(u64::from_le_bytes(a))
    };
    for _ in 0..n {
        let kind = Kind::from(take(&mut p, 1)?[0]).ok_or("bad entry type in archive")?;
        let mode = u32_(&mut p)?;
        let uid = u32_(&mut p)?;
        let gid = u32_(&mut p)?;
        let mtime = u64_(&mut p)?;
        let pl = u32_(&mut p)? as usize;
        let path = core::str::from_utf8(take(&mut p, pl)?).map_err(|_| "bad path in archive")?;
        let ll = u32_(&mut p)? as usize;
        let link = core::str::from_utf8(take(&mut p, ll)?).map_err(|_| "bad link in archive")?;
        let dl = u64_(&mut p)? as usize;
        let data = take(&mut p, dl)?;
        out.push(Entry {
            kind,
            mode,
            uid,
            gid,
            mtime,
            path,
            link,
            data,
        });
    }
    if p != b.len() {
        return Err("trailing bytes after the archive".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut w = Writer::new();
        let e = |kind, path, link, data| Entry {
            kind,
            mode: 0o755,
            uid: 1,
            gid: 2,
            mtime: 3,
            path,
            link,
            data,
        };
        w.push(&e(Kind::Dir, "bin", "", b""));
        w.push(&e(Kind::File, "bin/a", "", b"hello"));
        w.push(&e(Kind::Symlink, "bin/b", "a", b""));
        w.push(&e(Kind::Hardlink, "bin/c", "bin/a", b""));
        let b = w.finish();
        let es = entries(&b).unwrap();
        assert_eq!(es.len(), 4);
        assert_eq!(es[1].data, b"hello");
        assert_eq!(es[2].link, "a");
        assert_eq!(es[3].kind, Kind::Hardlink);
        assert!(entries(&b[..b.len() - 1]).is_err());
        assert!(entries(b"nope").is_err());
    }
}
