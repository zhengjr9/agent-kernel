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
    rt.set_timer_selftest(true);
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
    rt.set_timer_selftest(false);
    RUNNING.store(false, Ordering::SeqCst);
    let fires = vcpu::TIMER_FIRES.load(Ordering::Relaxed) - f0;
    let irqs = vcpu::TIMER_IRQS.load(Ordering::Relaxed) - i0;
    let nmis = vcpu::NMI_INJECTED.load(Ordering::Relaxed) - n0;
    let (line, slept) = match &r {
        Ok(e) if e.result.is_ok() => {
            let mut it = e.out.lines();
            let line = it.next().unwrap_or("").trim().to_string();
            let slept = it
                .next()
                .and_then(|l| l.trim().strip_prefix("slept "))
                .and_then(|n| n.trim().parse::<u64>().ok());
            (line, slept)
        }
        other => {
            println!(
                "[l2timer] task failed: {:?}",
                other.as_ref().map(|e| (e.out.clone(), e.result.clone()))
            );
            (String::new(), None)
        }
    };
    let guest_ok = line.starts_with("l2timer: oneshot=ok periodic=ok(")
        && line.contains(" deadline=ok masked=ok nmi=1 lint1=1 ")
        && line.contains(" lvterr=1")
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
        "[l2timer] guest APIC timer: {line}; sleep 30 in the guest: slept {} ms, {} sleep call(s) to L1, {fires} timer expiries ({irqs} interrupt(s) injected), {nmis} NMI(s) injected -> {}",
        slept.map(|s| alloc::format!("{s}")).unwrap_or_else(|| "?".into()),
        h.sleeps,
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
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
