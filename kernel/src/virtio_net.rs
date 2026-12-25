//! virtio-net 网卡驱动（legacy / transitional 接口，I/O 端口 + split virtqueue，轮询）。
//!
//! QEMU：`-device virtio-net-pci,netdev=...,disable-modern=on`。内核恒等映射前 1 GiB，
//! 所以静态缓冲区的虚拟地址就是设备 DMA 用的物理地址。
use crate::pci::{self, in32, in8, inw, out32, out8, outw};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

const QSIZE_MAX: usize = 256;
const BUF: usize = 2048;
/// 没协商 MRG_RXBUF 时 virtio_net_hdr 是 10 字节
const HDR: usize = 10;

// legacy 寄存器偏移
const DEV_FEATURES: u16 = 0x00;
const GUEST_FEATURES: u16 = 0x04;
const QUEUE_PFN: u16 = 0x08;
const QUEUE_SIZE: u16 = 0x0c;
const QUEUE_SEL: u16 = 0x0e;
const QUEUE_NOTIFY: u16 = 0x10;
const STATUS: u16 = 0x12;
const MAC: u16 = 0x14;

const F_MAC: u32 = 1 << 5;

#[repr(C, align(4096))]
struct QueueMem([u8; 4096 * 4]);
#[repr(C, align(4096))]
struct Bufs([[u8; BUF]; QSIZE_MAX]);

static mut RXQ: QueueMem = QueueMem([0; 4096 * 4]);
static mut TXQ: QueueMem = QueueMem([0; 4096 * 4]);
static mut RXBUF: Bufs = Bufs([[0; BUF]; QSIZE_MAX]);
static mut TXBUF: Bufs = Bufs([[0; BUF]; QSIZE_MAX]);

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}
const DESC_WRITE: u16 = 2;

/// 一条 split virtqueue：描述符表、available 环、used 环在一块连续内存里（legacy 布局）。
struct Queue {
    base: *mut u8,
    size: usize,
    avail_off: usize,
    used_off: usize,
    /// 已经处理到的 used 环下标
    last_used: u16,
    /// 下一个要放进 available 环的位置
    next_avail: u16,
    /// 已提交、设备还没用完的描述符数（只对 TX 有意义）
    in_flight: usize,
}

impl Queue {
    fn new(base: *mut u8, size: usize) -> Queue {
        let avail_off = 16 * size;
        let used_off = (avail_off + 6 + 2 * size + 4095) & !4095;
        Queue {
            base,
            size,
            avail_off,
            used_off,
            last_used: 0,
            next_avail: 0,
            in_flight: 0,
        }
    }
    unsafe fn desc(&self, i: usize) -> *mut Desc {
        (self.base as *mut Desc).add(i)
    }
    unsafe fn avail_idx(&self) -> *mut u16 {
        self.base.add(self.avail_off + 2) as *mut u16
    }
    unsafe fn avail_ring(&self, i: usize) -> *mut u16 {
        self.base.add(self.avail_off + 4 + 2 * i) as *mut u16
    }
    unsafe fn used_idx(&self) -> u16 {
        read_volatile(self.base.add(self.used_off + 2) as *const u16)
    }
    /// used 环第 i 项：(描述符号, 写入长度)
    unsafe fn used_elem(&self, i: usize) -> (u32, u32) {
        let p = self.base.add(self.used_off + 4 + 8 * i) as *const u32;
        (read_volatile(p), read_volatile(p.add(1)))
    }
    unsafe fn push(&mut self, desc: u16) {
        let slot = self.next_avail as usize % self.size;
        write_volatile(self.avail_ring(slot), desc);
        fence(Ordering::SeqCst);
        self.next_avail = self.next_avail.wrapping_add(1);
        write_volatile(self.avail_idx(), self.next_avail);
        fence(Ordering::SeqCst);
    }
}

pub struct VirtioNet {
    io: u16,
    pub mac: [u8; 6],
    rx: Queue,
    tx: Queue,
    pub rx_frames: u64,
    pub tx_frames: u64,
}

