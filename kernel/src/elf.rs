//! ELF64 装载器：静态链接的 x86_64 程序（`ET_EXEC`，或者静态 PIE `ET_DYN`）装进一个用户地址空间。
//!
//! - `ET_DYN`（Rust 的 x86_64-unknown-none 默认产出静态 PIE）装到 [`LOAD_BASE`]，
//!   处理 `R_X86_64_RELATIVE`（DT_RELA）和 DT_RELR 重定位；别的重定位类型说明它不是静态程序，拒绝；
//! - `ET_EXEC` 的所有段必须落在用户地址范围里（`[64 KiB, 128 TiB)`，整个低半区归用户，见 paging.rs），
//!   链接在 0x400000 这种传统地址上的程序照常装；
//! - [`load`]（内核自己的用户程序）拒绝有 `PT_INTERP`（动态链接）的；[`load_linux`] 报出解释器的路径，
//!   由 linux.rs 再装 ld.so；段同时可写又可执行的拒绝（W^X）；
//! - 段的页按 PF_W / PF_X 设权限，文件里的内容复制进去，`.bss` 部分保持清零。
use crate::paging::{AddressSpace, MapErr, NX, USER_BASE, USER_TOP, W};
use alloc::format;
use alloc::string::String;

/// 静态 PIE 的装载基址（512 GiB 往上 4 MiB，离传统非 PIE 程序的 0x400000 和它的 brk 远远的）
pub const LOAD_BASE: u64 = 0x0000_0080_0040_0000;
/// 映像最大 64 MiB
const MAX_IMAGE: u64 = 64 << 20;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const DT_NULL: u64 = 0;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;
const DT_RELRSZ: u64 = 35;
const DT_RELR: u64 = 36;
const R_X86_64_RELATIVE: u32 = 8;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

#[derive(Clone, Copy)]
struct Phdr {
    kind: u32,
    flags: u32,
    off: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

/// 线程局部存储的模板（`PT_TLS`）：初始内容在映像里 `vaddr` 起的 `filesz` 字节，整块 `memsz` 字节
///（后面的是 `.tbss`，清零），按 `align` 对齐。每个线程一份（x86_64 的 variant II：TLS 块在线程指针
/// 下面，线程指针指着的第一个字是它自己），见 process.rs 的 `Process::new_tls`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tls {
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

pub struct Loaded {
    pub entry: u64,
    pub tls: Option<Tls>,
    /// 可写的段（按页对齐的 [起点, 终点)）：fork 以后写时复制的页只有落在这里（或者堆、栈）才复制成可写的
    pub writable: alloc::vec::Vec<(u64, u64)>,
}

/// 写用户内存（经页表查物理页，恒等映射访问）；装载和重定位时用，忽略页的只读属性。
pub fn poke(asp: &AddressSpace, va: u64, data: &[u8]) -> Result<(), String> {
    let mut done = 0;
    while done < data.len() {
        let a = va + done as u64;
        let (pa, _) = asp
            .translate(a)
            .ok_or_else(|| format!("address {a:#x} is not mapped"))?;
        let n = (4096 - (a % 4096) as usize).min(data.len() - done);
        unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), pa as *mut u8, n) };
        done += n;
    }
    Ok(())
}

fn peek_u64(asp: &AddressSpace, va: u64) -> Result<u64, String> {
    let mut b = [0u8; 8];
    for (i, x) in b.iter_mut().enumerate() {
        let a = va + i as u64;
        let (pa, _) = asp
            .translate(a)
            .ok_or_else(|| format!("address {a:#x} is not mapped"))?;
        *x = unsafe { (pa as *const u8).read() };
    }
    Ok(u64::from_le_bytes(b))
}

