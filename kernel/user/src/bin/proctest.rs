//! 进程模型自检（`binary` Pod 的 ABI，kernel/src/uproc.rs）：fork（写时复制）、wait、exec、管道、
//! 描述符（偏移、dup2、O_APPEND、fstat、O_CLOEXEC）、线程（共享内存、join、futex）、TLS（PT_TLS）、
//! 信号（处理函数、掩码、默认动作、忽略、pause 被打断、SIGSEGV 处理函数、SIGPIPE、SIGCHLD）、
//! vDSO 的时钟、孤儿过继给 1 号进程、按 nice 的 CPU 份额。
//! 参数：`proctest <hello 的路径> <可写目录> [shares]`；`shares` 时多测一项 CPU 份额（要 1 秒多的 CPU）。
//! `proctest term <文件>`：等 SIGTERM，收到时写这个文件、正常退出（测删 Pod 时的优雅终止）。
#![no_std]
#![no_main]
extern crate alloc;
use ak_user::*;
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

struct T {
    ok: u32,
    n: u32,
}
impl T {
    fn check(&mut self, what: &str, good: bool, detail: &str) {
        self.n += 1;
        if good {
            self.ok += 1;
            println!("ok   {what} {detail}");
        } else {
            println!("FAIL {what} {detail}");
        }
    }
}

// 线程局部变量：.tdata 里初值 42 的 A，.tbss 里清零的 B（local-exec：fs 相对的偏移由链接器算）
core::arch::global_asm!(
    r#"
    .section .tdata,"awT",@progbits
    .balign 8
tls_a:
    .quad 42
    .section .tbss,"awT",@nobits
    .balign 8
tls_b:
    .quad 0
    .text
    .global pt_tls_a
pt_tls_a:
    mov rax, qword ptr fs:[tls_a@tpoff]
    ret
    .global pt_tls_b
pt_tls_b:
    mov rax, qword ptr fs:[tls_b@tpoff]
    ret
    .global pt_set_tls_b
pt_set_tls_b:
    mov qword ptr fs:[tls_b@tpoff], rdi
    ret
    .global pt_tp
pt_tp:
    mov rax, qword ptr fs:[0]
    ret
"#
);
extern "C" {
    fn pt_tls_a() -> u64;
    fn pt_tls_b() -> u64;
    fn pt_set_tls_b(v: u64);
    fn pt_tp() -> u64;
}

static mut SHARED: u64 = 1234;
static COUNTER: AtomicU64 = AtomicU64::new(0);
static USR1: AtomicU64 = AtomicU64::new(0);
static USR2: AtomicU64 = AtomicU64::new(0);
static CHLD: AtomicU64 = AtomicU64::new(0);
static FUTEX: AtomicU32 = AtomicU32::new(0);
static TLS_OK: AtomicU64 = AtomicU64::new(0);

extern "C" fn on_usr1(_s: u64, _a: u64, _f: u64) {
    USR1.fetch_add(1, Ordering::SeqCst);
}
extern "C" fn on_usr2(_s: u64, _a: u64, _f: u64) {
    USR2.fetch_add(1, Ordering::SeqCst);
}
extern "C" fn on_chld(_s: u64, _a: u64, _f: u64) {
    CHLD.fetch_add(1, Ordering::SeqCst);
}
static mut TERM_PATH: [u8; 128] = [0; 128];
static TERM_LEN: AtomicU64 = AtomicU64::new(0);

/// `term` 模式：收到 SIGTERM（Pod 被删掉、宽限期里）时写一个文件再正常退出
extern "C" fn on_term(_s: u64, _a: u64, _f: u64) {
    let n = TERM_LEN.load(Ordering::SeqCst) as usize;
    let p = unsafe { core::str::from_utf8(&(&*core::ptr::addr_of!(TERM_PATH))[..n]).unwrap_or("") };
    fs_write(p, 0, b"got SIGTERM", O_CREATE | O_TRUNC);
    exit(0);
}

extern "C" fn on_segv(s: u64, a: u64, _f: u64) {
    // 出错地址是 0x10：空指针加偏移
    exit(if s == 11 && a == 0x10 { 42 } else { 43 });
}

fn child(f: impl FnOnce() -> i32) -> i64 {
    let p = fork();
    if p == 0 {
        exit(f());
    }
    p
}

