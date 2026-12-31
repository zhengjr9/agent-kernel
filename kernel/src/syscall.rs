//! 系统调用和用户态程序运行时（实现 ak_agent::ProcessRuntime）。
//!
//! 约定和 Linux 一样：`rax` 放编号，参数依次 `rdi rsi rdx r10 r8 r9`，返回值在 `rax`，负数是 -errno。
//! 编号是 ak-kernel 自己的（kernel/user/src/lib.rs 里有同样的定义）：
//!
//! | 号 | 名字 | 参数 | 返回 |
//! |----|------|------|------|
//! | 0 | exit | 退出码 | 不返回 |
//! | 1 | write | fd(1/2), buf, len | 写了多少字节；输出进 Pod 的日志 |
//! | 2 | read | fd(0), buf, len | 读了多少字节，0 = 输入结束；标准输入来自 `kubectl attach/exec -i` |
//! | 3 | yield | | 0；让节点 agent 处理一下控制面的消息 |
//! | 4 | sleep | 毫秒 | 0 |
//! | 5 | grow | 字节数 | 新内存的起始地址（类似 mmap 匿名映射，清零、可写、不可执行） |
//! | 6 | time | 0 开机毫秒 / 1 unix 秒 / 2 本进程 CPU 微秒 | 值 |
//! | 7 | tool | 名字, 名字长, 参数(NUL 分隔), 参数长, 输出, 输出容量 | 结果长度；按 Pod 的 caps 检查，和 AgentScript 的同名工具一样 |
//! | 8 | random | buf, len | len |
//! | 9 | getpid | | pid |
//! | 10 | getuid | | uid \| gid << 32 |
//! | 11 | fs_read | 路径, 长, 偏移, buf, len | 读了多少 |
//! | 12 | fs_write | 路径, 长, 偏移, buf, len, 标志(1 创建 2 截断 4 追加) | 写了多少 |
//! | 13 | fs_stat | 路径, 长, stat 结构 | 0 |
//! | 14 | fs_mkdir | 路径, 长, 权限 | 0 |
//! | 15 | fs_unlink | 路径, 长 | 0（文件或空目录） |
//! | 16 | fs_readdir | 路径, 长, buf, len | 字节数（每行一个名字，目录带 `/`） |
//! | 17 | fs_chmod | 路径, 长, 权限 | 0 |
//! | 18 | fs_chown | 路径, 长, uid, gid | 0（只有 root） |
//!
//! 文件系统调用的路径是 Pod 里的路径：落在节点磁盘上的卷（hostPath、local）直接走内核 VFS，
//! 按 Pod 的 uid/gid 检查权限；其他路径（ConfigMap、PVC 这些控制面的卷）经 agent 的 file 工具，
//! 只支持整文件读写、列目录和删除。
//!
//! 资源限制：CPU 时间按 fuel 算（1 fuel = 10 µs，默认 100000 fuel = 1 秒），超了杀掉；
//! 内存（映射的页 + 页表）不超过 Pod 的 `limits.memory`（没设时最多 256 MiB），超了 grow 返回 -ENOMEM、
//! 装载或建栈时超了直接以 OOMKilled 结束；输出超过上限杀掉。
use crate::process::{Process, SpawnErr, Trap};
use ak_agent::{LocalMount, ProcSpec, ProcessRuntime};
use ak_proto::akfs2::{Cred, FsError, O_APPEND, O_CREATE, O_TRUNC};
use ak_vm::{Exec, Host, Tool, Value};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

const EPERM: i64 = 1;
const ENOENT: i64 = 2;
const EIO: i64 = 5;
const EBADF: i64 = 9;
const ENOMEM: i64 = 12;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const EROFS: i64 = 30;
const ENOSYS: i64 = 38;
const EOPNOTSUPP: i64 = 95;

/// 时间片（毫秒）
const SLICE_MS: u64 = 10;
/// 没设内存上限时的默认上限
const DEFAULT_MEM: u64 = 256 << 20;

/// 内核的用户态程序运行时。几个任务线程可以同时用它（每次运行的状态都在自己的栈上）。
pub struct KernelProcs {
    pub runs: AtomicU64,
}

impl KernelProcs {
    pub fn new() -> KernelProcs {
        KernelProcs {
            runs: AtomicU64::new(0),
        }
    }
}

