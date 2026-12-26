//! virtio 1.x 的 PCI 传输层（modern：PCI 能力表里的通用配置、通知、设备配置区，都在内存 BAR 里），
//! 加上一个简单的 split virtqueue。virtio-rng 和 virtio-vsock 用它（vsock 只有 modern 接口）；
//! virtio-net / virtio-blk 还是 legacy 的 I/O 端口接口（virtio_net.rs、virtio_blk.rs）。
//!
//! 队列内存从帧分配器拿（每个队列三页：描述符表、可用环、已用环），驱动全部轮询，不用中断。
use crate::pci::{self, Dev};
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

const CAP_VENDOR: u8 = 0x09;
const CFG_COMMON: u8 = 1;
const CFG_NOTIFY: u8 = 2;
const CFG_DEVICE: u8 = 4;

// 通用配置区的偏移
const C_DFSEL: u64 = 0x00;
const C_DF: u64 = 0x04;
const C_GFSEL: u64 = 0x08;
const C_GF: u64 = 0x0C;
const C_STATUS: u64 = 0x14;
const C_QSEL: u64 = 0x16;
const C_QSIZE: u64 = 0x18;
const C_QENABLE: u64 = 0x1C;
const C_QNOFF: u64 = 0x1E;
const C_QDESC: u64 = 0x20;
const C_QDRIVER: u64 = 0x28;
const C_QDEVICE: u64 = 0x30;

const S_ACK: u8 = 1;
const S_DRIVER: u8 = 2;
const S_DRIVER_OK: u8 = 4;
const S_FEATURES_OK: u8 = 8;
/// VIRTIO_F_VERSION_1
pub const F_VERSION_1: u64 = 1 << 32;

pub const DESC_NEXT: u16 = 1;
pub const DESC_WRITE: u16 = 2;

fn r8(a: u64) -> u8 {
    unsafe { read_volatile(a as *const u8) }
}
fn r16(a: u64) -> u16 {
    unsafe { read_volatile(a as *const u16) }
}
fn r32(a: u64) -> u32 {
    unsafe { read_volatile(a as *const u32) }
}
fn w8(a: u64, v: u8) {
    unsafe { write_volatile(a as *mut u8, v) }
}
fn w16(a: u64, v: u16) {
    unsafe { write_volatile(a as *mut u16, v) }
}
fn w32(a: u64, v: u32) {
    unsafe { write_volatile(a as *mut u32, v) }
}
fn w64(a: u64, v: u64) {
    w32(a, v as u32);
    w32(a + 4, (v >> 32) as u32);
}

/// 一个 BAR 的物理地址（内存 BAR，32 或 64 位）
fn bar_addr(d: &Dev, bar: u8) -> Option<u64> {
    let off = 0x10 + bar * 4;
    let lo = pci::read32(d, off);
    if lo & 1 != 0 {
        return None;
    }
    let mut a = (lo & !0xf) as u64;
    if (lo >> 1) & 3 == 2 {
        a |= (pci::read32(d, off + 4) as u64) << 32;
    }
    (a != 0).then_some(a)
}

pub struct Transport {
    pub dev: Dev,
    common: u64,
    notify: u64,
    notify_mul: u32,
    pub device_cfg: u64,
}

/// split virtqueue
pub struct Queue {
    pub idx: u16,
    pub size: u16,
    desc: u64,
    avail: u64,
    used: u64,
    notify_at: u64,
    next_avail: u16,
    last_used: u16,
    /// 空闲的描述符
    free: Vec<u16>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

impl Transport {
    /// 找 modern 设备：设备号 0x1040 + virtio 设备类型（或者 transitional 的老设备号），第 `nth` 个。
    pub fn find(modern_id: u16, transitional_id: u16, nth: usize) -> Option<Transport> {
        let d = pci::find_nth(0x1af4, modern_id, nth)
            .or_else(|| pci::find_nth(0x1af4, transitional_id, nth))?;
        // 状态寄存器 bit 4：有能力表
        if (pci::read32(&d, 0x04) >> 16) & 0x10 == 0 {
            return None;
        }
        let mut cap = (pci::read32(&d, 0x34) & 0xfc) as u8;
        let (mut common, mut notify, mut device_cfg, mut mul) = (0, 0, 0, 0);
        let mut guard = 0;
        while cap != 0 && guard < 48 {
            guard += 1;
            let h = pci::read32(&d, cap);
            let id = h as u8;
            let next = (h >> 8) as u8;
            if id == CAP_VENDOR {
                let cfg_type = (h >> 24) as u8;
                let w1 = pci::read32(&d, cap + 4);
                let bar = w1 as u8;
                let offset = pci::read32(&d, cap + 8) as u64;
                let len = pci::read32(&d, cap + 12) as u64;
                if let Some(base) = bar_addr(&d, bar) {
                    let a = base + offset;
                    if !crate::paging::map_mmio(a, len.max(4096)) {
                        return None;
                    }
                    match cfg_type {
                        CFG_COMMON if common == 0 => common = a,
                        CFG_NOTIFY if notify == 0 => {
                            notify = a;
                            mul = pci::read32(&d, cap + 16);
                        }
                        CFG_DEVICE if device_cfg == 0 => device_cfg = a,
                        _ => {}
                    }
                }
            }
            cap = next & 0xfc;
        }
        if common == 0 || notify == 0 {
            return None;
        }
        // 打开内存空间访问和总线主控
        let cmd = pci::read32(&d, 0x04);
        pci::write32(&d, 0x04, (cmd & 0xffff) | 0b110);
        Some(Transport {
            dev: d,
            common,
            notify,
            notify_mul: mul,
            device_cfg,
        })
    }

