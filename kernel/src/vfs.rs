//! 虚拟文件系统：一张挂载表，把路径交给对应的文件系统，带调用者身份（uid/gid）做权限检查。
//!
//! - `/`：节点磁盘（virtio-blk）上的 akfs v2（目录、属主和权限位、元数据日志，见 ak_proto::akfs2）；
//! - `/run`：内存里的 akfs v2（4 MiB 的内存块设备，重启就没了），没有磁盘的节点也有。
//!
//! 节点 agent 的 file 工具（`hostPath` / `local` 卷）和用户进程的文件系统调用都走这里，
//! 同一个文件两边看到的属主、权限、内容完全一样。
//! 崩溃记录（crash.rs）不经过文件系统：panic 时直接写磁盘的崩溃记录块。
use ak_proto::akfs::{BlockDev, SECTOR};
use ak_proto::akfs2::{self, Cred, DirEntry, FsError, Stat};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

pub type R<T> = Result<T, FsError>;

/// 文件系统要提供的操作（路径是文件系统内部的绝对路径）。
pub trait FileSystem {
    fn stat(&mut self, path: &str, c: Cred) -> R<Stat>;
    fn read_at(&mut self, path: &str, off: u64, len: usize, c: Cred) -> R<Vec<u8>>;
    fn write_at(
        &mut self,
        path: &str,
        off: u64,
        data: &[u8],
        flags: u32,
        mode: u32,
        c: Cred,
    ) -> R<usize>;
    fn write_file(&mut self, path: &str, data: &[u8], c: Cred) -> R<()>;
    fn mkdir(&mut self, path: &str, mode: u32, c: Cred, parents: bool) -> R<()>;
    fn remove(&mut self, path: &str, c: Cred) -> R<()>;
    fn readdir(&mut self, path: &str, c: Cred) -> R<Vec<DirEntry>>;
    fn chmod(&mut self, path: &str, mode: u32, c: Cred) -> R<()>;
    fn chown(&mut self, path: &str, uid: u32, gid: u32, c: Cred) -> R<()>;
    fn walk_files(&mut self, dir: &str) -> R<Vec<(String, u64)>>;
    fn set_time(&mut self, now: u64);
    /// (总字节, 已用字节)
    fn usage(&self) -> (u64, u64);
    fn counts(&mut self) -> (usize, usize);
    fn check(&mut self) -> Result<(usize, usize), String>;
    fn crash_record(&mut self) -> Option<(u64, String)> {
        None
    }
    fn crash_reported(&mut self) {}
}

impl<D: BlockDev> FileSystem for akfs2::Fs<D> {
    fn stat(&mut self, p: &str, c: Cred) -> R<Stat> {
        akfs2::Fs::stat(self, p, c)
    }
    fn read_at(&mut self, p: &str, off: u64, len: usize, c: Cred) -> R<Vec<u8>> {
        akfs2::Fs::read_at(self, p, off, len, c)
    }
    fn write_at(
        &mut self,
        p: &str,
        off: u64,
        d: &[u8],
        flags: u32,
        mode: u32,
        c: Cred,
    ) -> R<usize> {
        akfs2::Fs::write_at(self, p, off, d, flags, mode, c)
    }
    fn write_file(&mut self, p: &str, d: &[u8], c: Cred) -> R<()> {
        akfs2::Fs::write_file(self, p, d, c)
    }
    fn mkdir(&mut self, p: &str, mode: u32, c: Cred, parents: bool) -> R<()> {
        akfs2::Fs::mkdir(self, p, mode, c, parents)
    }
    fn remove(&mut self, p: &str, c: Cred) -> R<()> {
        akfs2::Fs::remove(self, p, c)
    }
    fn readdir(&mut self, p: &str, c: Cred) -> R<Vec<DirEntry>> {
        akfs2::Fs::readdir(self, p, c)
    }
    fn chmod(&mut self, p: &str, mode: u32, c: Cred) -> R<()> {
        akfs2::Fs::chmod(self, p, mode, c)
    }
    fn chown(&mut self, p: &str, uid: u32, gid: u32, c: Cred) -> R<()> {
        akfs2::Fs::chown(self, p, uid, gid, c)
    }
    fn walk_files(&mut self, dir: &str) -> R<Vec<(String, u64)>> {
        akfs2::Fs::walk_files(self, dir)
    }
    fn set_time(&mut self, now: u64) {
        self.now = now;
    }
    fn usage(&self) -> (u64, u64) {
        akfs2::Fs::usage(self)
    }
    fn counts(&mut self) -> (usize, usize) {
        akfs2::Fs::counts(self).unwrap_or((0, 0))
    }
    fn check(&mut self) -> Result<(usize, usize), String> {
        akfs2::Fs::check(self)
    }
    fn crash_record(&mut self) -> Option<(u64, String)> {
        akfs2::Fs::crash_record(self)
    }
    fn crash_reported(&mut self) {
        let _ = akfs2::Fs::crash_reported(self);
    }
}

