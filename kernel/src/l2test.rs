//! L2 沙箱的开机自检（`vmtest=1`，nested-test.sh 看这些行）：guest 自己的本地 APIC 定时器、LVT 和 NMI 投递
//! （`[l2timer]`），按 Pod 的 CPU 定 guest 的 vCPU 数（`[l2vcpus]`）。调度器起来以后跑（要别的线程拉 LINT1）。
use crate::sandbox::L2Runtime;
use crate::{clock, println, sched, vcpu};
use ak_agent::Isolator;
use alloc::string::{String, ToString};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// 只认 `ms` 的宿主：数一数 L1 收到了几次工具调用、有没有 `sleep`（guest 里的 sleep 不该回到 L1）
struct MsHost {
    ms: u32,
    sleeps: u32,
    other: u32,
}

impl ak_vm::Host for MsHost {
    fn call(
        &mut self,
        tool: ak_vm::Tool,
        _args: alloc::vec::Vec<ak_vm::Value>,
    ) -> Result<Option<ak_vm::Value>, String> {
        match tool {
            ak_vm::Tool::Ms => {
                self.ms += 1;
                Ok(Some(ak_vm::Value::Int(clock::millis() as i64)))
            }
            ak_vm::Tool::Sleep => {
                self.sleeps += 1;
                Ok(None)
            }
            _ => {
                self.other += 1;
                Err(alloc::format!("{} not available", tool.name()))
            }
        }
    }
}

/// guest 里的定时器 / NMI 自检加上 guest 里的 `sleep`：guest 先做 sandbox.rs 的 `guest_timer_selftest`
/// （单次、周期、TSC-deadline、屏蔽，ICR 的 NMI，L1 拉 LINT1 送的 NMI，ESR 和 LVT 错误中断），
/// 再跑一个 `30 sleep` 的程序：sleep 用 guest 自己的定时器，不回到 L1
pub fn timer(rt: &mut L2Runtime) -> &'static str {
    timer_with(rt, crate::sandbox::F_TIMER_TEST, "[l2timer]").0
}

