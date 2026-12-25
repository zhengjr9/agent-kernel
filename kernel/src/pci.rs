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
