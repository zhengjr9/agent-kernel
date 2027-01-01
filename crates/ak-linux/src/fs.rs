//! 容器里进程看到的文件系统和文件描述符：Linux 系统调用（`openat`、`read`、`getdents64`……）的文件部分。
//!
//! 名字空间是镜像的根文件系统（[`MemFs`]）加上 Pod 的卷（挂在 `mounts` 里的路径上，操作交给
//! [`Host`]：节点磁盘上的 hostPath / local 卷走内核 VFS，ConfigMap / Secret / PVC 经控制面整文件读写）。
//! 路径解析跟符号链接（最多 40 次），`..` 不会越过根，卷里没有符号链接。
//!
//! 打开的文件（[`OpenFile`]）用引用计数共享：`dup`、`fork` 后几个描述符共用偏移，和 Linux 一样。
//! 管道是内存里的缓冲区：读一个空管道（写端还在）、写一个满了的管道返回 `EAGAIN`，没开 `O_NONBLOCK` 时
//! 由调用方（内核的 linux.rs）睡下、等别的进程读写以后再试；[`Fs::poll`] 报告就绪状态（poll / epoll 用）。
//! 内核自己实现的对象（socket、epoll 实例……）是 [`Obj::Ext`]：这里只管描述符和引用计数，读写由内核处理，
//! 最后一个引用没了时内核对象自己的 `Drop` 收尾（关掉 socket）。
use crate::errno::*;
use crate::memfs::{Dev, MemFs, Node, ROOT};
use crate::sync::Lk;
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

pub const AT_FDCWD: i32 = -100;
pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
pub const AT_REMOVEDIR: u32 = 0x200;
pub const AT_EMPTY_PATH: u32 = 0x1000;

pub const O_ACCMODE: u32 = 3;
pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_NOCTTY: u32 = 0o400;
pub const O_TRUNC: u32 = 0o1000;
pub const O_APPEND: u32 = 0o2000;
pub const O_NONBLOCK: u32 = 0o4000;
pub const O_DIRECTORY: u32 = 0o200000;
pub const O_NOFOLLOW: u32 = 0o400000;
pub const O_CLOEXEC: u32 = 0o2000000;
pub const O_PATH: u32 = 0o10000000;

/// 一个进程最多打开多少个文件
pub const MAX_FDS: usize = 1024;
/// 管道里最多攒多少字节
pub const PIPE_CAP: usize = 64 << 20;

/// 卷上一个文件或目录的属性
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VStat {
    pub dir: bool,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub ino: u64,
    /// 符号链接（不跟随的 stat）
    pub link: bool,
    /// 链接数（0 时按 1 算）
    pub nlink: u32,
    /// socket 文件（AF_UNIX 绑定的路径）
    pub sock: bool,
    /// 访问时间、状态改变时间（unix 秒；0 时按 mtime 算）
    pub atime: u64,
    pub ctime: u64,
}

/// 卷的写入方式（`vwrite` 的 flags）
pub const V_CREATE: u32 = 1;
pub const V_TRUNC: u32 = 2;
pub const V_APPEND: u32 = 4;

/// 内核提供的那一侧：卷、标准输入输出、随机数和时间。错误是正的 errno。
pub trait Host {
    fn vstat(&mut self, m: usize, rel: &str) -> Result<VStat, i32>;
    fn vread(&mut self, m: usize, rel: &str, off: u64, len: usize) -> Result<Vec<u8>, i32>;
    fn vwrite(
        &mut self,
        m: usize,
        rel: &str,
        off: u64,
        data: &[u8],
        flags: u32,
        mode: u32,
    ) -> Result<usize, i32>;
    /// 一层目录：(名字, 是不是目录)
    fn vlist(&mut self, m: usize, rel: &str) -> Result<Vec<(String, bool)>, i32>;
    fn vmkdir(&mut self, m: usize, rel: &str, mode: u32) -> Result<(), i32>;
    /// 删文件或空目录
    fn vremove(&mut self, m: usize, rel: &str) -> Result<(), i32>;
    fn vchmod(&mut self, m: usize, rel: &str, mode: u32) -> Result<(), i32>;
    /// 写标准输出（1）/ 标准错误（2）：进 Pod 的日志
    fn out(&mut self, fd: u8, data: &[u8]) -> Result<usize, i32>;
    /// 读标准输入：最多 `max` 字节，空的表示输入结束
    fn stdin(&mut self, max: usize) -> Result<Vec<u8>, i32>;
    fn random(&mut self, buf: &mut [u8]);
    /// Unix 秒
    fn now(&self) -> u64;
    /// 卷里改名（同一个卷）；不支持的卷 EXDEV
    fn vrename(&mut self, _m: usize, _from: &str, _to: &str) -> Result<(), i32> {
        Err(EXDEV)
    }
    /// 卷里的硬链接；不支持的卷 EPERM
    fn vlink(&mut self, _m: usize, _from: &str, _to: &str) -> Result<(), i32> {
        Err(EPERM)
    }
    /// 卷里建符号链接；不支持的卷 EPERM
    fn vsymlink(&mut self, _m: usize, _target: &str, _rel: &str) -> Result<(), i32> {
        Err(EPERM)
    }
    /// 卷里建 socket 文件（AF_UNIX 的 bind），返回它的 inode 号；不支持的卷 EOPNOTSUPP
    fn vmksock(&mut self, _m: usize, _rel: &str, _mode: u32) -> Result<u64, i32> {
        Err(EOPNOTSUPP)
    }
    /// 读卷里的符号链接；不是符号链接 EINVAL
    fn vreadlink(&mut self, _m: usize, _rel: &str) -> Result<String, i32> {
        Err(EINVAL)
    }
    /// 卷里的文件写回盘上（fsync；节点磁盘的回写缓存）。没有缓存的卷什么也不做
    fn vsync(&mut self, _m: usize, _rel: &str) -> Result<(), i32> {
        Ok(())
    }
    /// 卷里的文件截断或者加长到 `size`；不支持的卷 EOPNOTSUPP
    fn vtruncate(&mut self, _m: usize, _rel: &str, _size: u64) -> Result<(), i32> {
        Err(EOPNOTSUPP)
    }
    /// 改卷里文件的访问时间、修改时间（None 是不改；`now_only` 时两个都是现在，有写权限就行）。
    /// 不记时间的卷（控制面的卷）什么也不做
    fn vutimes(
        &mut self,
        _m: usize,
        _rel: &str,
        _atime: Option<u64>,
        _mtime: Option<u64>,
        _now_only: bool,
    ) -> Result<(), i32> {
        Ok(())
    }
}

/// 解析路径时查卷里的符号链接：(卷编号, 卷里的相对路径) → 目标。没有符号链接的卷不设
pub type VolLinks = alloc::boxed::Box<dyn Fn(usize, &str) -> Option<String>>;

/// 一个卷挂在哪里
#[derive(Debug, Clone)]
pub struct Mount {
    /// Pod 里的绝对路径（规整过，不以 `/` 结尾）
    pub path: String,
    /// 交给 [`Host`] 的卷编号
    pub id: usize,
    pub ro: bool,
}

/// 一个普通文件是哪一个（内存文件系统的 inode，或者卷上的相对路径）：共享映射的页缓存的键
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileKey {
    Mem(u32),
    Vol(usize, String),
    /// MAP_SHARED 的匿名映射（没有文件：页一开始是零，不写回）
    Anon(u64),
}

/// 路径解析到的位置
#[derive(Debug, Clone, PartialEq)]
pub enum Loc {
    Mem(u32),
    /// 卷：挂载编号（`mounts` 里的下标）和卷里的相对路径（空串是卷的根）
    Vol(usize, String),
}

#[derive(Debug, Clone)]
pub struct Resolved {
    /// 不存在时是 None（只可能发生在最后一级）
    pub loc: Option<Loc>,
    pub parent: Loc,
    pub name: String,
    /// 规整后的绝对路径（没有符号链接）
    pub abs: String,
}

/// 文件的属性（stat / statx 的内容）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: (u32, u32),
    pub size: u64,
    pub mtime: u64,
    /// 访问时间、状态改变时间（0 时按 mtime 报）
    pub atime: u64,
    pub ctime: u64,
}

impl Stat {
    fn times(&self) -> (u64, u64, u64) {
        let or = |t: u64| if t == 0 { self.mtime } else { t };
        (or(self.atime), self.mtime, or(self.ctime))
    }

    /// `struct stat`（x86_64，144 字节）
    pub fn to_stat(&self) -> [u8; 144] {
        let mut b = [0u8; 144];
        let put = |b: &mut [u8], o: usize, v: &[u8]| b[o..o + v.len()].copy_from_slice(v);
        put(&mut b, 0, &self.dev.to_le_bytes());
        put(&mut b, 8, &self.ino.to_le_bytes());
        put(&mut b, 16, &(self.nlink as u64).to_le_bytes());
        put(&mut b, 24, &self.mode.to_le_bytes());
        put(&mut b, 28, &self.uid.to_le_bytes());
        put(&mut b, 32, &self.gid.to_le_bytes());
        let rdev = ((self.rdev.0 as u64) << 8) | self.rdev.1 as u64;
        put(&mut b, 40, &rdev.to_le_bytes());
        put(&mut b, 48, &self.size.to_le_bytes());
        put(&mut b, 56, &4096u64.to_le_bytes());
        put(&mut b, 64, &self.size.div_ceil(512).to_le_bytes());
        // st_atim、st_mtim、st_ctim
        let (a, m, c) = self.times();
        for (o, t) in [(72, a), (88, m), (104, c)] {
            put(&mut b, o, &t.to_le_bytes());
        }
        b
    }

    /// `struct statx`（256 字节）
    pub fn to_statx(&self) -> [u8; 256] {
        let mut b = [0u8; 256];
        let put = |b: &mut [u8], o: usize, v: &[u8]| b[o..o + v.len()].copy_from_slice(v);
        // STATX_BASIC_STATS
        put(&mut b, 0, &0x7ffu32.to_le_bytes());
        put(&mut b, 4, &4096u32.to_le_bytes());
        put(&mut b, 16, &self.nlink.to_le_bytes());
        put(&mut b, 20, &self.uid.to_le_bytes());
        put(&mut b, 24, &self.gid.to_le_bytes());
        put(&mut b, 28, &(self.mode as u16).to_le_bytes());
        put(&mut b, 32, &self.ino.to_le_bytes());
        put(&mut b, 40, &self.size.to_le_bytes());
        put(&mut b, 48, &self.size.div_ceil(512).to_le_bytes());
        // stx_atime、stx_btime（没有记创建时间：报 ctime）、stx_ctime、stx_mtime
        let (a, m, c) = self.times();
        for (o, t) in [(64, a), (80, c), (96, c), (112, m)] {
            put(&mut b, o, &(t as i64).to_le_bytes());
        }
        put(&mut b, 128, &self.rdev.0.to_le_bytes());
        put(&mut b, 132, &self.rdev.1.to_le_bytes());
        put(&mut b, 140, &(self.dev as u32).to_le_bytes());
        b
    }
}

