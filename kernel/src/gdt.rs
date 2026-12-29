//! GDT 和 TSS：内核代码/数据段、用户态代码/数据段（SYSRET 要求的排列），以及一个 64 位 TSS。
//!
//! 每个 CPU 一份 GDT 和一份 TSS（TSS 描述符在 GDT 里带“忙”位，几个 CPU 不能共用一个），
//! 选择子在所有 CPU 上都一样：0x08 内核代码、0x10 内核数据、0x18 TSS（占两项）、0x28 空、
//! 0x30 用户数据、0x38 用户代码。STAR[63:48] = 0x28，于是 SYSRET 回到 CS = 0x38|3、SS = 0x30|3；
//! SYSCALL 进来 CS = 0x08、SS = 0x10。
//!
//! TSS 里：RSP0 是用户态陷入（异常、中断）时的栈。用户态被打断以后陷入处理把现场存进进程的上下文，
//! 马上切回进入用户态的那个内核线程的栈（见 process.rs），所以 RSP0 只是每个 CPU 一块很小的中转栈，
//! 切换线程时不用改。IST1 给双重错误、IST2 给 NMI、IST3 给机器检查、IST4 给 #DB
//! （这几个向量走偏执入口，见 entry.rs），这样内核栈溢出踩到保护页时（缺页的帧压不上去，变成双重错误）
//! 还有栈可用，能把现场打印出来而不是三重错误重启，NMI 和 #MC 来的时候也不依赖被打断的栈。启动处理器用内核映像里带保护页的
//! 那几块栈（boot.rs、entry.rs），其余 CPU 的从 kstack.rs 分（下面都是不映射的保护区，
//! 启动它们之前由启动处理器分好，见 [`prepare_ap`]）。
//! VMX 的 VM exit 要求宿主 TR 非零，vmx.rs 用当前 CPU 的 TSS（选择子 0x18）。
//!
//! GDT、TSS 的基址和 TSS 里的栈指针都是高半区的别名地址（`paging::alias`）：用户态时 CR3 是进程的，
//! 里面没有内核的恒等映射，CPU 投递中断时读 GDT / TSS、往中转栈或 IST 栈上压帧都发生在换 CR3 之前。
use crate::sched::MAX_CPUS;
use core::arch::asm;

pub const KCODE: u16 = 0x08;
pub const KDATA: u16 = 0x10;
pub const TSS_SEL: u16 = 0x18;
pub const UDATA: u16 = 0x30 | 3;
pub const UCODE: u16 = 0x38 | 3;
/// STAR[63:48]：SYSRET 的选择子基准
pub const STAR_USER_BASE: u16 = 0x28;

#[repr(C, packed)]
pub struct Tss {
    _r0: u32,
    pub rsp: [u64; 3],
    _r1: u64,
    pub ist: [u64; 7],
    _r2: u64,
    _r3: u16,
    pub iomap: u16,
}

static mut TSS: [Tss; MAX_CPUS] = [const {
    Tss {
        _r0: 0,
        rsp: [0; 3],
        _r1: 0,
        ist: [0; 7],
        _r2: 0,
        _r3: 0,
        iomap: 104,
    }
}; MAX_CPUS];

#[repr(C, align(16))]
struct Gdt([u64; 8]);
const TEMPLATE: [u64; 8] = [
    0,
    0x00AF_9A00_0000_FFFF, // 0x08 内核代码（64 位）
    0x00CF_9200_0000_FFFF, // 0x10 内核数据
    0,                     // 0x18 TSS 低 8 字节（prepare 里填）
    0,                     // 0x20 TSS 高 8 字节
    0,                     // 0x28 空（STAR 基准）
    0x00CF_F200_0000_FFFF, // 0x30 用户数据（DPL 3）
    0x00AF_FA00_0000_FFFF, // 0x38 用户代码（64 位，DPL 3）
];
static mut GDT: [Gdt; MAX_CPUS] = [const { Gdt(TEMPLATE) }; MAX_CPUS];

#[repr(C, packed)]
struct Ptr {
    limit: u16,
    base: u64,
}

extern "C" {
    static trap_stack_top: u8;
}

/// 当前 CPU 的 TSS 的地址（VMX 的宿主 TR 基址）。
pub fn tss_addr() -> u64 {
    tss_of(crate::sched::this_cpu())
}

fn tss_of(c: usize) -> u64 {
    crate::paging::alias(unsafe { core::ptr::addr_of!(TSS[c]) as u64 })
}

/// 第 `c` 个 CPU 的 GDT：(基址（别名地址）, 界限)。AP 的启动跳板在长模式里用它装 GDT。
pub fn gdtr(c: usize) -> (u64, u16) {
    unsafe {
        (
            crate::paging::alias(core::ptr::addr_of!(GDT[c]) as u64),
            (core::mem::size_of::<Gdt>() - 1) as u16,
        )
    }
}

/// 填好第 `c` 个 CPU 的 TSS（中转栈和 IST 栈的栈顶，IST 栈顶上的数据区见 entry.rs）和它的 GDT 里的
/// TSS 描述符。
fn prepare(c: usize, s: &crate::entry::Stacks) {
    let ist = crate::entry::setup(c, s);
    unsafe {
        let tss = &mut *core::ptr::addr_of_mut!(TSS[c]);
        tss.rsp[0] = crate::paging::alias(s.rsp0.0);
        tss.ist = ist;
        let base = tss_of(c);
        let limit = (core::mem::size_of::<Tss>() - 1) as u64;
        let gdt = &mut *core::ptr::addr_of_mut!(GDT[c]);
        // 64 位可用 TSS（type 9），present
        gdt.0[3] = (limit & 0xffff)
            | (base & 0xff_ffff) << 16
            | 0x89 << 40
            | ((limit >> 16) & 0xf) << 48
            | ((base >> 24) & 0xff) << 56;
        gdt.0[4] = base >> 32;
    }
}

/// 启动处理器：栈用内核映像里的那几块（下面有保护页），装 GDT 和 TSS。
pub fn init_bsp() {
    prepare(
        0,
        &crate::entry::bsp_stacks(core::ptr::addr_of!(trap_stack_top) as u64),
    );
    load(0);
}

/// 启动第 `c` 个 AP 之前由启动处理器调用：分它的中转栈和 IST 栈（kstack.rs，带保护区），
/// 填好它的 TSS 和 GDT。
pub fn prepare_ap(c: usize) {
    prepare(c, &crate::entry::ap_stacks());
}

/// 在第 `c` 个 CPU 上装它自己的 GDT、重新装段寄存器、装 TR。
/// 装段寄存器会清掉 FS/GS（Intel 上 GS 基址也会变成 0），所以要在设 GS 基址（`sched::set_gs`）之前调。
pub fn load(c: usize) {
    let (base, limit) = gdtr(c);
    let p = Ptr { limit, base };
    unsafe {
        asm!(
            "lgdt [{p}]",
            "push 0x08",
            "lea {t}, [rip + 2f]",
            "push {t}",
            "retfq",
            "2:",
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "mov ss, ax",
            "xor eax, eax",
            "mov fs, ax",
            "mov gs, ax",
            "mov ax, 0x18",
            "ltr ax",
            p = in(reg) &p,
            t = out(reg) _,
            out("rax") _,
        );
    }
}
