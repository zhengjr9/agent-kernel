//! ACPI 电源管理：关机（S5）和重启。只做这两件事需要的最小解析（合并时和 kernel-cpu 的 acpi.rs 统一）：
//!
//! - RSDP：PVH 启动信息里的 `rsdp_paddr`，没有就扫 BIOS 区（0xE0000–0xFFFFF）找 `RSD PTR `；
//! - RSDT / XSDT 里找 FADT（`FACP`）：PM1a/PM1b 控制寄存器、SMI 命令端口和 ACPI_ENABLE 值、复位寄存器；
//! - DSDT 的 AML 里找 `\_S5_` 对象：`Name(_S5_, Package(){ SLP_TYPa, SLP_TYPb, … })`，取前两个整数；
//! - 关机：没开 ACPI 模式就先往 SMI 命令端口写 ACPI_ENABLE，然后往 PM1 控制寄存器写 `SLP_TYP << 10 | SLP_EN`；
//! - 重启：FADT 的复位寄存器（QEMU q35 是 I/O 端口 0xCF9 写 6），不行就用 8042 键盘控制器的复位线。
//!
//! QEMU 收到 S5 就退出（退出码 0）；带 `-no-reboot` 时重启也让 QEMU 退出。
use crate::io::{inb, outb};
use crate::pci::{inw, outw};
use alloc::string::String;

#[derive(Clone, Copy, Debug, Default)]
pub struct Acpi {
    pub rsdp: u64,
    pub revision: u8,
    pub pm1a_cnt: u32,
    pub pm1b_cnt: u32,
    pub smi_cmd: u32,
    pub acpi_enable: u8,
    pub slp_typa: u16,
    pub slp_typb: u16,
    /// 复位寄存器：(地址空间, 地址, 值)；地址空间 1 是 I/O 端口
    pub reset: Option<(u8, u64, u8)>,
    pub tables: u32,
}

static mut ACPI: Option<Acpi> = None;

pub fn get() -> Option<Acpi> {
    unsafe { *core::ptr::addr_of!(ACPI) }
}

fn sum(p: u64, n: usize) -> u8 {
    (0..n).fold(0u8, |a, i| {
        a.wrapping_add(unsafe { ((p + i as u64) as *const u8).read() })
    })
}
fn rd8(p: u64) -> u8 {
    unsafe { (p as *const u8).read_unaligned() }
}
fn rd32(p: u64) -> u32 {
    unsafe { (p as *const u32).read_unaligned() }
}
fn rd64(p: u64) -> u64 {
    unsafe { (p as *const u64).read_unaligned() }
}
fn sig(p: u64) -> [u8; 4] {
    unsafe { (p as *const [u8; 4]).read_unaligned() }
}

/// 物理地址能不能直接访问（恒等映射覆盖了 4 GiB 以下和全部内存）
fn ok(p: u64, len: u64) -> bool {
    p != 0
        && crate::paging::kernel_translate(p).is_some()
        && crate::paging::kernel_translate(p + len - 1).is_some()
}

fn find_rsdp(hint: u64) -> Option<u64> {
    if hint != 0
        && ok(hint, 20)
        && unsafe { (hint as *const [u8; 8]).read_unaligned() } == *b"RSD PTR "
    {
        return Some(hint);
    }
    let mut p = 0xE0000;
    while p < 0x100000 {
        if unsafe { (p as *const [u8; 8]).read_unaligned() } == *b"RSD PTR " && sum(p, 20) == 0 {
            return Some(p);
        }
        p += 16;
    }
    None
}

/// AML 的 PkgLength：返回 (长度, 编码占的字节数)
fn pkg_len(p: u64) -> (u32, u64) {
    let b0 = rd8(p);
    let extra = (b0 >> 6) as u64;
    if extra == 0 {
        return ((b0 & 0x3f) as u32, 1);
    }
    let mut v = (b0 & 0x0f) as u32;
    for i in 0..extra {
        v |= (rd8(p + 1 + i) as u32) << (4 + 8 * i);
    }
    (v, 1 + extra)
}

/// AML 的整数（ZeroOp、OneOp、BytePrefix、WordPrefix……）：返回 (值, 字节数)
fn aml_int(p: u64) -> Option<(u16, u64)> {
    match rd8(p) {
        0x00 => Some((0, 1)),
        0x01 => Some((1, 1)),
        0x0A => Some((rd8(p + 1) as u16, 2)),
        0x0B => Some((rd8(p + 1) as u16 | (rd8(p + 2) as u16) << 8, 3)),
        0x0C => Some((rd32(p + 1) as u16, 5)),
        _ => None,
    }
}

