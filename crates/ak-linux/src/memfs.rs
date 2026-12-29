//! 容器的根文件系统：内存里的 inode 树，从根文件系统归档（`archive.rs`）建出来。
//!
//! 一个 Pod 的一次运行一份（相当于容器的可写层）：进程改的文件只在这一份里，Pod 结束就扔掉。
//! 硬链接共用一个 inode（busybox 那样几百个命令指向同一个程序也只占一份内存）。
//! 写入的总量有上限（`cap`），超了是 ENOSPC。
use crate::archive::{self, Kind};
use crate::errno::*;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// 设备文件（`/dev` 下的）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dev {
    Null,
    Zero,
    Full,
    Random,
    Stdin,
    Stdout,
    Stderr,
}

impl Dev {
    pub fn rdev(self) -> (u32, u32) {
        match self {
            Dev::Null => (1, 3),
            Dev::Zero => (1, 5),
            Dev::Full => (1, 7),
            Dev::Random => (1, 9),
            Dev::Stdin | Dev::Stdout | Dev::Stderr => (136, 0),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Node {
    Dir(BTreeMap<String, u32>),
    File(Vec<u8>),
    Link(String),
    Dev(Dev),
    /// AF_UNIX socket 文件（bind 到路径时建；编号是 Pod 里名字表的键，见 `unix::Names`）
    Sock(u32),
}

#[derive(Debug, Clone)]
pub struct Inode {
    pub node: Node,
    /// 权限位（低 12 位）
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub nlink: u32,
}

impl Inode {
    pub fn kind_bits(&self) -> u32 {
        match self.node {
            Node::Dir(_) => S_IFDIR,
            Node::File(_) => S_IFREG,
            Node::Link(_) => S_IFLNK,
            Node::Dev(_) => S_IFCHR,
            Node::Sock(_) => S_IFSOCK,
        }
    }
    pub fn size(&self) -> u64 {
        match &self.node {
            Node::File(d) => d.len() as u64,
            Node::Link(t) => t.len() as u64,
            Node::Dir(m) => 4096.max(m.len() as u64 * 32),
            Node::Dev(_) | Node::Sock(_) => 0,
        }
    }
}

pub const ROOT: u32 = 0;

pub struct MemFs {
    nodes: Vec<Option<Inode>>,
    /// 文件内容占的字节数
    pub used: usize,
    /// 上限（字节）
    pub cap: usize,
}

impl MemFs {
    pub fn new(cap: usize) -> MemFs {
        MemFs {
            nodes: alloc::vec![Some(Inode {
                node: Node::Dir(BTreeMap::new()),
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime: 0,
                nlink: 2,
            })],
            used: 0,
            cap,
        }
    }

    /// 从归档建：父目录不存在时补上（0755），硬链接共用 inode。
    pub fn from_archive(b: &[u8], cap: usize) -> Result<MemFs, String> {
        let mut fs = MemFs::new(cap);
        for e in archive::entries(b)? {
            let path = e.path.trim_matches('/');
            if path.is_empty() {
                if e.kind == Kind::Dir {
                    let r = fs.get_mut(ROOT).unwrap();
                    r.mode = e.mode & 0o7777;
                    r.uid = e.uid;
                    r.gid = e.gid;
                    r.mtime = e.mtime;
                }
                continue;
            }
            let (dir, name) = match path.rsplit_once('/') {
                Some((d, n)) => (fs.mkdir_p(d, e.mtime), n),
                None => (ROOT, path),
            };
            if name == "." || name == ".." || name.is_empty() {
                continue;
            }
            match e.kind {
                Kind::Hardlink => {
                    if let Some(t) = fs.lookup_path(e.link.trim_matches('/')) {
                        if !matches!(fs.get(t).map(|i| &i.node), Some(Node::Dir(_))) {
                            let _ = fs.unlink_name(dir, name);
                            fs.link_into(dir, name, t);
                        }
                    }
                }
                _ => {
                    // 同名的旧项（同一路径在归档里出现两次）换掉；目录保留里面的东西，只改属性
                    if let Some(old) = fs.child(dir, name) {
                        if e.kind == Kind::Dir {
                            if let Some(Inode {
                                node: Node::Dir(_), ..
                            }) = fs.get(old)
                            {
                                let i = fs.get_mut(old).unwrap();
                                i.mode = e.mode & 0o7777;
                                i.uid = e.uid;
                                i.gid = e.gid;
                                i.mtime = e.mtime;
                                continue;
                            }
                        }
                        let _ = fs.unlink_name(dir, name);
                    }
                    let node = match e.kind {
                        Kind::Dir => Node::Dir(BTreeMap::new()),
                        Kind::File => Node::File(e.data.to_vec()),
                        _ => Node::Link(e.link.to_string()),
                    };
                    fs.used += e.data.len();
                    let ino = fs.alloc(Inode {
                        nlink: if e.kind == Kind::Dir { 2 } else { 1 },
                        node,
                        mode: e.mode & 0o7777,
                        uid: e.uid,
                        gid: e.gid,
                        mtime: e.mtime,
                    });
                    fs.insert(dir, name, ino);
                }
            }
        }
        // 归档本身不算进可写层的上限
        fs.cap = fs.cap.saturating_add(fs.used);
        Ok(fs)
    }

    pub fn get(&self, ino: u32) -> Option<&Inode> {
        self.nodes.get(ino as usize)?.as_ref()
    }
    pub fn get_mut(&mut self, ino: u32) -> Option<&mut Inode> {
        self.nodes.get_mut(ino as usize)?.as_mut()
    }

    pub fn alloc(&mut self, i: Inode) -> u32 {
        self.nodes.push(Some(i));
        (self.nodes.len() - 1) as u32
    }

    pub fn child(&self, dir: u32, name: &str) -> Option<u32> {
        match &self.get(dir)?.node {
            Node::Dir(m) => m.get(name).copied(),
            _ => None,
        }
    }

    pub fn is_dir(&self, ino: u32) -> bool {
        matches!(self.get(ino).map(|i| &i.node), Some(Node::Dir(_)))
    }

    fn insert(&mut self, dir: u32, name: &str, ino: u32) {
        let sub_dir = self.is_dir(ino);
        if let Some(Inode {
            node: Node::Dir(m),
            nlink,
            ..
        }) = self.get_mut(dir)
        {
            m.insert(name.to_string(), ino);
            if sub_dir {
                *nlink += 1;
            }
        }
    }

    fn link_into(&mut self, dir: u32, name: &str, ino: u32) {
        self.insert(dir, name, ino);
        if let Some(i) = self.get_mut(ino) {
            i.nlink += 1;
        }
    }

    /// 不跟符号链接地按路径找（建归档时用，路径里不会有链接）
    pub fn lookup_path(&self, path: &str) -> Option<u32> {
        let mut cur = ROOT;
        for c in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            cur = self.child(cur, c)?;
        }
        Some(cur)
    }

    /// `a/b/c` 各级目录不存在就建（0755，属于 root）
    pub fn mkdir_p(&mut self, path: &str, mtime: u64) -> u32 {
        let mut cur = ROOT;
        for c in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            cur = match self.child(cur, c) {
                Some(i) if self.is_dir(i) => i,
                old => {
                    if old.is_some() {
                        let _ = self.unlink_name(cur, c);
                    }
                    let ino = self.alloc(Inode {
                        node: Node::Dir(BTreeMap::new()),
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime,
                        nlink: 2,
                    });
                    self.insert(cur, c, ino);
                    ino
                }
            };
        }
        cur
    }

    /// 在目录里新建一项
    pub fn create(
        &mut self,
        dir: u32,
        name: &str,
        node: Node,
        mode: u32,
        uid: u32,
        gid: u32,
        now: u64,
    ) -> Result<u32, i32> {
        if !self.is_dir(dir) {
            return Err(ENOTDIR);
        }
        if name.len() > 255 {
            return Err(ENAMETOOLONG);
        }
        if self.child(dir, name).is_some() {
            return Err(EEXIST);
        }
        let d = matches!(node, Node::Dir(_));
        let ino = self.alloc(Inode {
            node,
            mode: mode & 0o7777,
            uid,
            gid,
            mtime: now,
            nlink: if d { 2 } else { 1 },
        });
        self.insert(dir, name, ino);
        if let Some(p) = self.get_mut(dir) {
            p.mtime = now;
        }
        Ok(ino)
    }

    /// 从目录里去掉一项（目录必须是空的）。
    pub fn unlink_name(&mut self, dir: u32, name: &str) -> Result<(), i32> {
        let ino = self.child(dir, name).ok_or(ENOENT)?;
        if let Some(Node::Dir(m)) = self.get(ino).map(|i| &i.node) {
            if !m.is_empty() {
                return Err(ENOTEMPTY);
            }
        }
        let sub_dir = self.is_dir(ino);
        if let Some(Inode {
            node: Node::Dir(m),
            nlink,
            ..
        }) = self.get_mut(dir)
        {
            m.remove(name);
            if sub_dir {
                *nlink = nlink.saturating_sub(1);
            }
        }
        let gone = match self.get_mut(ino) {
            Some(i) => {
                i.nlink = i.nlink.saturating_sub(if sub_dir { 2 } else { 1 });
                i.nlink == 0
            }
            None => false,
        };
        if gone {
            // 打开着的文件还能读：inode 留着，只是不再算进用量
            if let Some(Inode {
                node: Node::File(d),
                ..
            }) = self.get(ino)
            {
                self.used = self.used.saturating_sub(d.len());
            }
        }
        Ok(())
    }

    /// 把同一目录树里的一项挪到另一个名字（rename）：目标是文件时换掉，是空目录时换掉。
    pub fn rename(&mut self, sdir: u32, sname: &str, ddir: u32, dname: &str) -> Result<(), i32> {
        let ino = self.child(sdir, sname).ok_or(ENOENT)?;
        if sdir == ddir && sname == dname {
            return Ok(());
        }
        // 不能把目录挪进它自己下面：从目标目录往上没法走（没有父指针），所以查一遍子树
        if self.is_dir(ino) && (ino == ddir || self.contains(ino, ddir)) {
            return Err(EINVAL);
        }
        if let Some(old) = self.child(ddir, dname) {
            match (self.is_dir(ino), self.is_dir(old)) {
                (true, false) => return Err(ENOTDIR),
                (false, true) => return Err(EISDIR),
                _ => {}
            }
            self.unlink_name(ddir, dname)?;
        }
        let sub_dir = self.is_dir(ino);
        if let Some(Inode {
            node: Node::Dir(m),
            nlink,
            ..
        }) = self.get_mut(sdir)
        {
            m.remove(sname);
            if sub_dir {
                *nlink = nlink.saturating_sub(1);
            }
        }
        self.insert(ddir, dname, ino);
        Ok(())
    }

    fn contains(&self, dir: u32, target: u32) -> bool {
        match self.get(dir).map(|i| &i.node) {
            Some(Node::Dir(m)) => m
                .values()
                .any(|&c| c == target || (self.is_dir(c) && self.contains(c, target))),
            _ => false,
        }
    }

    /// 写文件内容（按偏移），超出上限是 ENOSPC。
    pub fn write_at(&mut self, ino: u32, off: u64, data: &[u8], now: u64) -> Result<usize, i32> {
        let cap = self.cap;
        let used = self.used;
        let i = self.get_mut(ino).ok_or(ENOENT)?;
        let Node::File(d) = &mut i.node else {
            return Err(EISDIR);
        };
        let end = off.checked_add(data.len() as u64).ok_or(EFBIG)? as usize;
        if end > 1 << 30 {
            return Err(EFBIG);
        }
        let grow = end.saturating_sub(d.len());
        if used + grow > cap {
            return Err(ENOSPC);
        }
        if d.len() < end {
            d.resize(end, 0);
        }
        d[off as usize..end].copy_from_slice(data);
        i.mtime = now;
        self.used += grow;
        Ok(data.len())
    }

    pub fn truncate(&mut self, ino: u32, len: u64, now: u64) -> Result<(), i32> {
        let cap = self.cap;
        let used = self.used;
        let i = self.get_mut(ino).ok_or(ENOENT)?;
        let Node::File(d) = &mut i.node else {
            return Err(EISDIR);
        };
        if len > 1 << 30 {
            return Err(EFBIG);
        }
        let len = len as usize;
        if len > d.len() && used + (len - d.len()) > cap {
            return Err(ENOSPC);
        }
        let old = d.len();
        d.resize(len, 0);
        i.mtime = now;
        if len > old {
            self.used += len - old;
        } else {
            self.used -= old - len;
        }
        Ok(())
    }

    /// 文件和目录的个数（统计用）
    pub fn counts(&self) -> (usize, usize) {
        let (mut f, mut d) = (0, 0);
        for i in self.nodes.iter().flatten() {
            if i.nlink == 0 {
                continue;
            }
            match i.node {
                Node::Dir(_) => d += 1,
                _ => f += 1,
            }
        }
        (f, d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{Entry, Writer};

    fn ent<'a>(kind: Kind, path: &'a str, link: &'a str, data: &'a [u8]) -> Entry<'a> {
        Entry {
            kind,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 1,
            path,
            link,
            data,
        }
    }

    #[test]
    fn build_and_edit() {
        let mut w = Writer::new();
        w.push(&ent(Kind::File, "bin/box", "", b"ELF..."));
        w.push(&ent(Kind::Hardlink, "bin/cat", "bin/box", b""));
        w.push(&ent(Kind::Symlink, "bin/sh", "box", b""));
        w.push(&ent(Kind::Dir, "etc", "", b""));
        let mut fs = MemFs::from_archive(&w.finish(), 100).unwrap();
        let bx = fs.lookup_path("bin/box").unwrap();
        assert_eq!(fs.lookup_path("bin/cat"), Some(bx));
        assert_eq!(fs.get(bx).unwrap().nlink, 2);
        assert!(
            matches!(&fs.get(fs.lookup_path("bin/sh").unwrap()).unwrap().node, Node::Link(t) if t == "box")
        );
        let etc = fs.lookup_path("etc").unwrap();
        let f = fs
            .create(etc, "x", Node::File(Vec::new()), 0o644, 0, 0, 5)
            .unwrap();
        fs.write_at(f, 3, b"abc", 6).unwrap();
        assert!(matches!(&fs.get(f).unwrap().node, Node::File(d) if d == b"\0\0\0abc"));
        assert_eq!(fs.write_at(f, 0, &[0u8; 200], 7), Err(ENOSPC));
        assert_eq!(fs.unlink_name(ROOT, "etc"), Err(ENOTEMPTY));
        fs.rename(etc, "x", ROOT, "y").unwrap();
        assert!(fs.lookup_path("etc/x").is_none());
        assert_eq!(fs.lookup_path("y"), Some(f));
        fs.unlink_name(ROOT, "y").unwrap();
        fs.unlink_name(ROOT, "etc").unwrap();
        let bin = fs.lookup_path("bin").unwrap();
        assert_eq!(fs.rename(ROOT, "bin", bin, "inner"), Err(EINVAL));
    }
}
