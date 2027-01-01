//! 调度器和中断的自检（`selftest=1` 时启动后跑，`schedtest=0` 不跑，结果打到控制台：`[sched-test] 名字 … ok/FAIL`）：
//! 时钟中断真的在来、`sleep` 不占 CPU 且准时、两个不让出的忙循环线程靠抢占轮流跑、高优先级线程
//! 拿到大部分 CPU 但低优先级的不会饿死、多核时线程分散到不同 CPU 上并行、睡眠锁和事件计数。
use crate::{apic, clock, idt, sched};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

fn report(name: &str, ok: bool, detail: alloc::string::String) -> bool {
    crate::println!(
        "[sched-test] {name}: {detail} -> {}",
        if ok { "ok" } else { "FAIL" }
    );
    ok
}

/// 起 `n` 个忙循环线程跑 `ms` 毫秒（不让出、不睡），返回每个线程数到多少、跑在哪些 CPU 上。
fn busy(n: usize, ms: u64, prio: &[u8], pin: Option<usize>) -> Vec<(u64, u64)> {
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicUsize::new(0));
    let counts: Arc<Vec<AtomicU64>> = Arc::new((0..n).map(|_| AtomicU64::new(0)).collect());
    let cpus: Arc<Vec<AtomicU64>> = Arc::new((0..n).map(|_| AtomicU64::new(0)).collect());
    for i in 0..n {
        let (stop, done, counts, cpus) = (stop.clone(), done.clone(), counts.clone(), cpus.clone());
        let name = alloc::format!("busy{i}");
        sched::spawn(&name, prio[i % prio.len()], pin, move || {
            // 纯计算（不用 pause：TCG 里 pause 会让出 vCPU，量不出真实的并行）
            let mut x = i as u64 + 1;
            let mut n = 0u64;
            let mut seen = 0u64;
            while !stop.load(Ordering::Relaxed) {
                for _ in 0..2000 {
                    x = core::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                }
                n += 1;
                seen |= 1 << sched::this_cpu();
                if n % 16 == 0 {
                    counts[i].store(n, Ordering::Relaxed);
                    cpus[i].fetch_or(seen, Ordering::Relaxed);
                }
            }
            counts[i].store(n, Ordering::Relaxed);
            cpus[i].fetch_or(seen, Ordering::Relaxed);
            done.fetch_add(1, Ordering::Release);
        });
    }
    // 测试线程自己（优先级 0）睡着等：忙循环线程不让出也不会挡住它醒来
    sched::sleep_ms(ms);
    stop.store(true, Ordering::Relaxed);
    let deadline = clock::millis() + 5000;
    while done.load(Ordering::Acquire) < n && clock::millis() < deadline {
        sched::sleep_ms(5);
    }
    (0..n)
        .map(|i| {
            (
                counts[i].load(Ordering::Relaxed),
                cpus[i].load(Ordering::Relaxed),
            )
        })
        .collect()
}

