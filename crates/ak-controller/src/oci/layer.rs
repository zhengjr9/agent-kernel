//! 镜像的层：gzip 解压、tar 解析、按 OCI 的规则一层层叠起来（whiteout：`.wh.名字` 删掉下层的那一项，
//! `.wh..wh..opq` 让目录在下层的内容都不见），最后写成节点用的根文件系统归档（`ak_linux::archive`）。
use ak_linux::archive::{self, Entry, Kind};
use std::collections::BTreeMap;
use std::rc::Rc;

/// 一个层最多解出多少字节
pub const MAX_LAYER: usize = 1 << 30;

// ------------------------------------------------------------------ gzip

fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB88320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        t
    });
    let mut c = !0u32;
    for &b in data {
        c = t[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// 解 gzip（RFC 1952；可以有几个成员首尾相接），校验每个成员的 CRC32 和长度。
pub fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < data.len() {
        let d = &data[p..];
        if d.len() < 18 || d[0] != 0x1f || d[1] != 0x8b || d[2] != 8 {
            if !out.is_empty() && d.iter().all(|&b| b == 0) {
                break;
            }
            return Err("not a gzip stream".into());
        }
        let flg = d[3];
        let mut i = 10;
        if flg & 4 != 0 {
            let xlen = u16::from_le_bytes([d[i], d[i + 1]]) as usize;
            i += 2 + xlen;
        }
        for bit in [8u8, 16] {
            if flg & bit != 0 {
                while *d.get(i).ok_or("truncated gzip header")? != 0 {
                    i += 1;
                }
                i += 1;
            }
        }
        if flg & 2 != 0 {
            i += 2;
        }
        let body = d.get(i..).ok_or("truncated gzip header")?;
        let (chunk, used) = crate::inflate::inflate(body, MAX_LAYER - out.len())?;
        let tail = body.get(used..used + 8).ok_or("truncated gzip trailer")?;
        let crc = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
        let isize = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
        if crc != crc32(&chunk) || isize != chunk.len() as u32 {
            return Err("gzip checksum mismatch (corrupted layer)".into());
        }
        out.extend_from_slice(&chunk);
        p += i + used + 8;
    }
    Ok(out)
}

// ------------------------------------------------------------------ tar

#[derive(Debug, Clone, PartialEq)]
pub enum TarKind {
    File,
    Dir,
    Symlink,
    Hardlink,
    /// 设备文件、FIFO 这类：跳过
    Other,
}

#[derive(Debug, Clone)]
pub struct TarEntry {
    pub path: String,
    pub kind: TarKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub link: String,
    pub data: Vec<u8>,
}

fn octal(b: &[u8]) -> Result<u64, String> {
    // 很大的数（GNU 的 base-256 编码）：最高位是 1
    if b.first().is_some_and(|c| c & 0x80 != 0) {
        let mut v = 0u64;
        for (i, &c) in b.iter().enumerate() {
            v = v << 8 | if i == 0 { (c & 0x7f) as u64 } else { c as u64 };
        }
        return Ok(v);
    }
    let s: String = b
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as char)
        .collect();
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| format!("bad number {s:?} in tar header"))
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// pax 扩展头：`长度 键=值\n` 一条一条
fn pax(data: &[u8]) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let mut p = 0;
    while p < data.len() {
        let Some(sp) = data[p..].iter().position(|&c| c == b' ') else {
            break;
        };
        let Some(len) = std::str::from_utf8(&data[p..p + sp])
            .ok()
            .and_then(|l| l.parse::<usize>().ok())
        else {
            break;
        };
        if len == 0 || p + len > data.len() {
            break;
        }
        let rec = &data[p + sp + 1..p + len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|&c| c == b'=') {
            m.insert(
                String::from_utf8_lossy(&rec[..eq]).into_owned(),
                String::from_utf8_lossy(&rec[eq + 1..]).into_owned(),
            );
        }
        p += len;
    }
    m
}