/// 内存块设备（`/run` 用）
pub struct RamDisk(Vec<u8>);
impl BlockDev for RamDisk {
    fn sectors(&self) -> u64 {
        (self.0.len() / SECTOR) as u64
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), String> {
        let o = lba as usize * SECTOR;
        buf.copy_from_slice(
            self.0
                .get(o..o + buf.len())
                .ok_or("ramdisk: out of range")?,
        );
        Ok(())
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), String> {
        let o = lba as usize * SECTOR;
        self.0
            .get_mut(o..o + buf.len())
            .ok_or("ramdisk: out of range")?
            .copy_from_slice(buf);
        Ok(())
    }
}

struct Mount {
    at: String,
    kind: &'static str,
    fs: Box<dyn FileSystem>,
}

static mut MOUNTS: Vec<Mount> = Vec::new();
/// 节点磁盘的块设备（崩溃时直接写崩溃记录块）
static mut CRASH_DEV: Option<*mut crate::virtio_blk::VirtioBlk> = None;

fn mounts() -> &'static mut Vec<Mount> {
    unsafe { &mut *core::ptr::addr_of_mut!(MOUNTS) }
}

pub fn mount(at: &str, kind: &'static str, fs: Box<dyn FileSystem>) {
    mounts().retain(|m| m.at != at);
    mounts().push(Mount {
        at: at.to_string(),
        kind,
        fs,
    });
    // 长的前缀在前，按最长匹配找
    mounts().sort_by_key(|m| core::cmp::Reverse(m.at.len()));
}

/// 挂上节点磁盘（返回 akfs 的挂载信息）。
pub fn mount_disk(blk: crate::virtio_blk::VirtioBlk) -> Result<akfs2::MountInfo, String> {
    let mut fs = Box::new(akfs2::Fs::mount(blk)?);
    fs.now = crate::rtc::unix_now();
    let info = fs.info.clone();
    unsafe { *core::ptr::addr_of_mut!(CRASH_DEV) = Some(&mut fs.dev as *mut _) };
    mount("/", "akfs", fs);
    Ok(info)
}

/// `/run`：内存里的文件系统。
pub fn mount_run() {
    if let Ok(fs) = akfs2::Fs::mount(RamDisk(vec![0u8; 4 << 20])) {
        mount("/run", "ramfs", Box::new(fs));
    }
}

/// 找路径所在的文件系统，返回它和文件系统内部的路径。
fn resolve(path: &str) -> R<(&'static mut dyn FileSystem, String)> {
    if !path.starts_with('/') {
        return Err(FsError::Inval(alloc::format!(
            "{path}: path must be absolute"
        )));
    }
    let now = crate::rtc::unix_now();
    for m in mounts().iter_mut() {
        let inner = if m.at == "/" {
            Some(path)
        } else if path == m.at {
            Some("/")
        } else {
            path.strip_prefix(m.at.as_str())
                .filter(|r| r.starts_with('/'))
        };
        if let Some(inner) = inner {
            m.fs.set_time(now);
            return Ok((&mut *m.fs, inner.to_string()));
        }
    }
    Err(FsError::Io("this node has no disk".into()))
}

