//! ACPI 表：RSDP → RSDT/XSDT → 按签名找表。现在用到 MADT（CPU、LAPIC、IOAPIC、中断重定向），
//! 解析是通用的：[`find`] 按签名返回任意一张表（比如关机要用的 `FACP`/FADT），表头校验和不对的不要。
//!
//! RSDP 的地址从 PVH 启动信息里来（`hvm_start_info.rsdp_paddr`）；没有的话按 ACPI 规范
//! 在 EBDA 头 1 KiB 和 0xE0000~0xFFFFF 里找 `"RSD PTR "`。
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

/// 读一张表的表头并校验（地址要在恒等映射的前 1 GiB 里，校验和要对）。
pub fn header(addr: u64) -> Option<SdtHeader> {
    if addr == 0 || addr >= (1 << 30) {
        return None;
    }
    let h = unsafe { core::ptr::read_unaligned(addr as *const SdtHeader) };
    let len = h.length as usize;
    if len < core::mem::size_of::<SdtHeader>() || len > (1 << 20) {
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