/// 定时器自检，`flags` 是 guest 开机时的自检标志，`tag` 是日志行的开头。返回结果和 guest 输出的头几行
fn timer_with(rt: &mut L2Runtime, flags: u64, tag: &str) -> (&'static str, String) {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    static PULSES: AtomicU64 = AtomicU64::new(0);
    let (f0, i0, n0) = (
        vcpu::TIMER_FIRES.load(Ordering::Relaxed),
        vcpu::TIMER_IRQS.load(Ordering::Relaxed),
        vcpu::NMI_INJECTED.load(Ordering::Relaxed),
    );
    // 拉 LINT1 的线程：guest 把 LINT1 设成 NMI 投递以后拉一下（哪个槽的 vCPU 0 都看）
    RUNNING.store(true, Ordering::SeqCst);
    PULSES.store(0, Ordering::SeqCst);
    sched::spawn("l2-lint1", 1, None, || {
        let t0 = clock::millis();
        while RUNNING.load(Ordering::SeqCst) && clock::millis() < t0 + 60_000 {
            if (0..crate::sandbox::MAX_SLOTS).any(|s| L2Runtime::pulse_lint1(s, 0)) {
                PULSES.fetch_add(1, Ordering::SeqCst);
                break;
            }
            sched::sleep_ms(1);
        }
    });
    rt.set_guest_flags(flags);
    let mut h = MsHost {
        ms: 0,
        sleeps: 0,
        other: 0,
    };
    let r = rt.run(
        "ms 30 sleep ms swap - \"slept \" emit .",
        &[],
        &ak_vm::Limits::default(),
        &mut h,
    );
    rt.set_guest_flags(0);
    RUNNING.store(false, Ordering::SeqCst);
    let fires = vcpu::TIMER_FIRES.load(Ordering::Relaxed) - f0;
    let irqs = vcpu::TIMER_IRQS.load(Ordering::Relaxed) - i0;
    let nmis = vcpu::NMI_INJECTED.load(Ordering::Relaxed) - n0;
    let mut head = String::new();
    let (line, slept) = match &r {
        Ok(e) if e.result.is_ok() => {
            let mut it = e.out.lines().peekable();
            // 前面可能还有别的自检行（xAPIC），l2timer 那一行之前的都交给调用方
            while it.peek().is_some_and(|l| !l.starts_with("l2timer:")) {
                head.push_str(it.next().unwrap_or(""));
                head.push('\n');
            }
            let line = it.next().unwrap_or("").trim().to_string();
            let slept = it
                .next()
                .and_then(|l| l.trim().strip_prefix("slept "))
                .and_then(|n| n.trim().parse::<u64>().ok());
            (line, slept)
        }
        other => {
            println!(
                "{tag} task failed: {:?}",
                other.as_ref().map(|e| (e.out.clone(), e.result.clone()))
            );
            (String::new(), None)
        }
    };
    let guest_ok = line.starts_with("l2timer: oneshot=ok periodic=ok(")
        && line.contains(" deadline=ok masked=ok nmi=1 lint1=1 ")
        && line.contains(" lvterr=1 divchg=ok(")
        && (line.ends_with(" lowprio=ok") || line.ends_with(" lowprio=skip"))
        && line
            .split(" esr=")
            .nth(1)
            .and_then(|x| x.split(' ').next())
            .and_then(|x| u64::from_str_radix(x.trim_start_matches("0x"), 16).ok())
            .is_some_and(|e| e & 0x20 != 0);
    let sleep_ok = slept.is_some_and(|ms| ms >= 30) && h.sleeps == 0 && h.ms == 2;
    // 单次、周期（至少 3 次）、TSC-deadline、LINT1 等待里的超时定时器没到期也行；sleep 至少一次
    let ok = guest_ok && sleep_ok && irqs >= 6 && nmis >= 2 && PULSES.load(Ordering::SeqCst) == 1;
    println!(
        "{tag} guest APIC timer: {line}; sleep 30 in the guest: slept {} ms, {} sleep call(s) to L1, {fires} timer expiries ({irqs} interrupt(s) injected), {nmis} NMI(s) injected -> {}",
        slept.map(|s| alloc::format!("{s}")).unwrap_or_else(|| "?".into()),
        h.sleeps,
        if ok { "pass" } else { "fail" }
    );
    (if ok { "pass" } else { "fail" }, head)
}

