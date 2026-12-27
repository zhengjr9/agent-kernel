//! Linux 的系统调用 ABI（“personality”）：跑 OCI 镜像里静态链接的 x86_64 Linux 程序。
//!
//! 一个镜像容器的 Pod（RUN 带 `img=`）由这里跑：
//! 1. 根文件系统归档（控制面把镜像的层叠好以后写成的 `AKROOT01` 文件）按摘要向控制面要（`IMAGE`，
//!    一块 384 KiB），收齐以后算 SHA-256、和 RUN 里的摘要比对，对不上就失败；校验过的归档按摘要缓存在内存里
//!    （最多 [`CACHE_BYTES`]），下一个用同一镜像的 Pod 不用再传；
//! 2. 归档解成这个 Pod 的内存文件系统（`ak_linux::memfs`，相当于容器的可写层，Pod 结束就扔掉），
//!    Pod 的卷挂在上面（节点磁盘上的 hostPath / local 卷走内核 VFS，ConfigMap / Secret / PVC / emptyDir
//!    经控制面整文件读写）；
//! 3. 按 `argv[0]` 在镜像里找程序（没有 `/` 时按 PATH 找），装载（`elf::load_linux`：静态 PIE 或者链接在
//!    用户地址范围里的程序，不做重定位，程序自己做），建 Linux 的初始栈（argc、argv、envp、auxv：
//!    AT_PHDR / AT_ENTRY / AT_RANDOM / AT_PAGESZ / AT_HWCAP……），然后和 syscall.rs 一样“跑到陷入为止”。
//!
//! 系统调用按 Linux x86_64 的编号分发（`ak_linux::nr`），文件部分在 `ak_linux::fs`。内存：mmap / brk / 栈
//! 只记下区域（`ak_linux::vm`），页在第一次访问时缺页补上（清零的页）；栈 8 MiB。`arch_prctl(ARCH_SET_FS)`
//! 设 TLS 的 FS 基址（每次进用户态写 MSR）。
//!
//! 进程：`fork` / `vfork` / `clone`（不带 CLONE_THREAD）复制整个地址空间（没有写时复制），然后**子进程先跑完**，
//! 父进程才从 fork 返回（同一个任务线程里递归地跑），`wait4` 拿到子进程的退出状态。所以 `sh -c "a; b"`、
//! `a && b`、`a | b`（管道的写端先写完，读端再读）都行，但父子进程不能同时跑：子进程等父进程的输入时
//! 读到结束。没有线程（CLONE_THREAD 返回 EAGAIN）、没有信号投递（`rt_sigaction` 只记下来；给自己发信号按
//! 默认动作结束进程）。Pod 里的 pid 从 1 开始（容器的 pid 名字空间）。
//!
//! 资源：整个 Pod 的 CPU 时间按 fuel 算（所有进程加起来）；内存上限对每个进程算（父进程的页加子进程的页）；
//! 输出（标准输出和标准错误都进 Pod 的日志）超过上限杀掉。
use crate::paging::{NX, USER_BASE, USER_TOP, W};
use crate::process::{Process, Trap, HEAP_BASE, STACK_TOP};
use crate::sync::SpinLock;
use ak_agent::{ImageRun, LocalMount, ProcSpec};
use ak_linux::errno::*;
use ak_linux::fs::{self as lfs, Files, Fs, Mount, VStat, V_APPEND, V_CREATE, V_TRUNC};
use ak_linux::memfs::MemFs;
use ak_linux::nr;
use ak_linux::vm::{Vmas, PROT_EXEC, PROT_READ, PROT_WRITE};
use ak_proto::akfs2::{Cred, O_APPEND, O_CREATE, O_TRUNC};
use ak_vm::{Exec, Host, Tool, Value};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

/// 时间片（毫秒），和 syscall.rs 一样
const SLICE_MS: u64 = 10;
const DEFAULT_MEM: u64 = 256 << 20;
/// 内存里最多缓存多少字节的根文件系统归档
pub const CACHE_BYTES: usize = 96 << 20;
/// 容器可写层（内存文件系统里新写的内容）的上限
const WRITABLE_CAP: usize = 64 << 20;
const STACK_SIZE: u64 = 8 << 20;
/// mmap 从这里往下分（栈下面留 16 MiB）
const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE - (16 << 20);
const MMAP_BOTTOM: u64 = HEAP_BASE;
/// fork 最多嵌套几层、一个 Pod 里最多同时有几个进程（祖先都挂着）
const MAX_DEPTH: u32 = 24;
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const SIGCHLD: i32 = 17;

/// 校验过的根文件系统归档：(摘要, 内容)，最近用的在后面
static CACHE: SpinLock<Vec<(String, Arc<Vec<u8>>)>> = SpinLock::new(Vec::new());

fn cached(digest: &str) -> Option<Arc<Vec<u8>>> {
    let mut c = CACHE.lock();
    let i = c.iter().position(|(d, _)| d == digest)?;
    let e = c.remove(i);
    let v = e.1.clone();
    c.push(e);
    Some(v)
}

fn remember(digest: &str, data: Arc<Vec<u8>>) {
    let mut c = CACHE.lock();
    c.retain(|(d, _)| d != digest);
    c.push((digest.to_string(), data));
    while c.iter().map(|(_, d)| d.len()).sum::<usize>() > CACHE_BYTES && c.len() > 1 {
        c.remove(0);
    }
}

/// 缓存里有几个镜像、多少字节（`[oci]` 日志用）
pub fn cache_stats() -> (usize, usize) {
    let c = CACHE.lock();
    (c.len(), c.iter().map(|(_, d)| d.len()).sum())
}

/// 向控制面要归档，校验摘要
fn fetch(img: &ImageRun, host: &mut dyn Host) -> Result<(Arc<Vec<u8>>, bool), String> {
    if let Some(d) = cached(&img.rootfs) {
        return Ok((d, true));
    }
    let mut data: Vec<u8> = Vec::new();
    loop {
        let (total, chunk) = host
            .image(&img.rootfs, data.len() as u64)
            .map_err(|e| format!("fetching the image root filesystem: {e}"))?;
        if total > 512 << 20 {
            return Err("image root filesystem is larger than 512 MiB".into());
        }
        if data.is_empty() {
            data.reserve(total as usize);
        }
        data.extend_from_slice(&chunk);
        if data.len() as u64 >= total || chunk.is_empty() {
            break;
        }
    }
    let got = ak_linux::sha256::digest(&data);
    if got != img.rootfs {
        return Err(format!(
            "image root filesystem digest mismatch: expected {}, got {got} ({} bytes)",
            img.rootfs,
            data.len()
        ));
    }
    let d = Arc::new(data);
    remember(&img.rootfs, d.clone());
    Ok((d, false))
}

// ------------------------------------------------------------------ 进程

struct LProc {
    p: Process,
    vpid: u32,
    ppid: u32,
    vmas: Vmas,
    brk_start: u64,
    brk: u64,
    files: Files,
    exe: String,
    /// 跑完了、还没被 wait 的子进程：(pid, 等待状态)
    zombies: Vec<(u32, i32)>,
    /// 信号处理：0 默认，1 忽略，别的是处理函数的地址（不投递）
    sigs: [u64; 65],
    sigmask: u64,
}

/// Pod 的输入输出和卷（`ak_linux::fs::Host` 的状态）
struct PodIo<'a> {
    out: String,
    overflow: bool,
    max_out: usize,
    stdin: Vec<u8>,
    stdin_eof: bool,
    local: &'a [LocalMount],
    remote: Vec<(String, bool)>,
    cred: Cred,
}

struct Pod<'a> {
    spec: &'a ProcSpec<'a>,
    fs: Fs,
    io: PodIo<'a>,
    next_vpid: u32,
    /// 别的进程（跑完的和挂着的祖先）用掉的 CPU（微秒）
    cpu_acc: u64,
    budget_us: u64,
    limit: u64,
    syscalls: u64,
    next_tick: u64,
    /// 挂着的祖先占的页
    mem_acc: u64,
    nproc: u32,
    /// 最近一个被信号杀掉的进程的说明
    last_kill: Option<String>,
}

/// 结束整个 Pod 的原因：说明和退出码
type Fatal = (String, i32);

/// 系统调用的结果
enum Act {
    Go,
    Exit(i32),
    Signal(i32, String),
    Fatal(String, i32),
    /// fork：子进程用的栈（0 是和父进程一样）、TLS（0 不改）、要写子进程 tid 的地址（父 / 子）
    Fork {
        stack: u64,
        tls: Option<u64>,
        ptid: u64,
        ctid: u64,
    },
}

struct Br<'a, 'b> {
    host: &'a mut dyn Host,
    io: &'a mut PodIo<'b>,
}

fn fs_err(e: &ak_proto::akfs2::FsError) -> i32 {
    e.errno() as i32
}

impl Br<'_, '_> {
    /// 卷编号 → 节点磁盘上的完整路径（hostPath / local）或者 Pod 里的路径（控制面的卷）
    fn local_full(&self, m: usize, rel: &str) -> Option<String> {
        let lm = self.io.local.get(m)?;
        let prefix = lm.prefix.trim_end_matches('/');
        Some(if rel.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}/{rel}")
        })
    }
    fn remote_path(&self, m: usize, rel: &str) -> String {
        let base = &self.io.remote[m - self.io.local.len()].0;
        if rel.is_empty() {
            base.clone()
        } else {
            format!("{}/{rel}", base.trim_end_matches('/'))
        }
    }
    fn tool(&mut self, t: Tool, args: Vec<String>) -> Result<Option<String>, i32> {
        match self
            .host
            .call(t, args.into_iter().map(Value::Str).collect())
        {
            Ok(v) => Ok(v.map(|v| v.to_string())),
            Err(e)
                if e.contains("no such file")
                    || e.contains("not mounted")
                    || e.contains("no volume") =>
            {
                Err(ENOENT)
            }
            Err(e) if e.contains("not a directory") => Err(ENOTDIR),
            Err(e) if e.contains("read-only") => Err(EROFS),
            Err(e) if e.contains("no space") => Err(ENOSPC),
            Err(e) if e.contains("denied") => Err(EPERM),
            Err(_) => Err(EIO),
        }
    }
}

