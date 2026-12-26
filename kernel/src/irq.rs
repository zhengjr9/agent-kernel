//! 设备中断：virtio 设备的 MSI-X、串口经 IOAPIC。中断处理函数只推进节点 agent 的事件计数
//! （`rt::EVENT`），收发数据还是在拿着大锁的线程里做；没有 APIC 或设备不支持时驱动照旧轮询
//! （等待的线程最多睡几毫秒就自己醒来看一眼）。
use crate::apic;
use core::sync::atomic::{AtomicU8, Ordering};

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

/// 给设备打开 MSI-X（表项 0 → 启动处理器上的设备向量），再由驱动 `setup(表项号)` 把设备自己的
/// 中断源接到表项上。成功返回 true。
pub fn msix_for(dev: &crate::pci::Dev, setup: impl FnOnce(u16) -> bool) -> bool {
    if !apic::enabled() {
        return false;
    }
    let Some(v) = dev_vector() else { return false };
    if crate::pci::msix_enable(dev, v, crate::sched::cpu(0).apic_id, 4).is_none() {
        return false;
    }
    setup(0)
}

/// 串口收到数据时来中断（ISA IRQ 经 IOAPIC 接到启动处理器）。
pub fn serial(base: u16, isa_irq: u8) -> bool {
    if !apic::enabled() {
        return false;
    }
    let v = apic::VEC_ISA + isa_irq;
    crate::idt::set_handler(v, crate::rt::device_irq);
    if !apic::route_isa(isa_irq, crate::sched::cpu(0).apic_id) {
        return false;
    }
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
    alloc::format!(
        "mode={} cpus={n} timer={} (per cpu {}, busy {}) resched_ipi={} msix={} serial={} spurious={} switches={switches} preemptions={} steals={}",
        apic::mode(),
        crate::idt::count(apic::VEC_TIMER),
        ticks.join("/"),
        busy.join("/"),
        crate::idt::count(apic::VEC_RESCHED),
        msi_count(),
        crate::idt::count_range(apic::VEC_ISA, apic::VEC_ISA + 15),
        crate::idt::count(apic::VEC_SPURIOUS),
        crate::sched::PREEMPTIONS.load(Ordering::Relaxed),
        crate::sched::STEALS.load(Ordering::Relaxed),
    )
}
