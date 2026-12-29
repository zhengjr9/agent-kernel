//! 内核自己的四级页表，以及用户进程的地址空间。
//!
//! 内核地址空间（内核的 CR3）：
//! - PML4 第 0 项：物理内存恒等映射（虚拟地址 = 物理地址）：`[0, 4 GiB)` 全部映射（内存表里不是可用内存的
//!   2 MiB 块按不可缓存映射，留给 LAPIC / IOAPIC / PCI BAR 之类的 MMIO），4 GiB 以上只映射可用内存；
//!   448 GiB 起是 kstack.rs 的内核栈区。内核的代码、数据、堆、帧分配器给的页都按这个地址访问；
//! - PML4 第 256 项（[`ALIAS`] = `0xFFFF_8000_0000_0000` 起）：和第 0 项指向同一张 PDPT，
//!   于是整个低 512 GiB 在高半区又有一份**别名**（地址 = 低地址 | ALIAS），表是共用的，
//!   低处补的映射（4 GiB 以上的内存、MMIO、内核栈）别名里自动就有；
//! - `[0, 64 MiB)` 用 4 KiB 页，按段设权限：第 0 页不映射（空指针解引用直接缺页）、`.text` 只读可执行、
//!   `.rodata` 只读不可执行、`.data`/`.bss` 和其余内存可写不可执行（W^X），各个栈下面的保护页不映射；
//!   64 MiB 以上用 2 MiB 大页，可写不可执行；
//! - 页表本身（PML4、第一个 PDPT、前 4 GiB 的 4 个 PD、前 64 MiB 的 32 个 PT）都在内核映像的 .bss 里：
//!   L2 沙箱把内核映像复制成 guest 的模板、guest 直接用同一个 CR3（见 sandbox.rs），
//!   所以 guest 窗口 `[0, 64 MiB)` 里的页表必须落在映像里；4 GiB 以上的 PD 从帧分配器拿，guest 碰不到那里。
//!
//! 用户地址空间：每个进程一张 PML4（从帧分配器拿），**低半区（第 0–255 项）整个归用户**：
//! 用户映射在 `[USER_BASE, USER_TOP)` = `[64 KiB, 128 TiB)`，所有级别的表项带 U 位，链接在 0x400000 的
//! 传统非 PIE 程序也装得下。内核的恒等映射不在用户的页表里；用户页表里只有第 256 项抄内核的别名
//! （不带 U 位）。所以进出内核要换 CR3（和 Linux 的 KPTI 一样）：CPU 在用户的 CR3 下投递异常、中断、
//! SYSCALL 时要读的东西（IDT、GDT、TSS、中转栈和 IST 栈、入口代码、每 CPU 数据）都按别名地址给 CPU，
//! 入口代码在别名地址上执行，第一件事是换上内核的 CR3（见 idt.rs、entry.rs、process.rs），
//! 回用户态时最后一步才换成用户的 CR3、`iretq`。处理系统调用时 CR3 是内核的，用户内存按进程页表
//! 查到物理地址再访问（本来就不直接解引用用户指针）。
//!
//! 内核的映射不再是全局页（G 位）：用户的低地址和内核的恒等映射重叠，全局页留在 TLB 里会让
//! 用户态看到内核的映射；每次换 CR3 都刷掉非全局的 TLB 项（TCG 上换 CR3 本来就整个刷）。
//! 进程销毁时把用户那一半的表和它们映射的页全部还给帧分配器。
use crate::mm::{self, PAGE};
use crate::pvh::Region;
use core::arch::asm;

pub const P: u64 = 1;
pub const W: u64 = 1 << 1;
pub const U: u64 = 1 << 2;
pub const PWT: u64 = 1 << 3;
pub const PCD: u64 = 1 << 4;
pub const PS: u64 = 1 << 7;
pub const G: u64 = 1 << 8;
pub const NX: u64 = 1 << 63;
/// 软件位（CPU 不看的第 9、10 位）：写时复制的页（fork 以后父子共用、都只读，第一次写时复制一份）
pub const COW: u64 = 1 << 9;
/// 软件位：共享映射的页（MAP_SHARED），fork 以后父子仍然共用、可写，不做写时复制
pub const SHR: u64 = 1 << 10;
/// 软件位：这一页是“借来的”——fork 时从父进程那里共用过来、还没写过的页，或者页缓存里的页；
/// 内存上限不算在这个地址空间头上（父进程、页缓存已经算过了），见 [`AddressSpace::charged`]
pub const BORROW: u64 = 1 << 11;
const ADDR: u64 = 0x000F_FFFF_FFFF_F000;