impl lfs::Host for Br<'_, '_> {
    fn vstat(&mut self, m: usize, rel: &str) -> Result<VStat, i32> {
        if let Some(full) = self.local_full(m, rel) {
            let st = crate::vfs::stat(&full, self.io.cred).map_err(|e| fs_err(&e))?;
            return Ok(VStat {
                dir: st.is_dir(),
                size: st.size,
                mode: st.mode & 0o7777,
                uid: st.uid,
                gid: st.gid,
                mtime: st.mtime,
                ino: st.ino as u64 + 0x1_0000_0000,
            });
        }
        // 控制面的卷：文件按整个读出来看大小；读不出来再看是不是目录（列得出东西的才算）
        let p = self.remote_path(m, rel);
        if rel.is_empty() {
            return Ok(VStat {
                dir: true,
                mode: 0o755,
                ..VStat::default()
            });
        }
        match self.tool(Tool::FileGet, vec![p.clone()]) {
            Ok(t) => Ok(VStat {
                size: t.map(|t| t.len() as u64).unwrap_or(0),
                mode: 0o644,
                ..VStat::default()
            }),
            Err(_) => match self.tool(Tool::Files, vec![p]) {
                Ok(Some(l)) if !l.trim().is_empty() => Ok(VStat {
                    dir: true,
                    mode: 0o755,
                    ..VStat::default()
                }),
                _ => Err(ENOENT),
            },
        }
    }
    fn vread(&mut self, m: usize, rel: &str, off: u64, len: usize) -> Result<Vec<u8>, i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::read_at(&full, off, len, self.io.cred).map_err(|e| fs_err(&e));
        }
        let p = self.remote_path(m, rel);
        let t = self.tool(Tool::FileGet, vec![p])?.unwrap_or_default();
        let b = t.as_bytes();
        let s = (off as usize).min(b.len());
        Ok(b[s..(s + len).min(b.len())].to_vec())
    }
    fn vwrite(
        &mut self,
        m: usize,
        rel: &str,
        off: u64,
        data: &[u8],
        flags: u32,
        mode: u32,
    ) -> Result<usize, i32> {
        if let Some(full) = self.local_full(m, rel) {
            let mut f = 0;
            if flags & V_CREATE != 0 || flags & V_TRUNC != 0 || flags & V_APPEND != 0 {
                f |= O_CREATE;
            }
            if flags & V_TRUNC != 0 {
                f |= O_TRUNC;
            }
            if flags & V_APPEND != 0 {
                f |= O_APPEND;
            }
            if f == 0 {
                f = O_CREATE;
            }
            return crate::vfs::write_at(&full, off, data, f, mode & 0o7777, self.io.cred)
                .map_err(|e| fs_err(&e));
        }
        // 控制面的卷只有整文件读写：读出旧内容、改好、整个写回去
        let p = self.remote_path(m, rel);
        let old = if flags & V_TRUNC != 0 {
            Vec::new()
        } else {
            match self.tool(Tool::FileGet, vec![p.clone()]) {
                Ok(t) => t.unwrap_or_default().into_bytes(),
                Err(ENOENT) => Vec::new(),
                Err(e) => return Err(e),
            }
        };
        let mut new = old;
        let off = if flags & V_APPEND != 0 {
            new.len()
        } else {
            off as usize
        };
        if new.len() < off + data.len() {
            new.resize(off + data.len(), 0);
        }
        new[off..off + data.len()].copy_from_slice(data);
        let text = String::from_utf8(new).map_err(|_| EINVAL)?;
        self.tool(Tool::FilePut, vec![p, text])?;
        Ok(data.len())
    }
    fn vlist(&mut self, m: usize, rel: &str) -> Result<Vec<(String, bool)>, i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::readdir(&full, self.io.cred)
                .map(|v| v.into_iter().map(|e| (e.name, e.dir)).collect())
                .map_err(|e| fs_err(&e));
        }
        let p = self.remote_path(m, rel);
        let l = self.tool(Tool::Files, vec![p])?.unwrap_or_default();
        Ok(l.lines()
            .filter(|x| !x.is_empty())
            .map(|x| match x.strip_suffix('/') {
                Some(d) => (d.to_string(), true),
                None => (x.to_string(), false),
            })
            .collect())
    }
    fn vmkdir(&mut self, m: usize, rel: &str, mode: u32) -> Result<(), i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::mkdir(&full, mode, self.io.cred, false).map_err(|e| fs_err(&e));
        }
        // 控制面的卷没有空目录：目录随着里面的文件出现
        Ok(())
    }
    fn vremove(&mut self, m: usize, rel: &str) -> Result<(), i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::remove(&full, self.io.cred).map_err(|e| fs_err(&e));
        }
        let p = self.remote_path(m, rel);
        self.tool(Tool::FileDel, vec![p]).map(|_| ())
    }
    fn vchmod(&mut self, m: usize, rel: &str, mode: u32) -> Result<(), i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::chmod(&full, mode, self.io.cred).map_err(|e| fs_err(&e));
        }
        Ok(())
    }
    fn out(&mut self, _fd: u8, data: &[u8]) -> Result<usize, i32> {
        if self.io.out.len() + data.len() > self.io.max_out {
            self.io.overflow = true;
        }
        self.io.out.push_str(&String::from_utf8_lossy(data));
        Ok(data.len())
    }
    fn stdin(&mut self, max: usize) -> Result<Vec<u8>, i32> {
        if self.io.stdin.is_empty() && !self.io.stdin_eof {
            self.host.flush(&self.io.out);
            match self.host.call(Tool::Stdin, Vec::new()) {
                Ok(Some(v)) => {
                    let s = v.to_string();
                    if s.is_empty() {
                        self.io.stdin_eof = true;
                    }
                    self.io.stdin.extend_from_slice(s.as_bytes());
                }
                Ok(None) => self.io.stdin_eof = true,
                Err(_) => return Err(EINTR),
            }
        }
        let k = self.io.stdin.len().min(max);
        Ok(self.io.stdin.drain(..k).collect())
    }
    fn random(&mut self, buf: &mut [u8]) {
        crate::rng::fill(buf);
    }
    fn now(&self) -> u64 {
        crate::rtc::unix_now()
    }
}

fn prot_flags(prot: u32) -> u64 {
    (if prot & PROT_WRITE != 0 { W } else { 0 }) | (if prot & PROT_EXEC != 0 { 0 } else { NX })
}

impl LProc {
    /// 缺页：地址落在某个区域里、访问方式允许，就补一页清零的内存。超出内存上限返回 Err。
    fn fault_in(&mut self, va: u64, write: bool, exec: bool) -> Result<bool, ()> {
        let page = va & !4095;
        if let Some((_, f)) = self.p.asp.translate(page) {
            return Ok(!(write && f & W == 0) && !(exec && f & NX != 0));
        }
        let Some(v) = self.vmas.find(va) else {
            return Ok(false);
        };
        if v.prot == 0 || (write && v.prot & PROT_WRITE == 0) || (exec && v.prot & PROT_EXEC == 0) {
            return Ok(false);
        }
        if self.p.mem_limit > 0 && self.p.mem_pages() + 1 > self.p.mem_limit {
            return Err(());
        }
        match self.p.asp.map_new(page, prot_flags(v.prot)) {
            Ok(_) => Ok(true),
            Err(_) => Err(()),
        }
    }

    /// 系统调用要访问的用户内存：先把落在区域里、还没分配的页补上
    fn touch(&mut self, va: u64, len: usize, write: bool) -> Result<(), i32> {
        if len == 0 {
            return Ok(());
        }
        let end = va.checked_add(len as u64).ok_or(EFAULT)?;
        if va < USER_BASE || end > USER_TOP {
            return Err(EFAULT);
        }
        let mut a = va & !4095;
        while a < end {
            match self.fault_in(a, write, false) {
                Ok(true) => {}
                Ok(false) => return Err(EFAULT),
                Err(()) => return Err(ENOMEM),
            }
            a += 4096;
        }
        Ok(())
    }

    fn rd(&mut self, va: u64, len: usize) -> Result<Vec<u8>, i32> {
        if len > 16 << 20 {
            return Err(EINVAL);
        }
        self.touch(va, len, false)?;
        self.p.read_user(va, len).ok_or(EFAULT)
    }

    fn wr(&mut self, va: u64, data: &[u8]) -> Result<(), i32> {
        self.touch(va, data.len(), true)?;
        self.p.write_user(va, data).map_err(|_| EFAULT)
    }