/// 管道的缓冲区
pub struct Pipe {
    data: VecDeque<u8>,
    /// 写端还在不在：每个写端的 [`OpenFile`] 拿着一份强引用
    writers: Weak<()>,
    readers: Weak<()>,
}

impl Pipe {
    /// 读走最多 `len` 字节：空的、写端还在时 EAGAIN（阻塞的描述符由调用方睡下再试），写端都关了读到 0 字节
    pub fn read_some(&mut self, len: usize) -> Result<Vec<u8>, i32> {
        let k = self.data.len().min(len);
        if k == 0 && len > 0 && self.writers.strong_count() > 0 {
            return Err(EAGAIN);
        }
        Ok(self.data.drain(..k).collect())
    }
    /// 写进去放得下的部分（和 Linux 一样，大于 PIPE_BUF 的写可能只写进去一部分）：满了 EAGAIN，读端都关了 EPIPE
    pub fn write_some(&mut self, data: &[u8]) -> Result<usize, i32> {
        if self.readers.strong_count() == 0 {
            return Err(EPIPE);
        }
        let room = PIPE_CAP.saturating_sub(self.data.len());
        if room == 0 && !data.is_empty() {
            return Err(EAGAIN);
        }
        let k = room.min(data.len());
        self.data.extend(data[..k].iter().copied());
        Ok(k)
    }
    /// 读端的就绪状态
    pub fn poll_read(&self) -> u16 {
        if self.writers.strong_count() == 0 {
            POLLIN | POLLHUP
        } else if !self.data.is_empty() {
            POLLIN
        } else {
            0
        }
    }
    /// 写端的就绪状态
    pub fn poll_write(&self) -> u16 {
        if self.readers.strong_count() == 0 {
            POLLOUT | POLLERR
        } else if self.data.len() < PIPE_CAP {
            POLLOUT
        } else {
            0
        }
    }
    pub fn len(&self) -> usize {
        self.data.len()
    }
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// 新建一个管道：(读端, 写端) 两个打开的文件（`flags` 里只看 O_NONBLOCK）
pub fn new_pipe(flags: u32) -> (FileRef, FileRef) {
    let w = Arc::new(());
    let rr = Arc::new(());
    let p = Arc::new(Lk::new(Pipe {
        data: VecDeque::new(),
        writers: Arc::downgrade(&w),
        readers: Arc::downgrade(&rr),
    }));
    let fl = flags & O_NONBLOCK;
    (
        Arc::new(Lk::new(OpenFile::new(
            Obj::PipeR(p.clone(), rr),
            O_RDONLY | fl,
            "pipe:".into(),
        ))),
        Arc::new(Lk::new(OpenFile::new(
            Obj::PipeW(p, w),
            O_WRONLY | fl,
            "pipe:".into(),
        ))),
    )
}

/// 内核实现的文件对象（socket、epoll 实例）：描述符表只拿着它的引用
pub trait ExtFile: core::any::Any {
    /// `fstat` 的文件类型（`S_IFSOCK` 之类）
    fn mode(&self) -> u32;
    fn as_any(&self) -> &dyn core::any::Any;
}

/// 打开的文件指向什么
pub enum Obj {
    Mem(u32),
    Vol(usize, String),
    Dev(Dev),
    PipeR(Arc<Lk<Pipe>>, #[allow(dead_code)] Arc<()>),
    PipeW(Arc<Lk<Pipe>>, #[allow(dead_code)] Arc<()>),
    Ext(Arc<dyn ExtFile>),
}

/// poll 的就绪位（和 Linux 的 POLLIN / POLLOUT / POLLERR / POLLHUP 一样）
pub const POLLIN: u16 = 0x1;
pub const POLLOUT: u16 = 0x4;
pub const POLLERR: u16 = 0x8;
pub const POLLHUP: u16 = 0x10;
pub const POLLNVAL: u16 = 0x20;

/// 打开的文件（open file description）：几个描述符可以共用一个（dup、fork）。
/// 用 `Arc<Lk<..>>` 共享（[`FileRef`]）：同一个 Pod 的几个线程、进程在几个 CPU 上同时读写它（偏移、标志）。
pub struct OpenFile {
    pub obj: Obj,
    pub off: u64,
    pub flags: u32,
    /// 打开时的绝对路径（目录的 openat 相对它解析，fchdir 用它）
    pub path: String,
    /// 目录读到一半时的快照（getdents64 分几次读）
    dir: Option<Vec<(u64, u8, String)>>,
    /// 文件锁（OFD 锁、flock）的主人编号：第一次用这个打开的文件加锁时由内核分配（0 是还没有）；
    /// 打开的文件没了（最后一个描述符关掉）时调 `on_drop` 放掉它的锁（见 [`crate::flock`]）
    pub lock_id: u64,
    pub on_drop: Option<fn(u64)>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        if self.lock_id != 0 {
            if let Some(f) = self.on_drop {
                f(self.lock_id);
            }
        }
    }
}

impl OpenFile {
    fn new(obj: Obj, flags: u32, path: String) -> OpenFile {
        OpenFile {
            obj,
            off: 0,
            flags,
            path,
            dir: None,
            lock_id: 0,
            on_drop: None,
        }
    }
    /// lseek：设偏移；`rewind` 时（SEEK_SET 到 0，rewinddir）扔掉目录读到一半的快照
    pub fn seek(&mut self, off: u64, rewind: bool) {
        if rewind {
            self.dir = None;
        }
        self.off = off;
    }
}

/// 一个打开的文件的引用（描述符表里的、SCM_RIGHTS 传在路上的）
pub type FileRef = Arc<Lk<OpenFile>>;

/// 卷上的打开的文件：(挂载编号, 卷里的路径)。读写卷时先把它拿出来、放开打开的文件的锁再找宿主
/// （控制面的卷要等控制面回答，那时 Pod 锁是放开的，别的线程可能要用这个打开的文件）
fn vol_of(f: &FileRef) -> Option<(usize, String)> {
    match &f.borrow().obj {
        Obj::Vol(m, r) => Some((*m, r.clone())),
        _ => None,
    }
}

#[derive(Clone)]
pub struct Fd {
    pub file: Arc<Lk<OpenFile>>,
    pub cloexec: bool,
}

/// 一个进程的文件描述符表和当前目录（fork 时整个复制，打开的文件共享）
#[derive(Clone)]
pub struct Files {
    pub fds: Vec<Option<Fd>>,
    pub cwd: String,
    pub umask: u32,
}

impl Files {
    /// 0、1、2 是 Pod 的标准输入、标准输出（日志）、标准错误（日志）
    pub fn stdio() -> Files {
        let f = |d: Dev, flags, p: &str| {
            Some(Fd {
                file: Arc::new(Lk::new(OpenFile::new(Obj::Dev(d), flags, p.into()))),
                cloexec: false,
            })
        };
        Files {
            fds: alloc::vec![
                f(Dev::Stdin, O_RDONLY, "/dev/stdin"),
                f(Dev::Stdout, O_WRONLY, "/dev/stdout"),
                f(Dev::Stderr, O_WRONLY, "/dev/stderr"),
            ],
            cwd: "/".into(),
            umask: 0o022,
        }
    }

    pub fn get(&self, fd: i32) -> Result<Arc<Lk<OpenFile>>, i32> {
        if fd < 0 {
            return Err(EBADF);
        }
        self.fds
            .get(fd as usize)
            .and_then(|f| f.as_ref())
            .map(|f| f.file.clone())
            .ok_or(EBADF)
    }

    /// 放到不小于 `min` 的最小空号上
    pub fn install(
        &mut self,
        file: Arc<Lk<OpenFile>>,
        cloexec: bool,
        min: usize,
    ) -> Result<i32, i32> {
        let mut i = min;
        while i < self.fds.len() && self.fds[i].is_some() {
            i += 1;
        }
        if i >= MAX_FDS {
            return Err(EMFILE);
        }
        if i >= self.fds.len() {
            self.fds.resize(i + 1, None);
        }
        self.fds[i] = Some(Fd { file, cloexec });
        Ok(i as i32)
    }

    pub fn close(&mut self, fd: i32) -> Result<(), i32> {
        let slot = self
            .fds
            .get_mut(usize::try_from(fd).map_err(|_| EBADF)?)
            .ok_or(EBADF)?;
        if slot.take().is_none() {
            return Err(EBADF);
        }
        Ok(())
    }

    pub fn dup2(&mut self, old: i32, new: i32, cloexec: bool) -> Result<i32, i32> {
        let f = self.get(old)?;
        if new < 0 || new as usize >= MAX_FDS {
            return Err(EBADF);
        }
        let n = new as usize;
        if n >= self.fds.len() {
            self.fds.resize(n + 1, None);
        }
        self.fds[n] = Some(Fd { file: f, cloexec });
        Ok(new)
    }

    /// execve：关掉带 FD_CLOEXEC 的
    pub fn exec(&mut self) {
        for f in self.fds.iter_mut() {
            if f.as_ref().is_some_and(|f| f.cloexec) {
                *f = None;
            }
        }
    }
}

/// 一个 Pod 的文件系统（根文件系统 + 卷），这个 Pod 的所有进程共用。
pub struct Fs {
    pub mem: MemFs,
    pub mounts: Vec<Mount>,
    pub uid: u32,
    pub gid: u32,
    /// 卷里的符号链接（节点磁盘上的卷有；内核设）：路径解析时跟随
    pub vol_links: Option<VolLinks>,
    /// 卷上的 socket 文件：(卷编号, inode 号) → 绑在上面的 socket（这个 Pod 的名字表里的编号）
    pub vol_socks: alloc::collections::BTreeMap<(usize, u64), u32>,
}

fn norm(path: &str) -> String {
    let mut v: Vec<&str> = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                v.pop();
            }
            c => v.push(c),
        }
    }
    let mut s = String::from("/");
    s.push_str(&v.join("/"));
    s
}

fn join(base: &str, rel: &str) -> String {
    if rel.is_empty() {
        base.to_string()
    } else if base.is_empty() {
        rel.to_string()
    } else {
        alloc::format!("{base}/{rel}")
    }
}

const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;
const DT_CHR: u8 = 2;
const DT_SOCK: u8 = 12;

impl Fs {
    /// `mounts` 的路径要规整过；挂载点在根文件系统里不存在时补上目录（`ls /` 看得到）。
    /// 还补上 `/dev`（null、zero、random……）、`/proc`、`/tmp`。
    pub fn new(mut mem: MemFs, mut mounts: Vec<Mount>, uid: u32, gid: u32) -> Fs {
        for m in mounts.iter_mut() {
            m.path = norm(&m.path);
        }
        // 最长的挂载路径优先
        mounts.sort_by(|a, b| b.path.len().cmp(&a.path.len()));
        let dev = mem.mkdir_p("dev", 0);
        for (name, d, mode) in [
            ("null", Dev::Null, 0o666),
            ("zero", Dev::Zero, 0o666),
            ("full", Dev::Full, 0o666),
            ("random", Dev::Random, 0o444),
            ("urandom", Dev::Random, 0o444),
            ("stdin", Dev::Stdin, 0o666),
            ("stdout", Dev::Stdout, 0o666),
            ("stderr", Dev::Stderr, 0o666),
            ("tty", Dev::Stdout, 0o666),
        ] {
            if mem.child(dev, name).is_none() {
                let _ = mem.create(dev, name, Node::Dev(d), mode, 0, 0, 0);
            }
        }
        mem.mkdir_p("proc/self", 0);
        let tmp = mem.mkdir_p("tmp", 0);
        if let Some(t) = mem.get_mut(tmp) {
            t.mode = 0o1777;
        }
        for m in &mounts {
            mem.mkdir_p(m.path.trim_start_matches('/'), 0);
        }
        Fs {
            mem,
            mounts,
            uid,
            gid,
            vol_links: None,
            vol_socks: alloc::collections::BTreeMap::new(),
        }
    }

