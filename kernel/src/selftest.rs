//! 启动自检（`selftest=1`）：帧分配器、页表、内核堆扩展、用户态进程和系统调用、进程隔离；
//! 以及 kernel-test.sh 用的文件系统断电测试（`fstest=write|check`）和崩溃记录测试（`crashtest=…`）。
use crate::process::{Process, Sched, HEAP_BASE};
use crate::syscall::KernelProcs;
use ak_agent::{LocalMount, ProcSpec, ProcessRuntime};
use ak_proto::akfs2::Cred;
use ak_vm::{Host, Tool, Value};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

pub static HELLO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hello"));
pub static EVIL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/evil"));
pub static SYSTEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/systest"));

struct Tally {
    ok: u32,
    n: u32,
}

impl Tally {
    fn check(&mut self, what: &str, good: bool, detail: &str) {
        self.n += 1;
        if good {
            self.ok += 1;
        }
        crate::println!(
            "[selftest] {} {what}{}{detail}",
            if good { "ok  " } else { "FAIL" },
            if detail.is_empty() { "" } else { ": " }
        );
    }
}

/// 用户程序测试用的宿主：node、kv、stdin，别的工具都不可用。
struct TestHost {
    kv: BTreeMap<String, String>,
    stdin: VecDeque<String>,
}

impl Host for TestHost {
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        let a = |i: usize| args.get(i).map(|v| v.to_string()).unwrap_or_default();
        match t {
            Tool::Node => Ok(Some(Value::Str("selftest-node".into()))),
            Tool::KvSet => {
                self.kv.insert(a(0), a(1));
                Ok(None)
            }
            Tool::KvGet => Ok(Some(Value::Str(
                self.kv.get(&a(0)).cloned().unwrap_or_default(),
            ))),
            Tool::Stdin => Ok(Some(Value::Str(self.stdin.pop_front().unwrap_or_default()))),
            _ => Err(format!("{} not available", t.name())),
        }
    }
}

struct Case<'a> {
    name: &'a str,
    elf: &'a [u8],
    args: &'a [&'a str],
    fuel: u64,
    mem: usize,
    caps: &'a [&'a str],
    mounts: &'a [LocalMount],
    code: i64,
    want: &'a [&'a str],
}

