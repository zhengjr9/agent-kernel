//! 设备寄存器（MMIO）的恒等映射。
//!
//! 启动页表只恒等映射了前 1 GiB，而 LAPIC（0xFEE0_0000）、IOAPIC（0xFEC0_0000）、
//! PCI 设备的 MMIO BAR（MSI-X 表）都在 3~4 GiB 之间。这里顺着当前 CR3 往下走，
//! 缺的页目录从一个静态池里拿，用 2 MiB 大页把要用的物理区间恒等映射成不缓存（PCD|PWT）。
//! 只给内核自己用；内存管理（kernel-mem）换成自己的页表后可以改成从帧分配器拿页目录。
use crate::sync::SpinLock;

#[repr(C, align(4096))]
struct Table([u64; 512]);

const POOL: usize = 8;
static mut TABLES: [Table; POOL] = [const { Table([0; 512]) }; POOL];
static USED: SpinLock<usize> = SpinLock::new(0);

const P: u64 = 1;
const RW: u64 = 2;
const PWT: u64 = 1 << 3;
const PCD: u64 = 1 << 4;
const PS: u64 = 1 << 7;
const ADDR: u64 = 0x000f_ffff_ffff_f000;

/// 恒等映射 `[phys, phys+len)`（按 2 MiB 对齐扩大），不缓存。已经映射了的保持原样。
pub fn map(phys: u64, len: u64) -> Result<(), &'static str> {
    if len == 0 {
        return Ok(());
    }
    let mut used = USED.lock();
    let start = phys & !0x1f_ffff;
    let end = (phys + len + 0x1f_ffff) & !0x1f_ffff;
    let mut a = start;
    while a < end {
        unsafe {
            let pml4 = (crate::io::read_cr3() & ADDR) as *mut u64;
            let pdpt = next_level(pml4.add((a >> 39) as usize & 511), &mut used)?;
            let pde = pdpt.add((a >> 30) as usize & 511);
            if *pde & P != 0 && *pde & PS != 0 {
                // 已经是 1 GiB 大页
                a += 2 << 20;
                continue;
            }
            let pd = next_level(pde, &mut used)?;
            let e = pd.add((a >> 21) as usize & 511);
            if *e & P == 0 {
                *e = a | P | RW | PS | PCD | PWT;
                core::arch::asm!("invlpg [{}]", in(reg) a, options(nostack));
            }
        }
        a += 2 << 20;
    }
    Ok(())
}

/// 页表项指向的下一级表；没有就从池里拿一张清零的挂上。
unsafe fn next_level(e: *mut u64, used: &mut usize) -> Result<*mut u64, &'static str> {
    if *e & P == 0 {
        if *used >= POOL {
            return Err("mmio: page table pool exhausted");
        }
        let t = core::ptr::addr_of_mut!(TABLES[*used]) as *mut u64;
        *used += 1;
        core::ptr::write_bytes(t, 0, 512);
        *e = t as u64 | P | RW;
    }
    Ok((*e & ADDR) as *mut u64)
}
