//! 进出内核的边界测试（`edgetest=…`，scripts/kernel-edge-test.sh 驱动），以及
//! `crashtest=kstack|dfault` 两种崩溃。
//!
//! - `edgetest=1`：
//!   1. 每个 CPU 给自己发 NMI、启动处理器给其余 CPU 发 NMI（本地 APIC，xAPIC 和 x2APIC 两条路径）；
//!      在内核态换成用户的 GS（和 SYSCALL 入口的窗口一样）时来 NMI，偏执入口换对 GS；
//!   2. NMI 嵌套：NMI 处理里给自己再发一个 NMI、执行 int3，int3 返回时解除 NMI 屏蔽，第二个 NMI
//!      嵌套进来，外层收尾时再跑一遍（entry.rs）；
//!   3. 用户态的 int3、ud2、TF 单步（进程被杀）、带着 TF 做 SYSCALL（进程正常退出）；
//!   4. 返回地址非规范的进程（ELF 入口改成非规范地址）：进之前被认出来；关掉检查直接 iretq 时
//!      不管 CPU 在 ring 0 还是 ring 3 报错，进程都被杀、内核照常；
//!   5. iretq 回 ring 3 在 ring 0 出 #GP（iret 帧的 SS 不对）：GS 已经是用户的，修复路径按用户态陷入处理；
//!   6. NMI 风暴：每个 CPU 一个线程不停地给下一个 CPU 和自己发 NMI（时不时做一次嵌套；`extnmi=1` 时
//!      脚本还经 QEMU 监视器从 LINT1 送 NMI），同时每个 CPU
//!      两个不绑定的线程轮流跑用户程序：寄存器 / XMM 完整性检查（系统调用、空转被中断和 NMI 打断、
//!      睡眠换 CPU）、空指针、int3、ud2。最后检查：用户程序都按预期结束，NMI 在每个 CPU 上都处理过
//!      （包括打断用户态的），GS 基址从没错过、进出用户态后每 CPU 数据一致、中断从没打断 IST 栈，
//!      多 CPU 时进程换过 CPU。
//! - `edgetest=mce`：机器检查（QEMU 监视器的 `mce` 命令注入）：先在第二个 CPU 上让用户程序一直跑在
//!   用户态，注入后进程被杀、内核照常（脚本用 `mce -b` 广播时，别的 CPU 收到的那份没有打开报告的银行，
//!   忽略、接着跑）；然后 CPU 都空闲在内核里，再注入一次：内核态的机器检查停机、写崩溃记录。
use crate::process::{Process, Trap};
use crate::syscall::KernelProcs;
use ak_agent::{ProcSpec, ProcessRuntime};
use ak_vm::Value;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub static EDGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/edge"));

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
            "[edgetest] {} {what}{}{detail}",
            if good { "ok  " } else { "FAIL" },
            if detail.is_empty() { "" } else { ": " }
        );
    }
}

/// 跑一个用户程序（并发模式：用户代码在大锁外，`sleep` 真的睡、线程可以换 CPU），返回 (退出码, 输出和原因)。
fn run_prog(elf: &[u8], argv: &[&str], fuel: u64) -> (i64, String) {
    let env = BTreeMap::new();
    let spec = ProcSpec {
        elf,
        argv: argv.iter().map(|s| s.to_string()).collect(),
        env: &env,
        caps: &[],
        fuel,
        mem: 16 << 20,
        mounts: &[],
        uid: 0,
        gid: 0,
        max_out: 16 * 1024,
        rt: Some(&crate::rt::RT),
        image: None,
    };
    crate::rt::AGENT.lock();
    let r = KernelProcs::new().run(&spec, &mut ak_vm::NoHost);
    crate::rt::AGENT.unlock();
    match r {
        Ok(e) => {
            let code = match e.stack.first() {
                Some(Value::Int(n)) => *n,
                _ => -1,
            };
            let why = e.result.err().unwrap_or_default();
            (code, format!("{}{why}", e.out))
        }
        Err(e) => (-1, e),
    }
}