fn run_case(t: &mut Tally, c: &Case) {
    let mut env = BTreeMap::new();
    env.insert("GREETING".to_string(), "hi".to_string());
    let mut argv = vec![format!(
        "/bin/{}",
        c.name.split([' ', ':']).next().unwrap_or("x")
    )];
    argv.extend(c.args.iter().map(|s| s.to_string()));
    let spec = ProcSpec {
        elf: c.elf,
        argv,
        env: &env,
        caps: c.caps,
        fuel: c.fuel,
        mem: c.mem,
        mounts: c.mounts,
        uid: 0,
        gid: 0,
        max_out: 64 * 1024,
        rt: None,
        image: None,
    };
    let mut host = TestHost {
        kv: BTreeMap::new(),
        stdin: ["line one\n", "line two\n"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };
    let t0 = crate::clock::millis();
    let e = KernelProcs::new().run(&spec, &mut host);
    let ms = crate::clock::millis() - t0;
    match e {
        Err(err) => t.check(c.name, false, &err),
        Ok(e) => {
            let code = match e.stack.first() {
                Some(Value::Int(n)) => *n,
                _ => -1,
            };
            let text = format!(
                "{}{}",
                e.out,
                e.result.as_ref().err().cloned().unwrap_or_default()
            );
            let missing: Vec<&&str> = c.want.iter().filter(|w| !text.contains(**w)).collect();
            let good = code == c.code && missing.is_empty();
            let why = e.result.as_ref().err().cloned().unwrap_or_default();
            t.check(
                c.name,
                good,
                &if good {
                    format!(
                        "exit {code} in {ms} ms{}",
                        if why.is_empty() {
                            String::new()
                        } else {
                            format!(" ({why})")
                        }
                    )
                } else {
                    format!(
                        "exit {code} (want {}), missing {missing:?}, output {text:?}",
                        c.code
                    )
                },
            );
        }
    }
}

fn mm_tests(t: &mut Tally) {
    use crate::mm;
    let before = mm::free_bytes();
    let mut v = Vec::new();
    for _ in 0..512 {
        match mm::alloc() {
            Some(pa) => v.push(pa),
            None => break,
        }
    }
    let (ks, ke) = mm::kernel_image();
    let all = v.len() == 512
        && v.iter().all(|pa| {
            pa % 4096 == 0 && *pa >= 1 << 20 && *pa < mm::top() && !(ks..ke).contains(pa)
        })
        && v.iter().all(|pa| !mm::is_free(*pa));
    let mut u = v.clone();
    u.sort();
    u.dedup();
    t.check(
        "frame allocator: 512 distinct page-aligned frames outside the kernel image",
        all && u.len() == 512,
        "",
    );
    for pa in &v {
        mm::free(*pa);
    }
    t.check(
        "frame allocator: freeing returns every frame",
        mm::free_bytes() == before,
        "",
    );
    let c = mm::alloc_contig(512);
    let ok = c.is_some_and(|base| (0..512).all(|i| !mm::is_free(base + i * 4096)));
    if let Some(base) = c {
        for i in 0..512 {
            mm::free(base + i * 4096);
        }
    }
    t.check(
        "frame allocator: 2 MiB of contiguous frames",
        ok && mm::free_bytes() == before,
        "",
    );
    // 堆扩展：一次要的比静态区域（32 MiB）还大
    let grown0 = crate::heap::HEAP.grown();
    let big: Vec<u8> = vec![0x5a; 40 << 20];
    let ok = big[0] == 0x5a && big[(40 << 20) - 1] == 0x5a && crate::heap::HEAP.grown() > grown0;
    t.check(
        "kernel heap grows from frames past the 32 MiB static arena",
        ok,
        &format!("heap {} MiB", crate::heap::HEAP.capacity() >> 20),
    );
    drop(big);
}

fn paging_tests(t: &mut Tally) {
    use crate::paging::{kernel_translate, AddressSpace, MapErr, NX, PCD, U, USER_BASE, W};
    extern "C" {
        static __text_start: u8;
        static __text_end: u8;
    }
    static RO: [u8; 8] = *b"readonly";
    static mut RW: u64 = 1;
    let text = core::ptr::addr_of!(__text_start) as u64;
    let ro = core::ptr::addr_of!(RO) as u64;
    let rw = core::ptr::addr_of!(RW) as u64;
    let f = |a: u64| kernel_translate(a).map(|x| x.1);
    let ok = f(text).is_some_and(|x| x & W == 0 && x & NX == 0)
        && f(ro).is_some_and(|x| x & W == 0 && x & NX != 0)
        && f(rw).is_some_and(|x| x & W != 0 && x & NX != 0)
        && f(text).is_some_and(|x| x & U == 0);
    t.check(
        "paging: .text RX, .rodata R, .data RW+NX (W^X), all supervisor-only",
        ok,
        "",
    );
    let guards = crate::paging::guard_pages();
    t.check(
        "paging: null page and stack guard pages are unmapped",
        f(0).is_none() && guards.iter().all(|g| f(*g).is_none()),
        "",
    );
    let top = crate::mm::top();
    t.check(
        "paging: all RAM and the LAPIC MMIO page are mapped",
        f(top - 4096).is_some() && f(0xFEE0_0000).is_some_and(|x| x & PCD != 0),
        &format!("ram top {top:#x}"),
    );
    let _ = core::ptr::addr_of!(__text_end);
    let before = crate::mm::free_bytes();
    let ok = (|| {
        let mut a = AddressSpace::new()?;
        a.map_new(USER_BASE, W | NX).ok()?;
        a.map_new(USER_BASE + (1 << 30), 0).ok()?;
        let (pa, fl) = a.translate(USER_BASE)?;
        let good = fl & U != 0
            && fl & W != 0
            && a.map(0x1000, pa, W) == Err(MapErr::BadAddress)
            && a.map(crate::paging::alias(0x100000), pa, W) == Err(MapErr::BadAddress)
            && a.map_new(USER_BASE, 0) == Err(MapErr::Exists)
            // 内核的映像只在别名上，而且不是用户页
            && a.translate(crate::paging::alias(0x100000)).is_none()
            && a.translate(0x100000).is_none();
        Some(good)
    })()
    .unwrap_or(false);
    t.check(
        "paging: user address space maps only user addresses and frees its frames",
        ok && crate::mm::free_bytes() == before,
        "",
    );
    cow_test(t);
}

/// 写时复制：fork 以后父子共用页、都只读；一边写时复制一份，另一边看不到；共享页（SHR）一直共用；
/// 两边都销毁以后帧全部还回去。
fn cow_test(t: &mut Tally) {
    use crate::paging::{AddressSpace, COW, NX, SHR, USER_BASE, W};
    let before = crate::mm::free_bytes();
    let shared0 = crate::mm::shared_pages();
    let ok = (|| {
        let mut a = AddressSpace::new()?;
        let pa = a.map_new(USER_BASE, W | NX).ok()?;
        let sa = a.map_new(USER_BASE + 4096, W | NX).ok()?;
        a.mark_shared(USER_BASE + 4096);
        unsafe { *(pa as *mut u64) = 0x1111 };
        let (mut b, down) = a.clone_cow()?;
        let (pb, fb) = b.translate(USER_BASE)?;
        let (_, fa) = a.translate(USER_BASE)?;
        let same = pb == pa && fa & W == 0 && fb & W == 0 && crate::mm::refs(pa) == 2;
        let cow_bits = a.entry_flags(USER_BASE)? & COW != 0 && b.entry_flags(USER_BASE)? & COW != 0;
        let shr = b.translate(USER_BASE + 4096)?.0 == sa
            && b.translate(USER_BASE + 4096)?.1 & W != 0
            && b.entry_flags(USER_BASE + 4096)? & SHR != 0
            && b.charged() == b.tables;
        // 子进程写：复制一份
        b.break_cow(USER_BASE, true).ok()?;
        let (pb2, fb2) = b.translate(USER_BASE)?;
        unsafe { *(pb2 as *mut u64) = 0x2222 };
        let split = pb2 != pa
            && fb2 & W != 0
            && unsafe { *(pa as *const u64) } == 0x1111
            && crate::mm::refs(pa) == 1;
        // 父进程写：只剩一个引用，直接改回可写
        a.break_cow(USER_BASE, true).ok()?;
        let (pa2, fa2) = a.translate(USER_BASE)?;
        let back = pa2 == pa && fa2 & W != 0;
        drop(b);
        let shr_left = crate::mm::refs(sa) == 1;
        Some(down && same && cow_bits && shr && split && back && shr_left)
    })()
    .unwrap_or(false);
    t.check(
        "paging: copy-on-write fork shares pages read-only, copies on the first write and frees everything",
        ok && crate::mm::free_bytes() == before && crate::mm::shared_pages() == shared0,
        "",
    );
}

/// 两个进程同时存在：B 读 A 映射了秘密数据的地址，B 被杀，A 的内存不受影响。
fn isolation_test(t: &mut Tally) {
    let before = crate::mm::free_bytes();
    let grown0 = crate::heap::HEAP.grown();
    let mut sched = Sched::new();
    let ok = (|| {
        let mut a = Process::spawn(HELLO, &["/bin/a"], &[], 16 << 20).ok()?;
        a.grow(1 << 20).ok()?;
        let secret = a.grow(4096).ok()?;
        a.write_user(secret, b"top secret").ok()?;
        let pid = sched.spawn(a);
        // task 接口：睡眠的进程不就绪，醒来后又就绪
        let now = crate::clock::millis();
        sched.block(pid, now + 5);
        let blocked = sched.next_ready(0).is_none();
        sched.wake(now + 10);
        let woke = sched.next_ready(0) == Some(pid);
        let addr = format!("{secret:#x}");
        let c = Case {
            name: "isolation: process B reads process A's secret page",
            elf: EVIL,
            args: &["peek", &addr],
            fuel: 100_000,
            mem: 0,
            caps: &[],
            mounts: &[],
            code: 139,
            want: &["segmentation fault", "unmapped"],
        };
        run_case(t, &c);
        let a = sched.get(pid)?;
        let intact = a.0.read_user(secret, 10)? == b"top secret"
            && secret >= HEAP_BASE + (1 << 20)
            && blocked
            && woke;
        a.1 = crate::process::State::Exited(0);
        sched.remove(pid);
        Some(intact)
    })()
    .unwrap_or(false);
    let leaked = before as i64
        - crate::mm::free_bytes() as i64
        - (crate::heap::HEAP.grown() - grown0) as i64;
    t.check(
        "isolation: process A's memory is intact; all process frames are freed",
        ok && leaked == 0,
        &format!("leaked {leaked} bytes"),
    );
}

pub fn run_all(_boot: &crate::pvh::BootInfo) -> bool {
    let mut t = Tally { ok: 0, n: 0 };
    mm_tests(&mut t);
    paging_tests(&mut t);
    let _ = crate::vfs::mkdir("/run/selftest", 0o755, Cred::ROOT, true);
    let mounts = [LocalMount {
        path: "/work".into(),
        prefix: "/run/selftest".into(),
        read_only: false,
        cap: 0,
    }];
    let none: &[LocalMount] = &[];
    let k = |name, args, code, want| Case {
        name,
        elf: EVIL,
        args,
        fuel: 100_000,
        mem: 0,
        caps: &[],
        mounts: none,
        code,
        want,
    };
    let cases = [
        Case {
            name: "hello: output, argv, env, exit code",
            elf: HELLO,
            args: &["exit=3"],
            fuel: 100_000,
            mem: 0,
            caps: &[],
            mounts: none,
            code: 3,
            want: &[
                "hello from user mode",
                "args: /bin/hello exit=3",
                "env GREETING=hi",
            ],
        },
        Case {
            name: "hello: stdin",
            elf: HELLO,
            args: &["echo"],
            fuel: 100_000,
            mem: 0,
            caps: &[],
            mounts: none,
            code: 0,
            want: &["stdin: line one", "stdin: line two"],
        },
        k(
            "evil kwrite: write to kernel memory",
            &["kwrite"],
            139,
            &["kernel memory"],
        ),
        k(
            "evil kread: read kernel memory",
            &["kread"],
            139,
            &["kernel memory"],
        ),
        k(
            "evil kexec: jump into kernel code",
            &["kexec"],
            139,
            &["instruction fetch"],
        ),
        k("evil null: null pointer", &["null"], 139, &["null pointer"]),
        k(
            "evil cli: privileged instruction",
            &["cli"],
            139,
            &["general protection"],
        ),
        k(
            "evil hlt: privileged instruction",
            &["hlt"],
            139,
            &["general protection"],
        ),
        k("evil io: port I/O", &["io"], 139, &["general protection"]),
        k("evil msr: rdmsr", &["msr"], 139, &["general protection"]),
        k(
            "evil stack: stack overflow",
            &["stack"],
            139,
            &["stack overflow"],
        ),
        k(
            "evil badptr: kernel pointers to syscalls get EFAULT",
            &["badptr"],
            0,
            &["= -14"],
        ),
        Case {
            name: "evil spin: CPU time limit (timer preemption)",
            fuel: 3000,
            ..k("", &["spin"], 152, &["CPU time limit exceeded"])
        },
        Case {
            name: "evil bigmem: memory limit",
            mem: 8 << 20,
            ..k("", &["bigmem"], 2, &["grow failed after"])
        },
        Case {
            name: "systest: syscalls, tools with caps, VFS files and directories",
            elf: SYSTEST,
            args: &["/work"],
            fuel: 1_000_000,
            mem: 0,
            caps: &["kv"],
            mounts: &mounts,
            code: 0,
            want: &["systest: ", " ok"],
        },
        Case {
            name: "not an ELF file",
            elf: b"#!/bin/sh\necho hi\n",
            args: &[],
            fuel: 100_000,
            mem: 0,
            caps: &[],
            mounts: none,
            code: 126,
            want: &["not an ELF file"],
        },
    ];
    for c in &cases {
        run_case(&mut t, c);
    }
    isolation_test(&mut t);
    every_cpu_test(&mut t);
    crate::println!(
        "[selftest] memory + user mode: {}/{} pass, {} MiB free",
        t.ok,
        t.n,
        crate::free_mem_bytes() >> 20
    );
    t.ok == t.n
}

/// 在一个内核线程里跑一个用户程序（不经节点 agent），返回退出码。
fn run_prog(elf: &[u8], argv: &[&str], fuel: u64) -> i64 {
    let env = BTreeMap::new();
    let spec = ProcSpec {
        elf,
        argv: argv.iter().map(|s| s.to_string()).collect(),
        env: &env,
        caps: &[],
        fuel,
        mem: 0,
        mounts: &[],
        uid: 0,
        gid: 0,
        max_out: 64 * 1024,
        rt: None,
        image: None,
    };
    let mut host = TestHost {
        kv: BTreeMap::new(),
        stdin: VecDeque::new(),
    };
    match KernelProcs::new().run(&spec, &mut host) {
        Ok(e) => match e.stack.first() {
            Some(Value::Int(n)) => *n,
            _ => -1,
        },
        Err(_) => -1,
    }
}

/// 每个 CPU 上同时跑用户程序：每个 CPU 一个绑定的线程，依次跑 hello（退出码 3）、死循环被时钟中断
/// 打断直到 CPU 时间用完（152）、写内核内存被杀（139）。检查每 CPU 的 GDT/TSS、SYSCALL 的 MSR、
/// `swapgs` 和陷入后回到正确的线程（线程结束时还在自己的 CPU 上）。
fn every_cpu_test(t: &mut Tally) {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};
    let n = crate::sched::ncpus();
    let done = Arc::new(AtomicUsize::new(0));
    let results: Arc<crate::sync::SpinLock<Vec<String>>> =
        Arc::new(crate::sync::SpinLock::new(Vec::new()));
    for c in 0..n {
        let (done, results) = (done.clone(), results.clone());
        crate::sched::spawn(&format!("user-cpu{c}"), 1, Some(c), move || {
            let a = run_prog(HELLO, &["/bin/hello", "exit=3"], 100_000);
            let b = run_prog(EVIL, &["/bin/evil", "spin"], 3000);
            let k = run_prog(EVIL, &["/bin/evil", "kwrite"], 100_000);
            let here = crate::sched::this_cpu();
            let r = if (a, b, k) == (3, 152, 139) && here == c {
                String::new()
            } else {
                format!("cpu{c}: exits {a}/{b}/{k} (want 3/152/139), ended on cpu{here}")
            };
            results.lock().push(r);
            done.fetch_add(1, Ordering::Release);
        });
    }
    let deadline = crate::clock::millis() + 20_000;
    while done.load(Ordering::Acquire) < n && crate::clock::millis() < deadline {
        crate::sched::sleep_ms(10);
    }
    let r = results.lock();
    let bad: Vec<&String> = r.iter().filter(|x| !x.is_empty()).collect();
    t.check(
        "user processes on every cpu at once",
        r.len() == n && bad.is_empty(),
        &format!(
            "{} of {n} cpu(s) ran hello, a preempted spin and a killed kwrite{}",
            r.len(),
            if bad.is_empty() {
                String::new()
            } else {
                format!(": {bad:?}")
            }
        ),
    );
}