    fn mount_at(&self, abs: &str) -> Option<usize> {
        self.mounts.iter().position(|m| m.path == abs)
    }

    /// 相对 `base`（绝对路径）解析 `path`，`follow` 决定最后一级是符号链接时跟不跟。
    pub fn resolve(&self, base: &str, path: &str, follow: bool) -> Result<Resolved, i32> {
        if path.is_empty() {
            return Err(ENOENT);
        }
        if path.len() > 4096 {
            return Err(ENAMETOOLONG);
        }
        let mut todo: VecDeque<String> = VecDeque::new();
        let start = if path.starts_with('/') {
            String::from(path)
        } else {
            join(base, path)
        };
        for c in start.split('/').filter(|c| !c.is_empty()) {
            todo.push_back(c.to_string());
        }
        // (绝对路径的各级, 每级的位置)
        let mut names: Vec<String> = Vec::new();
        let mut locs: Vec<Loc> = alloc::vec![Loc::Mem(ROOT)];
        let mut links = 0;
        let mut missing = false;
        while let Some(c) = todo.pop_front() {
            let last = todo.is_empty();
            if missing {
                return Err(ENOENT);
            }
            match c.as_str() {
                "." => {
                    if last {
                        // `a/.`：就是 a 本身
                    }
                    continue;
                }
                ".." => {
                    if !names.is_empty() {
                        names.pop();
                        locs.pop();
                    }
                    continue;
                }
                _ => {}
            }
            let cur = locs.last().unwrap().clone();
            let mut abs = String::new();
            for n in &names {
                abs.push('/');
                abs.push_str(n);
            }
            abs.push('/');
            abs.push_str(&c);
            let next = match cur {
                Loc::Vol(m, rel) => {
                    let r = join(&rel, &c);
                    // 卷里的符号链接（节点磁盘上的卷）：和内存文件系统里的一样跟随
                    let target = match &self.vol_links {
                        Some(f) if !last || follow => f(self.mounts[m].id, &r),
                        _ => None,
                    };
                    if let Some(t) = target {
                        links += 1;
                        if links > 40 {
                            return Err(ELOOP);
                        }
                        if t.starts_with('/') {
                            names.clear();
                            locs.truncate(1);
                        }
                        for x in t.split('/').filter(|x| !x.is_empty()).rev() {
                            todo.push_front(x.to_string());
                        }
                        continue;
                    }
                    Some(Loc::Vol(m, r))
                }
                Loc::Mem(dir) => {
                    if let Some(m) = self.mount_at(&abs) {
                        Some(Loc::Vol(m, String::new()))
                    } else {
                        if !self.mem.is_dir(dir) {
                            return Err(ENOTDIR);
                        }
                        match self.mem.child(dir, &c) {
                            None => None,
                            Some(ino) => {
                                if let Some(Node::Link(t)) = self.mem.get(ino).map(|i| &i.node) {
                                    if !last || follow {
                                        links += 1;
                                        if links > 40 {
                                            return Err(ELOOP);
                                        }
                                        if t.starts_with('/') {
                                            names.clear();
                                            locs.truncate(1);
                                        }
                                        for x in t.split('/').filter(|x| !x.is_empty()).rev() {
                                            todo.push_front(x.to_string());
                                        }
                                        continue;
                                    }
                                }
                                Some(Loc::Mem(ino))
                            }
                        }
                    }
                }
            };
            names.push(c);
            match next {
                Some(l) => locs.push(l),
                None => {
                    // 不存在：只能是最后一级（中间的报 ENOENT）
                    missing = true;
                    locs.push(Loc::Mem(u32::MAX));
                }
            }
        }
        let mut abs = String::new();
        for n in &names {
            abs.push('/');
            abs.push_str(n);
        }
        if abs.is_empty() {
            abs.push('/');
        }
        let name = names.last().cloned().unwrap_or_default();
        let parent = if locs.len() >= 2 {
            locs[locs.len() - 2].clone()
        } else {
            Loc::Mem(ROOT)
        };
        let loc = if missing {
            None
        } else {
            Some(locs.last().unwrap().clone())
        };
        Ok(Resolved {
            loc,
            parent,
            name,
            abs,
        })
    }