fn wait(cond: impl Fn() -> bool, ms: u64) -> bool {
    let deadline = crate::clock::millis() + ms;
    while !cond() {
        if crate::clock::millis() > deadline {
            return false;
        }
        crate::sched::sleep_ms(1);
    }
    true
}

fn nmis(c: usize) -> u64 {
    crate::entry::NMIS[c].load(Ordering::Relaxed)
}

fn apic_of(c: usize) -> u32 {
    crate::sched::cpu(c).apic_id
}

/// 在每个 CPU 上（绑定的线程）跑一次 `f(cpu)`，等全部跑完，返回结果。
fn on_each_cpu(f: fn(usize) -> bool) -> Vec<bool> {
    let n = crate::sched::ncpus();
    let done = Arc::new(AtomicUsize::new(0));
    let res: Arc<crate::sync::SpinLock<Vec<(usize, bool)>>> =
        Arc::new(crate::sync::SpinLock::new(Vec::new()));
    for c in 0..n {
        let (done, res) = (done.clone(), res.clone());
        crate::sched::spawn(&format!("edge-cpu{c}"), 1, Some(c), move || {
            let ok = f(c) && crate::sched::this_cpu() == c;
            res.lock().push((c, ok));
            done.fetch_add(1, Ordering::Release);
        });
    }
    wait(|| done.load(Ordering::Acquire) == n, 20_000);
    let mut r = res.lock().clone();
    r.sort();
    let mut out: Vec<bool> = r.into_iter().map(|(_, ok)| ok).collect();
    out.resize(n, false);
    out
}

fn self_nmi(c: usize) -> bool {
    let before = nmis(c);
    crate::apic::send_nmi(apic_of(c));
    let t0 = crate::clock::millis();
    while nmis(c) == before && crate::clock::millis() < t0 + 1000 {
        core::hint::spin_loop();
    }
    nmis(c) > before
}

fn nested_nmi(c: usize) -> bool {
    let before = crate::entry::NEST_DONE[c].load(Ordering::Relaxed);
    let n0 = nmis(c);
    crate::entry::request_nest(c);
    crate::apic::send_nmi(apic_of(c));
    let t0 = crate::clock::millis();
    while (crate::entry::NEST_DONE[c].load(Ordering::Relaxed) == before || nmis(c) < n0 + 2)
        && crate::clock::millis() < t0 + 1000
    {
        core::hint::spin_loop();
    }
    // 外层 + 收尾时重跑的一遍：至少两次处理
    crate::entry::NEST_DONE[c].load(Ordering::Relaxed) > before && nmis(c) >= n0 + 2
}

/// 把 ELF 的入口改成非规范地址（静态 PIE：入口 = 装载基址 + e_entry）
fn noncanonical_elf() -> Vec<u8> {
    let mut e = EDGE.to_vec();
    e[24..32].copy_from_slice(&0x4000_0000_0000_0000u64.to_le_bytes());
    e
}