// ------------------------------------------------------------------ 文件系统断电测试

fn content(i: u64) -> Vec<u8> {
    let len = (i * 977 % 20_000) as usize;
    let mut v = format!("v{i} {len}\n").into_bytes();
    v.extend(core::iter::repeat_n((i % 251) as u8, len));
    let sum: u64 = v.iter().map(|b| *b as u64).sum();
    v.extend(format!("\nend {sum}\n").into_bytes());
    v
}

fn valid(d: &[u8]) -> Option<u64> {
    let s = core::str::from_utf8(&d[..d.iter().position(|b| *b == b'\n')?]).ok()?;
    let i: u64 = s.strip_prefix('v')?.split(' ').next()?.parse().ok()?;
    (content(i) == d).then_some(i)
}

/// 回写的断电测试里一个日志文件的第 `i` 条记录（定长 12 字节）
fn wb_record(i: u64) -> Vec<u8> {
    format!("r{i:010}\n").into_bytes()
}

/// 拿着 VFS 的锁用根文件系统（后台的回写线程也会拿这把锁碰它）
fn with_root<T>(f: impl FnOnce(&mut dyn crate::vfs::FileSystem) -> T) -> T {
    crate::vfs::with_root(|r| f(r.expect("the disk is mounted")))
}

/// `fstest=write`：不停地改写一组文件、建删目录（脚本在中途杀掉 QEMU）；
/// `fstest=check`：开机挂载（必要时重放日志）后做一致性检查，每个文件都必须是某一次完整写入的内容。
/// `fstest=wb`：经回写缓存往 4 个日志文件里追加定长记录（每个文件每 7 条 fsync 一次，打出 fsync 过几条），
/// 每 25 条写一个临时文件、改名盖掉 `/wb/cfg`（改名返回以后它一定是完整的新内容）；
/// `fstest=wbcheck`：一致性检查，每个日志文件必须是从 0 开始连续的完整记录（某一次回写以后的样子），
/// 打出每个文件有几条、cfg 是第几版（脚本和写的时候打出来的 fsync 过的条数比）。
pub fn fs_crash_test(mode: &str, n: u64) -> ! {
    if crate::vfs::root().is_none() {
        crate::println!("[fstest] FAIL: no disk");
        crate::io::qemu_exit(0x11);
        crate::io::halt_forever()
    }
    let c = Cred::ROOT;
    match mode {
        "write" => {
            let _ = with_root(|r| r.mkdir("/crash", 0o755, c, true));
            for i in 0..n {
                let f = format!("/crash/f{}", i % 8);
                if let Err(e) = with_root(|r| r.write_file(&f, &content(i), c)) {
                    crate::println!("[fstest] write {f}: {e}");
                }
                if i % 5 == 0 {
                    let _ = with_root(|r| r.mkdir(&format!("/crash/d{i}"), 0o700, c, false));
                    let _ = with_root(|r| r.write_file(&format!("/crash/d{i}/x"), &content(i), c));
                }
                if i % 5 == 0 && i >= 10 {
                    let _ = with_root(|r| r.remove(&format!("/crash/d{}/x", i - 10), c));
                    let _ = with_root(|r| r.remove(&format!("/crash/d{}", i - 10), c));
                }
                crate::println!("[fstest] wrote {i}");
            }
            crate::println!("[fstest] write done");
            crate::io::qemu_exit(0x10);
            crate::io::halt_forever()
        }
        "wb" => {
            let _ = with_root(|r| r.mkdir("/wb", 0o755, c, true));
            for i in 0..n {
                let k = i % 4;
                let f = format!("/wb/f{k}");
                let rec = i / 4;
                if let Err(e) = with_root(|r| {
                    r.write_at(
                        &f,
                        0,
                        &wb_record(rec),
                        ak_proto::akfs2::O_APPEND | ak_proto::akfs2::O_CREATE,
                        0o644,
                        c,
                    )
                }) {
                    crate::println!("[fstest] write {f}: {e}");
                }
                if rec % 7 == 6 {
                    match with_root(|r| r.fsync(&f, c)) {
                        Ok(()) => crate::println!("[fstest] synced f{k} {}", rec + 1),
                        Err(e) => crate::println!("[fstest] fsync {f}: {e}"),
                    }
                }
                if i % 25 == 24 {
                    let v = i / 25;
                    let body = format!("cfg {v}\n{}\nend\n", "x".repeat((v as usize * 37) % 3000));
                    let ok = with_root(|r| {
                        r.write_at(
                            "/wb/cfg.tmp",
                            0,
                            body.as_bytes(),
                            ak_proto::akfs2::O_CREATE | ak_proto::akfs2::O_TRUNC,
                            0o644,
                            c,
                        )?;
                        r.rename("/wb/cfg.tmp", "/wb/cfg", c)
                    });
                    match ok {
                        Ok(()) => crate::println!("[fstest] renamed cfg {v}"),
                        Err(e) => crate::println!("[fstest] cfg {v}: {e}"),
                    }
                }
                crate::println!("[fstest] wrote {i}");
            }
            crate::println!("[fstest] write done");
            crate::io::qemu_exit(0x10);
            crate::io::halt_forever()
        }
        "wbcheck" => {
            let fsck = with_root(|r| r.check());
            let mut ok = fsck.is_ok();
            let mut counts = Vec::new();
            for k in 0..4 {
                let d = with_root(|r| r.read_at(&format!("/wb/f{k}"), 0, 1 << 24, c))
                    .unwrap_or_default();
                let m = (d.len() / 12) as u64;
                let good = d.len() % 12 == 0
                    && (0..m)
                        .all(|i| d[i as usize * 12..(i as usize + 1) * 12] == wb_record(i)[..]);
                if !good {
                    crate::println!(
                        "[fstest] f{k}: {} bytes are not whole consecutive records",
                        d.len()
                    );
                    ok = false;
                }
                counts.push(format!("f{k} {m}"));
            }
            let cfg = with_root(|r| r.read_at("/wb/cfg", 0, 1 << 20, c)).unwrap_or_default();
            let cfg = String::from_utf8_lossy(&cfg).into_owned();
            let ver = cfg
                .strip_prefix("cfg ")
                .and_then(|x| x.split('\n').next())
                .and_then(|v| v.parse::<u64>().ok());
            let cfg_ok = match ver {
                Some(v) => {
                    cfg == format!("cfg {v}\n{}\nend\n", "x".repeat((v as usize * 37) % 3000))
                }
                None => cfg.is_empty(),
            };
            if !cfg_ok {
                crate::println!("[fstest] cfg is torn: {} bytes", cfg.len());
                ok = false;
            }
            crate::println!(
                "[fstest] wbcheck: fsck {fsck:?}, records {}, cfg {}",
                counts.join(" "),
                ver.map(|v| format!("{v}")).unwrap_or_else(|| "none".into())
            );
            crate::println!("[fstest] {}", if ok { "PASS" } else { "FAIL" });
            crate::io::qemu_exit(if ok { 0x10 } else { 0x11 });
            crate::io::halt_forever()
        }
        "ls" => {
            // 列出整个磁盘（迁移测试用）并做一致性检查
            for (f, len) in with_root(|r| r.walk_files("/")).unwrap_or_default() {
                let st = with_root(|r| r.stat(&f, c));
                let head = with_root(|r| r.read_at(&f, 0, 32, c))
                    .map(|d| String::from_utf8_lossy(&d).into_owned())
                    .unwrap_or_default();
                crate::println!(
                    "[fstest] {f} {len} bytes mode {:o} uid {}: {head:?}",
                    st.as_ref().map(|s| s.mode & 0o7777).unwrap_or(0),
                    st.map(|s| s.uid).unwrap_or(0)
                );
            }
            let fsck = with_root(|r| r.check());
            crate::println!("[fstest] fsck {fsck:?}");
            crate::println!("[fstest] {}", if fsck.is_ok() { "PASS" } else { "FAIL" });
            crate::io::qemu_exit(if fsck.is_ok() { 0x10 } else { 0x11 });
            crate::io::halt_forever()
        }
        _ => {
            let fsck = with_root(|r| r.check());
            let mut good = 0;
            let mut bad = Vec::new();
            for (f, _) in with_root(|r| r.walk_files("/crash")).unwrap_or_default() {
                match with_root(|r| r.read_at(&f, 0, 1 << 20, c))
                    .ok()
                    .and_then(|d| valid(&d))
                {
                    Some(_) => good += 1,
                    None => bad.push(f),
                }
            }
            let ok = fsck.is_ok() && bad.is_empty() && good > 0;
            crate::println!(
                "[fstest] check: fsck {:?}, {good} file(s) hold a complete version, {} torn: {:?}",
                fsck,
                bad.len(),
                bad
            );
            crate::println!("[fstest] {}", if ok { "PASS" } else { "FAIL" });
            crate::io::qemu_exit(if ok { 0x10 } else { 0x11 });
            crate::io::halt_forever()
        }
    }
}

#[inline(never)]
#[allow(unconditional_recursion)]
fn overflow(n: u64) -> u64 {
    let pad = [n; 128];
    core::hint::black_box(&pad);
    overflow(n + 1) + pad[7]
}

/// `crashtest=panic|null|stack|kstack|dfault`：故意让内核崩溃（测崩溃转储和崩溃记录）。
pub fn crash_test(kind: &str) -> ! {
    crate::println!("[crashtest] crashing the kernel on purpose: {kind}");
    match kind {
        "null" => unsafe {
            core::ptr::write_volatile(8 as *mut u64, 1);
        },
        "stack" => {
            crate::println!("{}", overflow(0));
        }
        // 内核线程的栈溢出、双重错误（见 edgetest.rs）
        "kstack" | "dfault" => crate::edgetest::crash(kind),
        _ => {}
    }
    panic!("crash test requested on the kernel command line ({kind})")
}
