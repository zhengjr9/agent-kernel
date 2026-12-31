//! 设备中断：virtio 设备的 MSI-X、串口经 IOAPIC。中断处理函数只推进节点 agent 的事件计数
//! （`rt::EVENT`），收发数据还是在拿着大锁的线程里做；没有 APIC 或设备不支持时驱动照旧轮询
//! （等待的线程最多睡几毫秒就自己醒来看一眼）。
//!
//! **中断亲和**（命令行 `irqaff=`）：每个设备的中断发给哪个 CPU。默认 `spread`：设备按初始化的顺序轮流分给
//! 各个 CPU，从 1 号开始（0 号 CPU 管时钟、到点的睡眠线程，最后才轮到它），MSI-X 表项的目标和 IOAPIC 的
//! 重定向表项都按这个写；`irqaff=bsp` 是以前的做法（都给启动处理器）；`irqaff=2,3` 在列出的 CPU 里轮流。
//! 每个 CPU 收到了多少设备中断在 `[irq]` 统计行的 `dev_per_cpu=` 里，分给谁记在启动日志的 `[irq]` 行。
use crate::apic;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

/// 中断亲和的设置：0 spread，1 bsp，2 按列表（[`LIST`]）
static MODE: AtomicU8 = AtomicU8::new(0);
static LIST: [AtomicU8; crate::sched::MAX_CPUS] =
    [const { AtomicU8::new(0) }; crate::sched::MAX_CPUS];
static LIST_LEN: AtomicUsize = AtomicUsize::new(0);
/// 下一个设备轮到第几个
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// 命令行 `irqaff=spread|bsp|<CPU 列表>`（列表里不在线的 CPU 跳过；一个也不在线时退回 spread）
pub fn configure(arg: Option<&str>) {
    match arg {
        None | Some("spread") => MODE.store(0, Ordering::Relaxed),
        Some("bsp") => MODE.store(1, Ordering::Relaxed),
        Some(l) => {
            let n = crate::sched::ncpus();
            let mut k = 0;
            for c in l.split(',').filter_map(|x| x.trim().parse::<usize>().ok()) {
                if c < n && k < LIST.len() {
                    LIST[k].store(c as u8, Ordering::Relaxed);
                    k += 1;
                }
            }
            LIST_LEN.store(k, Ordering::Relaxed);
            MODE.store(if k > 0 { 2 } else { 0 }, Ordering::Relaxed);
        }
    }
}

/// 下一个设备的中断给哪个 CPU（返回 CPU 号）
fn next_cpu() -> usize {
    let n = crate::sched::ncpus();
    let i = NEXT.fetch_add(1, Ordering::Relaxed);
    match MODE.load(Ordering::Relaxed) {
        1 => 0,
        2 => {
            let k = LIST_LEN.load(Ordering::Relaxed).max(1);
            LIST[i % k].load(Ordering::Relaxed) as usize
        }
        _ => (1 + i) % n.max(1),
    }
}

/// 设备中断处理函数里调：这个 CPU 收到了一个设备中断
pub fn count_here() {
    crate::sched::this_percpu()
        .dev_irqs
        .fetch_add(1, Ordering::Relaxed);
}

/// 所有 virtio 设备共用的 MSI-X 向量（0 表示还没分）
static DEV_VEC: AtomicU8 = AtomicU8::new(0);

fn dev_vector() -> Option<u8> {
    let v = DEV_VEC.load(Ordering::Relaxed);
    if v != 0 {
        return Some(v);
    }
    let v = apic::alloc_msi_vector()?;
    crate::idt::set_handler(v, crate::rt::device_irq);
    DEV_VEC.store(v, Ordering::Relaxed);
    Some(v)
}

/// 给设备打开 MSI-X（表项 0 → 按中断亲和挑的 CPU 上的设备向量），再由驱动 `setup(表项号)` 把设备自己的
/// 中断源接到表项上。成功返回 true。`what` 是日志里的设备名。
pub fn msix_for(dev: &crate::pci::Dev, what: &str, setup: impl FnOnce(u16) -> bool) -> bool {
    if !apic::enabled() {
        return false;
    }
    let Some(v) = dev_vector() else { return false };
    let c = next_cpu();
    if crate::pci::msix_enable(dev, v, crate::sched::cpu(c).apic_id, 4).is_none() {
        return false;
    }
    let ok = setup(0);
    if ok {
        crate::println!("[irq]  {what}: MSI-X vector {v:#x} -> cpu{c}");
    }
    ok
}

/// 串口收到数据时来中断（ISA IRQ 经 IOAPIC 接到按中断亲和挑的 CPU）。
pub fn serial(base: u16, isa_irq: u8) -> bool {
    if !apic::enabled() {
        return false;
    }
    let v = apic::VEC_ISA + isa_irq;
    crate::idt::set_handler(v, crate::rt::device_irq);
    let c = next_cpu();
    if !apic::route_isa(isa_irq, crate::sched::cpu(c).apic_id) {
        return false;
    }
    crate::println!("[irq]  serial IRQ {isa_irq}: IOAPIC vector {v:#x} -> cpu{c}");
    unsafe {
        // MCR 的 OUT2 接通中断线，IER 只开“收到数据”
        crate::io::outb(base + 4, 0x0b);
        crate::io::outb(base + 1, 0x01);
    }
    true
}

pub fn msi_count() -> u64 {
    match DEV_VEC.load(Ordering::Relaxed) {
        0 => 0,
        v => crate::idt::count(v),
    }
}

/// 控制台里的一行统计（`[irq] …`）：每种中断收到多少次，调度器的切换和抢占。
pub fn summary() -> alloc::string::String {
    let n = crate::sched::ncpus();
    let ticks: alloc::vec::Vec<alloc::string::String> = (0..n)
        .map(|i| alloc::format!("{}", crate::sched::cpu(i).ticks.load(Ordering::Relaxed)))
        .collect();
    // 每个 CPU 不在空闲线程里的时钟中断数（≈ 忙了多少个 10 ms）
    let busy: alloc::vec::Vec<alloc::string::String> = (0..n)
        .map(|i| {
            let c = crate::sched::cpu(i);
            alloc::format!(
                "{}",
                c.ticks.load(Ordering::Relaxed) - c.idle_ticks.load(Ordering::Relaxed)
            )
        })
        .collect();
    let switches: u64 = (0..n)
        .map(|i| crate::sched::cpu(i).switches.load(Ordering::Relaxed))
        .sum();
    // 每个 CPU 收到的设备中断（MSI-X、IOAPIC；中断亲和把它们分到几个 CPU 上）
    let dev: alloc::vec::Vec<alloc::string::String> = (0..n)
        .map(|i| alloc::format!("{}", crate::sched::cpu(i).dev_irqs.load(Ordering::Relaxed)))
        .collect();
    alloc::format!(
        "mode={} cpus={n} timer={} (per cpu {}, busy {}) resched_ipi={} msix={} serial={} dev_per_cpu={} spurious={} switches={switches} preemptions={} steals={} {}",
        apic::mode(),
        crate::idt::count(apic::VEC_TIMER),
        ticks.join("/"),
        busy.join("/"),
        crate::idt::count(apic::VEC_RESCHED),
        msi_count(),
        crate::idt::count_range(apic::VEC_ISA, apic::VEC_ISA + 15),
        dev.join("/"),
        crate::idt::count(apic::VEC_SPURIOUS),
        crate::sched::PREEMPTIONS.load(Ordering::Relaxed),
        crate::sched::STEALS.load(Ordering::Relaxed),
        crate::sched::rq_summary(),
    )
}
