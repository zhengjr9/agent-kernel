//! virtio-blk 磁盘驱动（legacy 接口，I/O 端口 + 一条 split virtqueue；请求完成时来 MSI-X 中断，
//! 等的线程睡着不占 CPU，没有中断时自旋轮询）。
//!
//! QEMU：`-drive file=disk.img,if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0,disable-modern=on`。
//! 每个请求三个描述符：请求头（类型、扇区号）→ 数据 → 状态字节，一次最多 [`CHUNK`] 字节，
//! 提交后自旋等设备在 used 环里交回来。上面跑 [`ak_proto::akfs2`]，给 `hostPath` / `local` 卷用。
//! 协商了 VIRTIO_BLK_F_FLUSH 时 [`BlockDev::flush`] 发刷盘命令（akfs v2 的日志提交点前后各刷一次）。
use crate::pci::{self, in32, inw, out32, out8, outw};
use ak_proto::akfs::{BlockDev, SECTOR};
use alloc::format;
use alloc::string::String;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

const DEV_FEATURES: u16 = 0x00;
const GUEST_FEATURES: u16 = 0x04;
const QUEUE_PFN: u16 = 0x08;
const QUEUE_SIZE: u16 = 0x0c;
const QUEUE_SEL: u16 = 0x0e;
const QUEUE_NOTIFY: u16 = 0x10;
const STATUS: u16 = 0x12;
/// 设备配置区：容量（扇区数，u64）
const CAPACITY: u16 = 0x14;
/// 打开 MSI-X 以后（传统接口）：配置变化和队列的 MSI-X 表项号（设备配置区往后挪到 0x18）
const MSIX_CONFIG: u16 = 0x14;
const MSIX_QUEUE: u16 = 0x16;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
/// VIRTIO_BLK_F_FLUSH：设备支持刷盘命令（akfs v2 的日志提交点要用）
const F_FLUSH: u32 = 1 << 9;
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
/// 一次请求最多 64 KiB
const CHUNK: usize = 64 * 1024;
const QSIZE_MAX: usize = 1024;

#[repr(C, align(4096))]
struct QueueMem([u8; 4096 * 8]);
#[repr(C, align(4096))]
struct Data([u8; CHUNK]);
#[repr(C, align(16))]
struct Hdr {
    kind: u32,
    _reserved: u32,
    sector: u64,
}

/// 最多几块盘（第一块是 akfs 的数据盘，第二块可以是交换区，见 swap.rs）；每块盘一份队列和缓冲区
pub const MAX_DEVS: usize = 2;
static mut QMEM: [QueueMem; MAX_DEVS] = [const { QueueMem([0; 4096 * 8]) }; MAX_DEVS];
static mut DATA: [Data; MAX_DEVS] = [const { Data([0; CHUNK]) }; MAX_DEVS];
static mut HDR: [Hdr; MAX_DEVS] = [const {
    Hdr {
        kind: 0,
        _reserved: 0,
        sector: 0,
    }
}; MAX_DEVS];
static mut STAT: [[u8; 16]; MAX_DEVS] = [[0xff; 16]; MAX_DEVS];

/// 每块盘自己的完成事件（等待队列）：等请求完成的线程睡在这里，只有这块盘的 used 环动了才被叫醒
/// （设备中断共用一个向量，[`irq`] 看各块盘的 used 环）。不和节点 agent 的事件计数混在一起：
/// 网络中断、任务消息叫不醒等盘的线程，盘的中断也不叫醒等网络的线程。
static DONE: [crate::sched::Event; MAX_DEVS] = [const { crate::sched::Event::new() }; MAX_DEVS];
/// 每块盘的 used 环的 idx 字段的地址（0 是没有这块盘或者没有中断）和中断里上次看到的值
static USED_AT: [core::sync::atomic::AtomicUsize; MAX_DEVS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_DEVS];
static USED_SEEN: [core::sync::atomic::AtomicU16; MAX_DEVS] =
    [const { core::sync::atomic::AtomicU16::new(0) }; MAX_DEVS];
