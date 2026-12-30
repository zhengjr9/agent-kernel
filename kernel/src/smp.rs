//! 多处理器启动：按 MADT 列出的 CPU 发 INIT-SIPI-SIPI，把应用处理器（AP）从实模式一路带到长模式。
//!
//! 实模式跳板（`ak_trampoline_*`）在链接时放在内核映像里，启动 AP 前复制到物理地址 [`TRAMPOLINE`]
//! （必须在 1 MiB 以下、按页对齐，SIPI 的向量就是页号）。跳板依次：装临时 GDT → 保护模式 →
//! 开 PAE、用内核自己的页表（`paging.rs` 的 PML4 在内核映像里，4 GiB 以下）、EFER.LME 和 NXE → 分页 →
//! 64 位 → 装这个 AP 自己的 GDT（每个 CPU 一份，TSS 不能共用，见 `gdt.rs`）→ 切到为这个 AP
//! 分配的栈 → 调 [`ak_ap_main`]。跳板末尾的数据区（CR3、栈、CPU 编号、入口、GDTR）每启动一个 AP
//! 前由启动处理器填好。跳板那一页在内核页表里是可执行的（`paging.rs`），帧分配器不分 1 MiB 以下的页。
//!
//! AP 进到 Rust 以后：装自己的 GDT 和 TSS → 设 GS 基址（每 CPU 数据）→ IDT → 分页和浮点的控制位
//! （CR0.WP、CR4 的 SMEP/OSFXSR）→ SYSCALL 的 MSR → 本地 APIC → 进空闲循环。
use crate::sched;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, Ordering};

pub const TRAMPOLINE: u64 = 0x8000;
const AP_STACK: usize = 64 * 1024;

global_asm!(
    r#"
    .section .rodata.trampoline, "a"
    .balign 16
    .global ak_trampoline_start
    .global ak_trampoline_end
    .code16
ak_trampoline_start:
    cli
    cld
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    lgdt [A_TR_GDTR]
    mov eax, cr0
    or eax, 1
    mov cr0, eax
    // ljmp 0x08:tr_pm32（16 位代码里用 66 前缀的 32 位偏移远跳）
    .byte 0x66, 0xea
    .long A_TR_PM32
    .word 0x08

    .code32
tr_pm32:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov eax, cr4
    or eax, 0x20
    mov cr4, eax
    mov eax, [A_TR_CR3]
    mov cr3, eax
    mov ecx, 0xC0000080
    rdmsr
    or eax, [A_TR_EFER]
    wrmsr
    mov eax, cr0
    or eax, 0x80000001
    mov cr0, eax
    // ljmp 0x18:tr_lm64
    .byte 0xea
    .long A_TR_LM64
    .word 0x18

    .code64
tr_lm64:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    xor ax, ax
    mov fs, ax
    mov gs, ax
    // 换成内核自己的 GDT（选择子和启动处理器一样：0x08 代码、0x10 数据）
    lgdt [A_TR_KGDTR]
    mov rsp, [A_TR_STACK]
    push 0x08
    mov rax, offset A_TR_RELOAD
    push rax
    retfq
tr_reload:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov rdi, [A_TR_CPU]
    mov rax, [A_TR_ENTRY]
    and rsp, -16
    call rax
2:
    hlt
    jmp 2b

    .balign 8
tr_gdt:
    .quad 0
    .quad 0x00CF9A000000FFFF
    .quad 0x00CF92000000FFFF
    .quad 0x00AF9A000000FFFF
tr_gdt_end:
tr_gdtr:
    .word tr_gdt_end - tr_gdt - 1
    .long A_TR_GDT
    .balign 8
tr_cr3:
    .quad 0
tr_efer:
    .quad 0
tr_stack:
    .quad 0
tr_cpu:
    .quad 0
tr_entry:
    .quad 0
tr_kgdtr:
    .word 0
    .quad 0
ak_trampoline_end:
    .set A_TR_CPU, 0x8000 + (tr_cpu - ak_trampoline_start)
    .set A_TR_CR3, 0x8000 + (tr_cr3 - ak_trampoline_start)
    .set A_TR_EFER, 0x8000 + (tr_efer - ak_trampoline_start)
    .set A_TR_ENTRY, 0x8000 + (tr_entry - ak_trampoline_start)
    .set A_TR_GDT, 0x8000 + (tr_gdt - ak_trampoline_start)
    .set A_TR_GDTR, 0x8000 + (tr_gdtr - ak_trampoline_start)
    .set A_TR_KGDTR, 0x8000 + (tr_kgdtr - ak_trampoline_start)
    .set A_TR_LM64, 0x8000 + (tr_lm64 - ak_trampoline_start)
    .set A_TR_PM32, 0x8000 + (tr_pm32 - ak_trampoline_start)
    .set A_TR_RELOAD, 0x8000 + (tr_reload - ak_trampoline_start)
    .set A_TR_STACK, 0x8000 + (tr_stack - ak_trampoline_start)
    .code64
    .section .text
"#
);

extern "C" {
    static ak_trampoline_start: u8;
    static ak_trampoline_end: u8;
}

