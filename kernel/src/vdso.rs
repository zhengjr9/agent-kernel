//! vDSO：映射进每个 Linux 程序的一小段共享代码（`linux-vdso.so.1`），`clock_gettime`、`gettimeofday`、
//! `time`、`getcpu` 在用户态算，不进内核（glibc、musl、Go 的运行时都先找它，找不到才走系统调用）。
//!
//! 两页，所有进程共用同一份物理页（开机时做好，映射时只多一个引用）：
//! - 数据页（vvar，只读）：`T0`、`MULT`、开机时刻的 Unix 纳秒、有没有 RDTSCP。时间 = (TSC − T0) × MULT >> 32，
//!   和内核的 `clock::nanos` 是同一个公式，所以系统调用和 vDSO 读到的时间对得上，不会倒退；
//!   这些参数开机校准以后就不变，数据页不用 seqlock。
//! - 代码页（ELF 共享对象，只读可执行）：ELF 头、两个程序头（PT_LOAD、PT_DYNAMIC）、动态段、SysV 哈希表、
//!   符号表（`__vdso_clock_gettime` 等，也有不带前缀的别名）、字符串表，代码在 0x800 处。
//!   代码是位置无关的，按 RIP 相对地址读它前面一页的数据页。没有符号版本（glibc / musl / Go 没有版本信息时照样接受）。
//!
//! `clock_gettime` 只在用户态算 REALTIME / MONOTONIC / MONOTONIC_RAW / 两个 COARSE / BOOTTIME，
//! 别的时钟（进程、线程的 CPU 时间）发系统调用；`getcpu` 用 RDTSCP 读 TSC_AUX（每个 CPU 开机时写成 CPU 编号，
//! entry.rs），CPU 没有 RDTSCP 时发系统调用。
use crate::paging::{AddressSpace, NX};
use ak_linux::vm::{Vmas, PROT_EXEC, PROT_READ};
use core::sync::atomic::{AtomicU64, Ordering};

/// 代码页在 vDSO 里的偏移
const CODE_OFF: usize = 0x800;

static VVAR_PA: AtomicU64 = AtomicU64::new(0);
static TEXT_PA: AtomicU64 = AtomicU64::new(0);

core::arch::global_asm!(
    r#"
    .pushsection .rodata.vdso,"a"
    .balign 16
    .global ak_vdso_code_start
    .global ak_vdso_code_end
    .global ak_vdso_clock_gettime
    .global ak_vdso_gettimeofday
    .global ak_vdso_time
    .global ak_vdso_getcpu
    .global ak_vdso_clock_getres
ak_vdso_code_start:
    .set VV, ak_vdso_code_start - 0x800 - 0x1000

// 开机以来的纳秒数 → rax（用 rdx）
3:
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, qword ptr [rip + VV]
    mul qword ptr [rip + VV + 8]
    shrd rax, rdx, 32
    ret

// int clock_gettime(clockid_t clk, struct timespec *ts)
ak_vdso_clock_gettime:
    cmp edi, 0
    je 52f
    cmp edi, 5
    je 52f
    cmp edi, 1
    je 53f
    cmp edi, 4
    je 53f
    cmp edi, 6
    je 53f
    cmp edi, 7
    je 53f
    mov eax, 228
    syscall
    ret
52:
    call 3b
    add rax, qword ptr [rip + VV + 16]
    jmp 54f
53:
    call 3b
54:
    xor edx, edx
    mov rcx, 1000000000
    div rcx
    mov qword ptr [rsi], rax
    mov qword ptr [rsi + 8], rdx
    xor eax, eax
    ret

// int gettimeofday(struct timeval *tv, struct timezone *tz)
ak_vdso_gettimeofday:
    test rdi, rdi
    jz 22f
    call 3b
    add rax, qword ptr [rip + VV + 16]
    xor edx, edx
    mov rcx, 1000000000
    div rcx
    mov qword ptr [rdi], rax
    mov rax, rdx
    xor edx, edx
    mov rcx, 1000
    div rcx
    mov qword ptr [rdi + 8], rax
22:
    test rsi, rsi
    jz 23f
    mov qword ptr [rsi], 0
23:
    xor eax, eax
    ret

// time_t time(time_t *t)
ak_vdso_time:
    call 3b
    add rax, qword ptr [rip + VV + 16]
    xor edx, edx
    mov rcx, 1000000000
    div rcx
    test rdi, rdi
    jz 32f
    mov qword ptr [rdi], rax
32:
    ret

// int getcpu(unsigned *cpu, unsigned *node, void *cache)
ak_vdso_getcpu:
    cmp dword ptr [rip + VV + 24], 0
    je 42f
    rdtscp
    test rdi, rdi
    jz 44f
    mov dword ptr [rdi], ecx
44:
    test rsi, rsi
    jz 45f
    mov dword ptr [rsi], 0
45:
    xor eax, eax
    ret
42:
    mov eax, 309
    syscall
    ret

// int clock_getres(clockid_t clk, struct timespec *res)
ak_vdso_clock_getres:
    mov eax, 229
    syscall
    ret
ak_vdso_code_end:
    .popsection
"#
);