fn wait_code(pid: i64) -> (i64, i32) {
    match wait(pid, 0) {
        Ok((p, st)) => (p, st),
        Err(e) => (e, -1),
    }
}

fn read_all(fd: i64) -> String {
    let mut s = String::new();
    let mut b = [0u8; 256];
    loop {
        let n = read(fd as u64, &mut b);
        if n <= 0 {
            break;
        }
        s.push_str(core::str::from_utf8(&b[..n as usize]).unwrap_or("?"));
    }
    s
}

fn counter_thread(n: u64) -> i32 {
    for i in 0..n {
        COUNTER.fetch_add(1, Ordering::SeqCst);
        if i % 100 == 0 {
            yield_now();
        }
    }
    7
}

fn tls_thread(v: u64) -> i32 {
    let a = unsafe { pt_tls_a() };
    let b0 = unsafe { pt_tls_b() };
    unsafe { pt_set_tls_b(v) };
    for _ in 0..5 {
        yield_now();
    }
    let b = unsafe { pt_tls_b() };
    // 线程指针指着它自己，每个线程不一样
    let tp = unsafe { pt_tp() };
    if a == 42 && b0 == 0 && b == v && tp == fs_base() {
        TLS_OK.fetch_add(1, Ordering::SeqCst);
    }
    0
}

fn futex_thread(_: u64) -> i32 {
    let r = futex_wait(&FUTEX, 0, 0);
    if r == 0 && FUTEX.load(Ordering::SeqCst) == 1 {
        5
    } else {
        6
    }
}

fn exit_thread(_: u64) -> i32 {
    sleep_ms(20);
    // exit 结束整个进程（主线程还在睡）
    exit(9)
}

fn spin_until(deadline: i64) -> u64 {
    let mut x = 0u64;
    while time(0) < deadline {
        for _ in 0..1000 {
            x = x.wrapping_add(1);
            core::hint::black_box(x);
        }
    }
    time(2) as u64
}