/// guest 的 vCPU 数按 Pod 的 CPU 定：Pod 要 2 个时开 2 vCPU 的 guest（不超过节点的 CPU 数和 `l2maxvcpus`），
/// 要 1 个时开 1 vCPU 的，没说时用节点的 `l2vcpus`
pub fn vcpus(rt: &mut L2Runtime) -> &'static str {
    struct NoHost;
    impl ak_vm::Host for NoHost {
        fn call(
            &mut self,
            tool: ak_vm::Tool,
            _args: alloc::vec::Vec<ak_vm::Value>,
        ) -> Result<Option<ak_vm::Value>, String> {
            Err(alloc::format!("{} not available", tool.name()))
        }
    }
    let mut got = [0usize; 3];
    let mut ok = true;
    for (i, want) in [2usize, 1, 0].into_iter().enumerate() {
        rt.want_vcpus(want);
        let r = rt.run("6 7 * .", &[], &ak_vm::Limits::default(), &mut NoHost);
        ok &= matches!(&r, Ok(e) if e.result.is_ok() && e.out == "42 ");
        got[i] = rt.last_vcpus;
    }
    let two = 2usize.min(rt.max_vcpus).min(sched::ncpus().max(1));
    ok &= got == [two, 1, rt.vcpus];
    println!(
        "[l2vcpus] pod cpu 2 -> {}-vCPU guest (expected {two}: {} cpu(s), l2maxvcpus={}), cpu 1 -> {}, no cpu -> {} (node l2vcpus={}); APs started from the real-mode trampoline so far: {} -> {}",
        got[0],
        sched::ncpus(),
        rt.max_vcpus,
        got[1],
        got[2],
        rt.vcpus,
        crate::sandbox::L2_REALMODE_APS.load(Ordering::Relaxed),
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

/// 记下每次工具调用的时间的宿主：`node` 回自己的名字，`ms` 回 L1 的时钟；每次调用时顺便读一次 guest 里的统计
struct Recorder {
    name: &'static str,
    slot: usize,
    calls: u32,
    first: u64,
    last: u64,
    counters: (u64, u64, u64),
}

impl Recorder {
    fn new(name: &'static str, slot: usize) -> Recorder {
        Recorder {
            name,
            slot,
            calls: 0,
            first: 0,
            last: 0,
            counters: (0, 0, 0),
        }
    }
}

impl ak_vm::Host for Recorder {
    fn call(
        &mut self,
        tool: ak_vm::Tool,
        _args: alloc::vec::Vec<ak_vm::Value>,
    ) -> Result<Option<ak_vm::Value>, String> {
        let now = clock::millis();
        if self.calls == 0 {
            self.first = now;
        }
        self.last = now;
        self.calls += 1;
        self.counters = L2Runtime::guest_counters(self.slot);
        match tool {
            ak_vm::Tool::Node => Ok(Some(ak_vm::Value::Str(self.name.into()))),
            ak_vm::Tool::Ms => Ok(Some(ak_vm::Value::Int(now as i64))),
            _ => Err(alloc::format!("{} not available", tool.name())),
        }
    }
}

struct SendIso(alloc::boxed::Box<dyn Isolator>);
unsafe impl Send for SendIso {}

/// 同一个 vCPU 上两个 Pod 的任务：开一个 1 vCPU 的 guest 跑任务 A，同一个命名空间的任务 B 加入它、在同一个 vCPU 上
/// 当 guest 的第二个线程。guest 按自己的本地 APIC 定时器（时间片）抢占着轮流跑两个线程，两个任务的工具调用各自
/// 回到自己的宿主（任务的 L1 线程），一个在等工具调用的回复时另一个照样在 guest 里跑。看两个任务的工具调用的时间
/// 区间重叠（都在前进）、各自的宿主收到了自己的全部调用、guest 里有按时间片的抢占
pub fn threads(rt: &mut L2Runtime) -> &'static str {
    use core::sync::atomic::AtomicUsize;
    if rt.threads < 2 {
        println!("[l2threads] skipped (l2threads={})", rt.threads);
        return "pass";
    }
    static DONE: AtomicUsize = AtomicUsize::new(0);
    static A_OK: AtomicUsize = AtomicUsize::new(0);
    static A_SPAN: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    DONE.store(0, Ordering::SeqCst);
    A_OK.store(0, Ordering::SeqCst);
    let joins0 = crate::sandbox::L2_THREAD_JOINS.load(Ordering::Relaxed);
    let posted0 = crate::sandbox::L2_POSTED.load(Ordering::Relaxed);
    rt.want_vcpus(1);
    let a = rt.split_slot("threads-test");
    rt.want_vcpus(0);
    let Some(a) = a else {
        println!("[l2threads] no free slot -> fail");
        return "fail";
    };
    let slot = a.slot_of().unwrap_or(0);
    let lim = ak_vm::Limits {
        fuel: 200_000_000,
        ..ak_vm::Limits::default()
    };
    let lim2 = lim.clone();
    // 每一轮先算一段（比 guest 的时间片长，guest 的定时器要在中间抢占它），再调一次 node（回到自己的宿主）
    let prog = |tag: &str| {
        alloc::format!(
            "0 12 0 do 0 150000 0 do i + loop drop node drop loop \"{tag}: \" emit node emit"
        )
    };
    let pa = prog("A");
    let boxed = SendIso(alloc::boxed::Box::new(a));
    let pin = if rt.any_cpu() { None } else { Some(0) };
    sched::spawn("l2-thr-a", 1, pin, move || {
        let mut b = boxed;
        let mut h = Recorder::new("from-a", slot);
        let r = b.0.run(&pa, &[], &lim2, &mut h);
        if matches!(&r, Ok(e) if e.result.is_ok() && e.out == "A: from-a") && h.calls == 13 {
            A_OK.fetch_add(1, Ordering::SeqCst);
        } else {
            println!(
                "[l2threads] task A: {:?} ({} call(s))",
                r.map(|e| (e.out, e.result)),
                h.calls
            );
        }
        A_SPAN[0].store(h.first, Ordering::SeqCst);
        A_SPAN[1].store(h.last, Ordering::SeqCst);
        A_SPAN[2].store(h.counters.1, Ordering::SeqCst);
        drop(b);
        DONE.fetch_add(1, Ordering::SeqCst);
    });
    // 任务 B：等 A 的 guest 开机，加入它（只有一个 vCPU：在 vCPU 0 上当第二个线程）
    let t0 = clock::millis();
    let joined = loop {
        if let Some(j) = rt.join("threads-test") {
            break Some(j);
        }
        if DONE.load(Ordering::SeqCst) > 0 || clock::millis() > t0 + 20_000 {
            break None;
        }
        sched::sleep_ms(1);
    };
    let Some(mut j) = joined else {
        println!("[l2threads] could not join the running 1-vCPU guest -> fail");
        return "fail";
    };
    let mut h = Recorder::new("from-b", slot);
    let r = j.run(&prog("B"), &[], &lim, &mut h);
    let b_ok = matches!(&r, Ok(e) if e.result.is_ok() && e.out == "B: from-b") && h.calls == 13;
    if !b_ok {
        println!(
            "[l2threads] task B: {:?} ({} call(s))",
            r.map(|e| (e.out, e.result)),
            h.calls
        );
    }
    drop(j);
    while DONE.load(Ordering::SeqCst) == 0 {
        sched::sleep_ms(5);
    }
    let (a_first, a_last) = (
        A_SPAN[0].load(Ordering::SeqCst),
        A_SPAN[1].load(Ordering::SeqCst),
    );
    // 两个任务都在前进：B 的调用在 A 的调用的区间里开始，A 的最后一次调用在 B 开始以后
    let overlap = h.first < a_last && a_first < h.last;
    let preempts = h.counters.1.max(A_SPAN[2].load(Ordering::SeqCst));
    let switches = h.counters.0;
    let joins = crate::sandbox::L2_THREAD_JOINS.load(Ordering::Relaxed) - joins0;
    let posted = crate::sandbox::L2_POSTED.load(Ordering::Relaxed) - posted0;
    let again = rt.split().is_some();
    let ok = b_ok
        && A_OK.load(Ordering::SeqCst) == 1
        && overlap
        && preempts >= 1
        && joins >= 1
        && posted >= 2
        && again;
    println!(
        "[l2threads] two tasks on one vCPU of a 1-vCPU guest: A's tool calls {a_first}..{a_last} ms, B's {}..{} ms, both progressing: {overlap}, {switches} guest thread switch(es), {preempts} by the guest's APIC timer (time slice), {posted} tool call(s) routed to their own task's L1 thread, slot reusable: {again} -> {}",
        h.first,
        h.last,
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

/// xAPIC 的 MMIO：vCPU 0 开机时经 `IA32_APIC_BASE` 从 x2APIC 切到 xAPIC 模式，以后它的本地 APIC 都经 MMIO
/// （APIC 页不在第二层页表里，访问时缺页退出，L1 解码那条 mov、模拟寄存器）：定时器 / NMI 自检和 SMP 启动的
/// INIT / SIPI 都走 MMIO
pub fn xapic(rt: &mut L2Runtime) -> &'static str {
    let m0 = vcpu::MMIO_ACCESSES.load(Ordering::Relaxed);
    let s0 = vcpu::SIPIS.load(Ordering::Relaxed);
    let (r, head) = timer_with(
        rt,
        crate::sandbox::F_TIMER_TEST | crate::sandbox::F_XAPIC,
        "[l2xapic]",
    );
    let mmio = vcpu::MMIO_ACCESSES.load(Ordering::Relaxed) - m0;
    let sipis = vcpu::SIPIS.load(Ordering::Relaxed) - s0;
    let line = head.lines().next().unwrap_or("").trim();
    // 基址 0xFEE00000、EN（bit 11）、BSP（bit 8）、不是 x2APIC；版本和 ID 从 MMIO 读出来；平坦模式的 LDR 写进去读回来
    let mode_ok = line
        .starts_with("l2xapic: base=0xfee00900 x2apic=false version=0x50014 id=0x0 ldr=0x1000000");
    let smp_ok = rt.vcpus < 2 || sipis >= 1;
    let ok = r == "pass" && mode_ok && mmio >= 20 && smp_ok;
    println!(
        "[l2xapic] guest switched vCPU 0 to xAPIC mode: {line}; {mmio} MMIO access(es) emulated (timer, LVT, ICR, EOI), {sipis} SIPI(s) sent through the MMIO ICR -> {}",
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

/// guest 忙着（开着中断空转、不退出）时它的定时器准不准：guest 设 10 次 2–4 ms 以后的 TSC-deadline 定时器，
/// 量中断晚到多少。Intel 上 VMX 抢占定时器按 guest 的定时器缩短；AMD 上 L1 在 guest 的定时器比自己的时钟中断
/// 先到期时把自己的本地 APIC 定时器临时改成那时的单次中断，把 guest 踢出来（L1 自己的时钟中断照旧按时来）
pub fn tprec(rt: &mut L2Runtime) -> &'static str {
    struct NoHost;
    impl ak_vm::Host for NoHost {
        fn call(
            &mut self,
            tool: ak_vm::Tool,
            _args: alloc::vec::Vec<ak_vm::Value>,
        ) -> Result<Option<ak_vm::Value>, String> {
            Err(alloc::format!("{} not available", tool.name()))
        }
    }
    // 没有让 guest 准时退出的办法时（AMD 上 `l2kick=0`、Intel 上没有抢占定时器）只报告，不算失败
    let svm = crate::svm::KICK.load(Ordering::Relaxed) && rt.is_svm();
    let precise = svm || (!rt.is_svm() && crate::vmx::ptimer_on());
    let k0 = crate::svm::KICKS.load(Ordering::Relaxed);
    rt.set_guest_flags(crate::sandbox::F_TPREC);
    let r = rt.run("1 .", &[], &ak_vm::Limits::default(), &mut NoHost);
    rt.set_guest_flags(0);
    let kicks = crate::svm::KICKS.load(Ordering::Relaxed) - k0;
    let line = match &r {
        Ok(e) if e.result.is_ok() => e.out.lines().next().unwrap_or("").trim().to_string(),
        other => {
            println!(
                "[l2tprec] task failed: {:?}",
                other.as_ref().map(|e| (e.out.clone(), e.result.clone()))
            );
            String::new()
        }
    };
    let under = line
        .split(" under_3ms=")
        .nth(1)
        .and_then(|x| x.split('/').next())
        .and_then(|x| x.parse::<u32>().ok())
        .unwrap_or(0);
    // 至少 8 次在 3 ms 以内（QEMU TCG 上偶尔有一次被宿主拖慢；不踢的话几乎都要等 L1 的 10 ms 时钟中断）
    let ok = line.starts_with("l2tprec: ") && (under >= 8 || !precise);
    println!(
        "[l2tprec] busy guest's TSC-deadline timer: {line}; {kicks} L1 timer kick(s) at the guest's deadline (AMD) -> {}",
        if !precise && ok {
            "skip (no kick: l2kick=0 or no VMX preemption timer)"
        } else if ok {
            "pass"
        } else {
            "fail"
        }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

/// `par` 的线放到 guest 的别的 vCPU 上同时跑：2 vCPU 的 guest 里一个任务开两条线，一条在 vCPU 0（发起的线程），
/// 一条在 vCPU 1（L1 给的线上下文），线里的工具调用回到这个任务自己的宿主
pub fn par(rt: &mut L2Runtime) -> &'static str {
    if rt.vcpus < 2 && rt.max_vcpus < 2 || sched::ncpus() < 2 {
        println!("[l2par] skipped (needs a guest of 2 vCPUs on 2 cpus)");
        return "pass";
    }
    let lanes0 = crate::sandbox::L2_LANES.load(Ordering::Relaxed);
    let calls0 = crate::sandbox::L2_LANE_CALLS.load(Ordering::Relaxed);
    rt.want_vcpus(2);
    let Some(mut a) = rt.split_slot("par-test") else {
        rt.want_vcpus(0);
        println!("[l2par] no free slot -> fail");
        return "fail";
    };
    rt.want_vcpus(0);
    let slot = a.slot_of().unwrap_or(0);
    let mut h = Recorder::new("lane-host", slot);
    let r = a.run(
        "[ [: 0 400000 0 do i + loop node drop ;] [: 0 400000 0 do i 2 * + loop node drop ;] [: 0 400000 0 do i 3 * + loop node drop ;] ] par >json emit",
        &[],
        &ak_vm::Limits {
            fuel: 200_000_000,
            ..ak_vm::Limits::default()
        },
        &mut h,
    );
    drop(a);
    let lanes = crate::sandbox::L2_LANES.load(Ordering::Relaxed) - lanes0;
    let remote = crate::sandbox::L2_LANE_CALLS.load(Ordering::Relaxed) - calls0;
    let out_ok = matches!(&r, Ok(e) if e.result.is_ok() && e.out == "[79999800000,159999600000,239999400000]");
    if !out_ok {
        println!("[l2par] task: {:?}", r.map(|e| (e.out, e.result)));
    }
    let ok = out_ok && h.calls == 3 && lanes >= 1 && remote >= 1;
    println!(
        "[l2par] par in a 2-vCPU guest: {lanes} lane context(s) on another vCPU, {remote} tool call(s) from there, {} tool call(s) from the lanes to the task's host -> {}",
        h.calls,
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

/// 检查点（Pod 的 `spec.agent.checkpoint`）：guest 里的任务每次工具调用成功以后把虚拟机的状态交回 L1
/// （和 L1 的任务同一个格式，大的分块经邮箱送），L1 从 guest 的检查点接着跑、guest 从 L1 的检查点接着跑，
/// 坏的检查点让 guest 从头跑并告诉宿主
pub fn ckpt(rt: &mut L2Runtime) -> &'static str {
    use ak_vm::{Host, Limits, Tool, Value};
    use alloc::vec::Vec;
    #[derive(Default)]
    struct CkHost {
        calls: u32,
        want: bool,
        states: Vec<String>,
        resume: Option<String>,
        discarded: Option<String>,
    }
    impl Host for CkHost {
        fn call(&mut self, t: Tool, _a: Vec<Value>) -> Result<Option<Value>, String> {
            self.calls += 1;
            Ok((t != Tool::Sleep).then(|| Value::Str("ck".into())))
        }
        fn wants_checkpoint(&self) -> bool {
            self.want
        }
        fn checkpoint(&mut self, state: String) {
            self.states.push(state);
        }
        fn take_resume(&mut self) -> Option<String> {
            self.resume.take()
        }
        fn resume_failed(&mut self, why: &str) {
            self.discarded = Some(why.to_string());
        }
    }
    // 先把一个 256 KiB 的字符串放进命名值（检查点比一个邮箱大，要分块），再调 6 次工具：做检查点的任务的
    // sleep 照 L1 的样子经 L1（占调用编号），所以两边的编号一样
    let prog = r#""x" 18 0 do dup cat loop -> big 0 -> n 3 0 do n 1 + -> n node drop 1 sleep loop "n=" emit n . big len ."#;
    let lim = Limits {
        fuel: 50_000_000,
        max_str: 1 << 20,
        ..Limits::default()
    };
    let want_out = "n=3 262144 ";
    let (c0, r0, d0) = (
        crate::sandbox::L2_CKPTS.load(Ordering::Relaxed),
        crate::sandbox::L2_RESUMES.load(Ordering::Relaxed),
        crate::sandbox::L2_DISCARDS.load(Ordering::Relaxed),
    );
    let run_l2 = |rt: &mut L2Runtime, h: &mut CkHost| -> Option<String> {
        match rt.run(prog, &[], &lim, h) {
            Ok(e) if e.result.is_ok() => Some(e.out),
            r => {
                println!("[l2ckpt] task: {:?}", r.map(|e| (e.out, e.result)));
                None
            }
        }
    };
    // 1. guest 里做检查点
    let mut a = CkHost {
        want: true,
        ..Default::default()
    };
    let out1 = run_l2(rt, &mut a);
    let big = a.states.first().map_or(0, String::len);
    let ok1 = out1.as_deref() == Some(want_out) && a.states.len() == 6 && big > 256 * 1024;
    // 2. L1 从 guest 的第 1 个检查点接着跑：只剩 5 次工具调用
    let p = ak_vm::compile(prog, &[]).ok();
    let mut b = CkHost::default();
    let out2 = match (&p, a.states.first()) {
        (Some(p), Some(st)) => ak_vm::resume(p, st, &lim, &mut b).ok().map(|e| e.out),
        _ => None,
    };
    let ok2 = out2.as_deref() == Some(want_out) && b.calls == 5;
    // 3. guest 从 L1 的第 2 个检查点接着跑：只剩 4 次
    let mut l1 = CkHost {
        want: true,
        ..Default::default()
    };
    if let Some(p) = &p {
        ak_vm::run(p, Vec::new(), &lim, &mut l1);
    }
    let mut c = CkHost {
        want: true,
        resume: l1.states.get(1).cloned(),
        ..Default::default()
    };
    let out3 = run_l2(rt, &mut c);
    let ok3 = out3.as_deref() == Some(want_out) && c.calls == 4 && c.states.len() == 4;
    // 4. 坏的检查点：guest 从头跑，告诉宿主
    let mut d = CkHost {
        want: true,
        resume: Some("{\"pc\":1}".into()),
        ..Default::default()
    };
    let out4 = run_l2(rt, &mut d);
    let ok4 = out4.as_deref() == Some(want_out) && d.calls == 6 && d.discarded.is_some();
    let (ck, rs, ds) = (
        crate::sandbox::L2_CKPTS.load(Ordering::Relaxed) - c0,
        crate::sandbox::L2_RESUMES.load(Ordering::Relaxed) - r0,
        crate::sandbox::L2_DISCARDS.load(Ordering::Relaxed) - d0,
    );
    let ok = ok1 && ok2 && ok3 && ok4 && rs == 2 && ds == 1;
    println!(
        "[l2ckpt] guest checkpoints: {} of {big} bytes (in chunks through the mailbox) -> {ok1}; L1 resumed a guest checkpoint: {} tool call(s) left -> {ok2}; the guest resumed an L1 checkpoint: {} call(s) left -> {ok3}; a bad checkpoint restarted the guest task: {} -> {ok4}; {ck} checkpoint(s) from guests, {rs} resume(s), {ds} discarded -> {}",
        a.states.len(),
        b.calls,
        c.calls,
        d.discarded.as_deref().unwrap_or("-"),
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}
