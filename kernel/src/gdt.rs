//! GDT 和 TSS：内核代码/数据段、用户态代码/数据段（SYSRET 要求的排列），以及一个 64 位 TSS。
//!
//! 选择子：0x08 内核代码、0x10 内核数据、0x18 TSS（占两项）、0x28 空、0x30 用户数据、0x38 用户代码。
//! STAR[63:48] = 0x28，于是 SYSRET 回到 CS = 0x38|3、SS = 0x30|3；SYSCALL 进来 CS = 0x08、SS = 0x10。
//!
//! TSS 里：RSP0 是用户态陷入（异常、计时器中断）时的内核栈；IST1 给双重错误、IST2 给缺页，
//! 这样内核栈溢出踩到保护页时还有栈可用，能把现场打印出来而不是三重错误重启。
//! VMX 的 VM exit 要求宿主 TR 非零，vmx.rs 直接用这里的 TSS（选择子 0x18）。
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

pub static mut TSS: Tss = Tss {
    _r0: 0,
    rsp: [0; 3],
    _r1: 0,
    ist: [0; 7],
    _r2: 0,
    _r3: 0,
    iomap: 104,
};

#[repr(C, align(16))]
struct Gdt([u64; 8]);
static mut GDT: Gdt = Gdt([
    0,
    0x00AF_9A00_0000_FFFF, // 0x08 内核代码（64 位）
    0x00CF_9200_0000_FFFF, // 0x10 内核数据
    0,                     // 0x18 TSS 低 8 字节（init 里填）
    0,                     // 0x20 TSS 高 8 字节
    0,                     // 0x28 空（STAR 基准）
    0x00CF_F200_0000_FFFF, // 0x30 用户数据（DPL 3）
    0x00AF_FA00_0000_FFFF, // 0x38 用户代码（64 位，DPL 3）
]);

#[repr(C, packed)]
struct Ptr {
    limit: u16,
    base: u64,
}

extern "C" {
    static ist_df_top: u8;
    static ist_pf_top: u8;
    static trap_stack_top: u8;
}

pub fn tss_addr() -> u64 {
    core::ptr::addr_of!(TSS) as u64
}

pub fn init() {
    unsafe {
        let tss = &mut *core::ptr::addr_of_mut!(TSS);
        tss.rsp[0] = core::ptr::addr_of!(trap_stack_top) as u64;
        tss.ist[0] = core::ptr::addr_of!(ist_df_top) as u64;
        tss.ist[1] = core::ptr::addr_of!(ist_pf_top) as u64;
        let base = tss_addr();
        let limit = (core::mem::size_of::<Tss>() - 1) as u64;
        let gdt = &mut *core::ptr::addr_of_mut!(GDT);
        // 64 位可用 TSS（type 9），present
        gdt.0[3] = (limit & 0xffff)
            | (base & 0xff_ffff) << 16
            | 0x89 << 40
            | ((limit >> 16) & 0xf) << 48
            | ((base >> 24) & 0xff) << 56;
        gdt.0[4] = base >> 32;
        let p = Ptr {
            limit: (core::mem::size_of::<Gdt>() - 1) as u16,
            base: gdt.0.as_ptr() as u64,
        };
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