    /// 卷上的位置存在吗
    fn vexists(&self, h: &mut dyn Host, m: usize, rel: &str) -> Result<Option<VStat>, i32> {
        match h.vstat(self.mounts[m].id, rel) {
            Ok(s) => Ok(Some(s)),
            Err(ENOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// 容器的内存文件系统里一个 inode 的属性
    pub fn stat_mem(&self, ino: u32) -> Result<Stat, i32> {
        struct NoHost;
        impl Host for NoHost {
            fn vstat(&mut self, _: usize, _: &str) -> Result<VStat, i32> {
                Err(EIO)
            }
            fn vread(&mut self, _: usize, _: &str, _: u64, _: usize) -> Result<Vec<u8>, i32> {
                Err(EIO)
            }
            fn vwrite(
                &mut self,
                _: usize,
                _: &str,
                _: u64,
                _: &[u8],
                _: u32,
                _: u32,
            ) -> Result<usize, i32> {
                Err(EIO)
            }
            fn vlist(&mut self, _: usize, _: &str) -> Result<Vec<(String, bool)>, i32> {
                Err(EIO)
            }
            fn vmkdir(&mut self, _: usize, _: &str, _: u32) -> Result<(), i32> {
                Err(EIO)
            }
            fn vremove(&mut self, _: usize, _: &str) -> Result<(), i32> {
                Err(EIO)
            }
            fn vchmod(&mut self, _: usize, _: &str, _: u32) -> Result<(), i32> {
                Err(EIO)
            }
            fn out(&mut self, _: u8, _: &[u8]) -> Result<usize, i32> {
                Err(EIO)
            }
            fn stdin(&mut self, _: usize) -> Result<Vec<u8>, i32> {
                Err(EIO)
            }
            fn random(&mut self, _: &mut [u8]) {}
            fn now(&self) -> u64 {
                0
            }
        }
        self.stat_loc(&mut NoHost, &Loc::Mem(ino))
    }

    pub fn stat_loc(&self, h: &mut dyn Host, l: &Loc) -> Result<Stat, i32> {
        match l {
            Loc::Mem(ino) => {
                let i = self.mem.get(*ino).ok_or(ENOENT)?;
                let rdev = match i.node {
                    Node::Dev(d) => d.rdev(),
                    _ => (0, 0),
                };
                Ok(Stat {
                    dev: 1,
                    ino: *ino as u64 + 1,
                    mode: i.kind_bits() | i.mode,
                    nlink: i.nlink.max(1),
                    uid: i.uid,
                    gid: i.gid,
                    rdev,
                    size: i.size(),
                    mtime: i.mtime,
                    atime: 0,
                    ctime: 0,
                })
            }
            Loc::Vol(m, rel) => {
                let s = h.vstat(self.mounts[*m].id, rel)?;
                Ok(Stat {
                    dev: 2 + *m as u64,
                    ino: if s.ino != 0 {
                        s.ino
                    } else {
                        // 没有 inode 号的卷（控制面的卷）：按路径算一个
                        rel.bytes().fold(0xcbf29ce484222325u64, |a, b| {
                            (a ^ b as u64).wrapping_mul(0x100000001b3)
                        }) | 1
                    },
                    mode: if s.dir {
                        S_IFDIR
                    } else if s.sock {
                        S_IFSOCK
                    } else if s.link {
                        S_IFLNK
                    } else {
                        S_IFREG
                    } | if s.mode & 0o7777 != 0 {
                        s.mode & 0o7777
                    } else if s.dir {
                        0o755
                    } else {
                        0o644
                    },
                    nlink: if s.dir { 2 } else { s.nlink.max(1) },
                    uid: s.uid,
                    gid: s.gid,
                    rdev: (0, 0),
                    size: s.size,
                    mtime: s.mtime,
                    atime: s.atime,
                    ctime: s.ctime,
                })
            }
        }
    }

    fn base_of(&self, files: &Files, dirfd: i32) -> Result<String, i32> {
        if dirfd == AT_FDCWD {
            return Ok(files.cwd.clone());
        }
        let f = files.get(dirfd)?;
        let f = f.borrow();
        Ok(f.path.clone())
    }

    /// `openat`
    pub fn openat(
        &mut self,
        h: &mut dyn Host,
        files: &mut Files,
        dirfd: i32,
        path: &str,
        flags: u32,
        mode: u32,
    ) -> Result<i32, i32> {
        let base = if path.starts_with('/') {
            String::from("/")
        } else {
            self.base_of(files, dirfd)?
        };
        let follow = flags & O_NOFOLLOW == 0;
        let r = self.resolve(&base, path, follow)?;
        let acc = flags & O_ACCMODE;
        let writes = acc == O_WRONLY || acc == O_RDWR || flags & O_TRUNC != 0;
        let now = h.now();
        let obj = match r.loc.clone() {
            None => {
                if flags & O_CREAT == 0 {
                    return Err(ENOENT);
                }
                let mode = mode & !files.umask & 0o7777;
                match &r.parent {
                    Loc::Mem(d) => {
                        if *d == u32::MAX {
                            return Err(ENOENT);
                        }
                        let ino = self.mem.create(
                            *d,
                            &r.name,
                            Node::File(Vec::new()),
                            mode,
                            self.uid,
                            self.gid,
                            now,
                        )?;
                        Obj::Mem(ino)
                    }
                    Loc::Vol(m, prel) => {
                        if self.mounts[*m].ro {
                            return Err(EROFS);
                        }
                        let rel = join(prel, &r.name);
                        h.vwrite(self.mounts[*m].id, &rel, 0, &[], V_CREATE, mode)?;
                        Obj::Vol(*m, rel)
                    }
                }
            }
            Some(l) => {
                if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
                    return Err(EEXIST);
                }
                match l {
                    Loc::Mem(ino) => {
                        let i = self.mem.get(ino).ok_or(ENOENT)?;
                        match &i.node {
                            Node::Dir(_) => {
                                if writes {
                                    return Err(EISDIR);
                                }
                                Obj::Mem(ino)
                            }
                            Node::Link(_) => {
                                // O_NOFOLLOW 碰到链接
                                if flags & O_PATH == 0 {
                                    return Err(ELOOP);
                                }
                                Obj::Mem(ino)
                            }
                            Node::Dev(d) => Obj::Dev(*d),
                            // socket 文件不能 open（和 Linux 一样 ENXIO）
                            Node::Sock(_) => return Err(ENXIO),
                            Node::File(_) => {
                                if flags & O_DIRECTORY != 0 {
                                    return Err(ENOTDIR);
                                }
                                if flags & O_TRUNC != 0 && acc != O_RDONLY {
                                    self.mem.truncate(ino, 0, now)?;
                                }
                                Obj::Mem(ino)
                            }
                        }
                    }
                    Loc::Vol(m, rel) => {
                        let st = self.vexists(h, m, &rel)?;
                        match st {
                            None => {
                                if flags & O_CREAT == 0 {
                                    return Err(ENOENT);
                                }
                                if self.mounts[m].ro {
                                    return Err(EROFS);
                                }
                                h.vwrite(
                                    self.mounts[m].id,
                                    &rel,
                                    0,
                                    &[],
                                    V_CREATE,
                                    mode & !files.umask,
                                )?;
                            }
                            Some(s) => {
                                if s.dir && writes {
                                    return Err(EISDIR);
                                }
                                if !s.dir && flags & O_DIRECTORY != 0 {
                                    return Err(ENOTDIR);
                                }
                                if writes && self.mounts[m].ro {
                                    return Err(EROFS);
                                }
                                if flags & O_TRUNC != 0 && acc != O_RDONLY && !s.dir {
                                    h.vwrite(self.mounts[m].id, &rel, 0, &[], V_TRUNC, 0o644)?;
                                }
                            }
                        }
                        Obj::Vol(m, rel)
                    }
                }
            }
        };
        if flags & O_DIRECTORY != 0 {
            if let Obj::Mem(ino) = obj {
                if !self.mem.is_dir(ino) {
                    return Err(ENOTDIR);
                }
            }
        }
        let f = OpenFile::new(
            obj,
            flags & !(O_CREAT | O_EXCL | O_TRUNC | O_CLOEXEC),
            r.abs,
        );
        files.install(Arc::new(Lk::new(f)), flags & O_CLOEXEC != 0, 0)
    }

    pub fn pipe(&mut self, files: &mut Files, flags: u32) -> Result<(i32, i32), i32> {
        files.install_pipe(flags)
    }
}

impl Files {
    /// 新建一个管道，两头放进描述符表（最小的两个空号）
    pub fn install_pipe(&mut self, flags: u32) -> Result<(i32, i32), i32> {
        let (rf, wf) = new_pipe(flags);
        let cloexec = flags & O_CLOEXEC != 0;
        let r = self.install(rf, cloexec, 0)?;
        let files = self;
        match files.install(wf, cloexec, 0) {
            Ok(wfd) => Ok((r, wfd)),
            Err(e) => {
                let _ = files.close(r);
                Err(e)
            }
        }
    }
}

impl Fs {
    /// `read` / `pread64`（`at` 是 pread 的偏移，不动文件偏移）
    pub fn read(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        fd: i32,
        len: usize,
        at: Option<u64>,
    ) -> Result<Vec<u8>, i32> {
        let fr = files.get(fd)?;
        let len = len.min(16 << 20);
        {
            let f = fr.borrow();
            if f.flags & O_ACCMODE == O_WRONLY {
                return Err(EBADF);
            }
            if matches!(f.obj, Obj::Dev(Dev::Stdin)) {
                drop(f);
                return h.stdin(len);
            }
        }
        if let Some((m, rel)) = vol_of(&fr) {
            let off = at.unwrap_or(fr.borrow().off);
            let st = h.vstat(self.mounts[m].id, &rel)?;
            if st.dir {
                return Err(EISDIR);
            }
            let data = h.vread(self.mounts[m].id, &rel, off, len)?;
            if at.is_none() {
                fr.borrow_mut().off = off + data.len() as u64;
            }
            return Ok(data);
        }
        let mut f = fr.borrow_mut();
        let off = at.unwrap_or(f.off);
        let data = match &f.obj {
            Obj::Mem(ino) => match &self.mem.get(*ino).ok_or(EBADF)?.node {
                Node::File(d) => {
                    let s = (off as usize).min(d.len());
                    d[s..(s + len).min(d.len())].to_vec()
                }
                Node::Dir(_) => return Err(EISDIR),
                _ => return Err(EINVAL),
            },
            Obj::Vol(..) => return Err(EAGAIN),
            Obj::Dev(d) => match d {
                Dev::Null => Vec::new(),
                Dev::Zero | Dev::Full => alloc::vec![0; len.min(1 << 20)],
                Dev::Random => {
                    let mut b = alloc::vec![0; len.min(1 << 20)];
                    h.random(&mut b);
                    b
                }
                Dev::Stdin => Vec::new(),
                // 读终端（标准输出、错误）：没有输入
                Dev::Stdout | Dev::Stderr => Vec::new(),
            },
            Obj::PipeR(p, _) => return p.borrow_mut().read_some(len),
            Obj::PipeW(..) => return Err(EBADF),
            Obj::Ext(_) => return Err(EINVAL),
        };
        if at.is_none() {
            f.off = off + data.len() as u64;
        }
        Ok(data)
    }

    /// `write` / `pwrite64`
    pub fn write(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        fd: i32,
        data: &[u8],
        at: Option<u64>,
    ) -> Result<usize, i32> {
        let fr = files.get(fd)?;
        {
            let f = fr.borrow();
            if f.flags & O_ACCMODE == O_RDONLY
                && !matches!(f.obj, Obj::Dev(Dev::Stdout | Dev::Stderr))
            {
                return Err(EBADF);
            }
        }
        if let Some((m, rel)) = vol_of(&fr) {
            if self.mounts[m].ro {
                return Err(EROFS);
            }
            let (foff, append) = {
                let f = fr.borrow();
                (f.off, f.flags & O_APPEND != 0)
            };
            let (off, flags) = match at {
                Some(o) => (o, 0),
                None if append => (0, V_APPEND),
                None => (foff, 0),
            };
            let n = h.vwrite(self.mounts[m].id, &rel, off, data, flags, 0o644)?;
            if at.is_none() {
                let new = if append {
                    h.vstat(self.mounts[m].id, &rel)
                        .map(|s| s.size)
                        .unwrap_or(0)
                } else {
                    off + n as u64
                };
                fr.borrow_mut().off = new;
            }
            return Ok(n);
        }
        let mut f = fr.borrow_mut();
        let now = h.now();
        let append = f.flags & O_APPEND != 0;
        let n = match &f.obj {
            Obj::Mem(ino) => {
                let ino = *ino;
                let off = match at {
                    Some(o) => o,
                    None if append => self.mem.get(ino).map(|i| i.size()).unwrap_or(0),
                    None => f.off,
                };
                let n = self.mem.write_at(ino, off, data, now)?;
                if at.is_none() {
                    f.off = off + n as u64;
                }
                return Ok(n);
            }
            Obj::Vol(..) => return Err(EAGAIN),
            Obj::Dev(d) => match d {
                Dev::Null | Dev::Zero | Dev::Random => data.len(),
                Dev::Full => return Err(ENOSPC),
                Dev::Stdout | Dev::Stdin => h.out(1, data)?,
                Dev::Stderr => h.out(2, data)?,
            },
            Obj::PipeW(p, _) => p.borrow_mut().write_some(data)?,
            Obj::PipeR(..) => return Err(EBADF),
            Obj::Ext(_) => return Err(EINVAL),
        };
        Ok(n)
    }

    pub fn lseek(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        fd: i32,
        off: i64,
        whence: u32,
    ) -> Result<u64, i32> {
        let fr = files.get(fd)?;
        let vsize = match vol_of(&fr) {
            Some((m, rel)) => Some(h.vstat(self.mounts[m].id, &rel)?.size),
            None => None,
        };
        let mut f = fr.borrow_mut();
        let size = match &f.obj {
            Obj::Mem(ino) => self.mem.get(*ino).map(|i| i.size()).unwrap_or(0),
            Obj::Vol(..) => vsize.unwrap_or(0),
            Obj::Dev(_) => 0,
            _ => return Err(ESPIPE),
        };
        let new = match whence {
            0 => off,
            1 => f.off as i64 + off,
            2 => size as i64 + off,
            _ => return Err(EINVAL),
        };
        if new < 0 {
            return Err(EINVAL);
        }
        if whence == 0 && off == 0 {
            // rewinddir
            f.dir = None;
        }
        f.off = new as u64;
        Ok(new as u64)
    }

    pub fn fstat(&self, h: &mut dyn Host, files: &Files, fd: i32) -> Result<Stat, i32> {
        let fr = files.get(fd)?;
        if let Some((m, rel)) = vol_of(&fr) {
            return self.stat_loc(h, &Loc::Vol(m, rel));
        }
        let f = fr.borrow();
        match &f.obj {
            Obj::Mem(ino) => self.stat_loc(h, &Loc::Mem(*ino)),
            Obj::Vol(..) => Err(EBADF),
            Obj::Dev(d) => Ok(Stat {
                dev: 3,
                ino: 100 + *d as u64,
                // Pod 的标准输入输出像容器运行时给的那样是管道（不是终端）
                mode: match d {
                    Dev::Stdin | Dev::Stdout | Dev::Stderr => S_IFIFO | 0o600,
                    _ => S_IFCHR | 0o666,
                },
                nlink: 1,
                rdev: d.rdev(),
                ..Stat::default()
            }),
            Obj::PipeR(p, _) | Obj::PipeW(p, _) => Ok(Stat {
                dev: 4,
                ino: Arc::as_ptr(p) as u64,
                mode: S_IFIFO | 0o600,
                nlink: 1,
                size: p.borrow().len() as u64,
                ..Stat::default()
            }),
            Obj::Ext(x) => Ok(Stat {
                dev: 5,
                ino: Arc::as_ptr(x) as *const u8 as u64,
                mode: x.mode() | 0o777,
                nlink: 1,
                ..Stat::default()
            }),
        }
    }

    /// 一个描述符现在的就绪状态（`POLLIN` / `POLLOUT` / `POLLHUP` / `POLLERR`；`Ext` 的由内核自己算，这里给 0）：
    /// 普通文件和设备总是可读可写；管道里有数据或者写端都关了是可读（后者再加 `POLLHUP`），
    /// 读端还在、缓冲区没满是可写，读端都关了是 `POLLERR`。
    pub fn poll(&self, files: &Files, fd: i32) -> Result<u16, i32> {
        let f = files.get(fd)?;
        let f = f.borrow();
        Ok(match &f.obj {
            Obj::PipeR(p, _) => p.borrow().poll_read(),
            Obj::PipeW(p, _) => p.borrow().poll_write(),
            Obj::Ext(_) => 0,
            _ => POLLIN | POLLOUT,
        })
    }

    /// 打开一个内核对象（socket、epoll 实例），放进描述符表
    pub fn install_ext(
        &self,
        files: &mut Files,
        x: Arc<dyn ExtFile>,
        flags: u32,
        cloexec: bool,
    ) -> Result<i32, i32> {
        let f = OpenFile::new(Obj::Ext(x), flags, "ext:".into());
        files.install(Arc::new(Lk::new(f)), cloexec, 0)
    }

    /// `newfstatat` / `statx`：`AT_EMPTY_PATH` 时是 fd 本身
    pub fn statat(
        &self,
        h: &mut dyn Host,
        files: &Files,
        dirfd: i32,
        path: &str,
        flags: u32,
    ) -> Result<Stat, i32> {
        if path.is_empty() {
            if flags & AT_EMPTY_PATH != 0 {
                if dirfd == AT_FDCWD {
                    let r = self.resolve("/", &files.cwd, true)?;
                    return self.stat_loc(h, r.loc.as_ref().ok_or(ENOENT)?);
                }
                return self.fstat(h, files, dirfd);
            }
            return Err(ENOENT);
        }
        let base = if path.starts_with('/') {
            String::from("/")
        } else {
            self.base_of(files, dirfd)?
        };
        let r = self.resolve(&base, path, flags & AT_SYMLINK_NOFOLLOW == 0)?;
        self.stat_loc(h, r.loc.as_ref().ok_or(ENOENT)?)
    }

    /// 按路径找到一个已经存在的位置
    pub fn locate(
        &self,
        files: &Files,
        dirfd: i32,
        path: &str,
        follow: bool,
    ) -> Result<Resolved, i32> {
        let base = if path.starts_with('/') {
            String::from("/")
        } else {
            self.base_of(files, dirfd)?
        };
        self.resolve(&base, path, follow)
    }

    /// `getdents64`：返回 `linux_dirent64` 记录，最多 `cap` 字节；读完了返回空
    pub fn getdents64(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        fd: i32,
        cap: usize,
    ) -> Result<Vec<u8>, i32> {
        let fr = files.get(fd)?;
        // 卷上的目录：先放开打开的文件的锁列目录（可能要等控制面）
        let mut vents = None;
        if fr.borrow().dir.is_none() {
            if let Some((m, rel)) = vol_of(&fr) {
                let st = h.vstat(self.mounts[m].id, &rel)?;
                if !st.dir {
                    return Err(ENOTDIR);
                }
                let mut ents: Vec<(u64, u8, String)> =
                    alloc::vec![(1, DT_DIR, ".".into()), (1, DT_DIR, "..".into())];
                for (i, (name, dir)) in h.vlist(self.mounts[m].id, &rel)?.into_iter().enumerate() {
                    ents.push((i as u64 + 2, if dir { DT_DIR } else { DT_REG }, name));
                }
                vents = Some(ents);
            }
        }
        let mut f = fr.borrow_mut();
        if f.dir.is_none() {
            let mut ents: Vec<(u64, u8, String)> = Vec::new();
            match &f.obj {
                Obj::Mem(ino) => {
                    let Some(Node::Dir(m)) = self.mem.get(*ino).map(|i| &i.node) else {
                        return Err(ENOTDIR);
                    };
                    ents.push((*ino as u64 + 1, DT_DIR, ".".into()));
                    ents.push((*ino as u64 + 1, DT_DIR, "..".into()));
                    for (name, &c) in m {
                        let ty = match self.mem.get(c).map(|i| &i.node) {
                            Some(Node::Dir(_)) => DT_DIR,
                            Some(Node::Link(_)) => DT_LNK,
                            Some(Node::Dev(_)) => DT_CHR,
                            Some(Node::Sock(_)) => DT_SOCK,
                            _ => DT_REG,
                        };
                        ents.push((c as u64 + 1, ty, name.clone()));
                    }
                    // 挂载点在根文件系统里有目录（Fs::new 补的），不用另外列
                }
                Obj::Vol(..) => ents = vents.take().ok_or(ENOTDIR)?,
                _ => return Err(ENOTDIR),
            }
            f.dir = Some(ents);
            f.off = 0;
        }
        let ents = f.dir.as_ref().unwrap();
        let mut out = Vec::new();
        let mut i = f.off as usize;
        while i < ents.len() {
            let (ino, ty, name) = &ents[i];
            let reclen = (19 + name.len() + 1).div_ceil(8) * 8;
            if out.len() + reclen > cap {
                break;
            }
            let start = out.len();
            out.extend_from_slice(&ino.to_le_bytes());
            out.extend_from_slice(&((i + 1) as i64).to_le_bytes());
            out.extend_from_slice(&(reclen as u16).to_le_bytes());
            out.push(*ty);
            out.extend_from_slice(name.as_bytes());
            out.resize(start + reclen, 0);
            i += 1;
        }
        if out.is_empty() && i < ents.len() {
            return Err(EINVAL);
        }
        f.off = i as u64;
        Ok(out)
    }

    pub fn chdir(&self, h: &mut dyn Host, files: &mut Files, path: &str) -> Result<(), i32> {
        let r = self.resolve(&files.cwd, path, true)?;
        let st = self.stat_loc(h, r.loc.as_ref().ok_or(ENOENT)?)?;
        if st.mode & S_IFMT != S_IFDIR {
            return Err(ENOTDIR);
        }
        files.cwd = r.abs;
        Ok(())
    }

    pub fn fchdir(&self, h: &mut dyn Host, files: &mut Files, fd: i32) -> Result<(), i32> {
        let st = self.fstat(h, files, fd)?;
        if st.mode & S_IFMT != S_IFDIR {
            return Err(ENOTDIR);
        }
        let p = files.get(fd)?.borrow().path.clone();
        files.cwd = p;
        Ok(())
    }

    /// AF_UNIX 的 bind 到路径：在内存文件系统里建一个 socket 文件，记着名字表的编号 `id`。
    /// 已经有这个名字 EADDRINUSE；落在控制面的卷上 EOPNOTSUPP（节点磁盘上的卷建 socket 文件）。
    pub fn mksock(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        path: &str,
        id: u32,
        mode: u32,
        now: u64,
    ) -> Result<(), i32> {
        if path.is_empty() {
            return Err(ENOENT);
        }
        let r = self.locate(files, AT_FDCWD, path, false)?;
        if matches!(r.loc, Some(Loc::Mem(_))) {
            return Err(EADDRINUSE);
        }
        let mode = mode & !files.umask & 0o7777;
        match &r.parent {
            Loc::Mem(d) => {
                self.mem
                    .create(*d, &r.name, Node::Sock(id), mode, self.uid, self.gid, now)?;
                Ok(())
            }
            // 卷上（节点磁盘的 akfs v2）：卷里建一个 socket 文件，按它的 inode 号记住绑在上面的 socket
            Loc::Vol(m, pr) => {
                let m = *m;
                if self.mounts[m].ro {
                    return Err(EROFS);
                }
                let rel = join(pr, &r.name);
                if self.vexists(h, m, &rel)?.is_some() {
                    return Err(EADDRINUSE);
                }
                let ino = h.vmksock(self.mounts[m].id, &rel, mode)?;
                self.vol_socks.insert((m, ino), id);
                Ok(())
            }
        }
    }

    /// AF_UNIX 的 connect / sendto 到路径：socket 文件记着的编号。不存在 ENOENT，不是 socket ECONNREFUSED。
    pub fn sock_at(&self, h: &mut dyn Host, files: &Files, path: &str) -> Result<u32, i32> {
        let r = self.locate(files, AT_FDCWD, path, true)?;
        match r.loc.ok_or(ENOENT)? {
            Loc::Mem(ino) => match self.mem.get(ino).map(|i| &i.node) {
                Some(Node::Sock(id)) => Ok(*id),
                Some(_) => Err(ECONNREFUSED),
                None => Err(ENOENT),
            },
            Loc::Vol(m, rel) => {
                let s = self.vexists(h, m, &rel)?.ok_or(ENOENT)?;
                // 不是 socket 文件，或者是别的 Pod / 以前留下的（没人绑着）
                if !s.sock {
                    return Err(ECONNREFUSED);
                }
                self.vol_socks.get(&(m, s.ino)).copied().ok_or(ECONNREFUSED)
            }
        }
    }

    pub fn mkdirat(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        dirfd: i32,
        path: &str,
        mode: u32,
    ) -> Result<(), i32> {
        let r = self.locate(files, dirfd, path.trim_end_matches('/'), false)?;
        let mode = mode & !files.umask & 0o7777;
        if let Some(Loc::Vol(m, rel)) = &r.loc {
            // 卷上的路径解析时不知道在不在，问一下
            if rel.is_empty() || self.vexists(h, *m, rel)?.is_some() {
                return Err(EEXIST);
            }
            if self.mounts[*m].ro {
                return Err(EROFS);
            }
            return h.vmkdir(self.mounts[*m].id, rel, mode);
        }
        if r.loc.is_some() {
            return Err(EEXIST);
        }
        match &r.parent {
            Loc::Mem(d) => {
                self.mem.create(
                    *d,
                    &r.name,
                    Node::Dir(Default::default()),
                    mode,
                    self.uid,
                    self.gid,
                    h.now(),
                )?;
                Ok(())
            }
            Loc::Vol(m, prel) => {
                if self.mounts[*m].ro {
                    return Err(EROFS);
                }
                h.vmkdir(self.mounts[*m].id, &join(prel, &r.name), mode)
            }
        }
    }

    pub fn unlinkat(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        dirfd: i32,
        path: &str,
        flags: u32,
    ) -> Result<(), i32> {
        let r = self.locate(files, dirfd, path.trim_end_matches('/'), false)?;
        let l = r.loc.clone().ok_or(ENOENT)?;
        let st = self.stat_loc(h, &l)?;
        let is_dir = st.mode & S_IFMT == S_IFDIR;
        if flags & AT_REMOVEDIR != 0 && !is_dir {
            return Err(ENOTDIR);
        }
        if flags & AT_REMOVEDIR == 0 && is_dir {
            return Err(EISDIR);
        }
        match (&r.parent, &l) {
            (_, Loc::Vol(m, rel)) => {
                if rel.is_empty() {
                    return Err(EBUSY);
                }
                if self.mounts[*m].ro {
                    return Err(EROFS);
                }
                h.vremove(self.mounts[*m].id, rel)
            }
            (Loc::Mem(d), Loc::Mem(_)) => {
                // 挂载点不能删
                if self
                    .mounts
                    .iter()
                    .any(|m| m.path == r.abs || m.path.starts_with(&alloc::format!("{}/", r.abs)))
                {
                    return Err(EBUSY);
                }
                self.mem.unlink_name(*d, &r.name)
            }
            _ => Err(EINVAL),
        }
    }

    pub fn renameat(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        od: i32,
        op: &str,
        nd: i32,
        np: &str,
    ) -> Result<(), i32> {
        let a = self.locate(files, od, op, false)?;
        let b = self.locate(files, nd, np, false)?;
        a.loc.as_ref().ok_or(ENOENT)?;
        match (&a.parent, &b.parent, &a.loc, &b.loc) {
            (Loc::Mem(sd), Loc::Mem(dd), Some(Loc::Mem(_)), Some(Loc::Mem(_)) | None) => {
                if *dd == u32::MAX {
                    return Err(ENOENT);
                }
                self.mem.rename(*sd, &a.name, *dd, &b.name)
            }
            // 同一个卷里：交给卷（节点磁盘上的 akfs v2 有原子的改名）；跨卷、卷和容器文件系统之间是 EXDEV
            (_, _, Some(Loc::Vol(m, from)), to) => {
                let to = match (to, &b.parent) {
                    (Some(Loc::Vol(m2, t)), _) if m2 == m => t.clone(),
                    (None, Loc::Vol(m2, pr)) if m2 == m => join(pr, &b.name),
                    _ => return Err(EXDEV),
                };
                if self.mounts[*m].ro {
                    return Err(EROFS);
                }
                if from.is_empty() || to.is_empty() {
                    return Err(EBUSY);
                }
                h.vrename(self.mounts[*m].id, from, &to)
            }
            _ => Err(EXDEV),
        }
    }

    pub fn readlinkat(
        &self,
        h: &mut dyn Host,
        files: &Files,
        dirfd: i32,
        path: &str,
    ) -> Result<String, i32> {
        let r = self.locate(files, dirfd, path, false)?;
        match r.loc.ok_or(ENOENT)? {
            Loc::Mem(ino) => match &self.mem.get(ino).ok_or(ENOENT)?.node {
                Node::Link(t) => Ok(t.clone()),
                _ => Err(EINVAL),
            },
            Loc::Vol(m, rel) => h.vreadlink(self.mounts[m].id, &rel),
        }
    }

    pub fn symlinkat(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        target: &str,
        dirfd: i32,
        path: &str,
    ) -> Result<(), i32> {
        let r = self.locate(files, dirfd, path, false)?;
        // 卷上的位置解析时不查在不在（下面问卷）
        if matches!(r.loc, Some(Loc::Mem(_))) {
            return Err(EEXIST);
        }
        match r.parent {
            Loc::Mem(d) => {
                self.mem.create(
                    d,
                    &r.name,
                    Node::Link(target.into()),
                    0o777,
                    self.uid,
                    self.gid,
                    h.now(),
                )?;
                Ok(())
            }
            Loc::Vol(m, pr) => {
                if self.mounts[m].ro {
                    return Err(EROFS);
                }
                let rel = join(&pr, &r.name);
                if self.vexists(h, m, &rel)?.is_some() {
                    return Err(EEXIST);
                }
                h.vsymlink(self.mounts[m].id, target, &rel)
            }
        }
    }

    pub fn linkat(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        od: i32,
        op: &str,
        nd: i32,
        np: &str,
    ) -> Result<(), i32> {
        let a = self.locate(files, od, op, false)?;
        let b = self.locate(files, nd, np, false)?;
        if matches!(b.loc, Some(Loc::Mem(_))) {
            return Err(EEXIST);
        }
        match (a.loc.ok_or(ENOENT)?, b.parent) {
            (Loc::Mem(ino), Loc::Mem(d)) => {
                if self.mem.is_dir(ino) {
                    return Err(EPERM);
                }
                if d == u32::MAX {
                    return Err(ENOENT);
                }
                if self.mem.child(d, &b.name).is_some() {
                    return Err(EEXIST);
                }
                // 硬链接是同一个 inode：直接往目录里加一项
                self.link(d, &b.name, ino)
            }
            (Loc::Vol(m, from), Loc::Vol(m2, pr)) if m == m2 => {
                if self.mounts[m].ro {
                    return Err(EROFS);
                }
                let to = join(&pr, &b.name);
                if self.vexists(h, m, &to)?.is_some() {
                    return Err(EEXIST);
                }
                h.vlink(self.mounts[m].id, &from, &to)
            }
            _ => Err(EXDEV),
        }
    }

    fn link(&mut self, dir: u32, name: &str, ino: u32) -> Result<(), i32> {
        match self.mem.get_mut(dir).map(|i| &mut i.node) {
            Some(Node::Dir(m)) => {
                m.insert(name.into(), ino);
            }
            _ => return Err(ENOTDIR),
        }
        if let Some(i) = self.mem.get_mut(ino) {
            i.nlink += 1;
        }
        Ok(())
    }

    /// `utimensat` / `utimes` / `futimesat`：`path` 是 None 时是描述符本身（utimensat 的 NULL 路径）。
    /// 时间是 None 时不改；`now_only` 是两个都设成现在（权限要求低一些：有写权限就行）。
    /// 容器的内存文件系统只记修改时间（访问时间按它报）；节点磁盘上的卷两个都记。
    #[allow(clippy::too_many_arguments)]
    pub fn utimensat(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        dirfd: i32,
        path: Option<&str>,
        atime: Option<u64>,
        mtime: Option<u64>,
        now_only: bool,
        follow: bool,
    ) -> Result<(), i32> {
        let l = match path {
            Some(p) => self.locate(files, dirfd, p, follow)?.loc.ok_or(ENOENT)?,
            None => match &files.get(dirfd)?.borrow().obj {
                Obj::Mem(i) => Loc::Mem(*i),
                Obj::Vol(m, r) => Loc::Vol(*m, r.clone()),
                _ => return Ok(()),
            },
        };
        match l {
            Loc::Mem(ino) => {
                let uid = self.uid;
                let i = self.mem.get_mut(ino).ok_or(ENOENT)?;
                if uid != 0 && i.uid != uid {
                    // 不是属主：只能设成现在，而且要有写权限（内存文件系统不分组：看“其他人”的位）
                    if !now_only {
                        return Err(EPERM);
                    }
                    if i.mode & 0o002 == 0 {
                        return Err(EACCES);
                    }
                }
                if let Some(m) = mtime {
                    i.mtime = m;
                }
                Ok(())
            }
            Loc::Vol(m, rel) => {
                if self.mounts[m].ro {
                    return Err(EROFS);
                }
                h.vutimes(self.mounts[m].id, &rel, atime, mtime, now_only)
            }
        }
    }

    pub fn chmodat(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        dirfd: i32,
        path: &str,
        mode: u32,
    ) -> Result<(), i32> {
        let r = self.locate(files, dirfd, path, true)?;
        self.chmod_loc(h, &r.loc.ok_or(ENOENT)?, mode)
    }

    pub fn fchmod(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        fd: i32,
        mode: u32,
    ) -> Result<(), i32> {
        let l = match &files.get(fd)?.borrow().obj {
            Obj::Mem(i) => Loc::Mem(*i),
            Obj::Vol(m, r) => Loc::Vol(*m, r.clone()),
            _ => return Ok(()),
        };
        self.chmod_loc(h, &l, mode)
    }

    fn chmod_loc(&mut self, h: &mut dyn Host, l: &Loc, mode: u32) -> Result<(), i32> {
        match l {
            Loc::Mem(ino) => {
                let uid = self.uid;
                let i = self.mem.get_mut(*ino).ok_or(ENOENT)?;
                if uid != 0 && i.uid != uid {
                    return Err(EPERM);
                }
                i.mode = mode & 0o7777;
                Ok(())
            }
            Loc::Vol(m, rel) => {
                if self.mounts[*m].ro {
                    return Err(EROFS);
                }
                h.vchmod(self.mounts[*m].id, rel, mode & 0o7777)
            }
        }
    }

    pub fn chownat(
        &mut self,
        files: &Files,
        dirfd: i32,
        path: &str,
        uid: u32,
        gid: u32,
        follow: bool,
    ) -> Result<(), i32> {
        let r = self.locate(files, dirfd, path, follow)?;
        match r.loc.ok_or(ENOENT)? {
            Loc::Mem(ino) => {
                if self.uid != 0 {
                    return Err(EPERM);
                }
                let i = self.mem.get_mut(ino).ok_or(ENOENT)?;
                if uid != u32::MAX {
                    i.uid = uid;
                }
                if gid != u32::MAX {
                    i.gid = gid;
                }
                Ok(())
            }
            Loc::Vol(..) => Err(EPERM),
        }
    }

    pub fn truncate_fd(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        fd: i32,
        len: u64,
    ) -> Result<(), i32> {
        let fr = files.get(fd)?;
        if let Some((m, rel)) = vol_of(&fr) {
            if fr.borrow().flags & O_ACCMODE == O_RDONLY {
                return Err(EINVAL);
            }
            if self.mounts[m].ro {
                return Err(EROFS);
            }
            return if len == 0 {
                h.vwrite(self.mounts[m].id, &rel, 0, &[], V_TRUNC, 0o644)
                    .map(|_| ())
            } else {
                h.vtruncate(self.mounts[m].id, &rel, len)
            };
        }
        let f = fr.borrow();
        match &f.obj {
            Obj::Mem(ino) => self.mem.truncate(*ino, len, h.now()),
            _ => Err(EINVAL),
        }
    }

    /// fsync / fdatasync：描述符指着卷上的文件时让卷写回（节点磁盘的回写缓存）；别的什么也不做
    pub fn fsync_fd(&self, h: &mut dyn Host, files: &Files, fd: i32) -> Result<(), i32> {
        let fr = files.get(fd)?;
        match vol_of(&fr) {
            Some((m, rel)) => h.vsync(self.mounts[m].id, &rel),
            None => Ok(()),
        }
    }

    pub fn truncate_path(
        &mut self,
        h: &mut dyn Host,
        files: &Files,
        path: &str,
        len: u64,
    ) -> Result<(), i32> {
        let r = self.locate(files, AT_FDCWD, path, true)?;
        match r.loc.ok_or(ENOENT)? {
            Loc::Mem(ino) => self.mem.truncate(ino, len, h.now()),
            Loc::Vol(m, rel) if len == 0 => h
                .vwrite(self.mounts[m].id, &rel, 0, &[], V_TRUNC, 0o644)
                .map(|_| ()),
            Loc::Vol(m, rel) => {
                if self.mounts[m].ro {
                    return Err(EROFS);
                }
                h.vtruncate(self.mounts[m].id, &rel, len)
            }
        }
    }

    /// `faccessat`：存在，要执行（X_OK = 1）时还要有执行位
    pub fn accessat(
        &self,
        h: &mut dyn Host,
        files: &Files,
        dirfd: i32,
        path: &str,
        mode: u32,
    ) -> Result<(), i32> {
        let st = self.statat(h, files, dirfd, path, 0)?;
        if mode & 1 != 0 && st.mode & 0o111 == 0 && st.mode & S_IFMT != S_IFDIR {
            return Err(EACCES);
        }
        if mode & 2 != 0 {
            let r = self.locate(files, dirfd, path, true)?;
            if let Some(Loc::Vol(m, _)) = r.loc {
                if self.mounts[m].ro {
                    return Err(EROFS);
                }
            }
        }
        Ok(())
    }

    /// execve 要的程序：按路径读出整个文件（要有执行位），返回 (绝对路径, 内容)
    pub fn read_exec(
        &self,
        h: &mut dyn Host,
        files: &Files,
        path: &str,
    ) -> Result<(String, Vec<u8>), i32> {
        let r = self.locate(files, AT_FDCWD, path, true)?;
        let l = r.loc.clone().ok_or(ENOENT)?;
        let st = self.stat_loc(h, &l)?;
        if st.mode & S_IFMT == S_IFDIR {
            return Err(EACCES);
        }
        if st.mode & 0o111 == 0 {
            return Err(EACCES);
        }
        let data = match l {
            Loc::Mem(ino) => match &self.mem.get(ino).ok_or(ENOENT)?.node {
                Node::File(d) => d.clone(),
                _ => return Err(EACCES),
            },
            Loc::Vol(m, rel) => {
                let mut out = Vec::new();
                loop {
                    let c = h.vread(self.mounts[m].id, &rel, out.len() as u64, 1 << 20)?;
                    if c.is_empty() {
                        break;
                    }
                    out.extend_from_slice(&c);
                    if out.len() > 64 << 20 {
                        return Err(E2BIG);
                    }
                }
                out
            }
        };
        Ok((r.abs, data))
    }

    /// 文件描述符的文件内容（mmap 一个文件时用）
    /// 描述符背后的普通文件（MAP_SHARED 的页缓存按它找页）；不是普通文件时 None
    pub fn file_key(&self, files: &Files, fd: i32) -> Option<FileKey> {
        let f = files.get(fd).ok()?;
        let f = f.borrow();
        match &f.obj {
            Obj::Mem(ino) => match &self.mem.get(*ino)?.node {
                Node::File(_) => Some(FileKey::Mem(*ino)),
                _ => None,
            },
            Obj::Vol(m, rel) => Some(FileKey::Vol(*m, rel.clone())),
            _ => None,
        }
    }

    /// 按 [`FileKey`] 读：`[off, off + len)` 里文件有的部分（文件末尾以后没有）
    pub fn key_read(
        &self,
        h: &mut dyn Host,
        k: &FileKey,
        off: u64,
        len: usize,
    ) -> Result<Vec<u8>, i32> {
        match k {
            FileKey::Mem(ino) => match &self.mem.get(*ino).ok_or(EBADF)?.node {
                Node::File(d) => {
                    let s = (off as usize).min(d.len());
                    Ok(d[s..(s + len).min(d.len())].to_vec())
                }
                _ => Err(EACCES),
            },
            FileKey::Vol(m, rel) => h.vread(self.mounts[*m].id, rel, off, len),
            FileKey::Anon(_) => Ok(Vec::new()),
        }
    }

    /// 按 [`FileKey`] 写回（不改文件长度：写到文件末尾为止）
    pub fn key_write(
        &mut self,
        h: &mut dyn Host,
        k: &FileKey,
        off: u64,
        data: &[u8],
    ) -> Result<(), i32> {
        let size = self.key_size(h, k)?;
        if off >= size {
            return Ok(());
        }
        let data = &data[..data.len().min((size - off) as usize)];
        match k {
            FileKey::Mem(ino) => {
                let now = h.now();
                self.mem.write_at(*ino, off, data, now)?;
            }
            FileKey::Vol(m, rel) => {
                if self.mounts[*m].ro {
                    return Err(EROFS);
                }
                h.vwrite(self.mounts[*m].id, rel, off, data, 0, 0o644)?;
            }
            FileKey::Anon(_) => {}
        }
        Ok(())
    }

    /// 文件现在的长度
    pub fn key_size(&self, h: &mut dyn Host, k: &FileKey) -> Result<u64, i32> {
        match k {
            FileKey::Mem(ino) => Ok(self.mem.get(*ino).ok_or(EBADF)?.size()),
            FileKey::Vol(m, rel) => Ok(h.vstat(self.mounts[*m].id, rel)?.size),
            FileKey::Anon(_) => Ok(0),
        }
    }

    pub fn file_bytes(
        &self,
        h: &mut dyn Host,
        files: &Files,
        fd: i32,
        off: u64,
        len: usize,
    ) -> Result<Vec<u8>, i32> {
        let fr = files.get(fd)?;
        if let Some((m, rel)) = vol_of(&fr) {
            return h.vread(self.mounts[m].id, &rel, off, len);
        }
        let f = fr.borrow();
        match &f.obj {
            Obj::Mem(ino) => match &self.mem.get(*ino).ok_or(EBADF)?.node {
                Node::File(d) => {
                    let s = (off as usize).min(d.len());
                    Ok(d[s..(s + len).min(d.len())].to_vec())
                }
                _ => Err(EACCES),
            },
            Obj::Dev(Dev::Zero) => Ok(Vec::new()),
            _ => Err(EACCES),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{Entry, Kind, Writer};
    use alloc::collections::BTreeMap;

    /// 一个卷：内存里的路径 → 内容（目录是 None）
    #[derive(Default)]
    struct H {
        vol: BTreeMap<String, Option<Vec<u8>>>,
        /// 卷里的符号链接（和 Fs::vol_links 共用）
        links: alloc::rc::Rc<core::cell::RefCell<BTreeMap<String, String>>>,
        out: Vec<u8>,
        input: Vec<u8>,
    }

    impl Host for H {
        fn vstat(&mut self, _m: usize, rel: &str) -> Result<VStat, i32> {
            if rel.is_empty() {
                return Ok(VStat {
                    dir: true,
                    ..VStat::default()
                });
            }
            match self.vol.get(rel) {
                Some(None) => Ok(VStat {
                    dir: true,
                    ..VStat::default()
                }),
                Some(Some(d)) => Ok(VStat {
                    size: d.len() as u64,
                    ..VStat::default()
                }),
                None => Err(ENOENT),
            }
        }
        fn vread(&mut self, _m: usize, rel: &str, off: u64, len: usize) -> Result<Vec<u8>, i32> {
            let d = self.vol.get(rel).cloned().flatten().ok_or(ENOENT)?;
            let s = (off as usize).min(d.len());
            Ok(d[s..(s + len).min(d.len())].to_vec())
        }
        fn vwrite(
            &mut self,
            _m: usize,
            rel: &str,
            off: u64,
            data: &[u8],
            flags: u32,
            _mode: u32,
        ) -> Result<usize, i32> {
            let e = self.vol.entry(rel.into()).or_insert(Some(Vec::new()));
            let d = e.as_mut().ok_or(EISDIR)?;
            if flags & V_TRUNC != 0 {
                d.clear();
            }
            let off = if flags & V_APPEND != 0 {
                d.len()
            } else {
                off as usize
            };
            if d.len() < off + data.len() {
                d.resize(off + data.len(), 0);
            }
            d[off..off + data.len()].copy_from_slice(data);
            Ok(data.len())
        }
        fn vlist(&mut self, _m: usize, rel: &str) -> Result<Vec<(String, bool)>, i32> {
            let pre = if rel.is_empty() {
                String::new()
            } else {
                alloc::format!("{rel}/")
            };
            Ok(self
                .vol
                .iter()
                .filter_map(|(k, v)| {
                    let r = k.strip_prefix(&pre)?;
                    (!r.contains('/')).then(|| (r.to_string(), v.is_none()))
                })
                .collect())
        }
        fn vmkdir(&mut self, _m: usize, rel: &str, _mode: u32) -> Result<(), i32> {
            self.vol.insert(rel.into(), None);
            Ok(())
        }
        fn vremove(&mut self, _m: usize, rel: &str) -> Result<(), i32> {
            self.vol.remove(rel).map(|_| ()).ok_or(ENOENT)
        }
        fn vchmod(&mut self, _m: usize, _rel: &str, _mode: u32) -> Result<(), i32> {
            Ok(())
        }
        fn out(&mut self, _fd: u8, data: &[u8]) -> Result<usize, i32> {
            self.out.extend_from_slice(data);
            Ok(data.len())
        }
        fn stdin(&mut self, max: usize) -> Result<Vec<u8>, i32> {
            let k = max.min(self.input.len());
            Ok(self.input.drain(..k).collect())
        }
        fn random(&mut self, buf: &mut [u8]) {
            buf.fill(7);
        }
        fn now(&self) -> u64 {
            1000
        }
        fn vrename(&mut self, _m: usize, from: &str, to: &str) -> Result<(), i32> {
            let v = self.vol.remove(from).ok_or(ENOENT)?;
            self.vol.insert(to.into(), v);
            Ok(())
        }
        fn vsymlink(&mut self, _m: usize, target: &str, rel: &str) -> Result<(), i32> {
            self.links.borrow_mut().insert(rel.into(), target.into());
            self.vol.insert(rel.into(), Some(Vec::new()));
            Ok(())
        }
        fn vreadlink(&mut self, _m: usize, rel: &str) -> Result<String, i32> {
            self.links.borrow().get(rel).cloned().ok_or(EINVAL)
        }
        fn vlink(&mut self, _m: usize, from: &str, to: &str) -> Result<(), i32> {
            let v = self.vol.get(from).cloned().ok_or(ENOENT)?;
            self.vol.insert(to.into(), v);
            Ok(())
        }
    }

    #[test]
    fn volume_rename_links_and_symlinks() {
        let mut fs = image();
        let mut h = H::default();
        let links = h.links.clone();
        fs.vol_links = Some(alloc::boxed::Box::new(move |m, rel| {
            assert_eq!(m, 7);
            links.borrow().get(rel).cloned()
        }));
        let f = Files::stdio();
        h.vol.insert("a".into(), Some(b"vol data".to_vec()));
        fs.renameat(&mut h, &f, AT_FDCWD, "/data/a", AT_FDCWD, "/data/b")
            .unwrap();
        assert!(h.vol.contains_key("b") && !h.vol.contains_key("a"));
        // 跨卷、卷和容器文件系统之间不行
        assert_eq!(
            fs.renameat(&mut h, &f, AT_FDCWD, "/data/b", AT_FDCWD, "/tmp/b"),
            Err(EXDEV)
        );
        assert_eq!(
            fs.renameat(&mut h, &f, AT_FDCWD, "/data/b", AT_FDCWD, "/cfg/b"),
            Err(EXDEV)
        );
        fs.symlinkat(&mut h, &f, "b", AT_FDCWD, "/data/l").unwrap();
        fs.symlinkat(&mut h, &f, "/etc/motd", AT_FDCWD, "/data/abs")
            .unwrap();
        assert_eq!(fs.readlinkat(&mut h, &f, AT_FDCWD, "/data/l").unwrap(), "b");
        // 路径解析跟随卷里的符号链接：相对的在卷里，绝对的回到容器的根
        let r = fs.locate(&f, AT_FDCWD, "/data/l", true).unwrap();
        assert_eq!(r.loc, Some(Loc::Vol(0, "b".into())));
        let r = fs.locate(&f, AT_FDCWD, "/data/abs", true).unwrap();
        assert_eq!(r.abs, "/etc/motd");
        let r = fs.locate(&f, AT_FDCWD, "/data/l", false).unwrap();
        assert_eq!(r.loc, Some(Loc::Vol(0, "l".into())));
        fs.linkat(&mut h, &f, AT_FDCWD, "/data/b", AT_FDCWD, "/data/hard")
            .unwrap();
        assert_eq!(h.vol.get("hard"), Some(&Some(b"vol data".to_vec())));
    }

    fn image() -> Fs {
        let mut w = Writer::new();
        let e = |kind, path, link, data: &'static [u8]| Entry {
            kind,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 1,
            path,
            link,
            data,
        };
        w.push(&e(Kind::File, "bin/box", "", b"\x7fELFbox"));
        w.push(&e(Kind::Symlink, "bin/sh", "box", b""));
        w.push(&e(Kind::Symlink, "usr/bin", "/bin", b""));
        w.push(&e(Kind::Symlink, "loop", "loop", b""));
        w.push(&e(Kind::File, "etc/motd", "", b"hi\n"));
        let mem = MemFs::from_archive(&w.finish(), 1 << 20).unwrap();
        Fs::new(
            mem,
            alloc::vec![
                Mount {
                    path: "/data/".into(),
                    id: 7,
                    ro: false
                },
                Mount {
                    path: "/cfg".into(),
                    id: 8,
                    ro: true
                }
            ],
            0,
            0,
        )
    }

    #[test]
    fn resolve_paths() {
        let fs = image();
        let r = fs.resolve("/", "/usr/bin/sh", true).unwrap();
        assert_eq!(r.abs, "/bin/box");
        let r = fs.resolve("/bin", "../usr/bin/./sh", false).unwrap();
        assert_eq!(r.abs, "/bin/sh");
        assert_eq!(fs.resolve("/", "/loop", true).unwrap_err(), ELOOP);
        assert_eq!(fs.resolve("/", "/etc/motd/x", true).unwrap_err(), ENOTDIR);
        assert_eq!(fs.resolve("/", "/nope/x", true).unwrap_err(), ENOENT);
        let r = fs.resolve("/", "/nope", true).unwrap();
        assert!(r.loc.is_none());
        let r = fs.resolve("/", "/data/a/b", true).unwrap();
        assert_eq!(r.loc, Some(Loc::Vol(0, "a/b".into())));
        assert_eq!(
            fs.resolve("/", "/../../etc/motd", true).unwrap().abs,
            "/etc/motd"
        );
    }

    #[test]
    fn files_and_pipes() {
        let mut fs = image();
        let mut h = H::default();
        let mut f = Files::stdio();
        let fd = fs
            .openat(&mut h, &mut f, AT_FDCWD, "/etc/motd", O_RDONLY, 0)
            .unwrap();
        assert_eq!(fd, 3);
        assert_eq!(fs.read(&mut h, &f, fd, 100, None).unwrap(), b"hi\n");
        assert_eq!(fs.read(&mut h, &f, fd, 100, None).unwrap(), b"");
        assert_eq!(fs.lseek(&mut h, &f, fd, 1, 0).unwrap(), 1);
        assert_eq!(fs.read(&mut h, &f, fd, 100, None).unwrap(), b"i\n");
        // 新文件、追加、dup 共享偏移
        let w = fs
            .openat(
                &mut h,
                &mut f,
                AT_FDCWD,
                "/tmp/x",
                O_WRONLY | O_CREAT | O_APPEND,
                0o666,
            )
            .unwrap();
        fs.write(&mut h, &f, w, b"ab", None).unwrap();
        let w2 = f.dup2(w, 9, false).unwrap();
        fs.write(&mut h, &f, w2, b"cd", None).unwrap();
        assert_eq!(
            fs.statat(&mut h, &f, AT_FDCWD, "/tmp/x", 0).unwrap().size,
            4
        );
        assert_eq!(
            fs.statat(&mut h, &f, AT_FDCWD, "/tmp/x", 0).unwrap().mode & 0o777,
            0o644
        );
        // 标准输出
        fs.write(&mut h, &f, 1, b"out", None).unwrap();
        assert_eq!(h.out, b"out");
        // 管道：空的、写端还在时 EAGAIN；写端都关了以后读到结束
        let (r, wp) = fs.pipe(&mut f, 0).unwrap();
        assert_eq!(fs.read(&mut h, &f, r, 2, None), Err(EAGAIN));
        assert_eq!(fs.poll(&f, r).unwrap(), 0);
        assert_eq!(fs.poll(&f, wp).unwrap(), POLLOUT);
        fs.write(&mut h, &f, wp, b"xyz", None).unwrap();
        assert_eq!(fs.poll(&f, r).unwrap(), POLLIN);
        let child = f.clone();
        f.close(wp).unwrap();
        assert_eq!(fs.read(&mut h, &f, r, 2, None).unwrap(), b"xy");
        drop(child);
        assert_eq!(fs.read(&mut h, &f, r, 9, None).unwrap(), b"z");
        assert_eq!(fs.poll(&f, r).unwrap(), POLLIN | POLLHUP);
        assert_eq!(fs.read(&mut h, &f, r, 9, None).unwrap(), b"");
        // 读端关了以后写是 EPIPE
        let (r2, w3) = fs.pipe(&mut f, 0).unwrap();
        f.close(r2).unwrap();
        assert_eq!(fs.poll(&f, w3).unwrap(), POLLOUT | POLLERR);
        assert_eq!(fs.write(&mut h, &f, w3, b"x", None), Err(EPIPE));
        // 卷
        let v = fs
            .openat(&mut h, &mut f, AT_FDCWD, "/data/f", O_RDWR | O_CREAT, 0o644)
            .unwrap();
        fs.write(&mut h, &f, v, b"vol", None).unwrap();
        assert_eq!(h.vol.get("f").cloned().flatten().unwrap(), b"vol");
        assert_eq!(
            fs.openat(
                &mut h,
                &mut f,
                AT_FDCWD,
                "/cfg/x",
                O_WRONLY | O_CREAT,
                0o644
            ),
            Err(EROFS)
        );
        fs.mkdirat(&mut h, &f, AT_FDCWD, "/data/d", 0o755).unwrap();
        assert!(h.vol.get("d").unwrap().is_none());
        assert_eq!(
            fs.unlinkat(&mut h, &f, AT_FDCWD, "/data", AT_REMOVEDIR),
            Err(EBUSY)
        );
        // 关掉的 fd
        f.close(fd).unwrap();
        assert_eq!(fs.read(&mut h, &f, fd, 1, None), Err(EBADF));
    }

    #[test]
    fn socket_files() {
        let mut fs = image();
        let mut h = H::default();
        let mut f = Files::stdio();
        fs.mksock(&mut h, &f, "/tmp/s.sock", 42, 0o777, 1).unwrap();
        assert_eq!(
            fs.mksock(&mut h, &f, "/tmp/s.sock", 43, 0o777, 1),
            Err(EADDRINUSE)
        );
        assert_eq!(fs.sock_at(&mut h, &f, "/tmp/s.sock"), Ok(42));
        f.cwd = "/tmp".into();
        assert_eq!(fs.sock_at(&mut h, &f, "s.sock"), Ok(42));
        assert_eq!(fs.sock_at(&mut h, &f, "/etc/motd"), Err(ECONNREFUSED));
        assert_eq!(fs.sock_at(&mut h, &f, "/tmp/none"), Err(ENOENT));
        let st = fs.statat(&mut h, &f, AT_FDCWD, "/tmp/s.sock", 0).unwrap();
        assert_eq!(st.mode & S_IFMT, S_IFSOCK);
        assert_eq!(
            fs.openat(&mut h, &mut f, AT_FDCWD, "/tmp/s.sock", O_RDONLY, 0),
            Err(ENXIO)
        );
        // 删掉文件以后名字没了
        fs.unlinkat(&mut h, &f, AT_FDCWD, "/tmp/s.sock", 0).unwrap();
        assert_eq!(fs.sock_at(&mut h, &f, "/tmp/s.sock"), Err(ENOENT));
        // 控制面那一侧的卷（测试的 Host 没有 vmksock）：EOPNOTSUPP
        assert_eq!(
            fs.mksock(&mut h, &f, "/data/s.sock", 44, 0o777, 1),
            Err(EOPNOTSUPP)
        );
    }

    #[test]
    fn dirs() {
        let mut fs = image();
        let mut h = H::default();
        let mut f = Files::stdio();
        fs.mkdirat(&mut h, &f, AT_FDCWD, "/tmp/d", 0o777).unwrap();
        fs.chdir(&mut h, &mut f, "/tmp/d").unwrap();
        assert_eq!(f.cwd, "/tmp/d");
        let x = fs
            .openat(&mut h, &mut f, AT_FDCWD, "x", O_CREAT | O_WRONLY, 0o600)
            .unwrap();
        f.close(x).unwrap();
        assert!(fs.statat(&mut h, &f, AT_FDCWD, "/tmp/d/x", 0).is_ok());
        let d = fs
            .openat(&mut h, &mut f, AT_FDCWD, "/", O_RDONLY | O_DIRECTORY, 0)
            .unwrap();
        let mut names = Vec::new();
        loop {
            let b = fs.getdents64(&mut h, &f, d, 64).unwrap();
            if b.is_empty() {
                break;
            }
            let mut p = 0;
            while p < b.len() {
                let rl = u16::from_le_bytes([b[p + 16], b[p + 17]]) as usize;
                let name: Vec<u8> = b[p + 19..p + rl]
                    .iter()
                    .copied()
                    .take_while(|c| *c != 0)
                    .collect();
                names.push(String::from_utf8(name).unwrap());
                p += rl;
            }
        }
        for n in [".", "..", "bin", "data", "cfg", "dev", "etc", "tmp", "usr"] {
            assert!(names.iter().any(|x| x == n), "{n} in {names:?}");
        }
        assert_eq!(
            fs.unlinkat(&mut h, &f, AT_FDCWD, "/tmp/d", AT_REMOVEDIR),
            Err(ENOTEMPTY)
        );
        fs.renameat(&mut h, &f, AT_FDCWD, "x", AT_FDCWD, "/tmp/y")
            .unwrap();
        fs.unlinkat(&mut h, &f, AT_FDCWD, "/tmp/d", AT_REMOVEDIR)
            .unwrap();
        assert_eq!(
            fs.readlinkat(&mut h, &f, AT_FDCWD, "/bin/sh").unwrap(),
            "box"
        );
        fs.symlinkat(&mut h, &f, "/etc/motd", AT_FDCWD, "/tmp/l")
            .unwrap();
        let (abs, _) = fs.read_exec(&mut h, &f, "/usr/bin/sh").unwrap();
        assert_eq!(abs, "/bin/box");
        assert_eq!(fs.read_exec(&mut h, &f, "/etc/motd").map(|_| ()), Ok(()));
        fs.chmodat(&mut h, &f, AT_FDCWD, "/etc/motd", 0o644)
            .unwrap();
        assert_eq!(
            fs.read_exec(&mut h, &f, "/etc/motd").map(|_| ()),
            Err(EACCES)
        );
        fs.linkat(&mut h, &f, AT_FDCWD, "/etc/motd", AT_FDCWD, "/tmp/hard")
            .unwrap();
        assert_eq!(
            fs.statat(&mut h, &f, AT_FDCWD, "/etc/motd", 0)
                .unwrap()
                .nlink,
            2
        );
        let st = fs
            .statat(&mut h, &f, AT_FDCWD, "/tmp/l", AT_SYMLINK_NOFOLLOW)
            .unwrap();
        assert_eq!(st.mode & S_IFMT, S_IFLNK);
        assert_eq!(st.to_stat()[48], 9);
    }
}