fn main(args: &[&str], _env: &[&str]) -> i32 {
    if args.get(1) == Some(&"fdcheck") {
        let fd: i64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(-1);
        return if fstat(fd).is_ok() { 1 } else { 0 };
    }
    if args.get(1) == Some(&"term") {
        let p = args.get(2).copied().unwrap_or("/data/term.txt").as_bytes();
        let n = p.len().min(128);
        unsafe { (&mut *core::ptr::addr_of_mut!(TERM_PATH))[..n].copy_from_slice(&p[..n]) };
        TERM_LEN.store(n as u64, Ordering::SeqCst);
        sigaction(SIGTERM, on_term, 0, 0);
        println!("waiting for SIGTERM");
        loop {
            pause();
        }
    }
    let hello = args.get(1).copied().unwrap_or("/bin/hello");
    let dir = args.get(2).copied().unwrap_or("/data");
    let shares = args.iter().any(|a| *a == "shares");
    let mut t = T { ok: 0, n: 0 };
    let me = getpid();
    println!("proctest: pid {me} ppid {} tid {}", getppid(), gettid());

    // fork + wait + 写时复制
    unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(SHARED), 1234) };
    let c = child(|| {
        let before = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(SHARED)) };
        unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(SHARED), 99) };
        if before == 1234 && getppid() == me {
            7
        } else {
            8
        }
    });
    let (p, st) = wait_code(c);
    let parent_val = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(SHARED)) };
    t.check(
        "fork+wait",
        c > 0 && p == c && exit_code(st) == Some(7),
        &format!("child {c} status {st:#x}"),
    );
    t.check(
        "copy-on-write",
        parent_val == 1234,
        &format!("parent still sees {parent_val} after the child wrote 99"),
    );
    t.check("wait: no children", wait(-1, 0) == Err(-ECHILD), "");

    // WNOHANG
    let c = child(|| {
        sleep_ms(100);
        0
    });
    let r = wait(c, WNOHANG);
    let (p, _) = wait_code(c);
    t.check("wait WNOHANG", r == Ok((0, 0)) && p == c, "");

    // 管道：父写子读、子写父读
    let (r1, w1) = pipe(0).unwrap_or((-1, -1));
    let (r2, w2) = pipe(0).unwrap_or((-1, -1));
    let c = child(|| {
        close(w1 as i64);
        close(r2 as i64);
        let got = read_all(r1 as i64);
        let reply = format!("child got [{got}]");
        write(w2 as u64, reply.as_bytes());
        0
    });
    close(r1 as i64);
    close(w2 as i64);
    write(w1 as u64, b"hello through a pipe");
    close(w1 as i64);
    let back = read_all(r2 as i64);
    close(r2 as i64);
    wait_code(c);
    t.check(
        "pipe both ways + EOF",
        back == "child got [hello through a pipe]",
        &back,
    );

    // 写一个读端都关了的管道：SIGPIPE 默认结束进程；忽略时 -EPIPE
    let (r, w) = pipe(0).unwrap();
    close(r as i64);
    let c = child(|| {
        write(w as u64, b"x");
        0
    });
    let (_, st) = wait_code(c);
    signal_disp(SIGPIPE, SIG_IGN);
    let e = write(w as u64, b"x");
    signal_disp(SIGPIPE, SIG_DFL);
    close(w as i64);
    t.check(
        "SIGPIPE",
        term_signal(st) == Some(13) && e == -EPIPE,
        &format!("child status {st:#x}, ignored: {e}"),
    );

    // exec：子进程把标准输出接到管道上，换成 hello；父进程从管道读它的输出
    let (r, w) = pipe(0).unwrap();
    let c = child(|| {
        dup2(w as i64, 1);
        close(w as i64);
        close(r as i64);
        let e = exec(hello, &[hello, "exit=5", "from-exec"], None);
        println!("exec failed {e}");
        99
    });
    close(w as i64);
    let out = read_all(r as i64);
    close(r as i64);
    let (_, st) = wait_code(c);
    t.check(
        "exec + inherited fds",
        exit_code(st) == Some(5)
            && out.contains("hello from user mode")
            && out.contains("from-exec"),
        &format!(
            "status {st:#x}, output {:?}",
            out.lines().next().unwrap_or("")
        ),
    );
    let c = child(|| exec("/nonexistent/prog", &["x"], None) as i32 & 0xff);
    let (_, st) = wait_code(c);
    t.check(
        "exec of a missing file fails",
        exit_code(st) == Some((-ENOENT as i32) & 0xff),
        &format!("status {st:#x}"),
    );

    // 描述符：偏移、dup2 共用偏移、O_APPEND、fstat、O_CLOEXEC
    let path = format!("{dir}/proctest.txt");
    let fd = open(&path, O_CREATE | O_TRUNC | O_RDWR, 0o644);
    let w = write(fd as u64, b"abcdef");
    let s = lseek(fd, 2, SEEK_SET);
    let mut b = [0u8; 3];
    let n = read(fd as u64, &mut b);
    let d = dup2(fd, -1);
    let mut b2 = [0u8; 1];
    let n2 = read(d as u64, &mut b2);
    let size = fstat(fd).map(|s| s.size).unwrap_or(0);
    close(fd);
    close(d);
    let fd = open(&path, O_APPEND | O_WRONLY, 0);
    write(fd as u64, b"gh");
    let fs = fsync(fd);
    close(fd);
    let fsp = match pipe(0) {
        Ok((r, w)) => {
            let x = fsync(w as i64);
            close(r as i64);
            close(w as i64);
            x
        }
        Err(e) => e,
    };
    let fd = open(&path, O_RDONLY, 0);
    let all = read_all(fd);
    let end = lseek(fd, 0, SEEK_END);
    close(fd);
    t.check(
        "fd offsets, dup2, O_APPEND, fstat, fsync",
        w == 6
            && fs == 0
            && fsp == -EINVAL
            && s == 2
            && n == 3
            && &b == b"cde"
            && n2 == 1
            && b2[0] == b'f'
            && size == 6
            && all == "abcdefgh"
            && end == 8,
        &format!(
            "read {:?} then {:?}, size {size}, file {all:?}, fsync {fs} / pipe {fsp}",
            core::str::from_utf8(&b).unwrap_or("?"),
            b2[0] as char
        ),
    );
    // exec 自己的 `fdcheck N`：描述符 N 还在时退出码 1，没了是 0
    let selfp = args[0];
    let fdcheck = |fd: i64| -> Option<i32> {
        let s = format!("{fd}");
        let c = child(|| exec(selfp, &[selfp, "fdcheck", &s], None) as i32);
        exit_code(wait_code(c).1)
    };
    let fd = open(&path, O_RDONLY | O_CLOEXEC, 0);
    let gone = fdcheck(fd);
    close(fd);
    let fd = open(&path, O_RDONLY, 0);
    let kept = fdcheck(fd);
    close(fd);
    t.check(
        "O_CLOEXEC descriptors are closed by exec, others are kept",
        gone == Some(0) && kept == Some(1),
        &format!("{gone:?} {kept:?}"),
    );
    fs_unlink(&path);

    // 线程：共享内存、join 拿退出码
    let mut tids = [0i64; 4];
    for tid in tids.iter_mut() {
        *tid = spawn_thread(counter_thread, 1000, 64 * 1024);
    }
    let codes: alloc::vec::Vec<i64> = tids.iter().map(|t| thread_join(*t)).collect();
    t.check(
        "threads share memory, join returns the exit code",
        COUNTER.load(Ordering::SeqCst) == 4000
            && codes.iter().all(|c| *c == 7)
            && tids.iter().all(|t| *t > 0),
        &format!("counter {} codes {codes:?}", COUNTER.load(Ordering::SeqCst)),
    );

    // TLS：每个线程一份，初值从 PT_TLS 来
    let a0 = unsafe { pt_tls_a() };
    unsafe { pt_set_tls_b(1) };
    let mut ts = [0i64; 3];
    for (i, tid) in ts.iter_mut().enumerate() {
        *tid = spawn_thread(tls_thread, 100 + i as u64, 64 * 1024);
    }
    for tid in ts {
        thread_join(tid);
    }
    t.check(
        "thread-local storage (PT_TLS, FS base)",
        a0 == 42 && unsafe { pt_tls_b() } == 1 && TLS_OK.load(Ordering::SeqCst) == 3,
        &format!(
            "main tls_a={a0}, {} threads saw their own copy",
            TLS_OK.load(Ordering::SeqCst)
        ),
    );

    // futex
    let ft = spawn_thread(futex_thread, 0, 64 * 1024);
    sleep_ms(30);
    FUTEX.store(1, Ordering::SeqCst);
    let woke = futex_wake(&FUTEX, 1);
    let code = thread_join(ft);
    let to = futex_wait(&FUTEX, 1, 30);
    let again = futex_wait(&FUTEX, 0, 0);
    t.check(
        "futex wait / wake / timeout",
        woke == 1 && code == 5 && to == -ETIMEDOUT && again == -EAGAIN,
        &format!("woke {woke}, code {code}, timeout {to}, mismatch {again}"),
    );

    // exit 在别的线程里：整个进程结束
    let c = child(|| {
        spawn_thread(exit_thread, 0, 64 * 1024);
        sleep_ms(2000);
        1
    });
    let (_, st) = wait_code(c);
    t.check(
        "exit from a thread ends the process",
        exit_code(st) == Some(9),
        &format!("status {st:#x}"),
    );

    // 信号：处理函数、掩码、挂起
    sigaction(SIGUSR1, on_usr1, 0, 0);
    kill(me, SIGUSR1);
    let h1 = USR1.load(Ordering::SeqCst);
    sigaction(SIGUSR2, on_usr2, 0, 0);
    sigprocmask(SIG_BLOCK, sigmask_bit(SIGUSR2));
    kill(me, SIGUSR2);
    let blocked = USR2.load(Ordering::SeqCst);
    let pend = sigpending();
    sigprocmask(SIG_UNBLOCK, sigmask_bit(SIGUSR2));
    let after = USR2.load(Ordering::SeqCst);
    t.check(
        "signal handler runs and returns",
        h1 == 1,
        &format!("SIGUSR1 handled {h1} time(s)"),
    );
    t.check(
        "blocked signals stay pending until unblocked",
        blocked == 0 && pend & sigmask_bit(SIGUSR2) != 0 && after == 1,
        &format!("pending {pend:#x}"),
    );

    // 默认动作、忽略
    let c = child(|| {
        pause();
        0
    });
    sleep_ms(20);
    kill(c, SIGTERM);
    let (_, st) = wait_code(c);
    t.check(
        "default action: SIGTERM ends the process",
        term_signal(st) == Some(15),
        &format!("status {st:#x}"),
    );
    let c = child(|| {
        signal_disp(SIGTERM, SIG_IGN);
        kill(getpid(), SIGTERM);
        sleep_ms(20);
        0
    });
    let (_, st) = wait_code(c);
    t.check(
        "SIG_IGN",
        exit_code(st) == Some(0),
        &format!("status {st:#x}"),
    );

    // pause 被打断（-EINTR），处理函数在子进程里
    let c = child(|| {
        let r = pause();
        if r == -EINTR && USR1.load(Ordering::SeqCst) >= 1 {
            3
        } else {
            4
        }
    });
    sleep_ms(30);
    kill(c, SIGUSR1);
    let (_, st) = wait_code(c);
    t.check(
        "a signal interrupts pause (EINTR)",
        exit_code(st) == Some(3),
        &format!("status {st:#x}"),
    );

    // SIGSEGV 的处理函数拿到出错地址
    let c = child(|| {
        sigaction(SIGSEGV, on_segv, 0, 0);
        unsafe { core::ptr::write_volatile(0x10 as *mut u64, 1) };
        44
    });
    let (_, st) = wait_code(c);
    t.check(
        "SIGSEGV handler gets the fault address",
        exit_code(st) == Some(42),
        &format!("status {st:#x}"),
    );
    // 没有处理函数：段错误结束进程，父进程看到信号 11
    let c = child(|| {
        unsafe { core::ptr::write_volatile(0x10 as *mut u64, 1) };
        0
    });
    let (_, st) = wait_code(c);
    t.check(
        "an unhandled fault kills only the child",
        term_signal(st) == Some(11),
        &format!("status {st:#x}"),
    );

    // SIGCHLD
    sigaction(SIGCHLD, on_chld, 0, 0);
    let c = child(|| 0);
    wait_code(c);
    t.check("SIGCHLD", CHLD.load(Ordering::SeqCst) >= 1, "");
    signal_disp(SIGCHLD, SIG_DFL);

    // 孤儿过继给 1 号进程
    let (r, w) = pipe(0).unwrap();
    let c = child(|| {
        let g = fork();
        if g == 0 {
            sleep_ms(50);
            let s = format!("{}", getppid());
            write(w as u64, s.as_bytes());
            exit(0);
        }
        0
    });
    wait_code(c);
    close(w as i64);
    let pp = read_all(r as i64);
    close(r as i64);
    t.check(
        "orphans are re-parented to the pod's first process",
        pp == format!("{me}"),
        &format!("grandchild's parent {pp}"),
    );
    // 过继来的孙进程：1 号进程 wait 得到它
    let reaped = wait(-1, 0).map(|x| x.0).unwrap_or(-1);
    t.check("the first process reaps the orphan", reaped > 0, "");

    // vDSO 的时钟
    let m1 = clock_ns(1);
    sleep_ms(10);
    let m2 = clock_ns(1);
    let rt = clock_ns(0) / 1_000_000_000;
    let cpu = clock_ns(2);
    t.check(
        "vDSO clock_gettime",
        has_vdso() && m2 - m1 >= 10_000_000 && (rt - time(1)).abs() <= 2 && cpu > 0,
        &format!(
            "monotonic +{} ms, realtime {rt}, process cpu {} us",
            (m2 - m1) / 1_000_000,
            cpu / 1000
        ),
    );

    // CPU 份额：nice 0 和 nice 10 的两个进程同时转 0.8 秒，拿到的 CPU 大约 9:1
    if shares {
        let (r, w) = pipe(0).unwrap();
        let deadline = time(0) + 800;
        let mut kids = [0i64; 2];
        for (i, k) in kids.iter_mut().enumerate() {
            *k = child(move || {
                if i == 1 {
                    set_nice(0, 10);
                }
                let c = spin_until(deadline);
                write(w as u64, format!("{i}:{c}\n").as_bytes());
                0
            });
        }
        close(w as i64);
        let out = read_all(r as i64);
        close(r as i64);
        for k in kids {
            wait_code(k);
        }
        let mut cpu = [0u64; 2];
        for l in out.lines() {
            if let Some((i, c)) = l.split_once(':') {
                cpu[i.parse::<usize>().unwrap_or(0) & 1] = c.parse().unwrap_or(0);
            }
        }
        t.check(
            "CPU shares follow nice (0 vs 10)",
            cpu[1] > 0 && cpu[0] > cpu[1] * 3,
            &format!(
                "nice 0: {} ms, nice 10: {} ms",
                cpu[0] / 1000,
                cpu[1] / 1000
            ),
        );
    }

    println!("proctest: {}/{} ok", t.ok, t.n);
    if t.ok == t.n {
        0
    } else {
        1
    }
}
ak_user::entry!(main);