    fn u64_at(&mut self, va: u64) -> Result<u64, i32> {
        let b = self.rd(va, 8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    /// C 字符串（最长 4096 字节）
    fn cstr(&mut self, va: u64) -> Result<String, i32> {
        let mut out = Vec::new();
        let mut a = va;
        loop {
            let n = (4096 - (a % 4096)) as usize;
            let chunk = self.rd(a, n)?;
            if let Some(i) = chunk.iter().position(|&c| c == 0) {
                out.extend_from_slice(&chunk[..i]);
                break;
            }
            out.extend_from_slice(&chunk);
            if out.len() > 4096 {
                return Err(ENAMETOOLONG);
            }
            a += n as u64;
        }
        String::from_utf8(out).map_err(|_| EINVAL)
    }

    /// 以 NULL 结尾的字符串指针数组（argv、envp）
    fn strv(&mut self, va: u64) -> Result<Vec<String>, i32> {
        let mut v = Vec::new();
        if va == 0 {
            return Ok(v);
        }
        let mut total = 0;
        for i in 0..4096u64 {
            let p = self.u64_at(va + i * 8)?;
            if p == 0 {
                return Ok(v);
            }
            let s = self.cstr(p)?;
            total += s.len() + 1;
            if total > 128 * 1024 {
                return Err(E2BIG);
            }
            v.push(s);
        }
        Err(E2BIG)
    }

    fn unmap_range(&mut self, s: u64, e: u64) {
        let mut a = s & !4095;
        while a < e {
            self.p.asp.unmap(a);
            a += 4096;
        }
    }
}

// ------------------------------------------------------------------ 装载

/// 装载失败：errno 和给人看的说明
type LoadErr = (i32, String);

struct Loaded {
    p: Process,
    vmas: Vmas,
    brk: u64,
    exe: String,
}

// 新的工具链里 __cpuid 是安全函数，老的要 unsafe
#[allow(unused_unsafe)]
fn hwcap() -> u64 {
    unsafe { core::arch::x86_64::__cpuid(1).edx as u64 }
}

/// 按 PATH 找命令（命令里有 `/` 时原样用）
fn find_cmd(
    pod: &mut Pod,
    host: &mut dyn Host,
    files: &Files,
    cmd: &str,
    env: &[String],
) -> String {
    if cmd.contains('/') || cmd.is_empty() {
        return cmd.to_string();
    }
    let path = env
        .iter()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH)
        .to_string();
    let mut br = Br {
        host,
        io: &mut pod.io,
    };
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let cand = format!("{}/{cmd}", dir.trim_end_matches('/'));
        if let Ok(st) = pod.fs.statat(&mut br, files, lfs::AT_FDCWD, &cand, 0) {
            if st.mode & S_IFMT == S_IFREG && st.mode & 0o111 != 0 {
                return cand;
            }
        }
    }
    cmd.to_string()
}

/// 读程序、装进一个新进程、建栈。`#!` 脚本换成解释器（最多 4 层）。
fn load(
    pod: &mut Pod,
    host: &mut dyn Host,
    files: &Files,
    path: &str,
    mut argv: Vec<String>,
    envp: &[String],
    limit: u64,
) -> Result<Loaded, LoadErr> {
    let mut path = path.to_string();
    let mut data;
    let mut abs;
    let mut depth = 0;
    loop {
        let mut br = Br {
            host,
            io: &mut pod.io,
        };
        let r = pod.fs.read_exec(&mut br, files, &path);
        (abs, data) = r.map_err(|e| {
            (
                e,
                match e {
                    ENOENT => format!("exec {path}: no such file or directory"),
                    EACCES => format!("exec {path}: permission denied"),
                    _ => format!("exec {path}: error {e}"),
                },
            )
        })?;
        if data.starts_with(b"#!") && depth < 4 {
            let line_end = data
                .iter()
                .position(|&c| c == b'\n')
                .unwrap_or(data.len())
                .min(256);
            let line = String::from_utf8_lossy(&data[2..line_end])
                .trim()
                .to_string();
            let (interp, arg) = match line.split_once([' ', '\t']) {
                Some((i, a)) => (i.to_string(), Some(a.trim().to_string())),
                None => (line.clone(), None),
            };
            if interp.is_empty() {
                return Err((ENOEXEC, format!("exec {path}: empty #! line")));
            }
            let mut nv = vec![interp.clone()];
            nv.extend(arg);
            nv.push(path.clone());
            nv.extend(argv.into_iter().skip(1));
            argv = nv;
            path = interp;
            depth += 1;
            continue;
        }
        break;
    }
    let mut p = Process::blank(limit).ok_or((ENOMEM, "exec: out of memory".to_string()))?;
    let img = crate::elf::load_linux(&data, &mut p.asp).map_err(|e| {
        (
            if e.contains("out of memory") {
                ENOMEM
            } else {
                ENOEXEC
            },
            format!("exec {abs}: {e}"),
        )
    })?;
    drop(data);
    let mut vmas = Vmas::new();
    for (s, e, prot) in &img.segs {
        vmas.insert(*s, *e, *prot);
    }
    vmas.insert(STACK_TOP - STACK_SIZE, STACK_TOP, PROT_READ | PROT_WRITE);
    // 栈：字符串、16 字节随机数、平台名，然后 argc / argv / envp / auxv
    let platform = "x86_64";
    let strings: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum::<usize>()
        + abs.len()
        + 1
        + platform.len()
        + 1
        + 16;
    if strings > 256 * 1024 {
        return Err((
            E2BIG,
            "exec: arguments and environment are too large".into(),
        ));
    }
    let auxc = 18;
    let words = 1 + argv.len() + 1 + envp.len() + 1 + auxc * 2;
    let need = strings + words * 8 + 64;
    let pages = (need as u64).div_ceil(4096) + 1;
    for i in 0..pages {
        p.asp
            .map_new(STACK_TOP - (i + 1) * 4096, W | NX)
            .map_err(|_| (ENOMEM, "exec: out of memory building the stack".to_string()))?;
    }
    let over = |p: &Process| p.mem_limit > 0 && p.mem_pages() > p.mem_limit;
    if over(&p) {
        return Err((
            ENOMEM,
            format!(
                "memory limit exceeded (OOMKilled): the program needs more than {} KiB to start",
                limit >> 10
            ),
        ));
    }
    let mut sp = STACK_TOP;
    let put = |p: &mut Process, b: &[u8], sp: &mut u64| -> u64 {
        *sp -= b.len() as u64;
        let _ = p.write_user(*sp, b);
        *sp
    };
    let z = |s: &str| {
        let mut b = Vec::from(s.as_bytes());
        b.push(0);
        b
    };
    let execfn = put(&mut p, &z(&abs), &mut sp);
    let plat = put(&mut p, &z(platform), &mut sp);
    let mut rnd = [0u8; 16];
    crate::rng::fill(&mut rnd);
    let random = put(&mut p, &rnd, &mut sp);
    let av: Vec<u64> = argv.iter().map(|a| put(&mut p, &z(a), &mut sp)).collect();
    let ev: Vec<u64> = envp.iter().map(|e| put(&mut p, &z(e), &mut sp)).collect();
    sp &= !15;
    let (uid, gid) = (pod.fs.uid as u64, pod.fs.gid as u64);
    let aux: [(u64, u64); 18] = [
        (3, img.phdr),
        (4, img.phent),
        (5, img.phnum),
        (6, 4096),
        (7, 0),
        (8, 0),
        (9, img.entry),
        (11, uid),
        (12, uid),
        (13, gid),
        (14, gid),
        (15, plat),
        (16, hwcap()),
        (17, 100),
        (23, 0),
        (25, random),
        (26, 0),
        (31, execfn),
    ];
    let mut w: Vec<u64> = Vec::with_capacity(words);
    w.push(av.len() as u64);
    w.extend(&av);
    w.push(0);
    w.extend(&ev);
    w.push(0);
    for (k, v) in aux {
        w.push(k);
        w.push(v);
    }
    w.extend([0, 0]);
    sp -= w.len() as u64 * 8;
    sp &= !15;
    let bytes: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    p.write_user(sp, &bytes)
        .map_err(|_| (EFAULT, "exec: could not build the stack".to_string()))?;
    let _ = img.base;
    p.ctx.rip = img.entry;
    p.ctx.rsp = sp;
    p.ctx.rflags = 0x202;
    p.uid = pod.fs.uid;
    p.gid = pod.fs.gid;
    Ok(Loaded {
        p,
        vmas,
        brk: img.brk,
        exe: abs,
    })
}

// ------------------------------------------------------------------ 运行