/// 在 DSDT 的 AML 里找 `_S5_`。
fn find_s5(dsdt: u64) -> Option<(u16, u16)> {
    if !ok(dsdt, 36) || sig(dsdt) != *b"DSDT" {
        return None;
    }
    let len = rd32(dsdt + 4) as u64;
    if !ok(dsdt, len) {
        return None;
    }
    let mut p = dsdt + 36;
    while p + 4 < dsdt + len {
        if sig(p) == *b"_S5_" {
            // 前面是 NameOp（0x08），或者 NameOp + 根前缀 '\'
            let named = rd8(p - 1) == 0x08 || (rd8(p - 1) == b'\\' && rd8(p - 2) == 0x08);
            if named && rd8(p + 4) == 0x12 {
                let (_, n) = pkg_len(p + 5);
                let mut q = p + 5 + n + 1; // 跳过 PkgLength 和 NumElements
                let (a, la) = aml_int(q)?;
                q += la;
                let b = aml_int(q).map(|x| x.0).unwrap_or(0);
                return Some((a, b));
            }
        }
        p += 1;
    }
    None
}

/// 解析 ACPI 表；找到 FADT 就记下来（关机和重启要用）。
pub fn init(rsdp_hint: u64) -> Option<Acpi> {
    let rsdp = find_rsdp(rsdp_hint)?;
    let revision = rd8(rsdp + 15);
    let (root, entry) = if revision >= 2 && rd64(rsdp + 24) != 0 {
        (rd64(rsdp + 24), 8)
    } else {
        (rd32(rsdp + 16) as u64, 4)
    };
    if !ok(root, 36) {
        return None;
    }
    let rlen = rd32(root + 4) as u64;
    if !ok(root, rlen) || sum(root, rlen as usize) != 0 {
        return None;
    }
    let n = (rlen - 36) / entry;
    let mut a = Acpi {
        rsdp,
        revision,
        tables: n as u32,
        ..Acpi::default()
    };
    let mut fadt = 0;
    for i in 0..n {
        let e = root + 36 + i * entry;
        let t = if entry == 8 { rd64(e) } else { rd32(e) as u64 };
        if ok(t, 36) && sig(t) == *b"FACP" {
            fadt = t;
        }
    }
    if fadt == 0 {
        return None;
    }
    let flen = rd32(fadt + 4) as u64;
    if !ok(fadt, flen) {
        return None;
    }
    a.smi_cmd = rd32(fadt + 48);
    a.acpi_enable = rd8(fadt + 52);
    a.pm1a_cnt = rd32(fadt + 64);
    a.pm1b_cnt = rd32(fadt + 68);
    let mut dsdt = rd32(fadt + 40) as u64;
    if flen >= 148 && rd64(fadt + 140) != 0 {
        dsdt = rd64(fadt + 140);
    }
    // FADT 标志 bit 10：RESET_REG_SUP
    if flen >= 129 && rd32(fadt + 112) & (1 << 10) != 0 {
        let space = rd8(fadt + 116);
        let addr = rd64(fadt + 120);
        a.reset = Some((space, addr, rd8(fadt + 128)));
    }
    let (ta, tb) = find_s5(dsdt).unwrap_or((0, 0));
    a.slp_typa = ta;
    a.slp_typb = tb;
    unsafe { *core::ptr::addr_of_mut!(ACPI) = Some(a) };
    Some(a)
}

/// 关机（S5）。成功时不返回。
pub fn power_off() -> Result<(), String> {
    let a = get().ok_or("no ACPI FADT on this machine")?;
    if a.pm1a_cnt == 0 {
        return Err("the FADT has no PM1a control register".into());
    }
    unsafe {
        let sci_en = inw(a.pm1a_cnt as u16) & 1 != 0;
        if !sci_en && a.smi_cmd != 0 && a.acpi_enable != 0 {
            outb(a.smi_cmd as u16, a.acpi_enable);
            let t0 = crate::clock::millis();
            while inw(a.pm1a_cnt as u16) & 1 == 0 && crate::clock::millis() - t0 < 1000 {
                core::hint::spin_loop();
            }
        }
        outw(a.pm1a_cnt as u16, (a.slp_typa << 10) | (1 << 13));
        if a.pm1b_cnt != 0 {
            outw(a.pm1b_cnt as u16, (a.slp_typb << 10) | (1 << 13));
        }
    }
    let t0 = crate::clock::millis();
    while crate::clock::millis() - t0 < 2000 {
        core::hint::spin_loop();
    }
    Err("the machine did not power off".into())
}

/// 重启。成功时不返回。
pub fn reboot() -> Result<(), String> {
    unsafe {
        if let Some((space, addr, val)) = get().and_then(|a| a.reset) {
            if space == 1 {
                outb(addr as u16, val);
            } else if space == 0 && crate::paging::kernel_translate(addr).is_some() {
                (addr as *mut u8).write_volatile(val);
            }
        }
        // 8042 键盘控制器的复位线
        for _ in 0..100_000 {
            if inb(0x64) & 2 == 0 {
                break;
            }
        }
        outb(0x64, 0xFE);
    }
    let t0 = crate::clock::millis();
    while crate::clock::millis() - t0 < 2000 {
        core::hint::spin_loop();
    }
    Err("the machine did not reset".into())
}