    /// 复位、协商特性（`want` 里设备也支持的位，外加 VERSION_1），返回协商结果。
    pub fn negotiate(&mut self, want: u64) -> Option<u64> {
        let c = self.common;
        w8(c + C_STATUS, 0);
        while r8(c + C_STATUS) != 0 {
            core::hint::spin_loop();
        }
        w8(c + C_STATUS, S_ACK);
        w8(c + C_STATUS, S_ACK | S_DRIVER);
        w32(c + C_DFSEL, 0);
        let lo = r32(c + C_DF) as u64;
        w32(c + C_DFSEL, 1);
        let hi = r32(c + C_DF) as u64;
        let have = lo | hi << 32;
        if have & F_VERSION_1 == 0 {
            return None;
        }
        let got = have & (want | F_VERSION_1);
        w32(c + C_GFSEL, 0);
        w32(c + C_GF, got as u32);
        w32(c + C_GFSEL, 1);
        w32(c + C_GF, (got >> 32) as u32);
        w8(c + C_STATUS, S_ACK | S_DRIVER | S_FEATURES_OK);
        if r8(c + C_STATUS) & S_FEATURES_OK == 0 {
            return None;
        }
        Some(got)
    }

    /// 建第 `idx` 个队列（最多 `max` 项）。
    pub fn queue(&mut self, idx: u16, max: u16) -> Option<Queue> {
        let c = self.common;
        w16(c + C_QSEL, idx);
        let dev_size = r16(c + C_QSIZE);
        if dev_size == 0 {
            return None;
        }
        let size = dev_size.min(max).min(256);
        w16(c + C_QSIZE, size);
        let desc = crate::mm::alloc_zeroed()?;
        let avail = crate::mm::alloc_zeroed()?;
        let used = crate::mm::alloc_zeroed()?;
        w64(c + C_QDESC, desc);
        w64(c + C_QDRIVER, avail);
        w64(c + C_QDEVICE, used);
        let noff = r16(c + C_QNOFF) as u64;
        w16(c + C_QENABLE, 1);
        Some(Queue {
            idx,
            size,
            desc,
            avail,
            used,
            notify_at: self.notify + noff * self.notify_mul as u64,
            next_avail: 0,
            last_used: 0,
            free: (0..size).rev().collect(),
        })
    }

    /// PCI 位置（总线:设备.功能），启动日志用
    pub fn bdf(&self) -> alloc::string::String {
        alloc::format!(
            "{:02x}:{:02x}.{}",
            self.dev.bus,
            self.dev.dev,
            self.dev.func
        )
    }

    pub fn driver_ok(&mut self) {
        let c = self.common;
        w8(c + C_STATUS, r8(c + C_STATUS) | S_DRIVER_OK);
    }

    pub fn cfg_u64(&self, off: u64) -> u64 {
        r32(self.device_cfg + off) as u64 | (r32(self.device_cfg + off + 4) as u64) << 32
    }
}

impl Queue {
    /// 放一条描述符链（每段：物理地址、长度、设备是否写）；返回链头，或者描述符不够时 None。
    pub fn push(&mut self, segs: &[(u64, u32, bool)]) -> Option<u16> {
        if segs.is_empty() || self.free.len() < segs.len() {
            return None;
        }
        let ids: Vec<u16> = (0..segs.len()).map(|_| self.free.pop().unwrap()).collect();
        for (i, (addr, len, write)) in segs.iter().enumerate() {
            let last = i + 1 == segs.len();
            let d = Desc {
                addr: *addr,
                len: *len,
                flags: if last { 0 } else { DESC_NEXT } | if *write { DESC_WRITE } else { 0 },
                next: if last { 0 } else { ids[i + 1] },
            };
            unsafe { write_volatile((self.desc + ids[i] as u64 * 16) as *mut Desc, d) };
        }
        let slot = self.next_avail % self.size;
        w16(self.avail + 4 + 2 * slot as u64, ids[0]);
        fence(Ordering::SeqCst);
        self.next_avail = self.next_avail.wrapping_add(1);
        w16(self.avail + 2, self.next_avail);
        fence(Ordering::SeqCst);
        Some(ids[0])
    }

    pub fn notify(&self) {
        w16(self.notify_at, self.idx);
    }

    /// 取一项设备用完的：(链头, 设备写了多少字节)；把这条链的描述符收回。
    pub fn pop(&mut self) -> Option<(u16, u32)> {
        fence(Ordering::SeqCst);
        let used_idx = r16(self.used + 2);
        if used_idx == self.last_used {
            return None;
        }
        let slot = self.last_used % self.size;
        let e = self.used + 4 + 8 * slot as u64;
        let head = r32(e) as u16;
        let len = r32(e + 4);
        self.last_used = self.last_used.wrapping_add(1);
        // 收回整条链
        let mut i = head;
        loop {
            self.free.push(i);
            let d = unsafe { read_volatile((self.desc + i as u64 * 16) as *const Desc) };
            if d.flags & DESC_NEXT == 0 {
                break;
            }
            i = d.next;
        }
        Some((head, len))
    }
}