/// 一次运行的状态
struct Run<'a> {
    spec: &'a ProcSpec<'a>,
    out: String,
    stdin: Vec<u8>,
    stdin_eof: bool,
    syscalls: u64,
    /// 输出超过上限
    overflow: bool,
}

enum Next {
    Go,
    Exit(i32),
    Kill(String, i32),
}

fn errno(e: &FsError) -> i64 {
    -e.errno()
}

impl ProcessRuntime for KernelProcs {
    fn run(&self, spec: &ProcSpec, host: &mut dyn Host) -> Result<Exec, String> {
        self.runs.fetch_add(1, Ordering::Relaxed);
        // OCI 镜像的容器：Linux 的系统调用 ABI（linux.rs）
        if let Some(img) = &spec.image {
            return crate::linux::run(spec, img, host);
        }
        let envs: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let argv: Vec<&str> = spec.argv.iter().map(String::as_str).collect();
        let envp: Vec<&str> = envs.iter().map(String::as_str).collect();
        let limit = if spec.mem > 0 {
            spec.mem as u64
        } else {
            DEFAULT_MEM.min(crate::mm::free_bytes() / 2)
        };
        crate::virtio_rng::reseed();
        let mut p = match Process::spawn(spec.elf, &argv, &envp, limit) {
            Ok(p) => p,
            Err(SpawnErr::Bad(e)) => return Ok(done(String::new(), Err(format!("exec: {e}")), 0, 126)),
            Err(SpawnErr::OverLimit) => {
                return Ok(done(
                    String::new(),
                    Err(format!(
                        "memory limit exceeded (OOMKilled): the program needs more than {} KiB to start",
                        limit >> 10
                    )),
                    0,
                    137,
                ))
            }
            Err(SpawnErr::NoMemory) => {
                return Ok(done(String::new(), Err("exec: out of memory".into()), 0, 137))
            }
        };
        p.uid = spec.uid;
        p.gid = spec.gid;
        crate::println!(
            "[proc] pid {} {} started (uid {}, {} KiB mapped, limits: {} ms cpu, {} KiB memory)",
            p.pid,
            argv.first().copied().unwrap_or("?"),
            p.uid,
            p.mem_pages() * 4,
            spec.fuel / 100,
            limit >> 10
        );
        let budget_us = spec.fuel.saturating_mul(10);
        let mut run = Run {
            spec,
            out: String::new(),
            stdin: Vec::new(),
            stdin_eof: false,
            syscalls: 0,
            overflow: false,
        };
        let mut next_tick = 0;
        // 调用时拿着大锁（并发模式）；只有要碰节点共享状态的陷入才再拿（见 [`BigLock`]）
        let mut big = BigLock {
            rt: spec.rt,
            held: true,
            taken: 0,
        };
        let (result, code) = loop {
            if let Some(why) = host.cancelled() {
                break (Err(why), 143);
            }
            // 每个时间片至少拿一次锁：送出输出、看控制面的消息（CANCEL 等）
            let now = crate::clock::millis();
            if now >= next_tick {
                next_tick = now + SLICE_MS;
                big.take();
                host.flush(&run.out);
                host.tick();
                if let Some(why) = host.cancelled() {
                    break (Err(why), 143);
                }
            }
            // 用户代码在节点 agent 的大锁外跑（并发模式），陷入内核以后需要时再拿锁处理；
            // 被时钟中断打断时先在锁外让出 CPU（时间片用完、有更高优先级的线程）
            big.release();
            let trap = p.enter(SLICE_MS);
            if trap == Trap::Preempt {
                crate::sched::preempt_point();
            }
            if p.cpu_us() > budget_us {
                break (
                    Err(format!(
                        "CPU time limit exceeded: used {} ms of {} ms (process killed)",
                        p.cpu_us() / 1000,
                        budget_us / 1000
                    )),
                    152,
                );
            }
            match trap {
                // 输出和控制面的消息在循环开头按时间片处理
                Trap::Preempt => {}
                Trap::Syscall => {
                    run.syscalls += 1;
                    if run.syscalls % 256 == 0 {
                        big.take();
                        host.tick();
                    }
                    if !lock_free(p.ctx.rax) {
                        big.take();
                    }
                    match syscall(&mut p, &mut run, host) {
                        Next::Go => {}
                        Next::Exit(c) => {
                            break (
                                if c == 0 {
                                    Ok(())
                                } else {
                                    Err(format!("process exited with code {c}"))
                                },
                                c,
                            )
                        }
                        Next::Kill(m, c) => break (Err(m), c),
                    }
                    if run.overflow {
                        break (Err("output limit exceeded (process killed)".into()), 153);
                    }
                }
                // 按需分页：堆和栈里第一次碰到的页（没映射的缺页）补上再接着跑（只碰这个进程自己的页表）
                Trap::Fault {
                    vector: 14,
                    error,
                    cr2,
                    ..
                } if error & 1 == 0 && error & 16 == 0 && p.fault_in(cr2) => {}
                Trap::Fault {
                    vector,
                    error,
                    cr2,
                    rip,
                } => {
                    let (what, sig) = describe_fault(vector, error, cr2);
                    break (
                        Err(format!("process {} killed: {what} at rip={rip:#x}", p.pid)),
                        128 + sig,
                    );
                }
            }
        };
        // 返回时拿着锁（调用方的约定）
        big.take();
        let cpu = p.cpu_us();
        let pid = p.pid;
        let pages = p.mem_pages();
        drop(p);
        crate::println!(
            "[proc] pid {pid} exited with code {code} ({} ms cpu, peak {} KiB, {} syscalls, node lock taken {} times){}",
            cpu / 1000,
            pages * 4,
            run.syscalls,
            big.taken,
            match &result {
                Err(e) if code > 128 => format!(": {e}"),
                _ => String::new(),
            }
        );
        host.flush(&run.out);
        Ok(done(run.out, result, cpu / 10, code))
    }
}

