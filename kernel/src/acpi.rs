//! ACPI 表：RSDP → RSDT/XSDT → 按签名找表。用到两张：MADT（CPU、LAPIC、IOAPIC、中断重定向，
//! 见 [`madt`]）和 FADT（关机和重启，见下面“电源管理”）。解析是通用的：[`find`] 按签名返回任意一张表，
//! 表头校验和不对的不要。
//!
//! RSDP 的地址从 PVH 启动信息里来（`hvm_start_info.rsdp_paddr`）；没有的话按 ACPI 规范
//! 在 EBDA 头 1 KiB 和 0xE0000~0xFFFFF 里找 `"RSD PTR "`。
//!
//! 电源管理只做关机（S5）和重启需要的最小解析：
//! - FADT（`FACP`）：PM1a/PM1b 控制寄存器、SMI 命令端口和 ACPI_ENABLE 值、复位寄存器；
//! - DSDT 的 AML 里找 `\_S5_` 对象：`Name(_S5_, Package(){ SLP_TYPa, SLP_TYPb, … })`，取前两个整数；
//! - 关机：没开 ACPI 模式就先往 SMI 命令端口写 ACPI_ENABLE，然后往 PM1 控制寄存器写 `SLP_TYP << 10 | SLP_EN`；
//! - 重启：FADT 的复位寄存器（QEMU q35 是 I/O 端口 0xCF9 写 6），不行就用 8042 键盘控制器的复位线。
//!
//! QEMU 收到 S5 就退出（退出码 0）；带 `-no-reboot` 时重启也让 QEMU 退出。
use alloc::string::String;
use alloc::vec::Vec;

/// 所有 ACPI 表共有的表头。
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SdtHeader {
    pub signature: [u8; 4],
    pub length: u32,
    pub revision: u8,
    pub checksum: u8,
    pub oem_id: [u8; 6],
    pub oem_table_id: [u8; 8],
    pub oem_revision: u32,
    pub creator_id: u32,
    pub creator_revision: u32,
}

#[repr(C, packed)]
struct Rsdp {
    signature: [u8; 8],
    checksum: u8,
    oem_id: [u8; 6],
    revision: u8,
    rsdt: u32,
    // ACPI 2.0+
    length: u32,
    xsdt: u64,
    ext_checksum: u8,
    _r: [u8; 3],
}

static mut ROOT: Option<(u64, bool)> = None;
/// RSDP 的地址和版本（启动日志用）
static mut RSDP: (u64, u8) = (0, 0);

/// 启动早期（单核）调用一次：`rsdp` 是 PVH 给的地址，0 表示没给。返回是否找到了 ACPI。
pub fn init(rsdp: u64) -> bool {
    let p = if rsdp != 0 { Some(rsdp) } else { scan_rsdp() };
    let Some(p) = p.filter(|&p| p < (1 << 30)) else {
        return false;
    };
    unsafe {
        let r = &*(p as *const Rsdp);
        if &r.signature != b"RSD PTR " || sum(p as *const u8, 20) != 0 {
            return false;
        }
        let root = if r.revision >= 2 && r.xsdt != 0 {
            (r.xsdt, true)
        } else {
            (r.rsdt as u64, false)
        };
        *core::ptr::addr_of_mut!(ROOT) = Some(root);
        *core::ptr::addr_of_mut!(RSDP) = (p, r.revision);
    }
    true
}

fn sum(p: *const u8, len: usize) -> u8 {
    (0..len).fold(0u8, |s, i| s.wrapping_add(unsafe { *p.add(i) }))
}

fn scan_rsdp() -> Option<u64> {
    let ebda = unsafe { (*(0x40e as *const u16) as u64) << 4 };
    let ranges = [(ebda, ebda + 1024), (0xe0000, 0x100000)];
    for (a, b) in ranges {
        if a == 0 {
            continue;
        }
        let mut p = a & !15;
        while p + 20 <= b {
            if unsafe { &*(p as *const [u8; 8]) } == b"RSD PTR " && sum(p as *const u8, 20) == 0 {
                return Some(p);
            }
            p += 16;
        }
    }
    None
}

/// 根表（RSDT/XSDT）里列出的所有表的物理地址。
pub fn tables() -> Vec<u64> {
    let mut out = Vec::new();
    let Some((root, x)) = (unsafe { *core::ptr::addr_of!(ROOT) }) else {
        return out;
    };
    let Some(h) = header(root) else { return out };
    let n = (h.length as usize - core::mem::size_of::<SdtHeader>()) / if x { 8 } else { 4 };
    let base = root as usize + core::mem::size_of::<SdtHeader>();
    for i in 0..n {
        let a = unsafe {
            if x {
                core::ptr::read_unaligned((base + i * 8) as *const u64)
            } else {
                core::ptr::read_unaligned((base + i * 4) as *const u32) as u64
            }
        };
        out.push(a);
    }
    out
}

/// 读一张表的表头并校验（地址要在内核的恒等映射里，校验和要对）。
pub fn header(addr: u64) -> Option<SdtHeader> {
    if !ok(addr, core::mem::size_of::<SdtHeader>() as u64) {
        return None;
    }
    let h = unsafe { core::ptr::read_unaligned(addr as *const SdtHeader) };
    let len = h.length as usize;
    if len < core::mem::size_of::<SdtHeader>() || len > (1 << 20) || !ok(addr, len as u64) {
        return None;
    }
    (sum(addr as *const u8, len) == 0).then_some(h)
}