/// 跑一个镜像容器（ProcessRuntime::run 在 `spec.image` 有值时调过来）
pub fn run(spec: &ProcSpec, img: &ImageRun, host: &mut dyn Host) -> Result<Exec, String> {
    let t0 = crate::clock::millis();
    let (archive, hit) = match fetch(img, host) {
        Ok(a) => a,
        Err(e) => return Ok(done(String::new(), Err(e), 0, 128)),
    };
    let mem = match MemFs::from_archive(&archive, WRITABLE_CAP) {
        Ok(m) => m,
        Err(e) => return Ok(done(String::new(), Err(format!("image: {e}")), 0, 128)),
    };
    drop(archive);
    let (nf, nd) = mem.counts();
    let (cn, cb) = cache_stats();
    crate::println!(
        "[oci] {}: root filesystem {} ({} KiB, {nf} files, {nd} dirs, {} in {} ms; cache {cn} image(s), {} KiB)",
        img.image,
        &img.rootfs[..img.rootfs.len().min(19)],
        img.size >> 10,
        if hit { "cached" } else { "fetched and verified" },
        crate::clock::millis() - t0,
        cb >> 10
    );
    let mut mounts = Vec::new();
    for (i, m) in spec.mounts.iter().enumerate() {
        mounts.push(Mount {
            path: m.path.clone(),
            id: i,
            ro: m.read_only,
        });
    }
    for (i, (path, ro)) in img.remote.iter().enumerate() {
        // 同一路径节点磁盘上也有的（不会发生）以磁盘上的为准
        if spec.mounts.iter().any(|m| &m.path == path) {
            continue;
        }
        mounts.push(Mount {
            path: path.clone(),
            id: spec.mounts.len() + i,
            ro: *ro,
        });
    }
    let fs = Fs::new(mem, mounts, spec.uid, spec.gid);
    let limit = if spec.mem > 0 {
        spec.mem as u64
    } else {
        DEFAULT_MEM.min(crate::mm::free_bytes() / 2)
    };
    let mut pod = Pod {
        spec,
        fs,
        io: PodIo {
            out: String::new(),
            overflow: false,
            max_out: spec.max_out,
            stdin: Vec::new(),
            stdin_eof: false,
            local: spec.mounts,
            remote: img.remote.clone(),
            cred: Cred {
                uid: spec.uid,
                gid: spec.gid,
            },
        },
        next_vpid: 2,
        cpu_acc: 0,
        budget_us: spec.fuel.saturating_mul(10),
        limit,
        syscalls: 0,
        next_tick: 0,
        mem_acc: 0,
        nproc: 1,
        last_kill: None,
    };
    let envp: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut files = Files::stdio();
    // 工作目录：镜像里没有就建（和 Docker 的 WORKDIR 一样）
    {
        let mut br = Br {
            host,
            io: &mut pod.io,
        };
        let cwd = img.cwd.clone();
        if pod.fs.chdir(&mut br, &mut files, &cwd).is_err() {
            let mut acc = String::new();
            for c in cwd.split('/').filter(|c| !c.is_empty()) {
                acc.push('/');
                acc.push_str(c);
                let _ = pod.fs.mkdirat(&mut br, &files, lfs::AT_FDCWD, &acc, 0o755);
            }
            let _ = pod.fs.chdir(&mut br, &mut files, &cwd);
        }
    }
    crate::virtio_rng::reseed();
    let argv0 = spec.argv.first().cloned().unwrap_or_default();
    let path = find_cmd(&mut pod, host, &files, &argv0, &envp);
    let l = match load(
        &mut pod,
        host,
        &files,
        &path,
        spec.argv.clone(),
        &envp,
        limit,
    ) {
        Ok(l) => l,
        Err((e, msg)) => {
            let code = match e {
                ENOENT => 127,
                ENOMEM if msg.contains("OOMKilled") => 137,
                _ => 126,
            };
            return Ok(done(String::new(), Err(msg), 0, code));
        }
    };
    let mut lp = LProc {
        p: l.p,
        vpid: 1,
        ppid: 0,
        vmas: l.vmas,
        brk_start: l.brk,
        brk: l.brk,
        files,
        exe: l.exe,
        zombies: Vec::new(),
        sigs: [0; 65],
        sigmask: 0,
    };
    crate::println!(
        "[proc] pid {} {} started as pid 1 of {} (linux abi, uid {}, {} KiB mapped, limits: {} ms cpu, {} KiB memory)",
        lp.p.pid,
        lp.exe,
        img.image,
        spec.uid,
        lp.p.mem_pages() * 4,
        spec.fuel / 100,
        limit >> 10
    );
    let kpid = lp.p.pid;
    let r = run_proc(&mut pod, &mut lp, host, 0);
    let cpu = pod.cpu_acc + lp.p.cpu_us();
    let pages = lp.p.mem_pages();
    drop(lp);
    let (result, code) = match r {
        Ok(st) if st & 0x7f == 0 => {
            let c = (st >> 8) & 0xff;
            (
                if c == 0 {
                    Ok(())
                } else {
                    Err(format!("process exited with code {c}"))
                },
                c,
            )
        }
        Ok(sig) => (
            Err(pod
                .last_kill
                .take()
                .unwrap_or_else(|| format!("process killed by signal {sig}"))),
            128 + sig,
        ),
        Err((m, c)) => (Err(m), c),
    };
    crate::println!(
        "[proc] pid {kpid} exited with code {code} ({} ms cpu, {} KiB at exit, {} syscalls){}",
        cpu / 1000,
        pages * 4,
        pod.syscalls,
        match &result {
            Err(e) if code > 128 => format!(": {e}"),
            _ => String::new(),
        }
    );
    host.flush(&pod.io.out);
    Ok(done(pod.io.out, result, cpu / 10, code))
}

fn done(out: String, result: Result<(), String>, fuel: u64, code: i32) -> Exec {
    Exec {
        result,
        out,
        fuel_used: fuel,
        stack: vec![Value::Int(code as i64)],
    }
}

