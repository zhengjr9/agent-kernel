//! 解析 PVH `hvm_start_info`：内核命令行和物理内存表。
use alloc::string::String;

#[repr(C)]
struct StartInfo {
    magic: u32,
    version: u32,
    flags: u32,
    nr_modules: u32,
    modlist_paddr: u64,
    cmdline_paddr: u64,
    rsdp_paddr: u64,
    memmap_paddr: u64,
    memmap_entries: u32,
    reserved: u32,
}

#[repr(C)]
struct MemEntry {
    addr: u64,
    size: u64,
    kind: u32,
    reserved: u32,
}

const MAGIC: u32 = 0x336e_c578;

/// PVH 内存表里的一项（类型 1 是可用内存，2 保留，3 ACPI 可回收，4 ACPI NVS）。
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub addr: u64,
    pub size: u64,
    pub kind: u32,
}

pub struct BootInfo {
    pub cmdline: String,
    /// 可用内存（类型 1）的总字节数
    pub ram_bytes: u64,
    /// 完整的内存表（按地址排序）
    pub regions: alloc::vec::Vec<Region>,
    /// ACPI RSDP 的物理地址（0 表示启动方没给）
    pub rsdp: u64,
    /// `hvm_start_info` 本身的物理地址（帧分配器要避开它所在的页）
    pub start_info: u64,
    /// 启动方给的模块（QEMU 的 `-initrd`）：(物理地址, 字节数)；帧分配器要避开
    pub modules: alloc::vec::Vec<(u64, u64)>,
}

impl BootInfo {
    /// 取命令行参数 `key=value`。
    pub fn arg(&self, key: &str) -> Option<&str> {
        self.cmdline
            .split_whitespace()
            .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
    }
}

pub fn parse(paddr: u64) -> BootInfo {
    let mut info = BootInfo {
        cmdline: String::new(),
        ram_bytes: 0,
        regions: alloc::vec::Vec::new(),
        rsdp: 0,
        start_info: paddr,
        modules: alloc::vec::Vec::new(),
    };
    if paddr == 0 || paddr >= (1 << 30) {
        return info;
    }
    unsafe {
        let si = &*(paddr as *const StartInfo);
        if si.magic != MAGIC {
            return info;
        }
        info.rsdp = si.rsdp_paddr;
        // 模块表：每项 (paddr, size, cmdline_paddr, reserved)，各 8 字节
        if si.nr_modules > 0 && si.modlist_paddr != 0 && si.modlist_paddr < (1 << 30) {
            let m = si.modlist_paddr as *const u64;
            for i in 0..si.nr_modules.min(8) as usize {
                let (pa, size) = (*m.add(i * 4), *m.add(i * 4 + 1));
                if size > 0 {
                    info.modules.push((pa, size));
                }
            }
        }
        if si.cmdline_paddr != 0 && si.cmdline_paddr < (1 << 30) {
            let mut p = si.cmdline_paddr as *const u8;
            while *p != 0 && info.cmdline.len() < 1024 {
                info.cmdline.push(*p as char);
                p = p.add(1);
            }
        }
        if si.version >= 1 && si.memmap_paddr != 0 && si.memmap_paddr < (1 << 30) {
            let e = si.memmap_paddr as *const MemEntry;
            for i in 0..si.memmap_entries.min(128) as usize {
                let m = &*e.add(i);
                if m.size == 0 {
                    continue;
                }
                if m.kind == 1 {
                    info.ram_bytes += m.size;
                }
                info.regions.push(Region {
                    addr: m.addr,
                    size: m.size,
                    kind: m.kind,
                });
            }
            info.regions.sort_by_key(|r| r.addr);
        }
    }
    info
}
