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

pub struct BootInfo {
    pub cmdline: String,
    pub ram_bytes: u64,
    /// ACPI RSDP 的物理地址（0 表示启动信息里没给，见 `acpi.rs`）
    pub rsdp: u64,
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
        rsdp: 0,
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
                if m.kind == 1 {
                    info.ram_bytes += m.size;
                }
            }
        }
    }
    info
}