/// 等盘时睡下的次数（统计）
pub static SLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 设备中断（共用的向量）：used 环动了的盘叫醒等它的线程
pub fn irq() {
    for i in 0..MAX_DEVS {
        let a = USED_AT[i].load(Ordering::Acquire);
        if a == 0 {
            continue;
        }
        let used = unsafe { read_volatile(a as *const u16) };
        if USED_SEEN[i].swap(used, Ordering::AcqRel) != used {
            DONE[i].notify();
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

pub struct VirtioBlk {
    /// 第几块盘（用哪一份队列和缓冲区）
    idx: usize,
    io: u16,
    size: usize,
    avail_off: usize,
    used_off: usize,
    next_avail: u16,
    last_used: u16,
    pub sectors: u64,
    /// 请求完成有中断（MSI-X）
    pub irq: bool,
    /// 设备支持刷盘
    pub flush: bool,
}

impl VirtioBlk {
    /// 第 `idx` 块 virtio-blk 盘（PCI 枚举的顺序）
    pub fn probe_nth(idx: usize) -> Option<VirtioBlk> {
        if idx >= MAX_DEVS {
            return None;
        }
        let dev = pci::find_nth(0x1af4, 0x1001, idx)?;
        let io = pci::io_bar0(&dev)?;
        pci::enable(&dev);
        unsafe {
            out8(io + STATUS, 0);
            out8(io + STATUS, 1);
            out8(io + STATUS, 1 | 2);
            let feats = in32(io + DEV_FEATURES);
            out32(io + GUEST_FEATURES, feats & F_FLUSH);
            outw(io + QUEUE_SEL, 0);
            let size = inw(io + QUEUE_SIZE) as usize;
            if size == 0 || size > QSIZE_MAX {
                return None;
            }
            let avail_off = 16 * size;
            let used_off = (avail_off + 6 + 2 * size + 4095) & !4095;
            if used_off + 6 + 8 * size > 4096 * 8 {
                return None;
            }
            let mem = core::ptr::addr_of_mut!(QMEM[idx]) as *mut u8;
            core::ptr::write_bytes(mem, 0, 4096 * 8);
            out32(io + QUEUE_PFN, (mem as u64 >> 12) as u32);
            let lo = in32(io + CAPACITY) as u64;
            let hi = in32(io + CAPACITY + 4) as u64;
            // 容量读完了才能打开 MSI-X（之后设备配置区的偏移变了）
            let irq = crate::irq::msix_for(&dev, "virtio-blk", |e| {
                outw(io + MSIX_CONFIG, e);
                outw(io + QUEUE_SEL, 0);
                outw(io + MSIX_QUEUE, e);
                inw(io + MSIX_QUEUE) != 0xffff
            });
            out8(io + STATUS, 1 | 2 | 4);
            if irq {
                USED_AT[idx].store(
                    mem.add(used_off + 2) as usize,
                    core::sync::atomic::Ordering::Release,
                );
            }
            Some(VirtioBlk {
                idx,
                io,
                size,
                avail_off,
                used_off,
                next_avail: 0,
                last_used: 0,
                sectors: lo | (hi << 32),
                irq,
                flush: feats & F_FLUSH != 0,
            })
        }
    }

    /// 一次请求：`write` 时把 DATA 的前 `len` 字节写到 `lba`，否则从 `lba` 读 `len` 字节到 DATA。
    fn request(&mut self, write: bool, lba: u64, len: usize) -> Result<(), String> {
        self.request_kind(if write { T_OUT } else { T_IN }, lba, len)
    }

    /// `kind` 是 T_IN / T_OUT / T_FLUSH；刷盘请求没有数据描述符（`len` = 0）。
    fn request_kind(&mut self, kind: u32, lba: u64, len: usize) -> Result<(), String> {
        let write = kind == T_OUT;
        let i = self.idx;
        unsafe {
            let mem = core::ptr::addr_of_mut!(QMEM[i]) as *mut u8;
            let hdr = core::ptr::addr_of_mut!(HDR[i]);
            write_volatile(
                hdr,
                Hdr {
                    kind,
                    _reserved: 0,
                    sector: lba,
                },
            );
            let stat = core::ptr::addr_of_mut!(STAT[i]) as *mut u8;
            write_volatile(stat, 0xff);
            let d = mem as *mut Desc;
            let st = if len == 0 { 1 } else { 2 };
            write_volatile(
                d,
                Desc {
                    addr: hdr as u64,
                    len: 16,
                    flags: DESC_NEXT,
                    // 有数据时接数据描述符（1），刷盘时直接接状态（1 也是状态描述符的位置）
                    next: 1,
                },
            );
            if len > 0 {
                write_volatile(
                    d.add(1),
                    Desc {
                        addr: core::ptr::addr_of!(DATA[i]) as u64,
                        len: len as u32,
                        flags: DESC_NEXT | if write { 0 } else { DESC_WRITE },
                        next: 2,
                    },
                );
            }
            write_volatile(
                d.add(st),
                Desc {
                    addr: stat as u64,
                    len: 1,
                    flags: DESC_WRITE,
                    next: 0,
                },
            );
            let slot = self.next_avail as usize % self.size;
            write_volatile(mem.add(self.avail_off + 4 + 2 * slot) as *mut u16, 0);
            fence(Ordering::SeqCst);
            self.next_avail = self.next_avail.wrapping_add(1);
            write_volatile(mem.add(self.avail_off + 2) as *mut u16, self.next_avail);
            fence(Ordering::SeqCst);
            outw(self.io + QUEUE_NOTIFY, 0);
            let mut spins: u64 = 0;
            let sleep = self.irq && crate::sched::started();
            let deadline = crate::clock::millis() + 30_000;
            loop {
                // 先记下这块盘的完成事件的计数再看 used 环：看完到睡下之间来的中断不会丢
                let seen = DONE[i].seq();
                fence(Ordering::SeqCst);
                let used = read_volatile(mem.add(self.used_off + 2) as *const u16);
                if used != self.last_used {
                    self.last_used = used;
                    break;
                }
                if sleep {
                    if crate::clock::millis() > deadline {
                        return Err("virtio-blk request timed out".into());
                    }
                    SLEEPS.fetch_add(1, Ordering::Relaxed);
                    DONE[i].wait(seen, 10);
                    continue;
                }
                spins += 1;
                if spins > 2_000_000_000 {
                    return Err("virtio-blk request timed out".into());
                }
                core::hint::spin_loop();
            }
            match read_volatile(stat) {
                0 => Ok(()),
                s => Err(format!("virtio-blk error status {s} at sector {lba}")),
            }
        }
    }
}

impl BlockDev for VirtioBlk {
    fn sectors(&self) -> u64 {
        self.sectors
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(CHUNK);
            self.request(false, lba + (done / SECTOR) as u64, n)?;
            unsafe {
                let src = &*core::ptr::addr_of!(DATA[self.idx]);
                buf[done..done + n].copy_from_slice(&src.0[..n]);
            }
            done += n;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), String> {
        if self.flush {
            self.request_kind(T_FLUSH, 0, 0)?;
        }
        Ok(())
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(CHUNK);
            unsafe {
                let dst = &mut *core::ptr::addr_of_mut!(DATA[self.idx]);
                dst.0[..n].copy_from_slice(&buf[done..done + n]);
            }
            self.request(true, lba + (done / SECTOR) as u64, n)?;
            done += n;
        }
        Ok(())
    }
}