/// 节点 agent 的大锁（并发模式；单线程模式没有锁）：用户程序陷入内核以后只在要碰节点共享状态时才拿
/// （工具调用、标准输入、睡眠和让出、VFS、tick 和送输出），只碰这个进程自己的东西的系统调用
/// （[`lock_free`]）和按需分页不拿，所以几个用户程序的这些陷入不排队等这把锁。
struct BigLock {
    rt: Option<&'static dyn ak_agent::Runtime>,
    held: bool,
    /// 用户程序跑起来以后又拿了几次（日志、测试用）
    taken: u64,
}

impl BigLock {
    fn take(&mut self) {
        if let Some(rt) = self.rt {
            if !self.held {
                rt.lock();
                self.held = true;
                self.taken += 1;
            }
        }
    }
    fn release(&mut self) {
        if let Some(rt) = self.rt {
            if self.held {
                rt.unlock();
                self.held = false;
            }
        }
    }
}

/// 不用大锁的系统调用：退出、写标准输出 / 标准错误（进程自己的输出缓冲）、扩大堆、读时钟、
/// 随机数（随机数发生器自己有锁）、getpid、getuid。它们只碰这个进程自己的地址空间和状态
/// （帧分配器自己有锁）。
fn lock_free(n: u64) -> bool {
    matches!(n, 0 | 1 | 5 | 6 | 8 | 9 | 10)
}

fn done(out: String, result: Result<(), String>, fuel: u64, code: i32) -> Exec {
    Exec {
        result,
        out,
        fuel_used: fuel,
        stack: vec![Value::Int(code as i64)],
    }
}

/// CPU 异常 → 说明文字和对应的信号号（退出码 = 128 + 信号）
pub fn describe_fault(vector: u64, error: u64, cr2: u64) -> (String, i32) {
    match vector {
        14 => {
            let wher = if cr2 < 4096 {
                " (null pointer)"
            } else if cr2 < crate::paging::USER_BASE {
                " (below user space)"
            } else if cr2 >= crate::paging::ALIAS {
                // 进程的页表里内核只在高半区的别名上（见 paging.rs）
                " (kernel memory)"
            } else if cr2 >= crate::paging::USER_TOP {
                " (outside user space)"
            } else if cr2 < crate::process::STACK_TOP
                && cr2 >= crate::process::STACK_TOP - (crate::process::STACK_PAGES + 16) * 4096
            {
                " (stack overflow)"
            } else {
                ""
            };
            (
                format!(
                    "segmentation fault: {} at {cr2:#x}{wher}",
                    crate::idt::pf_reason(error)
                ),
                11,
            )
        }
        13 if error == crate::entry::BAD_RIP => (
            "bad return address: the saved rip is not canonical (not entered)".into(),
            11,
        ),
        13 => (
            "general protection fault (privileged instruction or bad memory access)".into(),
            11,
        ),
        1 => ("debug trap (single step)".into(), 5),
        18 => (
            format!("machine check (bank status {error:#x}, address {cr2:#x})"),
            7,
        ),
        6 => ("illegal instruction".into(), 4),
        0 => ("divide error".into(), 8),
        16 | 19 => ("floating point exception".into(), 8),
        3 => ("breakpoint".into(), 5),
        v => (format!("CPU exception {v} ({})", crate::idt::name(v)), 11),
    }
}