fn counter(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

fn basic_tests(t: &mut Tally) {
    use crate::entry::*;
    let n = crate::sched::ncpus();
    let r = on_each_cpu(self_nmi);
    t.check(
        "self-NMI on every cpu",
        r.iter().all(|x| *x),
        &format!("{n} cpu(s), {} apic, results {r:?}", crate::apic::mode()),
    );
    if n > 1 {
        let before: Vec<u64> = (1..n).map(nmis).collect();
        for c in 1..n {
            crate::apic::send_nmi(apic_of(c));
        }
        let got = wait(|| (1..n).all(|c| nmis(c) > before[c - 1]), 2000);
        t.check(
            "NMI IPIs from cpu0 to every other cpu",
            got,
            &format!(
                "{} cpu(s) answered",
                (1..n).filter(|&c| nmis(c) > before[c - 1]).count()
            ),
        );
    }
    // CR2 在 NMI 里保存：NMI 处理里改写了 CR2（像缺了一次页），返回时被打断的代码看到的还是原来的值
    let r = on_each_cpu(|c| {
        let restored = counter(&NMI_CR2_RESTORED);
        let want = 0x0000_7fff_dead_b000u64 + ((c as u64) << 12);
        let flags = crate::sync::irq_save();
        write_cr2(want);
        CR2_CLOBBER[c].store(true, Ordering::Release);
        let before = nmis(c);
        crate::apic::send_nmi(apic_of(c));
        let mut spins = 0u64;
        while nmis(c) == before && spins < 200_000_000 {
            core::hint::spin_loop();
            spins += 1;
        }
        let got = read_cr2();
        crate::sync::irq_restore(flags);
        nmis(c) > before && got == want && counter(&NMI_CR2_RESTORED) > restored
    });
    t.check(
        "CR2 is saved across an NMI (the handler clobbers CR2 as a page fault would; the interrupted code sees its own value)",
        r.iter().all(|x| *x),
        &format!("{} cpu(s), restored {}", r.len(), counter(&NMI_CR2_RESTORED)),
    );
    let (nested, repeats, bp) = (
        counter(&AK_NMI_NESTED),
        counter(&AK_NMI_REPEATS),
        counter(&KERNEL_BP),
    );
    let r = on_each_cpu(nested_nmi);
    t.check(
        "nested NMI (int3 inside the NMI handler unmasks NMIs, a pending NMI nests, the outer one repeats)",
        r.iter().all(|x| *x)
            && counter(&AK_NMI_NESTED) >= nested + n as u64
            && counter(&AK_NMI_REPEATS) >= repeats + n as u64
            && counter(&KERNEL_BP) >= bp + n as u64,
        &format!(
            "nested +{} repeats +{} kernel int3 +{}",
            counter(&AK_NMI_NESTED) - nested,
            counter(&AK_NMI_REPEATS) - repeats,
            counter(&KERNEL_BP) - bp
        ),
    );
    let r = on_each_cpu(|_| crate::entry::nmi_in_swapgs_window() == 1 && gs_is_kernel());
    t.check(
        "NMI in the swapgs window (ring 0 with the user's GS): the paranoid entry switches GS and back",
        r.iter().all(|x| *x),
        &format!("results {r:?}"),
    );
    t.check(
        "GS base was the kernel's in every NMI so far",
        counter(&GS_BAD) == 0,
        "",
    );

    // 用户态的 int3 / ud2 / 单步
    for (arg, code, want) in [
        ("int3", 133, "breakpoint"),
        ("ud2", 132, "illegal instruction"),
        ("tf", 133, "debug trap (single step)"),
        ("tfsys", 0, "survived a single step across syscall"),
    ] {
        let (c, out) = run_prog(EDGE, &["/bin/edge", arg], 100_000);
        t.check(
            &format!("user {arg}"),
            c == code && out.contains(want),
            &format!("exit {c} (want {code}): {}", out.trim()),
        );
    }
    crate::println!(
        "[edgetest]      single steps on the syscall entry ignored: {}",
        counter(&ENTRY_DB)
    );

    // 返回地址非规范：进之前认出来
    let bad = noncanonical_elf();
    let (c, out) = run_prog(&bad, &["/bin/edge"], 100_000);
    t.check(
        "a process whose return rip is non-canonical is killed before iretq",
        c == 139 && out.contains("not canonical"),
        &format!("exit {c}: {}", out.trim()),
    );
    // 关掉检查直接 iretq：Intel 在 ring 0 报 #GP（走 ak_bad_iret），AMD / TCG 在 ring 3 报
    let irets = counter(&BAD_IRETS);
    let r = match Process::spawn(&bad, &["/bin/edge"], &[], 16 << 20) {
        Ok(mut p) => {
            let trap = p.enter_via(0, crate::process::default_enter(), false);
            let gs_ok = gs_is_kernel();
            (
                format!("{trap:?}"),
                matches!(trap, Trap::Fault { .. }) && gs_ok,
            )
        }
        Err(e) => (format!("{e:?}"), false),
    };
    t.check(
        "iretq to a non-canonical rip without the check: the process faults, the kernel keeps running",
        r.1,
        &format!(
            "{}, {}",
            r.0,
            if counter(&BAD_IRETS) > irets {
                "faulted in ring 0 at iretq (fixed up as a user fault)"
            } else {
                "faulted in ring 3"
            }
        ),
    );
    // iretq 回 ring 3 在 ring 0 出错（SS 不对）：修复路径
    let irets = counter(&BAD_IRETS);
    let r = match Process::spawn(crate::selftest::HELLO, &["/bin/hello"], &[], 16 << 20) {
        Ok(mut p) => {
            let t1 = p.enter_via(0, crate::entry::ak_edge_enter_bad_ss, true);
            let gs_ok = gs_is_kernel();
            // 同一个进程之后还能正常进用户态（hello 第一件事是 write）；
            // 第一条系统调用之前来了时钟中断或 NMI 是正常的抢占，接着进就是
            let mut t2 = p.enter(0);
            for _ in 0..100 {
                if t2 != Trap::Preempt {
                    break;
                }
                t2 = p.enter(0);
            }
            (
                format!("{t1:?} then {t2:?}"),
                matches!(
                    t1,
                    Trap::Fault {
                        vector: 13,
                        error: 0x10,
                        ..
                    }
                ) && t2 == Trap::Syscall
                    && gs_ok,
            )
        }
        Err(e) => (format!("{e:?}"), false),
    };
    t.check(
        "iretq that faults in ring 0 with the user's GS: fixed up as a #GP of the process",
        r.1 && counter(&BAD_IRETS) == irets + 1,
        &r.0,
    );
}

fn gs_is_kernel() -> bool {
    let c = crate::sched::this_cpu();
    // GS 基址是每 CPU 数据的别名地址（见 paging.rs）
    unsafe {
        crate::io::rdmsr(0xC000_0101)
            == crate::paging::alias(crate::sched::cpu(c) as *const _ as u64)
    }
}

struct Stress {
    /// 主线程判断够了以后置位，风暴线程和用户线程看到就收工
    stop: core::sync::atomic::AtomicBool,
    runs: AtomicU64,
    bad: crate::sync::SpinLock<Vec<String>>,
    migrations: AtomicU64,
    cpus_seen: AtomicU64,
    sent: AtomicU64,
    workers: AtomicUsize,
}

/// `ext`：脚本同时经 QEMU 监视器的 `nmi` 命令从外面（LINT1）送 NMI。单 CPU 时只有这样 NMI 才能
/// 打进用户态（自己给自己发的 NMI 在发的那条指令之后马上就到，还在内核里）。
fn stress(t: &mut Tally, secs: u64, ext: bool) {
    use crate::entry::*;
    let n = crate::sched::ncpus();
    let before_user: u64 = (0..n).map(|c| NMIS_USER[c].load(Ordering::Relaxed)).sum();
    let before_win: u64 = (0..n).map(|c| NMIS_WINDOW[c].load(Ordering::Relaxed)).sum();
    let before: Vec<u64> = (0..n).map(nmis).collect();
    let nested0 = counter(&AK_NMI_NESTED);
    let s = Arc::new(Stress {
        stop: core::sync::atomic::AtomicBool::new(false),
        runs: AtomicU64::new(0),
        bad: crate::sync::SpinLock::new(Vec::new()),
        migrations: AtomicU64::new(0),
        cpus_seen: AtomicU64::new(0),
        sent: AtomicU64::new(0),
        workers: AtomicUsize::new(0),
    });
    crate::println!(
        "[edgetest] NMI storm for {secs} s on {n} cpu(s) while user processes make syscalls and faults"
    );
    for c in 0..n {
        let s2 = s.clone();
        s.workers.fetch_add(1, Ordering::AcqRel);
        crate::sched::spawn(&format!("nmi-storm{c}"), 1, Some(c), move || {
            let next = apic_of((c + 1) % n);
            let me = apic_of(c);
            let mut i = 0u64;
            while !s2.stop.load(Ordering::Acquire) {
                for _ in 0..16 {
                    crate::apic::send_nmi(next);
                    crate::apic::send_nmi(me);
                }
                if i % 4 == 0 {
                    crate::entry::request_nest(c);
                    crate::apic::send_nmi(me);
                }
                s2.sent.fetch_add(33, Ordering::Relaxed);
                i += 1;
                if n == 1 {
                    // 单 CPU：给用户程序留出时间，外部 NMI 才有机会打在用户态
                    crate::sched::sleep_ms(1);
                } else {
                    crate::sched::yield_now();
                }
            }
            s2.workers.fetch_sub(1, Ordering::AcqRel);
        });
        for k in 0..2 {
            let s2 = s.clone();
            s.workers.fetch_add(1, Ordering::AcqRel);
            crate::sched::spawn(&format!("edge-user{c}.{k}"), 1, None, move || {
                let mut j = 0u64;
                while !s2.stop.load(Ordering::Acquire) {
                    let (argv, code, want): (&[&str], i64, &str) = match j % 4 {
                        0 | 2 => (&["/bin/edge", "stress", "64"], 0, "stress ok"),
                        1 => (&["/bin/evil", "null"], 139, "null pointer"),
                        _ => (
                            if j % 8 == 3 {
                                &["/bin/edge", "int3"]
                            } else {
                                &["/bin/edge", "ud2"]
                            },
                            if j % 8 == 3 { 133 } else { 132 },
                            "killed",
                        ),
                    };
                    let elf = if argv[0] == "/bin/evil" {
                        crate::selftest::EVIL
                    } else {
                        EDGE
                    };
                    let (c2, out) = run_prog(elf, argv, 2_000_000);
                    s2.runs.fetch_add(1, Ordering::Relaxed);
                    if c2 != code || !out.contains(want) {
                        s2.bad.lock().push(format!(
                            "{}: exit {c2} (want {code}): {}",
                            argv.join(" "),
                            out.trim()
                        ));
                    }
                    if let Some(m) = parse_after(&out, "migrations ") {
                        s2.migrations.fetch_add(m, Ordering::Relaxed);
                    }
                    if let Some(m) = parse_hex_after(&out, "cpus 0x") {
                        s2.cpus_seen.fetch_or(m, Ordering::Relaxed);
                    }
                    j += 1;
                }
                s2.workers.fetch_sub(1, Ordering::AcqRel);
            });
        }
    }
    // 至少跑 `secs` 秒；宿主机很忙（TCG、和别的测试抢 CPU）时客户机拿到的时间少，再延长到每个 CPU
    // 都处理过 NMI、有 NMI 打进过用户态（单 CPU 且没有外部 NMI 时打不进去，见上面）、用户程序跑了
    // 每个 CPU 至少 4 个为止，最多再等 120 秒
    let t0 = crate::clock::millis();
    let enough = || {
        let user: u64 = (0..n)
            .map(|c| NMIS_USER[c].load(Ordering::Relaxed))
            .sum::<u64>()
            - before_user;
        (0..n).all(|c| nmis(c) > before[c])
            && (user > 0 || (n == 1 && !ext))
            && s.runs.load(Ordering::Relaxed) >= 4 * n as u64
    };
    wait(
        || crate::clock::millis() >= t0 + secs * 1000 && enough(),
        secs * 1000 + 120_000,
    );
    s.stop.store(true, Ordering::Release);
    wait(|| s.workers.load(Ordering::Acquire) == 0, 120_000);
    crate::println!(
        "[edgetest]      storm ran {} ms",
        crate::clock::millis() - t0
    );
    let bad = s.bad.lock().clone();
    let runs = s.runs.load(Ordering::Relaxed);
    t.check(
        "user processes under the NMI storm: registers and xmm intact, faults killed cleanly",
        s.workers.load(Ordering::Acquire) == 0 && bad.is_empty() && runs >= n as u64,
        &format!(
            "{runs} runs, {} failed{}",
            bad.len(),
            bad.first()
                .map(|b| format!(" (first: {b})"))
                .unwrap_or_default()
        ),
    );
    let got: Vec<u64> = (0..n).map(|c| nmis(c) - before[c]).collect();
    let user: u64 = (0..n)
        .map(|c| NMIS_USER[c].load(Ordering::Relaxed))
        .sum::<u64>()
        - before_user;
    let win: u64 = (0..n)
        .map(|c| NMIS_WINDOW[c].load(Ordering::Relaxed))
        .sum::<u64>()
        - before_win;
    t.check(
        "every cpu handled NMIs during the storm, some of them interrupting user mode",
        got.iter().all(|&x| x > 0) && (user > 0 || (n == 1 && !ext)),
        &format!(
            "{} sent, handled per cpu {got:?}, {user} in user mode, {win} in a swapgs window, {} nested",
            s.sent.load(Ordering::Relaxed),
            counter(&AK_NMI_NESTED) - nested0
        ),
    );
    t.check(
        "GS base right in every NMI, per-cpu data consistent after every return from user mode, no interrupt on an IST stack",
        counter(&GS_BAD) == 0 && counter(&PERCPU_BAD) == 0 && counter(&IRQ_ON_IST) == 0,
        &format!(
            "gs_bad {} percpu_bad {} irq_on_ist {}",
            counter(&GS_BAD),
            counter(&PERCPU_BAD),
            counter(&IRQ_ON_IST)
        ),
    );
    if n > 1 {
        let m = s.migrations.load(Ordering::Relaxed);
        let seen = s.cpus_seen.load(Ordering::Relaxed);
        t.check(
            "user processes migrated between cpus (rdtscp) with per-cpu data still right",
            m > 0 && seen.count_ones() > 1,
            &format!("{m} migrations, cpus seen {seen:#x}"),
        );
    }
}

fn parse_after(s: &str, key: &str) -> Option<u64> {
    let i = s.find(key)? + key.len();
    let d: String = s[i..].chars().take_while(|c| c.is_ascii_digit()).collect();
    d.parse().ok()
}

fn parse_hex_after(s: &str, key: &str) -> Option<u64> {
    let i = s.find(key)? + key.len();
    let d: String = s[i..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    u64::from_str_radix(&d, 16).ok()
}

/// `edgetest=1|mce`（命令行 `edgesecs=N` 改 NMI 风暴的时长，默认 8 秒）。
pub fn run(mode: &str, boot: &crate::pvh::BootInfo) -> ! {
    crate::entry::CHECKS.store(true, Ordering::Release);
    if mode == "mce" {
        mce_test();
    }
    let secs = boot
        .arg("edgesecs")
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    let mut t = Tally { ok: 0, n: 0 };
    if !crate::apic::enabled() {
        crate::println!("[edgetest] FAIL: needs the local APIC (not irq=poll)");
        crate::io::qemu_exit(0x11);
    }
    basic_tests(&mut t);
    stress(&mut t, secs, boot.arg("extnmi") == Some("1"));
    crate::println!(
        "[edgetest] {}; {} guarded kernel stack slot(s) in use",
        crate::entry::summary(),
        crate::kstack::slots_used()
    );
    crate::println!("[edgetest] kernel edges: {}/{} pass", t.ok, t.n);
    let ok = t.ok == t.n;
    crate::println!("[edgetest] {}", if ok { "PASS" } else { "FAIL" });
    crate::io::qemu_exit(if ok { 0x10 } else { 0x11 });
    crate::io::halt_forever()
}

/// 机器检查：脚本看到提示后用 QEMU 监视器的 `mce` 命令往指定的 CPU 注入。
fn mce_test() -> ! {
    let n = crate::sched::ncpus();
    if n < 2 {
        crate::println!("[edgetest] mce: needs 2 cpus");
        crate::io::qemu_exit(0x11);
    }
    let done = Arc::new(AtomicU64::new(0));
    let d2 = done.clone();
    crate::sched::spawn("mce-user", 0, Some(1), move || {
        // 这个 CPU 上停掉时钟：用户程序起来以后一直待在用户态，注入的机器检查一定打在用户态
        crate::apic::timer_stop();
        d2.store(1, Ordering::Release);
        let (code, out) = run_prog(EDGE, &["/bin/edge", "spin"], 100_000_000);
        crate::apic::timer_periodic(1_000_000 / crate::sched::HZ);
        let ok = code == 135 && out.contains("machine check");
        crate::println!(
            "[edgetest] mce: {} (exit {code}): {}",
            if ok {
                "user process killed by the machine check, the kernel keeps running"
            } else {
                "FAIL"
            },
            out.trim()
        );
        d2.store(if ok { 2 } else { 3 }, Ordering::Release);
    });
    wait(|| done.load(Ordering::Acquire) != 0, 10_000);
    // 给它一秒钟起进程、打印、进入空转（之后它不再进内核）
    crate::sched::sleep_ms(1000);
    crate::println!("[edgetest] mce: user process spinning on cpu1 in user mode; inject now");
    wait(|| done.load(Ordering::Acquire) >= 2, 180_000);
    if done.load(Ordering::Acquire) != 2 {
        crate::io::qemu_exit(0x11);
    }
    // 内核还活着：每个 CPU 上跑一下 NMI，确认都还在
    let alive = on_each_cpu(self_nmi);
    crate::println!(
        "[edgetest] mce: all cpus still answer NMIs: {}",
        alive.iter().all(|x| *x)
    );
    {
        use crate::entry::{MCE_LAST_ARRIVED, MCE_LAST_MONARCH, MCE_ROUNDS, MCE_RV_TIMEOUTS};
        crate::println!(
            "[edgetest] mce: rendezvous rounds {}, last round {} of {} cpus arrived, monarch cpu {}, timeouts {}",
            MCE_ROUNDS.load(Ordering::Relaxed),
            MCE_LAST_ARRIVED.load(Ordering::Relaxed),
            crate::sched::ncpus(),
            MCE_LAST_MONARCH.load(Ordering::Relaxed),
            MCE_RV_TIMEOUTS.load(Ordering::Relaxed)
        );
    }
    // 坏页隔离：银行里的地址那一页不再分配出去（空着的马上拿走，用着的放掉时不放回去）
    let bad = crate::entry::last_mce().addr & !0xfff;
    crate::println!(
        "[edgetest] mce: page {bad:#x} poisoned: {}, free: {}, poisoned pages: {}",
        crate::mm::poisoned(bad),
        crate::mm::is_free(bad),
        crate::mm::poisoned_pages()
    );
    // 可纠正的错误（没有 UC，不触发 #MC）：轮询读到
    let before = crate::entry::MCE_CORRECTED.load(Ordering::Relaxed);
    crate::println!("[edgetest] mce: inject a corrected error now");
    wait(
        || crate::entry::MCE_CORRECTED.load(Ordering::Relaxed) > before,
        60_000,
    );
    let (c, b, st, a) = crate::entry::last_corrected();
    crate::println!(
        "[edgetest] mce: corrected errors seen by polling: {} (cpu {c} bank {b} status {st:#x} addr {a:#x})",
        crate::entry::MCE_CORRECTED.load(Ordering::Relaxed) - before
    );
    // 注入时带了 -b（广播）的话，别的 CPU 上的那份没有打开报告的银行，忽略掉、接着跑
    crate::println!(
        "[edgetest] mce: machine checks on other cpus without an enabled bank, ignored: {}",
        crate::entry::MCE_IGNORED.load(Ordering::Relaxed)
    );
    crate::println!("[edgetest] mce: all cpus idle in the kernel; inject now");
    loop {
        crate::sched::sleep_ms(1000);
    }
}

#[inline(never)]
#[allow(unconditional_recursion)]
fn overflow(n: u64) -> u64 {
    let pad = [n; 128];
    core::hint::black_box(&pad);
    overflow(n + 1) + pad[7]
}

/// `crashtest=kstack`：内核线程栈溢出，踩到 kstack.rs 的保护区（缺页的帧压不上去，变成双重错误，
/// 在 IST1 上报告、写崩溃记录）；
/// `crashtest=dfault`：#GP 的门设成不存在后触发 #GP，投递时再出 #NP，变成双重错误（IST1）。
pub fn crash(kind: &str) -> ! {
    match kind {
        "kstack" => {
            crate::sched::spawn("overflow", 1, None, || {
                crate::println!("{}", overflow(0));
            });
            loop {
                crate::sched::sleep_ms(1000);
            }
        }
        _ => unsafe {
            crate::idt::clear_present(13);
            let v: u64;
            core::arch::asm!("mov {}, [{}]", out(reg) v, in(reg) 0x8000_0000_0000_0000u64);
            crate::println!("{v}");
            crate::io::halt_forever()
        },
    }
}