extern "C" {
    static ak_vdso_code_start: u8;
    static ak_vdso_code_end: u8;
    static ak_vdso_clock_gettime: u8;
    static ak_vdso_gettimeofday: u8;
    static ak_vdso_time: u8;
    static ak_vdso_getcpu: u8;
    static ak_vdso_clock_getres: u8;
}

fn off_of(sym: *const u8) -> u64 {
    let start = core::ptr::addr_of!(ak_vdso_code_start) as u64;
    sym as u64 - start + CODE_OFF as u64
}

/// 符号：(名字, 代码里的偏移)
fn symbols() -> [(&'static str, u64); 10] {
    let (cg, gt, tm, gc, gr) = {
        (
            off_of(core::ptr::addr_of!(ak_vdso_clock_gettime)),
            off_of(core::ptr::addr_of!(ak_vdso_gettimeofday)),
            off_of(core::ptr::addr_of!(ak_vdso_time)),
            off_of(core::ptr::addr_of!(ak_vdso_getcpu)),
            off_of(core::ptr::addr_of!(ak_vdso_clock_getres)),
        )
    };
    [
        ("__vdso_clock_gettime", cg),
        ("__vdso_gettimeofday", gt),
        ("__vdso_time", tm),
        ("__vdso_getcpu", gc),
        ("__vdso_clock_getres", gr),
        ("clock_gettime", cg),
        ("gettimeofday", gt),
        ("time", tm),
        ("getcpu", gc),
        ("clock_getres", gr),
    ]
}

fn put(b: &mut [u8], at: usize, v: &[u8]) {
    b[at..at + v.len()].copy_from_slice(v);
}

/// 拼出 vDSO 的 ELF 映像（一页）
fn build(page: &mut [u8; 4096]) {
    const PHOFF: usize = 64;
    const DYN: usize = 0x100;
    const HASH: usize = 0x180;
    const SYMTAB: usize = 0x200;
    const STRTAB: usize = 0x380;
    let syms = symbols();
    // 字符串表：0 是空串，然后 soname，然后各个符号名
    let mut strs: alloc::vec::Vec<u8> = alloc::vec![0];
    let soname = strs.len();
    strs.extend_from_slice(b"linux-vdso.so.1\0");
    let mut name_off = [0usize; 10];
    for (i, (n, _)) in syms.iter().enumerate() {
        name_off[i] = strs.len();
        strs.extend_from_slice(n.as_bytes());
        strs.push(0);
    }
    assert!(STRTAB + strs.len() <= CODE_OFF);
    let nsyms = syms.len() + 1;
    // ELF 头
    put(page, 0, b"\x7fELF\x02\x01\x01\x00");
    put(page, 16, &3u16.to_le_bytes()); // ET_DYN
    put(page, 18, &62u16.to_le_bytes()); // EM_X86_64
    put(page, 20, &1u32.to_le_bytes());
    put(page, 24, &0u64.to_le_bytes()); // e_entry
    put(page, 32, &(PHOFF as u64).to_le_bytes());
    put(page, 40, &0u64.to_le_bytes()); // e_shoff
    put(page, 52, &64u16.to_le_bytes()); // e_ehsize
    put(page, 54, &56u16.to_le_bytes()); // e_phentsize
    put(page, 56, &2u16.to_le_bytes()); // e_phnum
    put(page, 58, &64u16.to_le_bytes()); // e_shentsize
                                         // 程序头：PT_LOAD（整页，R+X）、PT_DYNAMIC
    let ph = |page: &mut [u8; 4096], i: usize, ty: u32, flags: u32, off: u64, sz: u64| {
        let a = PHOFF + i * 56;
        put(page, a, &ty.to_le_bytes());
        put(page, a + 4, &flags.to_le_bytes());
        put(page, a + 8, &off.to_le_bytes());
        put(page, a + 16, &off.to_le_bytes());
        put(page, a + 24, &off.to_le_bytes());
        put(page, a + 32, &sz.to_le_bytes());
        put(page, a + 40, &sz.to_le_bytes());
        put(
            page,
            a + 48,
            &(if ty == 1 { 4096u64 } else { 8 }).to_le_bytes(),
        );
    };
    ph(page, 0, 1, 5, 0, 4096);
    ph(page, 1, 2, 4, DYN as u64, 7 * 16);
    // 动态段
    let dyns: [(u64, u64); 7] = [
        (4, HASH as u64),        // DT_HASH
        (5, STRTAB as u64),      // DT_STRTAB
        (6, SYMTAB as u64),      // DT_SYMTAB
        (10, strs.len() as u64), // DT_STRSZ
        (11, 24),                // DT_SYMENT
        (14, soname as u64),     // DT_SONAME
        (0, 0),                  // DT_NULL
    ];
    for (i, (t, v)) in dyns.iter().enumerate() {
        put(page, DYN + i * 16, &t.to_le_bytes());
        put(page, DYN + i * 16 + 8, &v.to_le_bytes());
    }
    // SysV 哈希表：一个桶，链上挂着所有符号（查找时逐个比名字）
    put(page, HASH, &1u32.to_le_bytes());
    put(page, HASH + 4, &(nsyms as u32).to_le_bytes());
    put(page, HASH + 8, &1u32.to_le_bytes());
    for i in 0..nsyms {
        let next = if i == 0 || i + 1 == nsyms { 0 } else { i + 1 };
        put(page, HASH + 12 + i * 4, &(next as u32).to_le_bytes());
    }
    // 符号表：第 0 项是空的
    for (i, (_, off)) in syms.iter().enumerate() {
        let a = SYMTAB + (i + 1) * 24;
        put(page, a, &(name_off[i] as u32).to_le_bytes());
        page[a + 4] = 0x12; // STB_GLOBAL | STT_FUNC
        page[a + 5] = 0;
        put(page, a + 6, &1u16.to_le_bytes()); // st_shndx：不是 SHN_UNDEF 就行
        put(page, a + 8, &off.to_le_bytes());
        put(page, a + 16, &16u64.to_le_bytes());
    }
    put(page, STRTAB, &strs);
    // 代码
    let code = unsafe {
        let s = core::ptr::addr_of!(ak_vdso_code_start);
        let e = core::ptr::addr_of!(ak_vdso_code_end);
        core::slice::from_raw_parts(s, e as usize - s as usize)
    };
    assert!(CODE_OFF + code.len() <= 4096);
    put(page, CODE_OFF, code);
}

/// 开机时做好两页（时钟校准、墙上时间读好以后）
pub fn init() {
    let (Some(vv), Some(tx)) = (crate::mm::alloc_zeroed(), crate::mm::alloc_zeroed()) else {
        return;
    };
    let (t0, mult, boot_ns) = crate::clock::vvar_params();
    let rdtscp = {
        #[allow(unused_unsafe)]
        let (_, _, _, edx) = unsafe {
            let r = core::arch::x86_64::__cpuid(0x8000_0001);
            (r.eax, r.ebx, r.ecx, r.edx)
        };
        edx & (1 << 27) != 0
    };
    unsafe {
        let v = &mut *(vv as *mut [u8; 4096]);
        put(v, 0, &t0.to_le_bytes());
        put(v, 8, &mult.to_le_bytes());
        put(v, 16, &boot_ns.to_le_bytes());
        put(v, 24, &(rdtscp as u32).to_le_bytes());
        build(&mut *(tx as *mut [u8; 4096]));
    }
    VVAR_PA.store(vv, Ordering::Release);
    TEXT_PA.store(tx, Ordering::Release);
    crate::println!(
        "[vdso] linux-vdso.so.1: clock_gettime / gettimeofday / time / getcpu in user mode{}",
        if rdtscp {
            ""
        } else {
            " (getcpu via syscall: no RDTSCP)"
        }
    );
}

/// 把 vDSO 映射到地址空间的 `base`（数据页）和 `base + 4096`（ELF 映像）上，记进区域表。
/// 返回 ELF 映像的地址（auxv 的 AT_SYSINFO_EHDR），没做好时 None。
pub fn map(asp: &mut AddressSpace, vmas: &mut Vmas, base: u64) -> Option<u64> {
    let (vv, tx) = (
        VVAR_PA.load(Ordering::Acquire),
        TEXT_PA.load(Ordering::Acquire),
    );
    if vv == 0 || tx == 0 {
        return None;
    }
    asp.map_shared(base, vv, NX, true).ok()?;
    asp.map_shared(base + 4096, tx, 0, true).ok()?;
    vmas.insert(base, base + 4096, PROT_READ);
    vmas.insert(base + 4096, base + 8192, PROT_READ | PROT_EXEC);
    Some(base + 4096)
}

/// 内核自己的 `binary` 程序（没有区域表）：同样两页映射到 `base` / `base + 4096`，返回 ELF 映像的地址
///（auxv 的 AT_SYSINFO_EHDR），没做好时 None。`kernel/user` 的运行库按符号表找 `__vdso_clock_gettime`。
pub fn map_plain(asp: &mut AddressSpace, base: u64) -> Option<u64> {
    let (vv, tx) = (
        VVAR_PA.load(Ordering::Acquire),
        TEXT_PA.load(Ordering::Acquire),
    );
    if vv == 0 || tx == 0 {
        return None;
    }
    asp.map_shared(base, vv, NX, true).ok()?;
    asp.map_shared(base + 4096, tx, 0, true).ok()?;
    Some(base + 4096)
}