/// 用户内存里的字符串（最长 4 KiB）
fn user_str(p: &mut Process, ptr: u64, len: u64) -> Result<String, i64> {
    if len > 4096 {
        return Err(EINVAL);
    }
    let b = p.read_user(ptr, len as usize).ok_or(EFAULT)?;
    String::from_utf8(b).map_err(|_| EINVAL)
}

/// Pod 里的路径 → 节点磁盘上的路径（落在 hostPath / local 卷上时）
fn local_path(mounts: &[LocalMount], path: &str) -> Option<(String, bool)> {
    let m = mounts
        .iter()
        .filter(|m| path == m.path || path.starts_with(&format!("{}/", m.path)))
        .max_by_key(|m| m.path.len())?;
    let rel = path[m.path.len()..].trim_start_matches('/');
    let prefix = m.prefix.trim_end_matches('/');
    Some((
        if rel.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}/{rel}")
        },
        m.read_only,
    ))
}

fn clean(path: &str) -> Result<String, i64> {
    if !path.starts_with('/') {
        return Err(EINVAL);
    }
    let mut parts = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(EINVAL),
            c => parts.push(c),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// 经 agent 的工具调用（ConfigMap / PVC 等控制面的卷）
fn via_tool(host: &mut dyn Host, t: Tool, args: Vec<String>) -> Result<Option<String>, i64> {
    match host.call(t, args.into_iter().map(Value::Str).collect()) {
        Ok(v) => Ok(v.map(|v| v.to_string())),
        Err(e)
            if e.contains("no such file")
                || e.contains("not mounted")
                || e.contains("no volume") =>
        {
            Err(ENOENT)
        }
        Err(e) if e.contains("read-only") => Err(EROFS),
        Err(e) if e.contains("denied") => Err(EPERM),
        Err(_) => Err(EIO),
    }
}

fn syscall(p: &mut Process, run: &mut Run, host: &mut dyn Host) -> Next {
    let c = &p.ctx;
    let (n, a, b, d, e, f, g) = (c.rax, c.rdi, c.rsi, c.rdx, c.r10, c.r8, c.r9);
    let cred = Cred {
        uid: p.uid,
        gid: p.gid,
    };
    let r: i64 = match n {
        0 => return Next::Exit(a as i32),
        1 => match a {
            1 | 2 => match p.read_user(b, d.min(64 * 1024) as usize) {
                None => -EFAULT,
                Some(bytes) => {
                    if run.out.len() + bytes.len() > run.spec.max_out {
                        run.overflow = true;
                    }
                    run.out.push_str(&String::from_utf8_lossy(&bytes));
                    bytes.len() as i64
                }
            },
            _ => -EBADF,
        },
        2 => {
            if a != 0 {
                -EBADF
            } else {
                if run.stdin.is_empty() && !run.stdin_eof {
                    host.flush(&run.out);
                    match host.call(Tool::Stdin, Vec::new()) {
                        Ok(Some(v)) => {
                            let s = v.to_string();
                            if s.is_empty() {
                                run.stdin_eof = true;
                            }
                            run.stdin.extend_from_slice(s.as_bytes());
                        }
                        Ok(None) => run.stdin_eof = true,
                        Err(m) => return Next::Kill(m, 143),
                    }
                }
                let k = run.stdin.len().min(d as usize);
                let chunk: Vec<u8> = run.stdin.drain(..k).collect();
                match p.write_user(b, &chunk) {
                    Ok(()) => k as i64,
                    Err(()) => -EFAULT,
                }
            }
        }
        3 => {
            host.flush(&run.out);
            host.tick();
            // 并发模式：真的让出 CPU（放开大锁）
            if let Some(rt) = run.spec.rt {
                rt.unlock();
                crate::sched::yield_now();
                rt.lock();
            }
            0
        }
        4 => {
            host.flush(&run.out);
            let until = crate::clock::millis() + a.min(3_600_000);
            loop {
                host.tick();
                if let Some(why) = host.cancelled() {
                    return Next::Kill(why, 143);
                }
                let now = crate::clock::millis();
                if now >= until {
                    break;
                }
                match run.spec.rt {
                    // 并发模式：放开大锁真正睡（每 50 ms 醒来看一眼 CANCEL）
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
            0
        }
        5 => match p.grow(a) {
            Ok(addr) => addr as i64,
            Err(_) => -ENOMEM,
        },
        6 => match a {
            0 => crate::clock::millis() as i64,
            1 => crate::rtc::unix_now() as i64,
            2 => p.cpu_us() as i64,
            _ => -EINVAL,
        },
        7 => tool(p, run, host, a, b, d, e, f, g),
        8 => {
            let mut buf = vec![0u8; b.min(1 << 20) as usize];
            crate::rng::fill(&mut buf);
            match p.write_user(a, &buf) {
                Ok(()) => buf.len() as i64,
                Err(()) => -EFAULT,
            }
        }
        9 => p.pid as i64,
        10 => (p.uid as u64 | (p.gid as u64) << 32) as i64,
        11..=18 => match fs(p, run, host, n, cred) {
            Ok(v) => v,
            Err(e) => -e,
        },
        _ => -ENOSYS,
    };
    p.ctx.rax = r as u64;
    Next::Go
}

#[allow(clippy::too_many_arguments)]
fn tool(
    p: &mut Process,
    run: &mut Run,
    host: &mut dyn Host,
    name: u64,
    nlen: u64,
    args: u64,
    alen: u64,
    out: u64,
    cap: u64,
) -> i64 {
    let name = match user_str(p, name, nlen) {
        Ok(s) => s,
        Err(e) => return -e,
    };
    let args: Vec<Value> = if alen == u64::MAX {
        Vec::new()
    } else {
        if alen > 1 << 20 {
            return -EINVAL;
        }
        let Some(raw) = p.read_user(args, alen as usize) else {
            return -EFAULT;
        };
        raw.split(|b| *b == 0)
            .map(|s| Value::Str(String::from_utf8_lossy(s).into_owned()))
            .collect()
    };
    let reply = |msg: &str, p: &mut Process| {
        let n = msg.len().min(cap as usize);
        if p.write_user(out, &msg.as_bytes()[..n]).is_err() {
            return Err(());
        }
        if n < cap as usize {
            let _ = p.write_user(out + n as u64, &[0]);
        }
        Ok(msg.len() as i64)
    };
    let Some(t) = Tool::from_word(&name) else {
        let _ = reply(&format!("unknown tool {name}"), p);
        return -ENOSYS;
    };
    // 权限：和 AgentScript 编译时的检查一样，工具要的 cap 必须在 Pod 的 caps 里
    if let Some(need) = t.cap() {
        if !run.spec.caps.contains(&need) {
            let _ = reply(&format!("tool {name} needs caps: [{need}]"), p);
            return -EPERM;
        }
    }
    host.flush(&run.out);
    match host.call(t, args) {
        Ok(v) => {
            let s = v.map(|v| v.to_string()).unwrap_or_default();
            reply(&s, p).unwrap_or(-EFAULT)
        }
        Err(e) => {
            let _ = reply(&e, p);
            if e.contains("denied") {
                -EPERM
            } else {
                -EIO
            }
        }
    }
}

fn fs(p: &mut Process, run: &mut Run, host: &mut dyn Host, n: u64, c: Cred) -> Result<i64, i64> {
    let x = &p.ctx;
    let (a, b, d, e, f, g) = (x.rdi, x.rsi, x.rdx, x.r10, x.r8, x.r9);
    let path = clean(&user_str(p, a, b)?)?;
    let mounts = run.spec.mounts;
    let local = local_path(mounts, &path);
    let writes = matches!(n, 12 | 14 | 15 | 17 | 18);
    if let Some((full, ro)) = &local {
        if writes && *ro {
            return Err(EROFS);
        }
        let full = full.as_str();
        return match n {
            11 => {
                let data = crate::vfs::read_at(full, d, f.min(16 << 20) as usize, c)
                    .map_err(|x| -errno(&x))?;
                p.write_user(e, &data).map_err(|_| EFAULT)?;
                Ok(data.len() as i64)
            }
            12 => {
                let data = p.read_user(e, f.min(16 << 20) as usize).ok_or(EFAULT)?;
                let flags = g as u32 & (O_CREATE | O_TRUNC | O_APPEND);
                crate::vfs::write_at(full, d, &data, flags, 0o644, c)
                    .map(|n| n as i64)
                    .map_err(|x| -errno(&x))
            }
            13 => {
                let st = crate::vfs::stat(full, c).map_err(|x| -errno(&x))?;
                let mut buf = [0u8; 40];
                buf[0..4].copy_from_slice(&st.mode.to_le_bytes());
                buf[4..8].copy_from_slice(&st.uid.to_le_bytes());
                buf[8..12].copy_from_slice(&st.gid.to_le_bytes());
                buf[12..16].copy_from_slice(&st.nlink.to_le_bytes());
                buf[16..24].copy_from_slice(&st.size.to_le_bytes());
                buf[24..32].copy_from_slice(&st.mtime.to_le_bytes());
                buf[32..40].copy_from_slice(&(st.ino as u64).to_le_bytes());
                p.write_user(d, &buf).map_err(|_| EFAULT)?;
                Ok(0)
            }
            14 => crate::vfs::mkdir(full, d as u32, c, false)
                .map(|_| 0)
                .map_err(|x| -errno(&x)),
            15 => crate::vfs::remove(full, c)
                .map(|_| 0)
                .map_err(|x| -errno(&x)),
            16 => {
                let ents = crate::vfs::readdir(full, c).map_err(|x| -errno(&x))?;
                let s: Vec<String> = ents
                    .iter()
                    .map(|e| {
                        if e.dir {
                            format!("{}/", e.name)
                        } else {
                            e.name.clone()
                        }
                    })
                    .collect();
                let s = s.join("\n");
                let k = s.len().min(e as usize);
                p.write_user(d, &s.as_bytes()[..k]).map_err(|_| EFAULT)?;
                Ok(k as i64)
            }
            17 => crate::vfs::chmod(full, d as u32, c)
                .map(|_| 0)
                .map_err(|x| -errno(&x)),
            18 => crate::vfs::chown(full, d as u32, e as u32, c)
                .map(|_| 0)
                .map_err(|x| -errno(&x)),
            _ => Err(ENOSYS),
        };
    }
    // 不在节点磁盘上：经 agent 的 file 工具（整文件读写）
    match n {
        11 => {
            let s = via_tool(host, Tool::FileGet, vec![path])?.unwrap_or_default();
            let bytes = s.as_bytes();
            let st = (d as usize).min(bytes.len());
            let k = (bytes.len() - st).min(f as usize);
            p.write_user(e, &bytes[st..st + k]).map_err(|_| EFAULT)?;
            Ok(k as i64)
        }
        12 => {
            let data = p.read_user(e, f.min(1 << 20) as usize).ok_or(EFAULT)?;
            let data = String::from_utf8(data).map_err(|_| EINVAL)?;
            let content = if g & O_APPEND as u64 != 0 {
                let old = via_tool(host, Tool::FileGet, vec![path.clone()])
                    .unwrap_or_default()
                    .unwrap_or_default();
                format!("{old}{data}")
            } else if d == 0 && g & O_TRUNC as u64 != 0 {
                data.clone()
            } else {
                return Err(EOPNOTSUPP);
            };
            via_tool(host, Tool::FilePut, vec![path, content])?;
            Ok(data.len() as i64)
        }
        15 => via_tool(host, Tool::FileDel, vec![path]).map(|_| 0),
        16 => {
            let s = via_tool(host, Tool::Files, vec![path])?.unwrap_or_default();
            let k = s.len().min(e as usize);
            p.write_user(d, &s.as_bytes()[..k]).map_err(|_| EFAULT)?;
            Ok(k as i64)
        }
        _ => Err(EOPNOTSUPP),
    }
}