/// 校验并装载（用掉的页记在地址空间的 `pages` 里，内存上限由调用方检查）。
pub fn load(img: &[u8], asp: &mut AddressSpace) -> Result<Loaded, String> {
    if img.len() < 64 || &img[..4] != b"\x7fELF" {
        return Err("not an ELF file".into());
    }
    if img[4] != 2 || img[5] != 1 {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    let etype = u16_at(img, 16).unwrap_or(0);
    let machine = u16_at(img, 18).unwrap_or(0);
    if machine != 62 {
        return Err(format!("ELF machine {machine} is not x86_64"));
    }
    let base = match etype {
        2 => 0,
        3 => LOAD_BASE,
        t => return Err(format!("ELF type {t} is not an executable")),
    };
    let entry = u64_at(img, 24).ok_or("truncated ELF header")?;
    let phoff = u64_at(img, 32).ok_or("truncated ELF header")? as usize;
    let phentsize = u16_at(img, 54).unwrap_or(0) as usize;
    let phnum = u16_at(img, 56).unwrap_or(0) as usize;
    if phentsize < 56 || phnum == 0 || phnum > 64 {
        return Err("bad program header table".into());
    }
    let mut ph = alloc::vec::Vec::new();
    for i in 0..phnum {
        let o = phoff + i * phentsize;
        let p = Phdr {
            kind: u32_at(img, o).ok_or("truncated program header")?,
            flags: u32_at(img, o + 4).ok_or("truncated program header")?,
            off: u64_at(img, o + 8).ok_or("truncated program header")?,
            vaddr: u64_at(img, o + 16).ok_or("truncated program header")?,
            filesz: u64_at(img, o + 32).ok_or("truncated program header")?,
            memsz: u64_at(img, o + 40).ok_or("truncated program header")?,
            align: u64_at(img, o + 48).ok_or("truncated program header")?,
        };
        if p.kind == PT_INTERP {
            return Err("dynamically linked programs are not supported (link statically)".into());
        }
        ph.push(p);
    }
    let mut end = 0;
    let mut writable = alloc::vec::Vec::new();
    for p in ph.iter().filter(|p| p.kind == PT_LOAD) {
        if p.flags & PF_W != 0 && p.flags & PF_X != 0 {
            return Err("a segment is both writable and executable (W^X)".into());
        }
        let s = base
            .checked_add(p.vaddr)
            .ok_or("segment address overflows")?;
        let e = s.checked_add(p.memsz).ok_or("segment size overflows")?;
        if p.filesz > p.memsz || p.off.saturating_add(p.filesz) > img.len() as u64 {
            return Err("segment extends past the end of the file".into());
        }
        if s < USER_BASE || e > USER_TOP {
            return Err(format!(
                "segment at {s:#x} is outside user space ({USER_BASE:#x}..{USER_TOP:#x})"
            ));
        }
        if p.memsz > MAX_IMAGE {
            return Err("program image is too large".into());
        }
        let flags =
            if p.flags & PF_W != 0 { W } else { 0 } | if p.flags & PF_X != 0 { 0 } else { NX };
        if p.flags & PF_W != 0 {
            writable.push((s & !4095, e.div_ceil(4096) * 4096));
        }
        let mut va = s & !4095;
        while va < e {
            match asp.map_new(va, flags) {
                Ok(_) | Err(MapErr::Exists) => {}
                Err(MapErr::NoMemory) => return Err("out of memory loading the program".into()),
                Err(MapErr::BadAddress) => return Err(format!("bad segment address {va:#x}")),
            }
            va += 4096;
        }
        poke(asp, s, &img[p.off as usize..(p.off + p.filesz) as usize])?;
        end = end.max(e);
    }
    if end == 0 {
        return Err("no loadable segments".into());
    }
    if base != 0 {
        relocate(img, &ph, base, asp)?;
    }
    let mut tls = None;
    if let Some(t) = ph.iter().find(|p| p.kind == PT_TLS) {
        let align = t.align.max(1);
        if !align.is_power_of_two() || align > 4096 || t.filesz > t.memsz || t.memsz > 1 << 20 {
            return Err("bad PT_TLS segment".into());
        }
        let va = base
            .checked_add(t.vaddr)
            .ok_or("PT_TLS address overflows")?;
        // 初始内容必须在已经装好的段里（映像里）
        if t.filesz > 0 && asp.translate(va).is_none() {
            return Err("PT_TLS is not inside a loaded segment".into());
        }
        tls = Some(Tls {
            vaddr: va,
            filesz: t.filesz,
            memsz: t.memsz,
            align,
        });
    }
    Ok(Loaded {
        entry: base + entry,
        tls,
        writable,
    })
}

/// 静态 PIE 的重定位：只有 RELATIVE（位置无关的地址常量）。
fn relocate(img: &[u8], ph: &[Phdr], base: u64, asp: &mut AddressSpace) -> Result<(), String> {
    let Some(dynp) = ph.iter().find(|p| p.kind == PT_DYNAMIC) else {
        return Ok(());
    };
    let (mut rela, mut relasz, mut relaent, mut relr, mut relrsz) = (0, 0, 24, 0, 0);
    let mut o = dynp.off as usize;
    let end = (dynp.off + dynp.filesz) as usize;
    while o + 16 <= end {
        let tag = u64_at(img, o).ok_or("truncated dynamic section")?;
        let val = u64_at(img, o + 8).ok_or("truncated dynamic section")?;
        match tag {
            DT_NULL => break,
            DT_RELA => rela = val,
            DT_RELASZ => relasz = val,
            DT_RELAENT => relaent = val,
            DT_RELR => relr = val,
            DT_RELRSZ => relrsz = val,
            _ => {}
        }
        o += 16;
    }
    if relaent < 24 {
        return Err("bad DT_RELAENT".into());
    }
    // 重定位表本身在映像里：按虚拟地址从已经装好的内存里读
    let mut i = 0;
    while i + relaent <= relasz {
        let at = base + rela + i;
        let off = peek_u64(asp, at)?;
        let info = peek_u64(asp, at + 8)?;
        let addend = peek_u64(asp, at + 16)?;
        if info as u32 != R_X86_64_RELATIVE {
            return Err(format!(
                "relocation type {} is not supported (only static programs)",
                info as u32
            ));
        }
        poke(asp, base + off, &base.wrapping_add(addend).to_le_bytes())?;
        i += relaent;
    }
    // RELR：偶数项是地址，奇数项是后面 63 个字的位图
    let mut i = 0;
    let mut next = 0u64;
    while i + 8 <= relrsz {
        let e = peek_u64(asp, base + relr + i)?;
        if e & 1 == 0 {
            let a = base + e;
            let v = peek_u64(asp, a)?;
            poke(asp, a, &v.wrapping_add(base).to_le_bytes())?;
            next = a + 8;
        } else {
            for bit in 1..64 {
                if e >> bit & 1 != 0 {
                    let a = next + (bit - 1) * 8;
                    let v = peek_u64(asp, a)?;
                    poke(asp, a, &v.wrapping_add(base).to_le_bytes())?;
                }
            }
            next += 63 * 8;
        }
        i += 8;
    }
    Ok(())
}

// ------------------------------------------------------------------ Linux 程序（OCI 镜像里的，linux.rs 用）

const PT_PHDR: u32 = 6;
const PF_R: u32 = 4;

/// 装好的 Linux 程序：入口、程序头的位置（auxv 的 AT_PHDR 等）、段（记成 VMA）、brk 的起点
pub struct LinuxImage {
    pub entry: u64,
    pub phdr: u64,
    pub phnum: u64,
    pub phent: u64,
    pub base: u64,
    /// (起点, 终点, PROT_* 位)，按页对齐
    pub segs: alloc::vec::Vec<(u64, u64, u32)>,
    pub brk: u64,
    /// 动态链接的程序要的解释器（`PT_INTERP`，比如 `/lib64/ld-linux-x86-64.so.2`）
    pub interp: Option<String>,
}

/// 装 Linux 的程序（ET_EXEC，或者 ET_DYN：PIE 程序和共享库，装在 `dyn_base`）。和 [`load`] 不同，
/// 这里**不做重定位**：静态 PIE 自己的启动代码（glibc 的 `_dl_relocate_static_pie`、musl 的 rcrt1）会做，
/// 动态链接的程序由它的解释器（`PT_INTERP` 给的 ld.so，调用方另外装上）做，和 Linux 内核一样。
pub fn load_linux(img: &[u8], asp: &mut AddressSpace, dyn_base: u64) -> Result<LinuxImage, String> {
    if img.len() < 64 || &img[..4] != b"\x7fELF" {
        return Err("not an ELF file".into());
    }
    if img[4] != 2 || img[5] != 1 {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    let etype = u16_at(img, 16).unwrap_or(0);
    let machine = u16_at(img, 18).unwrap_or(0);
    if machine != 62 {
        return Err(format!("ELF machine {machine} is not x86_64"));
    }
    let base = match etype {
        2 => 0,
        3 => dyn_base,
        t => return Err(format!("ELF type {t} is not an executable")),
    };
    let entry = u64_at(img, 24).ok_or("truncated ELF header")?;
    let phoff = u64_at(img, 32).ok_or("truncated ELF header")?;
    let phentsize = u16_at(img, 54).unwrap_or(0) as usize;
    let phnum = u16_at(img, 56).unwrap_or(0) as usize;
    if phentsize < 56 || phnum == 0 || phnum > 64 {
        return Err("bad program header table".into());
    }
    let mut ph = alloc::vec::Vec::new();
    for i in 0..phnum {
        let o = phoff as usize + i * phentsize;
        let p = Phdr {
            kind: u32_at(img, o).ok_or("truncated program header")?,
            flags: u32_at(img, o + 4).ok_or("truncated program header")?,
            off: u64_at(img, o + 8).ok_or("truncated program header")?,
            vaddr: u64_at(img, o + 16).ok_or("truncated program header")?,
            filesz: u64_at(img, o + 32).ok_or("truncated program header")?,
            memsz: u64_at(img, o + 40).ok_or("truncated program header")?,
            align: u64_at(img, o + 48).ok_or("truncated program header")?,
        };
        ph.push(p);
    }
    let mut interp = None;
    for p in ph.iter().filter(|p| p.kind == PT_INTERP) {
        let end = (p.off + p.filesz).min(img.len() as u64) as usize;
        let s = core::str::from_utf8(img.get(p.off as usize..end).unwrap_or(&[]))
            .map_err(|_| "PT_INTERP is not a path")?
            .trim_end_matches('\0');
        if s.is_empty() || s.len() > 4096 {
            return Err("bad PT_INTERP".into());
        }
        interp = Some(String::from(s));
    }
    let mut end = 0;
    let mut segs = alloc::vec::Vec::new();
    let mut phdr = 0;
    for p in &ph {
        if p.kind == PT_PHDR {
            phdr = base + p.vaddr;
        }
    }
    for p in ph.iter().filter(|p| p.kind == PT_LOAD) {
        if p.flags & PF_W != 0 && p.flags & PF_X != 0 {
            return Err("a segment is both writable and executable (W^X)".into());
        }
        let s = base
            .checked_add(p.vaddr)
            .ok_or("segment address overflows")?;
        let e = s.checked_add(p.memsz).ok_or("segment size overflows")?;
        if p.filesz > p.memsz || p.off.saturating_add(p.filesz) > img.len() as u64 {
            return Err("segment extends past the end of the file".into());
        }
        if s < USER_BASE || e > USER_TOP {
            return Err(format!(
                "segment at {s:#x} is outside user space ({USER_BASE:#x}..{USER_TOP:#x})"
            ));
        }
        if p.memsz > MAX_IMAGE {
            return Err("program image is too large".into());
        }
        let flags =
            if p.flags & PF_W != 0 { W } else { 0 } | if p.flags & PF_X != 0 { 0 } else { NX };
        let mut va = s & !4095;
        while va < e {
            match asp.map_new(va, flags) {
                Ok(_) => {}
                // 两个段共用一页（比如 .text 的尾巴和 .rodata 的头）：权限取并集
                Err(MapErr::Exists) => {
                    if let Some((_, f)) = asp.translate(va) {
                        let w = (f | flags) & W;
                        let nx = f & flags & NX;
                        asp.set_flags(va, w | nx);
                    }
                }
                Err(MapErr::NoMemory) => return Err("out of memory loading the program".into()),
                Err(MapErr::BadAddress) => return Err(format!("bad segment address {va:#x}")),
            }
            va += 4096;
        }
        poke(asp, s, &img[p.off as usize..(p.off + p.filesz) as usize])?;
        // 程序头在第一个包含文件偏移 phoff 的段里（没有 PT_PHDR 时）
        if phdr == 0 && p.off <= phoff && phoff < p.off + p.filesz {
            phdr = s + (phoff - p.off);
        }
        let prot = if p.flags & PF_R != 0 { 1 } else { 0 }
            | if p.flags & PF_W != 0 { 2 } else { 0 }
            | if p.flags & PF_X != 0 { 4 } else { 0 };
        segs.push((s & !4095, e.div_ceil(4096) * 4096, prot));
        end = end.max(e);
    }
    if end == 0 {
        return Err("no loadable segments".into());
    }
    Ok(LinuxImage {
        entry: base + entry,
        phdr,
        phnum: phnum as u64,
        phent: phentsize as u64,
        base,
        segs,
        brk: end.div_ceil(4096) * 4096,
        interp,
    })
}
