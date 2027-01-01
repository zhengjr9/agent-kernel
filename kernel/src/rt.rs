//! 节点 agent 的并发运行时（实现 `ak_agent::Runtime`）：任务线程就是调度器的内核线程，
//! 大锁是调度器的睡眠锁，事件计数由设备中断（virtio-net 的 MSI-X、串口）、任务结束和
//! 消息分拣来推进。
//!
//! 内核共享数据的锁：
//! - 节点 agent、网络栈（smoltcp、两块 virtio-net）、NAT：这把大锁 [`AGENT`]（睡眠锁）；
//! - akfs 磁盘和挂载表：VFS 自己的睡眠锁（`vfs.rs`），交换区的盘：`swap.rs` 的睡眠锁；等盘时睡在
//!   每块盘自己的完成事件上（`virtio_blk.rs`），不拿着大锁；
//! - Linux 程序的 Pod：每个 Pod 一把睡眠锁（`linux.rs` 的 `Pod::lk`），只在碰节点共享的状态时才拿大锁；
//! - 堆、控制台、调度器：各自的关中断自旋锁（`sync.rs`）。
use crate::sched;
use alloc::boxed::Box;

pub static AGENT: sched::Mutex = sched::Mutex::new();
/// 有事件了：链路上可能有新数据、信箱里有新消息、有任务结束。
pub static EVENT: sched::Event = sched::Event::new();

/// 控制面链路和 Pod 网卡都有中断：等待的线程不用频繁醒来轮询
pub static DEVICE_IRQS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub struct KernelRt;
pub static RT: KernelRt = KernelRt;

impl ak_agent::Runtime for KernelRt {
    fn spawn(&self, name: &str, prio: u8, boot_cpu: bool, job: Box<dyn FnOnce() + Send>) -> bool {
        sched::spawn(name, prio, boot_cpu.then_some(0), job);
        true
    }
    fn lock(&self) {
        AGENT.lock();
    }
    fn unlock(&self) {
        AGENT.unlock();
    }
    fn seq(&self) -> u64 {
        EVENT.seq()
    }
    fn wait(&self, seen: u64, max_ms: u64) {
        EVENT.wait(seen, max_ms.max(1));
    }
    fn notify(&self) {
        EVENT.notify();
    }
    fn now_ms(&self) -> u64 {
        crate::clock::millis()
    }
    fn cpu_share(&self, task: u64, req_milli: u64, lim_milli: u64) {
        // 组号按任务号（0 留给内核自己的线程）
        sched::set_group((task as u32).max(1), req_milli, lim_milli);
    }
    fn poll_ms(&self) -> u64 {
        // 有中断时 20 ms 一次只是给网络栈的定时器（TCP 重传、DHCP 续租）兜底
        if DEVICE_IRQS.load(core::sync::atomic::Ordering::Relaxed) {
            20
        } else {
            5
        }
    }
}

/// 设备中断处理函数：只推进事件计数（真正的收包在拿着大锁的线程里做）。
pub fn device_irq(_v: u8) {
    crate::irq::count_here();
    // 盘有自己的完成事件（virtio_blk.rs）
    crate::virtio_blk::irq();
    EVENT.notify();
}