/// 按签名找表（比如 `b"APIC"` 是 MADT、`b"FACP"` 是 FADT），返回 (表的物理地址, 表头)。
pub fn find(sig: &[u8; 4]) -> Option<(u64, SdtHeader)> {
    tables()
        .into_iter()
        .filter_map(|a| Some((a, header(a)?)))
        .find(|(_, h)| &h.signature == sig)
}

/// MADT 里的中断控制器信息。
#[derive(Debug, Default, Clone)]
pub struct Madt {
    pub lapic_addr: u64,
    /// 启用了的处理器的 APIC ID（第一个是启动处理器之外按表的顺序；BSP 也在里面）
    pub cpus: Vec<u32>,
    /// (IOAPIC ID, MMIO 地址, 起始 GSI)
    pub ioapics: Vec<(u8, u64, u32)>,
    /// ISA 中断重定向：(ISA IRQ, GSI, 标志：低 2 位极性、2~3 位触发方式)
    pub overrides: Vec<(u8, u32, u16)>,
    /// 有 8259 双片 PIC（PCAT_COMPAT），用 APIC 前要把它屏蔽掉
    pub pcat: bool,
}

impl Madt {
    /// ISA IRQ 对应的 GSI 和是否低电平/电平触发。没有重定向时是恒等的、高电平边沿触发。
    pub fn isa_irq(&self, irq: u8) -> (u32, bool, bool) {
        match self.overrides.iter().find(|o| o.0 == irq) {
            Some(&(_, gsi, flags)) => (gsi, flags & 3 == 3, (flags >> 2) & 3 == 3),
            None => (irq as u32, false, false),
        }
    }
}

pub fn madt() -> Option<Madt> {
    let (addr, h) = find(b"APIC")?;
    let mut m = Madt {
        lapic_addr: unsafe { core::ptr::read_unaligned((addr + 36) as *const u32) } as u64,
        pcat: unsafe { core::ptr::read_unaligned((addr + 40) as *const u32) } & 1 != 0,
        ..Madt::default()
    };
    let end = addr + h.length as u64;
    let mut p = addr + 44;
    while p + 2 <= end {
        let (kind, len) = unsafe { (*(p as *const u8), *((p + 1) as *const u8) as u64) };
        if len < 2 || p + len > end {
            break;
        }
        let b = |o: u64| unsafe { *((p + o) as *const u8) };
        let d = |o: u64| unsafe { core::ptr::read_unaligned((p + o) as *const u32) };
        let w = |o: u64| unsafe { core::ptr::read_unaligned((p + o) as *const u16) };
        match kind {
            // 处理器本地 APIC：标志位 0 启用、位 1 可以上线
            0 if d(4) & 3 != 0 => m.cpus.push(b(3) as u32),
            1 => m.ioapics.push((b(2), d(4) as u64, d(8))),
            2 => m.overrides.push((b(3), d(4), w(8))),
            5 => m.lapic_addr = unsafe { core::ptr::read_unaligned((p + 4) as *const u64) },
            // 处理器本地 x2APIC（APIC ID ≥ 255 的处理器）
            9 if d(8) & 3 != 0 => {
                let id = d(4);
                if !m.cpus.contains(&id) {
                    m.cpus.push(id)
                }
            }
            _ => {}
        }
        p += len;
    }
    Some(m)
}

// ------------------------------------------------------------------ 电源管理

/// 物理地址能不能直接访问（恒等映射覆盖了 4 GiB 以下和全部内存）
fn ok(p: u64, len: u64) -> bool {
    p != 0
        && crate::paging::kernel_translate(p).is_some()
        && crate::paging::kernel_translate(p + len - 1).is_some()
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

/// 关机和重启要用的 FADT / DSDT 里的东西。
#[derive(Clone, Copy, Debug, Default)]
pub struct Power {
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

static mut POWER: Option<Power> = None;

pub fn power() -> Option<Power> {
    unsafe { *core::ptr::addr_of!(POWER) }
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

/// 在 [`init`] 之后调用：找 FADT 和 DSDT 里的 `_S5_`，记下关机和重启要用的寄存器。
pub fn init_power() -> Option<Power> {
    let (fadt, h) = find(b"FACP")?;
    let flen = h.length as u64;
    let (rsdp, revision) = unsafe { *core::ptr::addr_of!(RSDP) };
    let mut a = Power {
        rsdp,
        revision,
        tables: tables().len() as u32,
        ..Power::default()
    };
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
    unsafe { *core::ptr::addr_of_mut!(POWER) = Some(a) };
    Some(a)
}

/// 关机（S5）。成功时不返回。
pub fn power_off() -> Result<(), String> {
    use crate::io::outb;
    use crate::pci::{inw, outw};
    let a = power().ok_or("no ACPI FADT on this machine")?;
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
    use crate::io::{inb, outb};
    unsafe {
        if let Some((space, addr, val)) = power().and_then(|a| a.reset) {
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