/// 用户地址空间的范围：64 KiB 到 128 TiB（整个低半区；最低的 64 KiB 不映射，和 Linux 的 mmap_min_addr 一样）
pub const USER_BASE: u64 = 0x0000_0000_0001_0000;
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;
/// 内核低 512 GiB（恒等映射 + 内核栈区）的高半区别名：PML4 第 256 项
pub const ALIAS: u64 = 0xFFFF_8000_0000_0000;
const ALIAS_SLOT: usize = 256;

/// 低地址（< 512 GiB）的别名：CPU 在用户的 CR3 下也要访问的东西（IDT、GDT、TSS、入口栈、入口代码、
/// 每 CPU 数据）都用这个地址。
pub const fn alias(a: u64) -> u64 {
    a | ALIAS
}

/// 别名地址 → 低地址（缺页诊断用；不是别名的原样返回）
pub const fn unalias(a: u64) -> u64 {
    if a >= ALIAS && a < ALIAS + (512 << 30) {
        a - ALIAS
    } else {
        a
    }
}

/// 内核 PML4 的物理地址：入口汇编（idt.rs、entry.rs、process.rs）按 RIP 相对地址读它、换上内核的 CR3
#[no_mangle]
pub static mut AK_KERNEL_CR3: u64 = 0;

#[repr(C, align(4096))]
struct Table([u64; 512]);

const LOW_PT: usize = 32; // 64 MiB / 2 MiB
static mut KPML4: Table = Table([0; 512]);
static mut KPDPT: Table = Table([0; 512]);
static mut KPD: [Table; 4] = [const { Table([0; 512]) }; 4];
static mut KPT: [Table; LOW_PT] = [const { Table([0; 512]) }; LOW_PT];

extern "C" {
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_end: u8;
    static boot_stack_guard: u8;
    static ist_df_guard: u8;
    static ist_pf_guard: u8;
    static trap_stack_guard: u8;
}

fn sym(p: *const u8) -> u64 {
    p as u64
}

/// 各个内核栈下面的保护页（不映射）：启动栈、双重错误 / #DB 的 IST 栈（#DB 用的是 boot.rs 里的
/// ist_pf）、陷入栈，以及 entry.rs 里 NMI / NMI 工作栈 / #MC 的栈。
pub fn guard_pages() -> [u64; 7] {
    let e = crate::entry::bsp_guard_pages();
    [
        sym(core::ptr::addr_of!(boot_stack_guard)),
        sym(core::ptr::addr_of!(ist_df_guard)),
        sym(core::ptr::addr_of!(ist_pf_guard)),
        sym(core::ptr::addr_of!(trap_stack_guard)),
        e[0],
        e[1],
        e[2],
    ]
}

/// 一个地址是不是落在内核栈的保护页里（缺页处理据此报“内核栈溢出”）。
pub fn in_guard(va: u64) -> Option<&'static str> {
    let e = crate::entry::BSP_GUARD_NAMES;
    let names = [
        "boot stack",
        "double-fault stack",
        "debug stack",
        "trap stack",
        e[0],
        e[1],
        e[2],
    ];
    guard_pages()
        .iter()
        .zip(names)
        .find(|(g, _)| va >= **g && va < **g + PAGE)
        .map(|(_, n)| n)
}

static mut NX_OK: bool = false;

fn nx() -> u64 {
    if unsafe { NX_OK } {
        NX
    } else {
        0
    }
}
/// 内核映射不用全局页（见文件开头：用户的低地址和恒等映射重叠，换 CR3 时必须刷掉）
fn global() -> u64 {
    0
}

fn cpuid(leaf: u32, sub: u32) -> (u32, u32, u32, u32) {
    let r = core::arch::x86_64::__cpuid_count(leaf, sub);
    (r.eax, r.ebx, r.ecx, r.edx)
}

/// 页表的物理地址 → 表（恒等映射下就是同一个地址）。
unsafe fn table(pa: u64) -> &'static mut [u64; 512] {
    &mut *(pa as *mut [u64; 512])
}

fn is_ram(regions: &[Region], s: u64, e: u64) -> bool {
    regions
        .iter()
        .any(|r| r.kind == 1 && r.addr <= s && r.addr + r.size >= e)
}