/// 跳板数据区在跳板末尾，按偏移从后往前：kgdtr(10) entry(8) cpu(8) stack(8) efer(8) cr3(8)
const D_KGDTR: u64 = 10;
const D_ENTRY: u64 = D_KGDTR + 8;
const D_CPU: u64 = D_ENTRY + 8;
const D_STACK: u64 = D_CPU + 8;
const D_EFER: u64 = D_STACK + 8;
const D_CR3: u64 = D_EFER + 8;

static AP_UP: AtomicBool = AtomicBool::new(false);

/// AP 进到 Rust 的第一站（跳板 `call` 过来，栈已经是这个 AP 自己的）。
#[no_mangle]
extern "C" fn ak_ap_main(cpu: u64) -> ! {
    let c = cpu as usize;
    let apic_id = sched::cpu(c).apic_id;
    // 跳板装的已经是这个 AP 的 GDT：这里重新装一遍段寄存器、装 TR（会清掉 GS，所以在 set_gs 之前）
    crate::gdt::load(c);
    sched::set_gs(c, apic_id);
    crate::idt::load();
    crate::paging::cpu_init();
    crate::entry::cpu_init(c);
    // 启动处理器开了 AMD-V 的话这个 CPU 也开：L2 guest 能在任何 CPU 上跑（sandbox.rs）
    crate::svm::enable_ap();
    // Intel 也一样（每个 CPU 都 VMXON 成功时 L2 guest 不绑 CPU，见 vmx.rs）
    crate::vmx::enable_ap();
    crate::process::init();
    crate::apic::init_local();
    sched::NCPUS.fetch_max(c + 1, Ordering::AcqRel);
    AP_UP.store(true, Ordering::Release);
    sched::ap_enter(c)
}

/// 启动 MADT 里除了启动处理器以外的 CPU（最多 `max` 个 CPU，含启动处理器）。返回上线的 CPU 总数。
pub fn start_aps(max: usize) -> usize {
    if !crate::apic::enabled() {
        return 1;
    }
    let bsp = crate::apic::id();
    let ids: alloc::vec::Vec<u32> = crate::apic::cpu_ids()
        .into_iter()
        .filter(|&i| i != bsp)
        .collect();
    let (start, end) = (
        core::ptr::addr_of!(ak_trampoline_start) as u64,
        core::ptr::addr_of!(ak_trampoline_end) as u64,
    );
    let len = end - start;
    unsafe {
        core::ptr::copy_nonoverlapping(start as *const u8, TRAMPOLINE as *mut u8, len as usize)
    };
    let data = |off: u64| (TRAMPOLINE + len - off) as *mut u64;
    let mut online = 1;
    for apic_id in ids {
        if online >= max.min(sched::MAX_CPUS) {
            break;
        }
        let c = online;
        // 这个 AP 的 GDT 和 TSS（中转栈、IST 栈从堆上分）
        crate::gdt::prepare_ap(c);
        let (gdt_base, gdt_limit) = crate::gdt::gdtr(c);
        // 每个 AP 一块启动栈（之后就是它的空闲线程的栈），永不释放；下面是保护区（kstack.rs）
        let top = crate::kstack::alloc_forever(AP_STACK);
        unsafe {
            // 先把 APIC ID 记到它的每 CPU 数据里（AP 自己设 GS 时用）
            sched::set_gs_slot(c, apic_id);
            core::ptr::write_unaligned(data(D_CR3), crate::io::read_cr3());
            // EFER：长模式，启动处理器开了 NX 的话 AP 也要开（页表里可能有 NX 位）
            let efer = crate::io::rdmsr(0xC000_0080) & (0x100 | 0x800);
            core::ptr::write_unaligned(data(D_EFER), efer);
            core::ptr::write_unaligned(data(D_STACK), top);
            core::ptr::write_unaligned(data(D_CPU), c as u64);
            core::ptr::write_unaligned(data(D_ENTRY), ak_ap_main as *const () as u64);
            let g = data(D_KGDTR) as *mut u8;
            core::ptr::write_unaligned(g as *mut u16, gdt_limit);
            core::ptr::write_unaligned(g.add(2) as *mut u64, gdt_base);
        }
        AP_UP.store(false, Ordering::Release);
        crate::apic::send_init(apic_id);
        crate::clock::delay_us(10_000);
        let page = (TRAMPOLINE >> 12) as u8;
        crate::apic::send_sipi(apic_id, page);
        let mut up = wait_up(5);
        if !up {
            crate::apic::send_sipi(apic_id, page);
            up = wait_up(500);
        }
        if up {
            online += 1;
        } else {
            crate::println!("[smp]  cpu with apic id {apic_id} did not come up");
        }
    }
    online
}

fn wait_up(ms: u64) -> bool {
    let deadline = crate::clock::millis() + ms;
    while crate::clock::millis() < deadline {
        if AP_UP.load(Ordering::Acquire) {
            return true;
        }
        core::hint::spin_loop();
    }
    AP_UP.load(Ordering::Acquire)
}