/// 跑一个进程直到它结束：返回 Linux 的等待状态（`code << 8`，或者信号号）；整个 Pod 要停时返回 Err
fn run_proc(pod: &mut Pod, lp: &mut LProc, host: &mut dyn Host, depth: u32) -> Result<i32, Fatal> {
    loop {
        if let Some(why) = host.cancelled() {
            return Err((why, 143));
        }
        if let Some(rt) = pod.spec.rt {
            rt.unlock();
        }
        let trap = lp.p.enter(SLICE_MS);
        if trap == Trap::Preempt {
            crate::sched::preempt_point();
        }
        if let Some(rt) = pod.spec.rt {
            rt.lock();
        }
        let used = pod.cpu_acc + lp.p.cpu_us();
        if used > pod.budget_us {
            return Err((
                format!(
                    "CPU time limit exceeded: used {} ms of {} ms (process killed)",
                    used / 1000,
                    pod.budget_us / 1000
                ),
                152,
            ));
        }
        match trap {
            Trap::Preempt => {
                let now = crate::clock::millis();
                if now >= pod.next_tick {
                    pod.next_tick = now + SLICE_MS;
                    host.flush(&pod.io.out);
                    host.tick();
                }
            }
            Trap::Syscall => {
                pod.syscalls += 1;
                if pod.syscalls % 256 == 0 {
                    host.tick();
                }
                match syscall(pod, lp, host) {
                    Act::Go => {}
                    Act::Exit(c) => return Ok((c & 0xff) << 8),
                    Act::Signal(sig, msg) => {
                        pod.last_kill = Some(msg);
                        return Ok(sig);
                    }
                    Act::Fatal(m, c) => return Err((m, c)),
                    Act::Fork {
                        stack,
                        tls,
                        ptid,
                        ctid,
                    } => {
                        let r = fork(pod, lp, host, depth, stack, tls, ptid, ctid)?;
                        lp.p.ctx.rax = r as u64;
                    }
                }
                if pod.io.overflow {
                    return Err(("output limit exceeded (process killed)".into(), 153));
                }
            }
            Trap::Fault {
                vector: 14,
                error,
                cr2,
                ..
            } => match lp.fault_in(cr2, error & 2 != 0, error & 16 != 0) {
                Ok(true) => {}
                Ok(false) => {
                    let (what, sig) = crate::syscall::describe_fault(14, error, cr2);
                    pod.last_kill = Some(format!(
                        "process {} killed: {what} at rip={:#x}",
                        lp.vpid, lp.p.ctx.rip
                    ));
                    return Ok(sig);
                }
                Err(()) => {
                    return Err((
                        format!(
                            "memory limit exceeded (OOMKilled): limit {} KiB",
                            pod.limit >> 10
                        ),
                        137,
                    ))
                }
            },
            Trap::Fault {
                vector,
                error,
                cr2,
                rip,
            } => {
                let (what, sig) = crate::syscall::describe_fault(vector, error, cr2);
                pod.last_kill = Some(format!(
                    "process {} killed: {what} at rip={rip:#x}",
                    lp.vpid
                ));
                return Ok(sig);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fork(
    pod: &mut Pod,
    lp: &mut LProc,
    host: &mut dyn Host,
    depth: u32,
    stack: u64,
    tls: Option<u64>,
    ptid: u64,
    ctid: u64,
) -> Result<i64, Fatal> {
    if depth + 1 >= MAX_DEPTH {
        return Ok(-(EAGAIN as i64));
    }
    // 子进程的内存上限：Pod 的上限减去挂着的祖先（和父进程自己）占的
    let held = pod.mem_acc + lp.p.mem_pages();
    let left = (pod.limit / 4096).saturating_sub(held);
    if left < 16 || lp.p.mem_pages() > left {
        return Ok(-(ENOMEM as i64));
    }
    let Some(mut cp) = lp.p.fork_copy(left * 4096) else {
        return Ok(-(ENOMEM as i64));
    };
    cp.ctx.rax = 0;
    if stack != 0 {
        cp.ctx.rsp = stack;
    }
    if let Some(t) = tls {
        cp.fs_base = t;
    }
    let vpid = pod.next_vpid;
    pod.next_vpid += 1;
    let mut child = LProc {
        p: cp,
        vpid,
        ppid: lp.vpid,
        vmas: lp.vmas.clone(),
        brk_start: lp.brk_start,
        brk: lp.brk,
        files: lp.files.clone(),
        exe: lp.exe.clone(),
        zombies: Vec::new(),
        sigs: lp.sigs,
        sigmask: lp.sigmask,
    };
    if ctid != 0 {
        let _ = child.wr(ctid, &vpid.to_le_bytes());
    }
    if ptid != 0 {
        let _ = lp.wr(ptid, &vpid.to_le_bytes());
    }
    let parent_cpu = lp.p.cpu_us();
    let parent_pages = lp.p.mem_pages();
    pod.cpu_acc += parent_cpu;
    pod.mem_acc += parent_pages;
    pod.nproc += 1;
    let r = run_proc(pod, &mut child, host, depth + 1);
    pod.nproc -= 1;
    pod.mem_acc -= parent_pages;
    pod.cpu_acc = pod.cpu_acc - parent_cpu + child.p.cpu_us();
    let st = r?;
    if st & 0x7f != 0 {
        // 被信号杀掉的子进程：说明进日志（shell 也会打印，但不是所有父进程都会）
        if let Some(m) = pod.last_kill.take() {
            pod.io.out.push_str(&format!("[pid {vpid}] {m}\n"));
        }
    }
    drop(child);
    lp.zombies.push((vpid, st));
    Ok(vpid as i64)
}

/// 睡 `ms` 毫秒（放开大锁，照常心跳、能被 CANCEL）
fn sleep(pod: &mut Pod, host: &mut dyn Host, ms: u64) -> Result<(), Fatal> {
    host.flush(&pod.io.out);
    let until = crate::clock::millis() + ms.min(86_400_000);
    loop {
        host.tick();
        if let Some(why) = host.cancelled() {
            return Err((why, 143));
        }
        let now = crate::clock::millis();
        if now >= until {
            return Ok(());
        }
        match pod.spec.rt {
            Some(rt) => {
                rt.unlock();
                crate::sched::sleep_ms((until - now).min(50));
                rt.lock();
            }
            None => {
                for _ in 0..1000 {
                    core::hint::spin_loop();
                }
            }
        }
    }
}

/// 现在的时间：(秒, 纳秒)。实时时钟 = 开机时读的 RTC + 单调时钟
fn clock(id: u64, lp: &LProc) -> Option<(u64, u64)> {
    let tpm = crate::clock::tsc_per_ms().max(1);
    let tsc = crate::clock::rdtsc();
    let mono_ns = tsc / tpm * 1_000_000 + (tsc % tpm) * 1_000_000 / tpm;
    match id {
        // REALTIME、REALTIME_COARSE
        0 | 5 => {
            let ms = crate::clock::millis();
            let wall = crate::rtc::unix_now();
            Some((wall, (ms % 1000) * 1_000_000))
        }
        // MONOTONIC、MONOTONIC_RAW、MONOTONIC_COARSE、BOOTTIME
        1 | 4 | 6 | 7 => Some((mono_ns / 1_000_000_000, mono_ns % 1_000_000_000)),
        // PROCESS_CPUTIME_ID、THREAD_CPUTIME_ID
        2 | 3 => {
            let us = lp.p.cpu_us();
            Some((us / 1_000_000, (us % 1_000_000) * 1000))
        }
        _ => None,
    }
}

fn ts(s: u64, ns: u64) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&s.to_le_bytes());
    b[8..].copy_from_slice(&ns.to_le_bytes());
    b
}

/// timespec → 毫秒
fn ts_ms(lp: &mut LProc, va: u64) -> Result<u64, i32> {
    let b = lp.rd(va, 16)?;
    let s = i64::from_le_bytes(b[..8].try_into().unwrap());
    let ns = i64::from_le_bytes(b[8..].try_into().unwrap());
    if s < 0 || !(0..1_000_000_000).contains(&ns) {
        return Err(EINVAL);
    }
    Ok((s as u64).saturating_mul(1000) + (ns as u64).div_ceil(1_000_000))
}

fn rlimit(res: u64) -> (u64, u64) {
    match res {
        // RLIMIT_STACK
        3 => (STACK_SIZE, u64::MAX),
        // RLIMIT_NOFILE
        7 => (lfs::MAX_FDS as u64, lfs::MAX_FDS as u64),
        // RLIMIT_NPROC
        6 => (MAX_DEPTH as u64, MAX_DEPTH as u64),
        _ => (u64::MAX, u64::MAX),
    }
}

/// 给自己发信号：忽略的和默认忽略的不管，其余按默认动作结束进程（处理函数不会被调用）
fn self_signal(lp: &LProc, sig: u64) -> Act {
    let sig = sig as usize;
    if sig == 0 || sig > 64 {
        return Act::Go;
    }
    // SIGCHLD、SIGCONT、SIGURG、SIGWINCH 默认忽略
    if lp.sigs[sig] == 1 || matches!(sig, 17 | 18 | 23 | 28) {
        return Act::Go;
    }
    Act::Signal(
        sig as i32,
        format!("process {} killed by signal {sig}", lp.vpid),
    )
}

fn syscall(pod: &mut Pod, lp: &mut LProc, host: &mut dyn Host) -> Act {
    let c = &lp.p.ctx;
    let (n, a, b, d, e, f, g) = (c.rax, c.rdi, c.rsi, c.rdx, c.r10, c.r8, c.r9);
    let r = match sys(pod, lp, host, n, [a, b, d, e, f, g]) {
        Ok(Ok(v)) => v,
        Ok(Err(errno)) => -(errno as i64),
        Err(act) => return act,
    };
    lp.p.ctx.rax = r as u64;
    Act::Go
}

/// 系统调用：Ok(Ok(返回值))、Ok(Err(errno))，或者 Err(要运行时做的事：退出、fork……)
fn sys(
    pod: &mut Pod,
    lp: &mut LProc,
    host: &mut dyn Host,
    n: u64,
    x: [u64; 6],
) -> Result<Result<i64, i32>, Act> {
    let [a, b, d, e, f, _g] = x;
    let fd = a as i32;
    macro_rules! br {
        () => {
            &mut Br {
                host: &mut *host,
                io: &mut pod.io,
            }
        };
    }
    macro_rules! tryr {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(err) => return Ok(Err(err)),
            }
        };
    }
    let v: i64 = match n {
        nr::READ | nr::PREAD64 => {
            let at = (n == nr::PREAD64).then_some(e);
            if n == nr::READ && fd == 0 {
                host.flush(&pod.io.out);
            }
            let data = tryr!(pod.fs.read(br!(), &lp.files, fd, d as usize, at));
            tryr!(lp.wr(b, &data));
            data.len() as i64
        }
        nr::WRITE | nr::PWRITE64 => {
            let at = (n == nr::PWRITE64).then_some(e);
            let data = tryr!(lp.rd(b, (d as usize).min(1 << 20)));
            let r = pod.fs.write(br!(), &lp.files, fd, &data, at);
            if r == Err(EPIPE) {
                // 读端都关了：和 Linux 一样，没忽略 SIGPIPE 时进程被它结束
                if lp.sigs[13] == 0 {
                    return Err(Act::Signal(
                        13,
                        format!("process {} killed by SIGPIPE", lp.vpid),
                    ));
                }
            }
            tryr!(r) as i64
        }
        nr::READV | nr::WRITEV => {
            if d > 1024 {
                return Ok(Err(EINVAL));
            }
            let iov = tryr!(lp.rd(b, d as usize * 16));
            let mut total = 0i64;
            for i in 0..d as usize {
                let base = u64::from_le_bytes(iov[i * 16..i * 16 + 8].try_into().unwrap());
                let len =
                    u64::from_le_bytes(iov[i * 16 + 8..i * 16 + 16].try_into().unwrap()) as usize;
                if len == 0 {
                    continue;
                }
                if n == nr::WRITEV {
                    let data = tryr!(lp.rd(base, len.min(1 << 20)));
                    match pod.fs.write(br!(), &lp.files, fd, &data, None) {
                        Ok(k) => total += k as i64,
                        Err(EPIPE) if lp.sigs[13] == 0 => {
                            return Err(Act::Signal(
                                13,
                                format!("process {} killed by SIGPIPE", lp.vpid),
                            ))
                        }
                        Err(err) if total == 0 => return Ok(Err(err)),
                        Err(_) => break,
                    }
                } else {
                    if fd == 0 {
                        host.flush(&pod.io.out);
                    }
                    let data = match pod.fs.read(br!(), &lp.files, fd, len, None) {
                        Ok(x) => x,
                        Err(err) if total == 0 => return Ok(Err(err)),
                        Err(_) => break,
                    };
                    tryr!(lp.wr(base, &data));
                    total += data.len() as i64;
                    if data.len() < len {
                        break;
                    }
                }
            }
            total
        }
        nr::OPEN | nr::CREAT | nr::OPENAT => {
            let (dirfd, p, flags, mode) = match n {
                nr::OPEN => (lfs::AT_FDCWD, a, b as u32, d as u32),
                nr::CREAT => (
                    lfs::AT_FDCWD,
                    a,
                    lfs::O_CREAT | lfs::O_WRONLY | lfs::O_TRUNC,
                    b as u32,
                ),
                _ => (a as i32, b, d as u32, e as u32),
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod
                .fs
                .openat(br!(), &mut lp.files, dirfd, &path, flags, mode)) as i64
        }
        nr::CLOSE => {
            tryr!(lp.files.close(fd));
            0
        }
        nr::STAT | nr::LSTAT | nr::FSTAT | nr::NEWFSTATAT => {
            let st = match n {
                nr::FSTAT => tryr!(pod.fs.fstat(br!(), &lp.files, fd)),
                nr::NEWFSTATAT => {
                    let path = tryr!(lp.cstr(b));
                    tryr!(pod.fs.statat(br!(), &lp.files, a as i32, &path, e as u32))
                }
                _ => {
                    let path = tryr!(lp.cstr(a));
                    let fl = if n == nr::LSTAT {
                        lfs::AT_SYMLINK_NOFOLLOW
                    } else {
                        0
                    };
                    tryr!(pod.fs.statat(br!(), &lp.files, lfs::AT_FDCWD, &path, fl))
                }
            };
            let out = if n == nr::NEWFSTATAT { d } else { b };
            tryr!(lp.wr(out, &st.to_stat()));
            0
        }
        nr::STATX => {
            let path = tryr!(lp.cstr(b));
            let st = tryr!(pod.fs.statat(br!(), &lp.files, a as i32, &path, d as u32));
            tryr!(lp.wr(f, &st.to_statx()));
            0
        }
        nr::LSEEK => tryr!(pod.fs.lseek(br!(), &lp.files, fd, b as i64, d as u32)) as i64,
        nr::GETDENTS64 => {
            let data = tryr!(pod
                .fs
                .getdents64(br!(), &lp.files, fd, (d as usize).min(1 << 20)));
            tryr!(lp.wr(b, &data));
            data.len() as i64
        }
        nr::IOCTL => {
            tryr!(lp.files.get(fd));
            match b {
                // FIONBIO
                0x5421 => 0,
                // FIOCLEX / FIONCLEX
                0x5451 | 0x5450 => {
                    if let Some(Some(x)) = lp.files.fds.get_mut(fd as usize) {
                        x.cloexec = b == 0x5451;
                    }
                    0
                }
                // TCGETS、TIOCGWINSZ、TIOCGPGRP……：标准输入输出不是终端
                _ => return Ok(Err(ENOTTY)),
            }
        }
        nr::FCNTL => {
            let file = tryr!(lp.files.get(fd));
            match b {
                // F_DUPFD / F_DUPFD_CLOEXEC
                0 | 1030 => tryr!(lp.files.install(file, b == 1030, d as usize)) as i64,
                // F_GETFD
                1 => lp.files.fds[fd as usize]
                    .as_ref()
                    .map(|x| x.cloexec as i64)
                    .unwrap_or(0),
                // F_SETFD
                2 => {
                    if let Some(Some(x)) = lp.files.fds.get_mut(fd as usize) {
                        x.cloexec = d & 1 != 0;
                    }
                    0
                }
                // F_GETFL
                3 => file.borrow().flags as i64,
                // F_SETFL：只有 O_APPEND、O_NONBLOCK 能改
                4 => {
                    let mut fl = file.borrow_mut();
                    let keep = fl.flags & !(lfs::O_APPEND | lfs::O_NONBLOCK);
                    fl.flags = keep | (d as u32 & (lfs::O_APPEND | lfs::O_NONBLOCK));
                    0
                }
                // F_GETLK / F_SETLK / F_SETLKW：一个 Pod 里同时只有一个进程在跑，锁总能拿到
                5..=7 | 36..=38 => 0,
                // F_GETPIPE_SZ
                1032 => 65536,
                _ => return Ok(Err(EINVAL)),
            }
        }
        nr::DUP => {
            let file = tryr!(lp.files.get(fd));
            tryr!(lp.files.install(file, false, 0)) as i64
        }
        nr::DUP2 | nr::DUP3 => {
            if n == nr::DUP3 && a == b {
                return Ok(Err(EINVAL));
            }
            if n == nr::DUP2 && a == b {
                tryr!(lp.files.get(fd));
                return Ok(Ok(b as i64));
            }
            tryr!(lp.files.dup2(fd, b as i32, d as u32 & lfs::O_CLOEXEC != 0)) as i64
        }
        nr::PIPE | nr::PIPE2 => {
            let (r, w) = tryr!(pod
                .fs
                .pipe(&mut lp.files, if n == nr::PIPE2 { b as u32 } else { 0 }));
            let mut buf = [0u8; 8];
            buf[..4].copy_from_slice(&r.to_le_bytes());
            buf[4..].copy_from_slice(&w.to_le_bytes());
            if let Err(err) = lp.wr(a, &buf) {
                let _ = lp.files.close(r);
                let _ = lp.files.close(w);
                return Ok(Err(err));
            }
            0
        }
        nr::POLL | nr::PPOLL => {
            // 一个 Pod 里只有一个进程在跑，没有什么可等的：有效的描述符都算就绪
            if b > 1024 {
                return Ok(Err(EINVAL));
            }
            let mut buf = tryr!(lp.rd(a, b as usize * 8));
            let mut ready = 0;
            for i in 0..b as usize {
                let pfd = i32::from_le_bytes(buf[i * 8..i * 8 + 4].try_into().unwrap());
                let ev = u16::from_le_bytes(buf[i * 8 + 4..i * 8 + 6].try_into().unwrap());
                let rev: u16 = if pfd < 0 {
                    0
                } else if lp.files.get(pfd).is_err() {
                    0x20 // POLLNVAL
                } else {
                    ev & (0x1 | 0x4) // POLLIN | POLLOUT
                };
                buf[i * 8 + 6..i * 8 + 8].copy_from_slice(&rev.to_le_bytes());
                if rev != 0 {
                    ready += 1;
                }
            }
            tryr!(lp.wr(a, &buf));
            ready
        }
        nr::SELECT | nr::PSELECT6 => {
            // 集合原样留着（都算就绪），返回置位的个数
            let nfds = (a as usize).min(1024);
            let words = nfds.div_ceil(64);
            let mut count = 0;
            for set in [b, d, e] {
                if set != 0 && words > 0 {
                    let bytes = tryr!(lp.rd(set, words * 8));
                    count += bytes.iter().map(|x| x.count_ones() as i64).sum::<i64>();
                }
            }
            count
        }
        nr::MMAP => tryr!(mmap(pod, lp, host, x)),
        nr::MUNMAP => {
            if a % 4096 != 0 || b == 0 {
                return Ok(Err(EINVAL));
            }
            let end = a.saturating_add(b.div_ceil(4096) * 4096).min(USER_TOP);
            for (s, e) in lp.vmas.remove(a, end) {
                lp.unmap_range(s, e);
            }
            0
        }
        nr::MPROTECT => {
            if a % 4096 != 0 {
                return Ok(Err(EINVAL));
            }
            // mprotect(addr, len, prot)
            let prot = d as u32 & 7;
            if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
                return Ok(Err(EACCES));
            }
            let end = a.saturating_add(b.div_ceil(4096) * 4096);
            if !lp.vmas.protect(a, end, prot) {
                return Ok(Err(ENOMEM));
            }
            let mut va = a;
            while va < end {
                lp.p.asp.set_flags(va, prot_flags(prot));
                va += 4096;
            }
            0
        }
        nr::BRK => {
            let want = a;
            if want <= lp.brk_start {
                return Ok(Ok(lp.brk as i64));
            }
            let new_top = want.div_ceil(4096) * 4096;
            let old_top = lp.brk.div_ceil(4096) * 4096;
            if new_top > old_top {
                if new_top >= MMAP_BOTTOM
                    || lp
                        .vmas
                        .iter()
                        .any(|v| v.start < new_top && old_top < v.end && v.start >= old_top)
                {
                    return Ok(Ok(lp.brk as i64));
                }
                let start = lp.brk_start.div_ceil(4096) * 4096;
                lp.vmas.insert(start, new_top, PROT_READ | PROT_WRITE);
            } else if new_top < old_top {
                for (s, e) in lp.vmas.remove(new_top, old_top) {
                    lp.unmap_range(s, e);
                }
            }
            lp.brk = want;
            want as i64
        }
        nr::MADVISE => 0,
        nr::MREMAP => return Ok(Err(ENOMEM)),
        nr::RT_SIGACTION => {
            let sig = a as usize;
            if sig == 0 || sig > 64 || sig == 9 || sig == 19 {
                return Ok(Err(EINVAL));
            }
            if d != 0 {
                // struct sigaction：handler、flags、restorer、mask
                let mut old = [0u8; 32];
                old[..8].copy_from_slice(&lp.sigs[sig].to_le_bytes());
                tryr!(lp.wr(d, &old));
            }
            if b != 0 {
                lp.sigs[sig] = tryr!(lp.u64_at(b));
            }
            0
        }
        nr::RT_SIGPROCMASK => {
            if d != 0 {
                tryr!(lp.wr(d, &lp.sigmask.to_le_bytes()));
            }
            if b != 0 {
                let set = tryr!(lp.u64_at(b));
                lp.sigmask = match a {
                    0 => lp.sigmask | set,
                    1 => lp.sigmask & !set,
                    2 => set,
                    _ => return Ok(Err(EINVAL)),
                };
            }
            0
        }
        nr::SIGALTSTACK => {
            if b != 0 {
                // stack_t：ss_sp、ss_flags（SS_DISABLE）、ss_size
                let mut old = [0u8; 24];
                old[8..12].copy_from_slice(&2u32.to_le_bytes());
                tryr!(lp.wr(b, &old));
            }
            0
        }
        nr::RT_SIGRETURN => return Ok(Err(ENOSYS)),
        nr::SCHED_YIELD => {
            host.flush(&pod.io.out);
            host.tick();
            if let Some(rt) = pod.spec.rt {
                rt.unlock();
                crate::sched::yield_now();
                rt.lock();
            }
            0
        }
        nr::NANOSLEEP | nr::CLOCK_NANOSLEEP => {
            let (req, rem, abs) = if n == nr::NANOSLEEP {
                (a, b, false)
            } else {
                (d, e, b & 1 != 0)
            };
            let mut ms = tryr!(ts_ms(lp, req));
            if abs {
                let (s, ns) =
                    clock(if n == nr::CLOCK_NANOSLEEP { a } else { 1 }, lp).unwrap_or((0, 0));
                ms = ms.saturating_sub(s * 1000 + ns / 1_000_000);
            }
            if let Err(x) = sleep(pod, host, ms) {
                return Err(Act::Fatal(x.0, x.1));
            }
            if rem != 0 {
                let _ = lp.wr(rem, &[0u8; 16]);
            }
            0
        }
        nr::GETPID | nr::GETTID => lp.vpid as i64,
        nr::GETPPID => lp.ppid as i64,
        nr::GETUID | nr::GETEUID => pod.fs.uid as i64,
        nr::GETGID | nr::GETEGID => pod.fs.gid as i64,
        nr::SETUID | nr::SETGID => {
            if pod.fs.uid != 0 && a as u32 != pod.fs.uid {
                return Ok(Err(EPERM));
            }
            if n == nr::SETUID {
                pod.fs.uid = a as u32;
                pod.io.cred.uid = a as u32;
            } else {
                pod.fs.gid = a as u32;
                pod.io.cred.gid = a as u32;
            }
            0
        }
        nr::GETGROUPS => 0,
        nr::SETPGID => 0,
        nr::GETPGRP | nr::GETPGID | nr::GETSID => 1,
        nr::SETSID => lp.vpid as i64,
        nr::UMASK => {
            let old = lp.files.umask;
            lp.files.umask = a as u32 & 0o777;
            old as i64
        }
        nr::UNAME => {
            let mut u = [0u8; 65 * 6];
            let host_name = pod
                .spec
                .env
                .get("HOSTNAME")
                .or_else(|| pod.spec.env.get("POD_NAME"))
                .cloned()
                .unwrap_or_else(|| "agent-kernel".into());
            for (i, s) in [
                "Linux",
                host_name.as_str(),
                "6.1.0-agent-kernel",
                "#1 SMP agent-kernel",
                "x86_64",
                "(none)",
            ]
            .iter()
            .enumerate()
            {
                let k = s.len().min(64);
                u[i * 65..i * 65 + k].copy_from_slice(&s.as_bytes()[..k]);
            }
            tryr!(lp.wr(a, &u));
            0
        }
        nr::ARCH_PRCTL => match a {
            // ARCH_SET_FS
            0x1002 => {
                if b >= USER_TOP {
                    return Ok(Err(EPERM));
                }
                lp.p.fs_base = b;
                0
            }
            // ARCH_GET_FS
            0x1003 => {
                tryr!(lp.wr(b, &lp.p.fs_base.to_le_bytes()));
                0
            }
            _ => return Ok(Err(EINVAL)),
        },
        nr::SET_TID_ADDRESS => lp.vpid as i64,
        nr::SET_ROBUST_LIST => 0,
        nr::RSEQ => return Ok(Err(ENOSYS)),
        nr::FUTEX => {
            match b & 0x7f {
                // FUTEX_WAIT / FUTEX_WAIT_BITSET：只有一个线程，值对得上就永远等不到人叫醒
                0 | 9 => {
                    let cur = tryr!(lp.rd(a, 4));
                    if u32::from_le_bytes(cur.try_into().unwrap()) != d as u32 {
                        return Ok(Err(EAGAIN));
                    }
                    return Ok(Err(110)); // ETIMEDOUT
                }
                // FUTEX_WAKE 等：没有别的线程
                _ => 0,
            }
        }
        nr::SCHED_GETAFFINITY => {
            if b < 8 {
                return Ok(Err(EINVAL));
            }
            tryr!(lp.wr(d, &1u64.to_le_bytes()));
            8
        }
        nr::CLOCK_GETTIME | nr::CLOCK_GETRES => {
            let Some((s, ns)) = clock(a, lp) else {
                return Ok(Err(EINVAL));
            };
            if b != 0 {
                if n == nr::CLOCK_GETRES {
                    tryr!(lp.wr(b, &ts(0, 1_000_000)));
                } else {
                    tryr!(lp.wr(b, &ts(s, ns)));
                }
            }
            0
        }
        nr::GETTIMEOFDAY => {
            let (s, ns) = clock(0, lp).unwrap_or((0, 0));
            if a != 0 {
                tryr!(lp.wr(a, &ts(s, ns / 1000)));
            }
            0
        }
        nr::TIME => {
            let s = crate::rtc::unix_now();
            if a != 0 {
                tryr!(lp.wr(a, &s.to_le_bytes()));
            }
            s as i64
        }
        nr::GETRANDOM => {
            let mut buf = vec![0u8; b.min(1 << 20) as usize];
            crate::rng::fill(&mut buf);
            tryr!(lp.wr(a, &buf));
            buf.len() as i64
        }
        nr::PRLIMIT64 | nr::GETRLIMIT => {
            let (res, old) = if n == nr::GETRLIMIT { (a, b) } else { (b, e) };
            if old != 0 {
                let (cur, max) = rlimit(res);
                let mut buf = [0u8; 16];
                buf[..8].copy_from_slice(&cur.to_le_bytes());
                buf[8..].copy_from_slice(&max.to_le_bytes());
                tryr!(lp.wr(old, &buf));
            }
            0
        }
        nr::SETRLIMIT => 0,
        nr::GETRUSAGE => {
            let mut buf = [0u8; 144];
            let us = lp.p.cpu_us();
            buf[..16].copy_from_slice(&ts(us / 1_000_000, us % 1_000_000));
            tryr!(lp.wr(b, &buf));
            0
        }
        nr::TIMES => {
            if a != 0 {
                let ticks = lp.p.cpu_us() / 10_000;
                let mut buf = [0u8; 32];
                buf[..8].copy_from_slice(&ticks.to_le_bytes());
                tryr!(lp.wr(a, &buf));
            }
            (crate::clock::millis() / 10) as i64
        }
        nr::SYSINFO => {
            let mut buf = [0u8; 112];
            buf[..8].copy_from_slice(&(crate::clock::millis() / 1000).to_le_bytes());
            buf[32..40].copy_from_slice(&pod.limit.to_le_bytes());
            let free = pod
                .limit
                .saturating_sub((pod.mem_acc + lp.p.mem_pages()) * 4096);
            buf[40..48].copy_from_slice(&free.to_le_bytes());
            buf[80..82].copy_from_slice(&(pod.nproc as u16).to_le_bytes());
            buf[104..108].copy_from_slice(&1u32.to_le_bytes());
            tryr!(lp.wr(a, &buf));
            0
        }
        nr::GETCWD => {
            let mut cwd = lp.files.cwd.clone().into_bytes();
            cwd.push(0);
            if cwd.len() > b as usize {
                return Ok(Err(ERANGE));
            }
            tryr!(lp.wr(a, &cwd));
            cwd.len() as i64
        }
        nr::CHDIR => {
            let path = tryr!(lp.cstr(a));
            tryr!(pod.fs.chdir(br!(), &mut lp.files, &path));
            0
        }
        nr::FCHDIR => {
            tryr!(pod.fs.fchdir(br!(), &mut lp.files, fd));
            0
        }
        nr::MKDIR | nr::MKDIRAT => {
            let (dirfd, p, mode) = if n == nr::MKDIR {
                (lfs::AT_FDCWD, a, b)
            } else {
                (a as i32, b, d)
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod.fs.mkdirat(br!(), &lp.files, dirfd, &path, mode as u32));
            0
        }
        nr::UNLINK | nr::RMDIR | nr::UNLINKAT => {
            let (dirfd, p, flags) = match n {
                nr::UNLINK => (lfs::AT_FDCWD, a, 0),
                nr::RMDIR => (lfs::AT_FDCWD, a, lfs::AT_REMOVEDIR),
                _ => (a as i32, b, d as u32),
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod.fs.unlinkat(br!(), &lp.files, dirfd, &path, flags));
            0
        }
        nr::RENAME | nr::RENAMEAT | nr::RENAMEAT2 => {
            let (od, op, nd, np) = if n == nr::RENAME {
                (lfs::AT_FDCWD, a, lfs::AT_FDCWD, b)
            } else {
                (a as i32, b, d as i32, e)
            };
            let from = tryr!(lp.cstr(op));
            let to = tryr!(lp.cstr(np));
            tryr!(pod.fs.renameat(&lp.files, od, &from, nd, &to));
            0
        }
        nr::LINK | nr::LINKAT => {
            let (od, op, nd, np) = if n == nr::LINK {
                (lfs::AT_FDCWD, a, lfs::AT_FDCWD, b)
            } else {
                (a as i32, b, d as i32, e)
            };
            let from = tryr!(lp.cstr(op));
            let to = tryr!(lp.cstr(np));
            tryr!(pod.fs.linkat(&lp.files, od, &from, nd, &to));
            0
        }
        nr::SYMLINK | nr::SYMLINKAT => {
            let (t, dirfd, p) = if n == nr::SYMLINK {
                (a, lfs::AT_FDCWD, b)
            } else {
                (a, b as i32, d)
            };
            let target = tryr!(lp.cstr(t));
            let path = tryr!(lp.cstr(p));
            tryr!(pod.fs.symlinkat(br!(), &lp.files, &target, dirfd, &path));
            0
        }
        nr::READLINK | nr::READLINKAT => {
            let (dirfd, p, buf, cap) = if n == nr::READLINK {
                (lfs::AT_FDCWD, a, b, d)
            } else {
                (a as i32, b, d, e)
            };
            let path = tryr!(lp.cstr(p));
            let target = if path == "/proc/self/exe" {
                lp.exe.clone()
            } else {
                tryr!(pod.fs.readlinkat(&lp.files, dirfd, &path))
            };
            let k = target.len().min(cap as usize);
            tryr!(lp.wr(buf, &target.as_bytes()[..k]));
            k as i64
        }
        nr::CHMOD | nr::FCHMODAT => {
            let (dirfd, p, mode) = if n == nr::CHMOD {
                (lfs::AT_FDCWD, a, b)
            } else {
                (a as i32, b, d)
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod.fs.chmodat(br!(), &lp.files, dirfd, &path, mode as u32));
            0
        }
        nr::FCHMOD => {
            tryr!(pod.fs.fchmod(br!(), &lp.files, fd, b as u32));
            0
        }
        nr::CHOWN | nr::LCHOWN | nr::FCHOWNAT => {
            let (dirfd, p, uid, gid, follow) = match n {
                nr::CHOWN => (lfs::AT_FDCWD, a, b, d, true),
                nr::LCHOWN => (lfs::AT_FDCWD, a, b, d, false),
                _ => (a as i32, b, d, e, f as u32 & lfs::AT_SYMLINK_NOFOLLOW == 0),
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod
                .fs
                .chownat(&lp.files, dirfd, &path, uid as u32, gid as u32, follow));
            0
        }
        nr::FCHOWN => {
            if pod.fs.uid != 0 {
                return Ok(Err(EPERM));
            }
            0
        }
        nr::ACCESS | nr::FACCESSAT | nr::FACCESSAT2 => {
            let (dirfd, p, mode) = if n == nr::ACCESS {
                (lfs::AT_FDCWD, a, b)
            } else {
                (a as i32, b, d)
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod.fs.accessat(br!(), &lp.files, dirfd, &path, mode as u32));
            0
        }
        nr::UTIMENSAT | nr::UTIMES => {
            // 时间戳不记（文件的 mtime 在写入时更新）；文件得存在
            let (dirfd, p) = if n == nr::UTIMES {
                (lfs::AT_FDCWD, a)
            } else {
                (a as i32, b)
            };
            if p != 0 {
                let path = tryr!(lp.cstr(p));
                tryr!(pod.fs.statat(br!(), &lp.files, dirfd, &path, 0));
            }
            0
        }
        nr::TRUNCATE => {
            let path = tryr!(lp.cstr(a));
            tryr!(pod.fs.truncate_path(br!(), &lp.files, &path, b));
            0
        }
        nr::FTRUNCATE => {
            tryr!(pod.fs.truncate_fd(br!(), &lp.files, fd, b));
            0
        }
        nr::FSYNC | nr::FDATASYNC | nr::SYNC | nr::FLOCK => 0,
        nr::STATFS | nr::FSTATFS => {
            let mut buf = [0u8; 120];
            buf[..8].copy_from_slice(&0x0102_1994u64.to_le_bytes()); // TMPFS_MAGIC
            buf[8..16].copy_from_slice(&4096u64.to_le_bytes());
            let blocks = (WRITABLE_CAP as u64 + pod.fs.mem.used as u64) / 4096;
            let free = (pod.fs.mem.cap.saturating_sub(pod.fs.mem.used) / 4096) as u64;
            buf[16..24].copy_from_slice(&blocks.to_le_bytes());
            buf[24..32].copy_from_slice(&free.to_le_bytes());
            buf[32..40].copy_from_slice(&free.to_le_bytes());
            buf[40..48].copy_from_slice(&65536u64.to_le_bytes());
            buf[48..56].copy_from_slice(&65536u64.to_le_bytes());
            buf[64..72].copy_from_slice(&255u64.to_le_bytes());
            buf[72..80].copy_from_slice(&4096u64.to_le_bytes());
            tryr!(lp.wr(b, &buf));
            0
        }
        nr::PRCTL => match a {
            // PR_SET_NAME / PR_GET_NAME / PR_SET_PDEATHSIG / PR_SET_NO_NEW_PRIVS
            15 | 1 | 38 => 0,
            16 => {
                let mut name = [0u8; 16];
                let base = lp.exe.rsplit('/').next().unwrap_or("").as_bytes();
                let k = base.len().min(15);
                name[..k].copy_from_slice(&base[..k]);
                tryr!(lp.wr(b, &name));
                0
            }
            _ => return Ok(Err(EINVAL)),
        },
        nr::ALARM | nr::SETITIMER | nr::GETITIMER => 0,
        nr::SOCKET => return Ok(Err(EAFNOSUPPORT)),
        nr::KILL | nr::TKILL | nr::TGKILL => {
            let (pid, sig) = if n == nr::TGKILL { (b, d) } else { (a, b) };
            let pid = pid as i64;
            if pid == lp.vpid as i64 || pid == 0 || pid == -1 {
                return match self_signal(lp, sig) {
                    Act::Go => Ok(Ok(0)),
                    act => Err(act),
                };
            }
            if lp.zombies.iter().any(|(p, _)| *p as i64 == pid) || pid == lp.ppid as i64 {
                // 跑完的子进程、挂着的父进程：信号不投递
                0
            } else {
                return Ok(Err(ESRCH));
            }
        }
        nr::EXIT | nr::EXIT_GROUP => return Err(Act::Exit(a as i32)),
        nr::FORK | nr::VFORK => {
            return Err(Act::Fork {
                stack: 0,
                tls: None,
                ptid: 0,
                ctid: 0,
            })
        }
        nr::CLONE => {
            // clone(flags, newsp, parent_tid, child_tid, tls)
            let flags = a;
            const CLONE_VM: u64 = 0x100;
            const CLONE_VFORK: u64 = 0x4000;
            const CLONE_THREAD: u64 = 0x10000;
            const CLONE_SETTLS: u64 = 0x80000;
            const CLONE_PARENT_SETTID: u64 = 0x100000;
            const CLONE_CHILD_SETTID: u64 = 0x1000000;
            if flags & CLONE_THREAD != 0 || (flags & CLONE_VM != 0 && flags & CLONE_VFORK == 0) {
                // 线程：不支持
                return Ok(Err(EAGAIN));
            }
            return Err(Act::Fork {
                stack: b,
                tls: (flags & CLONE_SETTLS != 0).then_some(f),
                ptid: if flags & CLONE_PARENT_SETTID != 0 {
                    d
                } else {
                    0
                },
                ctid: if flags & CLONE_CHILD_SETTID != 0 {
                    e
                } else {
                    0
                },
            });
        }
        nr::CLONE3 => return Ok(Err(ENOSYS)),
        nr::EXECVE => {
            let path = tryr!(lp.cstr(a));
            let argv = tryr!(lp.strv(b));
            let envp = tryr!(lp.strv(d));
            let left = (pod.limit / 4096).saturating_sub(pod.mem_acc) * 4096;
            let l = match load(pod, host, &lp.files, &path, argv, &envp, left) {
                Ok(l) => l,
                Err((err, _)) => return Ok(Err(err)),
            };
            pod.cpu_acc += lp.p.cpu_us();
            let mut np = l.p;
            np.pid = lp.p.pid;
            lp.p = np;
            lp.vmas = l.vmas;
            lp.brk_start = l.brk;
            lp.brk = l.brk;
            lp.exe = l.exe;
            lp.files.exec();
            for s in lp.sigs.iter_mut() {
                if *s > 1 {
                    *s = 0;
                }
            }
            // 新程序的寄存器已经设好，不写返回值
            return Err(Act::Go);
        }
        nr::WAIT4 => {
            let pid = a as i32 as i64;
            let i = lp
                .zombies
                .iter()
                .position(|(p, _)| pid <= 0 || *p as i64 == pid);
            match i {
                None => return Ok(Err(ECHILD)),
                Some(i) => {
                    let (p, st) = lp.zombies.remove(i);
                    if b != 0 {
                        tryr!(lp.wr(b, &st.to_le_bytes()));
                    }
                    if e != 0 {
                        let _ = lp.wr(e, &[0u8; 144]);
                    }
                    p as i64
                }
            }
        }
        nr::WAITID => {
            // waitid(idtype, id, infop, options)：P_ALL 0、P_PID 1
            let i = lp
                .zombies
                .iter()
                .position(|(p, _)| a == 0 || (a == 1 && *p as u64 == b));
            match i {
                None => return Ok(Err(ECHILD)),
                Some(i) => {
                    let (p, st) = lp.zombies.remove(i);
                    if d != 0 {
                        let mut info = [0u8; 128];
                        info[..4].copy_from_slice(&SIGCHLD.to_le_bytes());
                        let (code, status) = if st & 0x7f == 0 {
                            (1, (st >> 8) & 0xff)
                        } else {
                            (2, st & 0x7f)
                        };
                        info[8..12].copy_from_slice(&(code as i32).to_le_bytes());
                        info[16..20].copy_from_slice(&p.to_le_bytes());
                        info[24..28].copy_from_slice(&status.to_le_bytes());
                        tryr!(lp.wr(d, &info));
                    }
                    0
                }
            }
        }
        _ => {
            crate::println!(
                "[linux] pid {} ({}): unsupported system call {n}",
                lp.vpid,
                lp.exe
            );
            return Ok(Err(ENOSYS));
        }
    };
    Ok(Ok(v))
}

