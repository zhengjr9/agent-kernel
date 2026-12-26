//! PCI 配置空间（端口 0xCF8 / 0xCFC），只做总线 0 的枚举。
use crate::io::{inb, outb};
use core::arch::asm;

unsafe fn outl(port: u16, v: u32) {
    asm!("out dx, eax", in("dx") port, in("eax") v, options(nomem, nostack, preserves_flags));
}
unsafe fn inl(port: u16) -> u32 {
    let v: u32;
    asm!("in eax, dx", out("eax") v, in("dx") port, options(nomem, nostack, preserves_flags));
    v
}
pub unsafe fn outw(port: u16, v: u16) {
    asm!("out dx, ax", in("dx") port, in("ax") v, options(nomem, nostack, preserves_flags));
}
pub unsafe fn inw(port: u16) -> u16 {
    let v: u16;
    asm!("in ax, dx", out("ax") v, in("dx") port, options(nomem, nostack, preserves_flags));
    v
}
pub unsafe fn out32(port: u16, v: u32) {
    outl(port, v)
}
pub unsafe fn in32(port: u16) -> u32 {
    inl(port)
}
pub unsafe fn out8(port: u16, v: u8) {
    outb(port, v)
}
pub unsafe fn in8(port: u16) -> u8 {
    inb(port)
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct Dev {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
}

fn addr(d: &Dev, off: u8) -> u32 {
    0x8000_0000
        | (d.bus as u32) << 16
        | (d.dev as u32) << 11
        | (d.func as u32) << 8
        | (off as u32 & 0xfc)
}

pub fn read32(d: &Dev, off: u8) -> u32 {
    unsafe {
        outl(0xcf8, addr(d, off));
        inl(0xcfc)
    }
}

pub fn write32(d: &Dev, off: u8, v: u32) {
    unsafe {
        outl(0xcf8, addr(d, off));
        outl(0xcfc, v);
    }
}

/// 找第 `nth` 个（从 0 数）vendor:device 匹配的设备。
pub fn find_nth(vendor: u16, device: u16, mut nth: usize) -> Option<Dev> {
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let probe = Dev {
                    bus,
                    dev,
                    func,
                    vendor: 0,
                    device: 0,
                };
                let id = read32(&probe, 0);
                if id == 0xffff_ffff {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                let (v, d) = (id as u16, (id >> 16) as u16);
                if v == vendor && d == device {
                    if nth > 0 {
                        nth -= 1;
                        continue;
                    }
                    return Some(Dev {
                        vendor: v,
                        device: d,
                        ..probe
                    });
                }
            }
        }
        // q35 上设备都在总线 0；再往后扫只是浪费时间
        if bus == 0 {
            break;
        }
    }
    None
}

/// BAR0 是 I/O 端口时返回端口基址。
pub fn io_bar0(d: &Dev) -> Option<u16> {
    let bar = read32(d, 0x10);
    (bar & 1 == 1).then_some((bar & 0xfffc) as u16)
}

/// 打开 I/O 空间访问和总线主控（DMA）。
pub fn enable(d: &Dev) {
    let cmd = read32(d, 0x04);
    write32(d, 0x04, (cmd & 0xffff) | 0b101);
}

/// 找一个 PCI 能力（capability），返回它在配置空间里的偏移。
pub fn find_cap(d: &Dev, id: u8) -> Option<u8> {
    if read32(d, 0x04) >> 16 & 0x10 == 0 {
        return None;
    }
    let mut p = (read32(d, 0x34) & 0xfc) as u8;
    let mut n = 0;
    while p != 0 && n < 48 {
        let v = read32(d, p);
        if v as u8 == id {
            return Some(p);
        }
        p = (v >> 8) as u8 & 0xfc;
        n += 1;
    }
    None
}

/// 打开 MSI-X：表里的前 `n` 项都指向 `dest` CPU 的 `vector`，返回表的项数。
/// 设备没有 MSI-X、表所在的 BAR 是 I/O 端口或者映射不上时返回 None（驱动接着轮询）。
pub fn msix_enable(d: &Dev, vector: u8, dest: u32, n: usize) -> Option<usize> {
    let cap = find_cap(d, 0x11)?;
    let ctrl = read32(d, cap) >> 16;
    let size = (ctrl & 0x7ff) as usize + 1;
    let tbl = read32(d, cap + 4);
    let bir = (tbl & 7) as u8;
    let off = (tbl & !7) as u64;
    let bar_reg = 0x10 + 4 * bir;
    let bar = read32(d, bar_reg);
    if bar & 1 != 0 {
        return None;
    }
    let mut base = (bar & !0xf) as u64;
    if bar >> 1 & 3 == 2 {
        base |= (read32(d, bar_reg + 4) as u64) << 32;
    }
    if base == 0 {
        return None;
    }
    let table = base + off;
    crate::paging::map_mmio(table, (size * 16) as u64).then_some(())?;
    // 内存空间访问、总线主控、关掉 INTx
    let cmd = read32(d, 0x04);
    write32(d, 0x04, (cmd & 0xffff) | 0b110 | 1 << 10);
    let (addr, data) = crate::apic::msi_message(dest, vector);
    for i in 0..size.min(n.max(1)) {
        let e = (table + 16 * i as u64) as *mut u32;
        unsafe {
            core::ptr::write_volatile(e, addr as u32);
            core::ptr::write_volatile(e.add(1), (addr >> 32) as u32);
            core::ptr::write_volatile(e.add(2), data);
            core::ptr::write_volatile(e.add(3), 0);
        }
    }
    // 消息控制：打开 MSI-X（位 15），去掉整体屏蔽（位 14）
    let v = read32(d, cap);
    write32(d, cap, (v & 0x3fff_ffff) | 1 << 31);
    Some(size)
}