/// 解析 tar（ustar、GNU 长文件名、pax 的 path / linkpath / size）。
pub fn untar(data: &[u8]) -> Result<Vec<TarEntry>, String> {
    let mut out = Vec::new();
    let mut p = 0;
    let mut long_name: Option<String> = None;
    let mut long_link: Option<String> = None;
    let mut ext: BTreeMap<String, String> = BTreeMap::new();
    while p + 512 <= data.len() {
        let h = &data[p..p + 512];
        if h.iter().all(|&c| c == 0) {
            break;
        }
        let sum: u64 = h
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    c as u64
                }
            })
            .sum();
        if octal(&h[148..156])? != sum {
            return Err(format!("tar header checksum mismatch at offset {p}"));
        }
        let mut size = octal(&h[124..136])? as usize;
        if let Some(s) = ext.get("size").and_then(|s| s.parse().ok()) {
            size = s;
        }
        let typ = h[156];
        let body = data
            .get(p + 512..p + 512 + size)
            .ok_or("truncated tar file")?;
        p += 512 + size.div_ceil(512) * 512;
        match typ {
            b'L' => {
                long_name = Some(cstr(body));
                continue;
            }
            b'K' => {
                long_link = Some(cstr(body));
                continue;
            }
            b'x' => {
                ext = pax(body);
                continue;
            }
            b'g' => continue,
            _ => {}
        }
        let mut name = cstr(&h[0..100]);
        if &h[257..262] == b"ustar" {
            let prefix = cstr(&h[345..500]);
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
        }
        if let Some(n) = long_name.take() {
            name = n;
        }
        if let Some(n) = ext.get("path") {
            name = n.clone();
        }
        let mut link = cstr(&h[157..257]);
        if let Some(l) = long_link.take() {
            link = l;
        }
        if let Some(l) = ext.get("linkpath") {
            link = l.clone();
        }
        ext.clear();
        let kind = match typ {
            b'0' | 0 | b'7' => TarKind::File,
            b'1' => TarKind::Hardlink,
            b'2' => TarKind::Symlink,
            b'5' => TarKind::Dir,
            _ => TarKind::Other,
        };
        let kind = if kind == TarKind::File && name.ends_with('/') {
            TarKind::Dir
        } else {
            kind
        };
        out.push(TarEntry {
            path: name,
            kind: kind.clone(),
            mode: octal(&h[100..108])? as u32 & 0o7777,
            uid: octal(&h[108..116])? as u32,
            gid: octal(&h[116..124])? as u32,
            mtime: octal(&h[136..148])?,
            link,
            data: if kind == TarKind::File {
                body.to_vec()
            } else {
                Vec::new()
            },
        });
    }
    Ok(out)
}

/// 规整层里的路径：去掉开头的 `./` 和 `/`、结尾的 `/`；`..` 不许有（防止写到根外面）
pub fn clean(p: &str) -> Option<String> {
    let mut v = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => return None,
            c => v.push(c),
        }
    }
    Some(v.join("/"))
}

// ------------------------------------------------------------------ 叠层

#[derive(Debug, Clone)]
enum Data {
    Dir,
    File(Rc<Vec<u8>>),
    Symlink(String),
    /// 硬链接：指向的路径（叠完以后决定写成硬链接还是文件）
    Hard(String, Rc<Vec<u8>>),
}

#[derive(Debug, Clone)]
struct Node {
    data: Data,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u64,
}

/// 叠好的根文件系统
#[derive(Default)]
pub struct Rootfs {
    nodes: BTreeMap<String, Node>,
}

const WH: &str = ".wh.";
const OPAQUE: &str = ".wh..wh..opq";

impl Rootfs {
    pub fn new() -> Rootfs {
        Rootfs::default()
    }