/// 建内核页表并切换过去；同时打开 NX（EFER.NXE）、写保护（CR0.WP）、
/// SMEP（内核不执行用户页）和 SSE（用户程序可能用到，CR4.OSFXSR）。
pub fn init(regions: &[Region]) {
    unsafe {
        let (_, _, _, edx81) = cpuid(0x8000_0001, 0);
        NX_OK = edx81 & (1 << 20) != 0;
        if NX_OK {
            crate::io::wrmsr(0xC000_0080, crate::io::rdmsr(0xC000_0080) | (1 << 11));
        }
        let pml4 = &mut *core::ptr::addr_of_mut!(KPML4);
        let pdpt = &mut *core::ptr::addr_of_mut!(KPDPT);
        let pds = &mut *core::ptr::addr_of_mut!(KPD);
        let pts = &mut *core::ptr::addr_of_mut!(KPT);
        pml4.0[0] = pdpt.0.as_ptr() as u64 | P | W;
        // 高半区别名：同一张 PDPT
        pml4.0[ALIAS_SLOT] = pdpt.0.as_ptr() as u64 | P | W;
        AK_KERNEL_CR3 = pml4.0.as_ptr() as u64;
        for (i, pd) in pds.iter().enumerate() {
            pdpt.0[i] = pd.0.as_ptr() as u64 | P | W;
        }
        // 前 64 MiB：4 KiB 页，按段设权限
        let text = (
            sym(core::ptr::addr_of!(__text_start)),
            sym(core::ptr::addr_of!(__text_end)),
        );
        let rodata_end = sym(core::ptr::addr_of!(__rodata_end));
        let guards = guard_pages();
        for (j, pt) in pts.iter_mut().enumerate() {
            pds[0].0[j] = pt.0.as_ptr() as u64 | P | W;
            for i in 0..512 {
                let pa = ((j * 512 + i) as u64) * PAGE;
                pt.0[i] = if pa == 0 || guards.contains(&pa) {
                    0
                } else if pa == crate::smp::TRAMPOLINE {
                    // AP 的启动跳板（实模式代码，复制到这一页执行）：可写可执行
                    pa | P | W | global()
                } else if pa >= text.0 && pa < text.1 {
                    pa | P | global()
                } else if pa >= text.1 && pa < rodata_end {
                    pa | P | global() | nx()
                } else {
                    pa | P | W | global() | nx()
                };
            }
        }
        // 64 MiB – 4 GiB：2 MiB 大页；不是可用内存的块不缓存（MMIO）
        for gi in LOW_PT..(4 * 512) {
            let pa = (gi as u64) << 21;
            let uc = if is_ram(regions, pa, pa + (2 << 20)) {
                0
            } else {
                PCD | PWT
            };
            pds[gi / 512].0[gi % 512] = pa | P | W | PS | global() | nx() | uc;
        }
        // 4 GiB 以上：只映射可用内存
        for r in regions.iter().filter(|r| r.kind == 1) {
            let s = r.addr.max(4 << 30) & !((2 << 20) - 1);
            let e = (r.addr + r.size).min(mm::top());
            let mut pa = s;
            while pa < e {
                map_kernel_2m(pa, 0);
                pa += 2 << 20;
            }
        }
        cpu_init();
    }
}