/// mmap：匿名映射只记下区域（第一次访问时缺页补页），文件映射马上把文件内容复制进去（MAP_SHARED 也是私有的副本）
fn mmap(pod: &mut Pod, lp: &mut LProc, host: &mut dyn Host, x: [u64; 6]) -> Result<i64, i32> {
    let [addr, len, prot, flags, fd, off] = x;
    const MAP_FIXED: u64 = 0x10;
    const MAP_ANONYMOUS: u64 = 0x20;
    const MAP_FIXED_NOREPLACE: u64 = 0x100000;
    if len == 0 || off % 4096 != 0 {
        return Err(EINVAL);
    }
    let prot = prot as u32 & 7;
    if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
        // W^X：可写又可执行的映射不给
        return Err(EACCES);
    }
    let size = len.checked_add(4095).ok_or(ENOMEM)? & !4095;
    let fixed = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    let start = if fixed {
        if addr % 4096 != 0 {
            return Err(EINVAL);
        }
        let end = addr.checked_add(size).ok_or(ENOMEM)?;
        if addr < USER_BASE || end > USER_TOP {
            return Err(ENOMEM);
        }
        if flags & MAP_FIXED_NOREPLACE != 0 && lp.vmas.iter().any(|v| v.start < end && addr < v.end)
        {
            return Err(EEXIST);
        }
        addr
    } else {
        let hint_ok = addr != 0
            && addr % 4096 == 0
            && addr >= MMAP_BOTTOM
            && addr.saturating_add(size) <= MMAP_TOP
            && !lp
                .vmas
                .iter()
                .any(|v| v.start < addr + size && addr < v.end);
        if hint_ok {
            addr
        } else {
            lp.vmas
                .find_free(size, MMAP_BOTTOM, MMAP_TOP)
                .ok_or(ENOMEM)?
        }
    };
    let data = if flags & MAP_ANONYMOUS == 0 {
        Some(pod.fs.file_bytes(
            &mut Br {
                host,
                io: &mut pod.io,
            },
            &lp.files,
            fd as i32,
            off,
            size as usize,
        )?)
    } else {
        None
    };
    for (s, e) in lp.vmas.insert(start, start + size, prot) {
        lp.unmap_range(s, e);
    }
    if let Some(data) = data {
        // 文件的内容：先按可写映射上去复制，再改成要的权限
        let mut va = start;
        let mut i = 0;
        while i < data.len() {
            if lp.p.mem_limit > 0 && lp.p.mem_pages() + 1 > lp.p.mem_limit {
                return Err(ENOMEM);
            }
            lp.p.asp.map_new(va, W | NX).map_err(|_| ENOMEM)?;
            let k = (data.len() - i).min(4096);
            lp.p.write_user(va, &data[i..i + k]).map_err(|_| EFAULT)?;
            lp.p.asp.set_flags(va, prot_flags(prot));
            va += 4096;
            i += k;
        }
    }
    Ok(start as i64)
}