pub fn run() -> bool {
    let mut ok = true;
    let irq = apic::enabled();
    let ncpus = sched::ncpus();

    // 1. 时钟中断：100 ms 里每个 CPU 都该来十来次
    let t0 = idt::count(apic::VEC_TIMER);
    let start = clock::millis();
    sched::sleep_ms(100);
    let slept = clock::millis() - start;
    let ticks = idt::count(apic::VEC_TIMER) - t0;
    if irq {
        ok &= report(
            "timer interrupts",
            ticks >= 5,
            alloc::format!("{ticks} APIC timer interrupts in {slept} ms across {ncpus} cpu(s)"),
        );
    }
    // 2. sleep 准时、不占 CPU（睡的时候本 CPU 在空闲线程里 hlt）
    let idle0 = sched::cpu(0).idle_ticks.load(Ordering::Relaxed);
    let start = clock::millis();
    sched::sleep_ms(50);
    let took = clock::millis() - start;
    let idle = sched::cpu(0).idle_ticks.load(Ordering::Relaxed) - idle0;
    // 上限放得很宽：TCG 下宿主机忙的时候 vCPU 线程会被宿主挂起，时钟中断跟着晚到
    ok &= report(
        "sleep",
        (45..=2000).contains(&took) && (!irq || idle >= 1),
        alloc::format!("sleep_ms(50) took {took} ms, cpu0 idle for {idle} ticks"),
    );
    if !irq {
        crate::println!("[sched-test] no APIC: skipping preemption tests");
        crate::println!("[sched-test] {}", if ok { "PASS" } else { "FAIL" });
        return ok;
    }
    // 3. 抢占：两个不让出的忙循环绑在同一个 CPU 上，都要有进展
    let r = busy(2, 300, &[2], Some(0));
    ok &= report(
        "preemption",
        r.iter().all(|c| c.0 > 0),
        alloc::format!(
            "two busy loops pinned to cpu0 counted {} and {}",
            r[0].0,
            r[1].0
        ),
    );
    // 4. 优先级：高优先级（1）的忙循环拿到大部分 CPU，低优先级（3）的靠老化还能跑一点
    let r = busy(2, 600, &[1, 3], Some(0));
    let (hi, lo) = (r[0].0, r[1].0);
    ok &= report(
        "priorities",
        hi > lo * 2 && lo > 0,
        alloc::format!("prio 1 counted {hi}, prio 3 counted {lo} on cpu0"),
    );
    // 4b. 抢占延迟：cpu0 上有一个不让出的忙循环（优先级 3），优先级 1 的线程反复睡 5 ms，
    //     量它每次醒来比预定晚多少（时钟是 10 ms 一跳，所以最多晚一跳左右）
    static LAT_MAX: AtomicU64 = AtomicU64::new(0);
    static LAT_SUM: AtomicU64 = AtomicU64::new(0);
    static LAT_DONE: AtomicBool = AtomicBool::new(false);
    sched::spawn("latency", 1, Some(0), || {
        for _ in 0..20 {
            let t = clock::millis();
            sched::sleep_ms(5);
            let late = clock::millis().saturating_sub(t + 5);
            LAT_MAX.fetch_max(late, Ordering::Relaxed);
            LAT_SUM.fetch_add(late, Ordering::Relaxed);
        }
        LAT_DONE.store(true, Ordering::Release);
    });
    let _ = busy(1, 400, &[3], Some(0));
    let deadline = clock::millis() + 5000;
    while !LAT_DONE.load(Ordering::Acquire) && clock::millis() < deadline {
        sched::sleep_ms(5);
    }
    let (mx, avg) = (
        LAT_MAX.load(Ordering::Relaxed),
        LAT_SUM.load(Ordering::Relaxed) / 20,
    );
    ok &= report(
        "preemption latency",
        LAT_DONE.load(Ordering::Acquire) && mx <= 200,
        alloc::format!(
            "prio-1 sleeper next to a busy prio-3 loop on cpu0 woke {avg} ms late on average, {mx} ms at most ({} ms ticks)",
            sched::TICK_MS
        ),
    );
    // 5. 多核：每个 CPU 一个不绑定的忙循环，要分散到不同的 CPU 上
    if ncpus > 1 {
        let one = busy(1, 300, &[2], None)[0].0.max(1);
        let r = busy(ncpus, 300, &[2], None);
        let mut used = 0u64;
        for c in &r {
            used |= c.1;
        }
        let distinct = used.count_ones() as usize;
        let total: u64 = r.iter().map(|c| c.0).sum();
        ok &= report(
            "smp spread",
            distinct >= ncpus.min(2) && r.iter().all(|c| c.0 > 0),
            alloc::format!(
                "{ncpus} busy threads ran on {distinct} distinct cpu(s), steals={}",
                sched::STEALS.load(Ordering::Relaxed)
            ),
        );
        // 吞吐：N 个线程一起数到的总数和 1 个线程单独数的比（理想是 N；QEMU TCG 下受宿主 CPU 限制）
        let x100 = total * 100 / one;
        report(
            "smp speedup",
            true,
            alloc::format!(
                "1 thread counted {one} in 300 ms, {ncpus} threads counted {total}: {}.{:02}x",
                x100 / 100,
                x100 % 100
            ),
        );
    }
    // 6. 睡眠锁：两个线程各加 2000 次，中间让出 CPU
    static M: sched::Mutex = sched::Mutex::new();
    static N: AtomicU64 = AtomicU64::new(0);
    let finished = Arc::new(AtomicUsize::new(0));
    for i in 0..2 {
        let f = finished.clone();
        sched::spawn(&alloc::format!("mutex{i}"), 2, None, move || {
            for k in 0..2000 {
                M.lock();
                let v = N.load(Ordering::Relaxed);
                if k % 64 == 0 {
                    sched::yield_now();
                }
                N.store(v + 1, Ordering::Relaxed);
                M.unlock();
            }
            f.fetch_add(1, Ordering::Release);
        });
    }
    let deadline = clock::millis() + 10_000;
    while finished.load(Ordering::Acquire) < 2 && clock::millis() < deadline {
        sched::sleep_ms(5);
    }
    let n = N.load(Ordering::Relaxed);
    ok &= report(
        "mutex",
        n == 4000,
        alloc::format!(
            "counter {n} (want 4000), contended {} times",
            M.contended.load(Ordering::Relaxed)
        ),
    );
    // 7. 事件计数：一个线程等事件，另一边通知，醒来的延迟
    static EV: sched::Event = sched::Event::new();
    static WOKE: AtomicU64 = AtomicU64::new(0);
    let seen = EV.seq();
    sched::spawn("waiter", 1, None, move || {
        EV.wait(seen, 5000);
        WOKE.store(clock::millis(), Ordering::Release);
    });
    sched::sleep_ms(20);
    let sent = clock::millis();
    EV.notify();
    let deadline = sent + 2000;
    while WOKE.load(Ordering::Acquire) == 0 && clock::millis() < deadline {
        sched::sleep_ms(1);
    }
    let woke = WOKE.load(Ordering::Acquire);
    ok &= report(
        "event",
        woke != 0,
        alloc::format!("waiter woke {} ms after notify", woke.saturating_sub(sent)),
    );
    // 8. 每个 CPU 自己的运行队列锁下的睡眠 / 唤醒：几对线程用事件计数来回传 500 次（跨 CPU 的唤醒、
    //    刚睡下就被叫醒），一次也不能丢（丢了就要等到 1 秒的超时）
    let pairs = ncpus.max(2);
    let rounds = 500u64;
    let finished = Arc::new(AtomicUsize::new(0));
    let lost = Arc::new(AtomicU64::new(0));
    let t0 = clock::millis();
    for i in 0..pairs {
        let evs: Arc<[sched::Event; 2]> = Arc::new([sched::Event::new(), sched::Event::new()]);
        let turn = Arc::new(AtomicU64::new(0));
        for side in 0..2u64 {
            let (evs, turn, f, lost) = (evs.clone(), turn.clone(), finished.clone(), lost.clone());
            sched::spawn(&alloc::format!("pp{i}.{side}"), 2, None, move || {
                for r in 0..rounds {
                    let mine = r * 2 + side;
                    // 等轮到自己（另一边改了 turn 再通知自己的事件）
                    loop {
                        let seen = evs[side as usize].seq();
                        if turn.load(Ordering::Acquire) == mine {
                            break;
                        }
                        if !evs[side as usize].wait(seen, 1000)
                            && turn.load(Ordering::Acquire) != mine
                        {
                            lost.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    turn.store(mine + 1, Ordering::Release);
                    evs[(1 - side) as usize].notify();
                }
                f.fetch_add(1, Ordering::Release);
            });
        }
    }
    let deadline = clock::millis() + 30_000;
    while finished.load(Ordering::Acquire) < pairs * 2 && clock::millis() < deadline {
        sched::sleep_ms(5);
    }
    let took = clock::millis() - t0;
    let l = lost.load(Ordering::Relaxed);
    ok &= report(
        "wake ping-pong",
        finished.load(Ordering::Acquire) == pairs * 2 && l == 0,
        alloc::format!(
            "{pairs} pair(s) passed a token {} times in {took} ms, {l} lost wakeup(s); {}",
            pairs as u64 * rounds * 2,
            sched::rq_summary()
        ),
    );
    // 9. 无时钟空闲：别的 CPU 空闲时停过自己的时钟，0 号 CPU 一直有
    if irq && ncpus > 1 {
        let z: Vec<u64> = (0..ncpus)
            .map(|c| sched::cpu(c).nohz.load(Ordering::Relaxed))
            .collect();
        ok &= report(
            "tickless idle",
            z[0] == 0 && z[1..].iter().any(|&n| n > 0),
            alloc::format!("timer stopped on idle: {z:?} times per cpu"),
        );
    }
    crate::println!("[sched-test] {}", if ok { "PASS" } else { "FAIL" });
    ok
}