impl VirtioNet {
    /// 找到并初始化网卡；没有网卡时返回 None。
    pub fn probe() -> Option<VirtioNet> {
        let dev = pci::find(0x1af4, 0x1000)?;
        let io = pci::io_bar0(&dev)?;
        pci::enable(&dev);
        unsafe {
            out8(io + STATUS, 0); // 复位
            out8(io + STATUS, 1); // ACKNOWLEDGE
            out8(io + STATUS, 1 | 2); // DRIVER
            let feats = in32(io + DEV_FEATURES);
            out32(io + GUEST_FEATURES, feats & F_MAC);
            let rx = Self::setup_queue(io, 0, core::ptr::addr_of_mut!(RXQ) as *mut u8)?;
            let tx = Self::setup_queue(io, 1, core::ptr::addr_of_mut!(TXQ) as *mut u8)?;
            let mut mac = [0u8; 6];
            if feats & F_MAC != 0 {
                for (i, m) in mac.iter_mut().enumerate() {
                    *m = in8(io + MAC + i as u16);
                }
            } else {
                mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
            }
            let mut n = VirtioNet {
                io,
                mac,
                rx,
                tx,
                rx_frames: 0,
                tx_frames: 0,
            };
            // 接收队列里放满缓冲区
            for i in 0..n.rx.size {
                let d = n.rx.desc(i);
                write_volatile(
                    d,
                    Desc {
                        addr: core::ptr::addr_of!(RXBUF.0[i]) as u64,
                        len: BUF as u32,
                        flags: DESC_WRITE,
                        next: 0,
                    },
                );
                n.rx.push(i as u16);
            }
            out8(io + STATUS, 1 | 2 | 4); // DRIVER_OK
            outw(io + QUEUE_NOTIFY, 0);
            Some(n)
        }
    }

    unsafe fn setup_queue(io: u16, idx: u16, mem: *mut u8) -> Option<Queue> {
        outw(io + QUEUE_SEL, idx);
        let size = inw(io + QUEUE_SIZE) as usize;
        if size == 0 || size > QSIZE_MAX {
            return None;
        }
        let q = Queue::new(mem, size);
        if q.used_off + 6 + 8 * size > 4096 * 4 {
            return None;
        }
        core::ptr::write_bytes(mem, 0, 4096 * 4);
        out32(io + QUEUE_PFN, (mem as u64 >> 12) as u32);
        Some(q)
    }

    /// 收一帧（不含 virtio 头），交给 `f`。没有新帧时返回 None。
    pub fn recv<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        unsafe {
            fence(Ordering::SeqCst);
            if self.rx.used_idx() == self.rx.last_used {
                return None;
            }
            let slot = self.rx.last_used as usize % self.rx.size;
            let (id, len) = self.rx.used_elem(slot);
            self.rx.last_used = self.rx.last_used.wrapping_add(1);
            let id = id as usize % self.rx.size;
            let len = (len as usize).min(BUF);
            let buf = &*core::ptr::addr_of!(RXBUF.0[id]);
            let r = f(&buf[HDR.min(len)..len]);
            // 缓冲区还给设备
            self.rx.push(id as u16);
            outw(self.io + QUEUE_NOTIFY, 0);
            self.rx_frames += 1;
            Some(r)
        }
    }

    /// 回收设备已经发完的描述符。
    fn reap_tx(&mut self) {
        unsafe {
            fence(Ordering::SeqCst);
            while self.tx.used_idx() != self.tx.last_used {
                self.tx.last_used = self.tx.last_used.wrapping_add(1);
                self.tx.in_flight = self.tx.in_flight.saturating_sub(1);
            }
        }
    }

    pub fn can_send(&mut self) -> bool {
        self.reap_tx();
        self.tx.in_flight < self.tx.size
    }

    /// 发一帧：`f` 往长度为 `len` 的缓冲区里写以太网帧。
    pub fn send<R>(&mut self, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
        let len = len.min(BUF - HDR);
        while !self.can_send() {
            core::hint::spin_loop();
        }
        unsafe {
            let i = self.tx.next_avail as usize % self.tx.size;
            let buf = &mut *core::ptr::addr_of_mut!(TXBUF.0[i]);
            buf[..HDR].fill(0);
            let r = f(&mut buf[HDR..HDR + len]);
            write_volatile(
                self.tx.desc(i),
                Desc {
                    addr: buf.as_ptr() as u64,
                    len: (HDR + len) as u32,
                    flags: 0,
                    next: 0,
                },
            );
            self.tx.push(i as u16);
            self.tx.in_flight += 1;
            outw(self.io + QUEUE_NOTIFY, 1);
            self.tx_frames += 1;
            r
        }
    }
}