pub fn stat(p: &str, c: Cred) -> R<Stat> {
    let (fs, i) = resolve(p)?;
    fs.stat(&i, c)
}
pub fn read_at(p: &str, off: u64, len: usize, c: Cred) -> R<Vec<u8>> {
    let (fs, i) = resolve(p)?;
    fs.read_at(&i, off, len, c)
}
pub fn read_file(p: &str, c: Cred) -> R<Vec<u8>> {
    read_at(p, 0, usize::MAX >> 1, c)
}
pub fn write_at(p: &str, off: u64, d: &[u8], flags: u32, mode: u32, c: Cred) -> R<usize> {
    let (fs, i) = resolve(p)?;
    fs.write_at(&i, off, d, flags, mode, c)
}
pub fn write_file(p: &str, d: &[u8], c: Cred) -> R<()> {
    let (fs, i) = resolve(p)?;
    fs.write_file(&i, d, c)
}
pub fn mkdir(p: &str, mode: u32, c: Cred, parents: bool) -> R<()> {
    let (fs, i) = resolve(p)?;
    fs.mkdir(&i, mode, c, parents)
}
pub fn remove(p: &str, c: Cred) -> R<()> {
    let (fs, i) = resolve(p)?;
    fs.remove(&i, c)
}
pub fn readdir(p: &str, c: Cred) -> R<Vec<DirEntry>> {
    let (fs, i) = resolve(p)?;
    fs.readdir(&i, c)
}
pub fn chmod(p: &str, mode: u32, c: Cred) -> R<()> {
    let (fs, i) = resolve(p)?;
    fs.chmod(&i, mode, c)
}
pub fn chown(p: &str, uid: u32, gid: u32, c: Cred) -> R<()> {
    let (fs, i) = resolve(p)?;
    fs.chown(&i, uid, gid, c)
}

/// 递归列出目录下的文件（返回完整路径）。
pub fn walk_files(dir: &str) -> R<Vec<(String, u64)>> {
    let (fs, i) = resolve(dir)?;
    let base = dir.trim_end_matches('/');
    let ib = i.trim_end_matches('/').len();
    Ok(fs
        .walk_files(&i)?
        .into_iter()
        .map(|(p, l)| (alloc::format!("{base}{}", &p[ib..]), l))
        .collect())
}

/// 根文件系统（节点磁盘）
pub fn root() -> Option<&'static mut dyn FileSystem> {
    mounts()
        .iter_mut()
        .find(|m| m.at == "/")
        .map(|m| &mut *m.fs as &mut dyn FileSystem)
}

/// 挂载表的文字说明（启动日志）
pub fn describe() -> String {
    let mut v: Vec<String> = mounts()
        .iter()
        .map(|m| alloc::format!("{} ({})", m.at, m.kind))
        .collect();
    v.reverse();
    v.join(", ")
}

/// 崩溃时把记录写进节点磁盘的崩溃记录块（不经过文件系统、不分配内存）。
pub fn write_crash_record(text: &str) -> bool {
    static mut BUF: [u8; akfs2::BLOCK] = [0; akfs2::BLOCK];
    unsafe {
        let Some(dev) = *core::ptr::addr_of!(CRASH_DEV) else {
            return false;
        };
        let buf = &mut *core::ptr::addr_of_mut!(BUF);
        akfs2::encode_crash(text, crate::rtc::unix_now(), buf);
        let dev = &mut *dev;
        // 崩溃路径（可能在 IST 栈上、关着中断、其余 CPU 已经停了）不能睡下等中断：轮询 used 环
        dev.irq = false;
        dev.write(akfs2::CRASH_SECTOR, buf).is_ok() && dev.flush().is_ok()
    }
}