    fn remove_tree(&mut self, path: &str) {
        self.nodes.remove(path);
        let pre = format!("{path}/");
        let keys: Vec<String> = self
            .nodes
            .range(pre.clone()..)
            .take_while(|(k, _)| k.starts_with(&pre))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            self.nodes.remove(&k);
        }
    }

    fn ensure_parents(&mut self, path: &str, mtime: u64) {
        let mut acc = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        for c in &parts[..parts.len().saturating_sub(1)] {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(c);
            match self.nodes.get(&acc) {
                Some(Node {
                    data: Data::Dir, ..
                }) => {}
                _ => {
                    self.remove_tree(&acc);
                    self.nodes.insert(
                        acc.clone(),
                        Node {
                            data: Data::Dir,
                            mode: 0o755,
                            uid: 0,
                            gid: 0,
                            mtime,
                        },
                    );
                }
            }
        }
    }

    /// 叠一层：先按这一层的 whiteout 删掉下层的东西，再加这一层的项（whiteout 只作用于下层）
    pub fn apply(&mut self, entries: &[TarEntry]) -> Result<(), String> {
        for e in entries {
            let Some(path) = clean(&e.path) else {
                return Err(format!("layer entry {:?} escapes the root", e.path));
            };
            let (dir, base) = match path.rsplit_once('/') {
                Some((d, b)) => (d.to_string(), b),
                None => (String::new(), path.as_str()),
            };
            if base == OPAQUE {
                let pre = if dir.is_empty() {
                    String::new()
                } else {
                    format!("{dir}/")
                };
                let keys: Vec<String> = self
                    .nodes
                    .keys()
                    .filter(|k| k.starts_with(&pre) && k.len() > pre.len())
                    .cloned()
                    .collect();
                for k in keys {
                    self.nodes.remove(&k);
                }
            } else if let Some(victim) = base.strip_prefix(WH) {
                let v = if dir.is_empty() {
                    victim.to_string()
                } else {
                    format!("{dir}/{victim}")
                };
                self.remove_tree(&v);
            }
        }
        for e in entries {
            let path = clean(&e.path).unwrap_or_default();
            if path.is_empty() {
                continue;
            }
            let base = path.rsplit('/').next().unwrap_or("");
            if base.starts_with(WH) {
                continue;
            }
            let data = match e.kind {
                TarKind::Dir => Data::Dir,
                TarKind::File => Data::File(Rc::new(e.data.clone())),
                TarKind::Symlink => Data::Symlink(e.link.clone()),
                TarKind::Hardlink => {
                    let Some(t) = clean(&e.link) else {
                        continue;
                    };
                    match self.nodes.get(&t).map(|n| &n.data) {
                        Some(Data::File(d)) | Some(Data::Hard(_, d)) => Data::Hard(t, d.clone()),
                        _ => continue,
                    }
                }
                TarKind::Other => continue,
            };
            self.ensure_parents(&path, e.mtime);
            let keep_children = matches!(data, Data::Dir)
                && matches!(self.nodes.get(&path).map(|n| &n.data), Some(Data::Dir));
            if !keep_children {
                self.remove_tree(&path);
            }
            self.nodes.insert(
                path,
                Node {
                    data,
                    mode: e.mode,
                    uid: e.uid,
                    gid: e.gid,
                    mtime: e.mtime,
                },
            );
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// 文件内容（不跟符号链接），镜像配置里的 User 按 /etc/passwd 解析时用
    pub fn file(&self, path: &str) -> Option<&[u8]> {
        match &self.nodes.get(path)?.data {
            Data::File(d) | Data::Hard(_, d) => Some(d),
            _ => None,
        }
    }

    /// 写成归档：目录、文件、符号链接按路径排序在前，硬链接在后（指向的文件已经写过）；
    /// 指向的文件已经不在了（被上层删掉或换掉）的硬链接写成文件的副本。
    pub fn archive(&self) -> Vec<u8> {
        let mut w = archive::Writer::new();
        let mut hard = Vec::new();
        for (path, n) in &self.nodes {
            let (kind, link, data): (Kind, &str, &[u8]) = match &n.data {
                Data::Dir => (Kind::Dir, "", &[]),
                Data::File(d) => (Kind::File, "", d),
                Data::Symlink(t) => (Kind::Symlink, t, &[]),
                Data::Hard(t, d) => {
                    let alive = matches!(self.nodes.get(t).map(|x| &x.data), Some(Data::File(x)) if Rc::ptr_eq(x, d));
                    if alive {
                        hard.push((path, n, t));
                        continue;
                    }
                    (Kind::File, "", d)
                }
            };
            w.push(&Entry {
                kind,
                mode: n.mode,
                uid: n.uid,
                gid: n.gid,
                mtime: n.mtime,
                path,
                link,
                data,
            });
        }
        for (path, n, t) in hard {
            w.push(&Entry {
                kind: Kind::Hardlink,
                mode: n.mode,
                uid: n.uid,
                gid: n.gid,
                mtime: n.mtime,
                path,
                link: t,
                data: &[],
            });
        }
        w.finish()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// 测试用：写一个 tar（ustar）
    pub fn tar(entries: &[(&str, u8, &str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, typ, link, data) in entries {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            let oct = |v: u64, w: usize| format!("{:0w$o}\0", v, w = w - 1);
            h[100..108].copy_from_slice(oct(0o755, 8).as_bytes());
            h[108..116].copy_from_slice(oct(0, 8).as_bytes());
            h[116..124].copy_from_slice(oct(0, 8).as_bytes());
            h[124..136].copy_from_slice(oct(data.len() as u64, 12).as_bytes());
            h[136..148].copy_from_slice(oct(1, 12).as_bytes());
            h[156] = *typ;
            h[157..157 + link.len()].copy_from_slice(link.as_bytes());
            h[257..263].copy_from_slice(b"ustar\0");
            h[263..265].copy_from_slice(b"00");
            h[148..156].copy_from_slice(b"        ");
            let sum: u64 = h.iter().map(|&c| c as u64).sum();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend_from_slice(&h);
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    /// 测试用：stored 块的 gzip
    pub fn gzip_stored(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![&[][..]]
        } else {
            data.chunks(65535).collect()
        };
        for (i, c) in chunks.iter().enumerate() {
            out.push(if i + 1 == chunks.len() { 1 } else { 0 });
            out.extend_from_slice(&(c.len() as u16).to_le_bytes());
            out.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
            out.extend_from_slice(c);
        }
        out.extend_from_slice(&crc32(data).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out
    }

    #[test]
    fn crc_and_gzip() {
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let gz = gzip_stored(&data);
        assert_eq!(gunzip(&gz).unwrap(), data);
        // 一个真的 gzip（`printf 'hello hello hello\n' | gzip -9n`）：动态 / 固定 Huffman 块
        let real = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0xcb, 0x48, 0xcd, 0xc9,
            0xc9, 0x57, 0xc8, 0x40, 0x90, 0x5c, 0x00, 0x3b, 0x7c, 0x8a, 0xdf, 0x12, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(gunzip(&real).unwrap(), b"hello hello hello\n");
        let mut bad = gz.clone();
        let n = bad.len();
        bad[n - 6] ^= 1;
        assert!(gunzip(&bad).unwrap_err().contains("checksum"));
        assert!(gunzip(b"plain").is_err());
    }

    #[test]
    fn layers_and_whiteouts() {
        let l1 = untar(&tar(&[
            ("bin/", b'5', "", b""),
            ("bin/box", b'0', "", b"BOX"),
            ("bin/cat", b'1', "bin/box", b""),
            ("bin/sh", b'2', "box", b""),
            ("etc/old/a", b'0', "", b"a"),
            ("etc/old/b", b'0', "", b"b"),
            ("etc/keep", b'0', "", b"k"),
            ("tmp/x", b'0', "", b"x"),
        ]))
        .unwrap();
        assert_eq!(l1.len(), 8);
        assert_eq!(l1[2].kind, TarKind::Hardlink);
        let l2 = untar(&tar(&[
            ("etc/.wh.keep", b'0', "", b""),
            ("etc/old/c", b'0', "", b"c"),
            ("etc/old/.wh..wh..opq", b'0', "", b""),
            ("./tmp/.wh.x", b'0', "", b""),
            ("bin/box", b'0', "", b"NEWBOX"),
        ]))
        .unwrap();
        let mut fs = Rootfs::new();
        fs.apply(&l1).unwrap();
        fs.apply(&l2).unwrap();
        // whiteout 删掉下层的 keep 和 x；opaque 删掉 old 下层的 a、b，同一层加的 c 留着
        assert!(fs.file("etc/keep").is_none());
        assert!(fs.file("tmp/x").is_none());
        assert!(fs.file("etc/old/a").is_none());
        assert_eq!(fs.file("etc/old/c"), Some(&b"c"[..]));
        assert_eq!(fs.file("bin/box"), Some(&b"NEWBOX"[..]));
        // bin/cat 原来链着旧的 box：box 被换掉了，写成旧内容的副本
        let ar = fs.archive();
        let es = archive::entries(&ar).unwrap();
        let cat = es.iter().find(|e| e.path == "bin/cat").unwrap();
        assert_eq!((cat.kind, cat.data), (Kind::File, &b"BOX"[..]));
        assert!(es
            .iter()
            .any(|e| e.path == "bin/sh" && e.kind == Kind::Symlink));
        assert!(!es.iter().any(|e| e.path.contains(".wh.")));
        // 硬链接还活着时写成硬链接，排在后面
        let mut fs2 = Rootfs::new();
        fs2.apply(&l1).unwrap();
        let es = fs2.archive();
        let es = archive::entries(&es).unwrap();
        assert_eq!(es.last().unwrap().kind, Kind::Hardlink);
        assert!(untar(&tar(&[("../evil", b'0', "", b"x")]))
            .map(|e| Rootfs::new().apply(&e))
            .unwrap()
            .is_err());
    }
}