/// 每个 CPU 都要设的分页和浮点相关的控制位（启动处理器在 [`init`] 里，其余 CPU 上线时调）：
/// EFER.NXE、CR4 的 SMEP / OSFXSR / OSXMMEXCPT、CR0 的 WP / MP（清 EM），然后换上内核页表。
pub fn cpu_init() {
    unsafe {
        if NX_OK {
            crate::io::wrmsr(0xC000_0080, crate::io::rdmsr(0xC000_0080) | (1 << 11));
        }
        let (_, ebx7, _, _) = cpuid(7, 0);
        // 不开 CR4.PGE：内核没有全局页（见文件开头），开着反而让换 CR3 时可能留下旧的全局项
        let mut cr4 = crate::io::read_cr4() & !(1 << 7);
        // SMEP（bit 20）：内核态不能执行用户页
        if ebx7 & (1 << 7) != 0 {
            cr4 |= 1 << 20;
        }
        // OSFXSR + OSXMMEXCPT：用户程序可以用 SSE（内核本身按软浮点编译，不碰 XMM 寄存器）
        cr4 |= (1 << 9) | (1 << 10);
        crate::io::write_cr4(cr4);
        // CR0：WP（内核也不能写只读页）、MP，清掉 EM
        let cr0 = (crate::io::read_cr0() | (1 << 16) | (1 << 1)) & !(1 << 2);
        crate::io::write_cr0(cr0);
        load_kernel_cr3();
        // PCID（CPUID.1:ECX[17]）：内核的 CR3 是 PCID 0，每个用户地址空间一个 PCID（process.rs）；
        // 要在 CR3 的低 12 位是 0 时打开（上面刚装了内核的 CR3）
        let (_, _, ecx1, _) = cpuid(1, 0);
        if ecx1 & (1 << 17) != 0 && !NO_PCID.load(core::sync::atomic::Ordering::Relaxed) {
            crate::io::write_cr4(crate::io::read_cr4() | (1 << 17));
            PCID_ON.store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// 内核 PML4 的物理地址。
pub fn kernel_cr3() -> u64 {
    core::ptr::addr_of!(KPML4) as u64
}

pub fn load_kernel_cr3() {
    unsafe { asm!("mov cr3, {}", in(reg) kernel_cr3(), options(nostack)) };
}

/// 在内核的恒等映射里补一个 2 MiB 块（4 GiB 以上的内存或 MMIO）；中间那一级 PD 从帧分配器拿。
unsafe fn map_kernel_2m(pa: u64, extra: u64) -> bool {
    let pdpt = &mut *core::ptr::addr_of_mut!(KPDPT);
    let i = (pa >> 30) as usize;
    if i >= 512 {
        return false;
    }
    if pdpt.0[i] & P == 0 {
        // 可能还在启动页表上（只映射了前 1 GiB）：页表页从 1 GiB 以下拿
        let Some(t) = mm::alloc_low_zeroed(1 << 30) else {
            return false;
        };
        pdpt.0[i] = t | P | W;
    }
    let pd = table(pdpt.0[i] & ADDR);
    let j = ((pa >> 21) & 511) as usize;
    if pd[j] & P == 0 {
        pd[j] = (pa & !((2 << 20) - 1)) | P | W | PS | global() | nx() | extra;
    }
    true
}

/// 在内核地址空间（PML4 第 0 项，别名第 256 项共用同一张表）里把一个 4 KiB 页 `va` 映射到物理页 `pa`（可写、不可执行）。
/// 中间几级表从帧分配器拿。只给恒等映射以外的专用区间用（kstack.rs 的线程栈区），
/// 那里的映射建好后不再拆，所以不用做 TLB 击落。`va` 已经映射过时返回 false。
pub fn map_kernel_page(va: u64, pa: u64) -> bool {
    if va >> 39 != 0 || va % PAGE != 0 {
        return false;
    }
    unsafe {
        let mut t = core::ptr::addr_of!(KPDPT) as u64;
        for level in (1..3).rev() {
            let idx = ((va >> (12 + 9 * level)) & 511) as usize;
            let e = table(t)[idx];
            if e & P != 0 && e & PS != 0 {
                return false;
            }
            t = if e & P == 0 {
                let Some(n) = mm::alloc_zeroed() else {
                    return false;
                };
                table(t)[idx] = n | P | W;
                n
            } else {
                e & ADDR
            };
        }
        let idx = ((va >> 12) & 511) as usize;
        if table(t)[idx] & P != 0 {
            return false;
        }
        table(t)[idx] = (pa & ADDR) | P | W | global() | nx();
    }
    true
}

/// 让一段物理地址可以按恒等映射访问（4 GiB 以上的 64 位 PCI BAR 用），不缓存。
pub fn map_mmio(pa: u64, len: u64) -> bool {
    if pa + len <= 4 << 30 {
        return true;
    }
    let mut a = pa & !((2 << 20) - 1);
    while a < pa + len {
        if !unsafe { map_kernel_2m(a, PCD | PWT) } {
            return false;
        }
        a += 2 << 20;
    }
    unsafe { asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack)) };
    true
}

/// 查内核页表：虚拟地址 → (物理地址, 表项标志)。自检和缺页诊断用。
pub fn kernel_translate(va: u64) -> Option<(u64, u64)> {
    translate_in(kernel_cr3(), va)
}

fn translate_in(pml4: u64, va: u64) -> Option<(u64, u64)> {
    unsafe {
        let mut t = pml4;
        // 权限取各级表项的交集：每一级都有 U 才是用户页，每一级都有 W 才可写，任何一级有 NX 就不可执行
        let (mut u, mut w, mut x) = (true, true, true);
        for level in (0..4).rev() {
            let idx = ((va >> (12 + 9 * level)) & 511) as usize;
            let e = table(t)[idx];
            if e & P == 0 {
                return None;
            }
            u &= e & U != 0;
            w &= e & W != 0;
            x &= e & NX == 0;
            if level == 0 || (level < 3 && e & PS != 0) {
                let size = 1u64 << (12 + 9 * level);
                let base = e & ADDR & !(size - 1);
                let flags = P
                    | if u { U } else { 0 }
                    | if w { W } else { 0 }
                    | if x { 0 } else { NX }
                    | (e & (G | PCD | PWT));
                return Some((base + (va & (size - 1)), flags));
            }
            t = e & ADDR;
        }
        None
    }
}

// ------------------------------------------------------------------ 用户地址空间

/// 一个进程的地址空间。`Drop` 时释放它所有的页表和映射的页。
pub struct AddressSpace {
    pml4: u64,
    /// 地址空间的编号（不重复）和映射改过几次（拆映射、降权限、写时复制换页）：开了 PCID 时
    /// 进用户态按它们决定这个 CPU 上这个地址空间的 TLB 项还能不能用（process.rs 的 `enter_raw`）
    pub id: u64,
    pub gen: core::sync::atomic::AtomicU64,
    /// 用户映射了多少页（内存上限按它算）
    pub pages: u64,
    /// 页表占了多少页（也算进内存上限）
    pub tables: u64,
    /// 带 [`BORROW`] 的页数（映射着、但不算在这个地址空间头上）
    pub borrowed: u64,
}

static NEXT_AS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// 开了 PCID（CR4.PCIDE）：进出内核换 CR3 时用户的 TLB 项按 PCID 留着，不每次都刷掉
static PCID_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// 内核命令行 `pcid=off`：不用 PCID（排查用）
pub static NO_PCID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn pcid_on() -> bool {
    PCID_ON.load(core::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, PartialEq)]
pub enum MapErr {
    NoMemory,
    BadAddress,
    Exists,
}

impl AddressSpace {
    pub fn new() -> Option<AddressSpace> {
        let pml4 = mm::alloc_zeroed()?;
        unsafe {
            // 只抄内核的别名（不带 U 位）：入口代码、IDT/GDT/TSS、入口栈在用户的 CR3 下也要在
            table(pml4)[ALIAS_SLOT] = (*core::ptr::addr_of!(KPML4)).0[ALIAS_SLOT];
        }
        Some(AddressSpace {
            pml4,
            id: NEXT_AS.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            gen: core::sync::atomic::AtomicU64::new(0),
            pages: 0,
            tables: 1,
            borrowed: 0,
        })
    }

    pub fn cr3(&self) -> u64 {
        self.pml4
    }

    /// 映射改了（拆映射、降权限、换页）：这个地址空间在各个 CPU 上缓存的 TLB 项都不能再用了
    pub fn changed(&self) {
        self.gen.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    }

    /// 把物理页 `pa` 映射到用户地址 `va`（页对齐）；`flags` 取 W / NX。
    /// 成功后这一页归地址空间所有（销毁时释放）。
    pub fn map(&mut self, va: u64, pa: u64, flags: u64) -> Result<(), MapErr> {
        if va % PAGE != 0 || !(USER_BASE..USER_TOP).contains(&va) {
            return Err(MapErr::BadAddress);
        }
        unsafe {
            let mut t = self.pml4;
            for level in (1..4).rev() {
                let idx = ((va >> (12 + 9 * level)) & 511) as usize;
                let e = table(t)[idx];
                t = if e & P == 0 {
                    let n = mm::alloc_zeroed().ok_or(MapErr::NoMemory)?;
                    self.tables += 1;
                    table(t)[idx] = n | P | W | U;
                    n
                } else {
                    e & ADDR
                };
            }
            let idx = ((va >> 12) & 511) as usize;
            if table(t)[idx] & P != 0 {
                return Err(MapErr::Exists);
            }
            table(t)[idx] = pa | P | U | (flags & (W | nx()));
        }
        self.pages += 1;
        Ok(())
    }

    /// 分配一页清零的内存映射到 `va`。
    pub fn map_new(&mut self, va: u64, flags: u64) -> Result<u64, MapErr> {
        let pa = mm::alloc_zeroed().ok_or(MapErr::NoMemory)?;
        if let Err(e) = self.map(va, pa, flags) {
            mm::free(pa);
            return Err(e);
        }
        Ok(pa)
    }

    /// 用户地址 → (物理地址, 标志)；只认带 U 位的用户映射。
    pub fn translate(&self, va: u64) -> Option<(u64, u64)> {
        if !(USER_BASE..USER_TOP).contains(&va) {
            return None;
        }
        translate_in(self.pml4, va).filter(|(_, f)| f & U != 0)
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        unsafe {
            // 只释放用户那一半（第 0–255 项）；第 256 项是共享的内核别名
            for i in 0..256 {
                free_level(table(self.pml4)[i], 3);
            }
            if read_cr3() == self.pml4 {
                load_kernel_cr3();
            }
        }
        mm::free(self.pml4);
    }
}

unsafe fn free_level(e: u64, level: u32) {
    if e & P == 0 {
        return;
    }
    let t = e & ADDR;
    if level > 0 {
        for i in 0..512 {
            free_level(table(t)[i], level - 1);
        }
    }
    mm::free(t);
}

pub fn read_cr3() -> u64 {
    unsafe { crate::io::read_cr3() & ADDR }
}

// ------------------------------------------------------------------ Linux 进程要的地址空间操作（linux.rs）

impl AddressSpace {
    /// 叶子表项的指针（没映射时 None）
    fn leaf(&self, va: u64) -> Option<*mut u64> {
        if va % PAGE != 0 || !(USER_BASE..USER_TOP).contains(&va) {
            return None;
        }
        unsafe {
            let mut t = self.pml4;
            for level in (1..4).rev() {
                let e = table(t)[((va >> (12 + 9 * level)) & 511) as usize];
                if e & P == 0 {
                    return None;
                }
                t = e & ADDR;
            }
            let p = &mut table(t)[((va >> 12) & 511) as usize] as *mut u64;
            (*p & P != 0).then_some(p)
        }
    }

    /// 解除一页的映射，但先不释放这一页，返回它的物理地址（别的 CPU 可能还缓存着这个映射：
    /// 调用方做完 TLB 击落再还给帧分配器）。
    pub fn unmap_keep(&mut self, va: u64) -> Option<u64> {
        let p = self.leaf(va)?;
        self.changed();
        let pa = unsafe {
            let pa = *p & ADDR;
            if *p & BORROW != 0 {
                self.borrowed = self.borrowed.saturating_sub(1);
            }
            *p = 0;
            pa
        };
        self.pages = self.pages.saturating_sub(1);
        Some(pa)
    }

    /// 改一页的权限（W / NX），`user` 为 false 时去掉 U 位（PROT_NONE：页和内容留着，用户态不能访问）；
    /// 没映射时返回 false。
    pub fn set_prot(&mut self, va: u64, flags: u64, user: bool) -> bool {
        let Some(p) = self.leaf(va) else {
            return false;
        };
        self.changed();
        unsafe {
            // 写时复制的页先不给 W：第一次写时缺页，由 [`break_cow`](Self::break_cow) 复制一份再给
            let w = if *p & COW != 0 { 0 } else { W };
            *p = (*p & (ADDR | P | COW | SHR | BORROW))
                | (flags & (w | nx()))
                | if user { U } else { 0 };
        }
        true
    }

    /// 改一页的权限（W / NX）；没映射时返回 false。
    pub fn set_flags(&mut self, va: u64, flags: u64) -> bool {
        let Some(p) = self.leaf(va) else {
            return false;
        };
        self.changed();
        unsafe {
            let w = if *p & COW != 0 { 0 } else { W };
            *p = (*p & (ADDR | P | U | COW | SHR | BORROW)) | (flags & (w | nx()));
        }
        true
    }

    /// 内存上限要算的页数：映射的页去掉借来的，加上页表
    pub fn charged(&self) -> u64 {
        self.pages.saturating_sub(self.borrowed) + self.tables
    }

    /// 叶子表项的全部标志位（没映射时 None），带软件位 [`COW`] / [`SHR`]。
    pub fn entry_flags(&self, va: u64) -> Option<u64> {
        self.leaf(va & !(PAGE - 1)).map(|p| unsafe { *p & !ADDR })
    }

    /// 把一页已有的物理页（页缓存、共享内存）映射到 `va`，多加一个引用（[`mm::share`]），带 [`SHR`] 位。
    pub fn map_shared(&mut self, va: u64, pa: u64, flags: u64, user: bool) -> Result<(), MapErr> {
        self.map(va, pa, flags)?;
        mm::share(pa);
        self.borrowed += 1;
        if let Some(p) = self.leaf(va) {
            unsafe {
                *p |= SHR | BORROW;
                if !user {
                    *p &= !U;
                }
            }
        }
        Ok(())
    }

    /// 给一页打上 [`SHR`] 位（MAP_SHARED 的匿名映射：缺页补上的页在 fork 以后仍然共用）。
    pub fn mark_shared(&mut self, va: u64) {
        if let Some(p) = self.leaf(va & !(PAGE - 1)) {
            unsafe { *p |= SHR };
        }
    }

    /// 写时复制的页第一次写：只剩这一个引用时直接给 W，否则复制一份换上去、放掉旧页的一个引用。
    /// `writable` 是这一页现在该不该可写（VMA 的权限）。返回 Ok(false) 表示这一页不是写时复制的。
    /// 调用方负责刷 TLB（这个 CPU 下次进用户态换 CR3 时会刷；别的 CPU 要击落）。
    pub fn break_cow(&mut self, va: u64, writable: bool) -> Result<bool, MapErr> {
        let Some(p) = self.leaf(va & !(PAGE - 1)) else {
            return Ok(false);
        };
        unsafe {
            let e = *p;
            if e & COW == 0 {
                return Ok(false);
            }
            self.changed();
            let old = e & ADDR;
            let w = if writable { W } else { 0 };
            if mm::refs(old) <= 1 {
                if e & BORROW != 0 {
                    self.borrowed = self.borrowed.saturating_sub(1);
                }
                *p = (e & !(COW | BORROW)) | w;
                return Ok(true);
            }
            let n = mm::alloc().ok_or(MapErr::NoMemory)?;
            core::ptr::copy_nonoverlapping(old as *const u8, n as *mut u8, PAGE as usize);
            if e & BORROW != 0 {
                self.borrowed = self.borrowed.saturating_sub(1);
            }
            *p = (e & !(COW | BORROW | ADDR)) | n | w;
            mm::free(old);
        }
        Ok(true)
    }

    /// 写时复制的 fork：新的地址空间和这个共用所有的页。可写的私有页在两边都改成只读、打上 [`COW`]，
    /// 谁先写谁复制；只读的页直接共用（以后 mprotect 成可写时同样按写时复制处理）；[`SHR`] 的页两边都可写、
    /// 一直共用。每个被共用的页多一个引用。返回新的地址空间和这边有没有页从可写改成了只读（要刷 TLB）。
    pub fn clone_cow(&mut self) -> Option<(AddressSpace, bool)> {
        let mut n = AddressSpace::new()?;
        let mut downgraded = false;
        unsafe {
            for i in 0..256 {
                let e3 = table(self.pml4)[i];
                if e3 & P == 0 {
                    continue;
                }
                for j in 0..512 {
                    let e2 = table(e3 & ADDR)[j];
                    if e2 & P == 0 {
                        continue;
                    }
                    for k in 0..512 {
                        let e1 = table(e2 & ADDR)[k];
                        if e1 & P == 0 {
                            continue;
                        }
                        for l in 0..512 {
                            let pe = &mut table(e1 & ADDR)[l];
                            let e0 = *pe;
                            if e0 & P == 0 {
                                continue;
                            }
                            let va = (i as u64) << 39
                                | (j as u64) << 30
                                | (k as u64) << 21
                                | (l as u64) << 12;
                            let child = if e0 & SHR != 0 {
                                e0 | BORROW
                            } else {
                                if e0 & W != 0 {
                                    downgraded = true;
                                }
                                let c = (e0 & !W) | COW;
                                *pe = c;
                                c | BORROW
                            };
                            let pa = e0 & ADDR;
                            if n.map(va, pa, 0).is_err() {
                                return None;
                            }
                            mm::share(pa);
                            n.borrowed += 1;
                            if let Some(cp) = n.leaf(va) {
                                *cp = child;
                            }
                        }
                    }
                }
            }
        }
        if downgraded {
            self.changed();
        }
        Some((n, downgraded))
    }
}
