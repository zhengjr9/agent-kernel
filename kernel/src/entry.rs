//! 进出内核的边界情况：IST 上的异常和 NMI 的“偏执入口”（paranoid entry）、NMI 嵌套、
//! iretq 回用户态时出错的修复、机器检查（#MC）、单步（#DB）、每个 CPU 的一致性检查。
//!
//! ## 为什么要偏执入口
//!
//! 用户态时 GS 基址是用户的，内核的每 CPU 数据（`sched::PerCpu`）的地址在 KERNEL_GS_BASE 里，
//! 进出内核时 `swapgs`。普通的异常和中断桩看被打断的 CS 的 RPL：是 3 就 `swapgs`。但有几个窗口
//! CPU 已经在 ring 0、GS 却还是用户的：SYSCALL 进来到 `swapgs` 之间（`ak_syscall_entry` 第一条指令），
//! 以及回用户态时 `swapgs` 到 `iretq` 之间（`ak_enter_user` 末尾）。这时来的 NMI、#MC、#DB
//! （都不受 IF 控制）按 RPL 判断会以为 GS 已经是内核的，一碰每 CPU 数据就是读地址 0 附近，缺页、崩溃。
//!
//! 所以 IST 上的向量（#DB 1 → IST4、NMI 2 → IST2、#DF 8 → IST1、#MC 18 → IST3）不看 RPL，而是像
//! Linux 的 `paranoid_entry` 那样按值判断：读 MSR_GS_BASE，和这个 CPU 内核 GS 的已知值比较，不一样才
//! `swapgs`，返回前再换回去。“已知值”存在每个 IST 栈顶上面的 64 字节数据区里（[`setup`] 填），
//! 进来时 rsp 离栈顶的距离是固定的，所以不用 GS 就能找到它。没有打开 FSGSBASE（不让用户态写 GS 基址），
//! 所以用 `rdmsr` 而不是 `rdgsbase`。从用户态（RPL 3）来的 #DB / #MC 一定是用户的 GS，
//! 照旧 `swapgs` 后交给进程运行时（不返回）；#DF 总是当内核态处理（停机）。
//!
//! 缺页（#PF）和 Linux 一样不走 IST：两个窗口里只有 `swapgs`、`iretq` 和对内核栈的访问，不会缺页，
//! 按 RPL 判断就够了；而放在 IST 上的话，缺页处理里（包括 `user_trap` 存现场、崩溃转储）再缺页会从
//! 同一个栈顶进来、盖掉外层的帧。内核栈溢出时缺页的帧压不上去（栈指针已经在保护页里），CPU 转成
//! 双重错误，在 IST1 上报告“内核栈溢出”（crash.rs 按 CR2 认保护页）并写崩溃记录，不会三重错误。
//!
//! ## NMI 和 NMI 嵌套
//!
//! CPU 从送出 NMI 到下一次 `iretq` 之间屏蔽 NMI；但 NMI 处理里只要有一次异常返回（`iretq`），
//! 屏蔽就解除了，下一个 NMI 会从同一个 IST 栈顶进来、盖掉外层 NMI 的中断帧。做法（Linux 的思路，
//! 换成更简单的布局）：
//!
//! - 每个 CPU 两块栈：NMI 的 IST 栈（只放硬件压的帧和几条指令用的临时值）和 NMI 的工作栈；
//!   工作栈栈顶上面的数据区里有 NEST（外层 NMI 在跑）、PENDING（期间又来过 NMI）和内核 GS 的值；
//! - 第一层 NMI 置 NEST、把硬件帧复制到工作栈、切过去，在工作栈上做偏执的 GS 判断、调 [`ak_nmi`]；
//!   此后 IST 栈顶可以随便被盖；
//! - 嵌套的 NMI（被打断的是内核态且 NEST = 1）只置 PENDING、马上 `iretq`，不调处理函数、不碰 GS；
//! - 外层收尾：恢复寄存器和 GS 以后，在“收尾窗口”里看 PENDING：有就从头再跑一遍（repeat），
//!   没有就清 NEST、`iretq`。清 NEST 到 `iretq` 之间来的 NMI 看到的 NEST 已经是 0，所以嵌套判断还看
//!   被打断的 RIP：落在收尾窗口里（`ak_nmi_window` .. `ak_nmi_window_end`，内核代码地址，
//!   用户态伪造不了）就把它的返回地址改成 `ak_nmi_repeat`，让外层再跑一遍，而不是当成新的第一层
//!   去盖工作栈上外层的帧。
//!
//! NMI 处理函数不拿锁、不打印（被打断的代码可能正拿着锁），只计数、做 GS 检查、响应测试钩子和
//! “崩溃了，其余 CPU 停下”的请求。内核按软浮点编译，NMI 不碰 x87/SSE 状态，用户态的 XMM 寄存器
//! 原样保留（edgetest 在 NMI 风暴里检查）。
//!
//! ## 回用户态
//!
//! 回用户态只用 `iretq`（不用 SYSRET：Intel 上 SYSRET 遇到非规范的 RCX 在 ring 0 出 #GP，
//! 而那时 RSP 已经是用户的）。`iretq` 本身在 ring 0 出错时（Intel 上返回地址非规范是在 ring 0 报 #GP，
//! 段选择子不对也是）GS 已经是用户的：`Process::enter` 进去之前先检查 RIP 是不是规范地址
//! （不是就直接按 #GP 杀进程），另外 idt.rs 的桩看到出错的 RIP 正好是 `ak_user_iret` 时按用户态陷入处理
//! （先 `swapgs`，现场取 iret 帧里用户的 RIP/RSP，见 [`ak_bad_iret`]），像 Linux 的 `fixup_bad_iret`。
use crate::idt::Frame;
use crate::sched::MAX_CPUS;
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const IST_DF: u64 = 1;
pub const IST_NMI: u64 = 2;
pub const IST_MC: u64 = 3;
pub const IST_DB: u64 = 4;
/// 每块 IST 栈（和 NMI 工作栈）顶上留的数据区
const DATA: u64 = 64;

/// `Trap::Fault` 的错误码里用它表示“返回地址不是规范地址，没有进用户态”
pub const BAD_RIP: u64 = 0xBAD0_0000_0000_0001;

const MSR_GS_BASE: u32 = 0xC000_0101;
const MSR_TSC_AUX: u32 = 0xC000_0103;
const MCG_CAP: u32 = 0x179;
const MCG_STATUS: u32 = 0x17A;
const MCG_CTL: u32 = 0x17B;

global_asm!(
    r#"
    .section .text
    // IST 上的异常（#DB 1、#DF 8、#MC 18）：桩已经压了错误码（或 0）和向量号，
    // 进来时 rsp = D - 56，D 是这块 IST 栈的数据区，[D] 是这个 CPU 内核 GS 的值
    .global ak_paranoid_entry
ak_paranoid_entry:
    cld
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    // 从用户态来的（#DF 除外）：GS 一定是用户的，换掉；CR3 一定是进程的，换成内核的；
    // 交给进程运行时（不返回）
    cmp qword ptr [rsp + 15*8], 8
    je 1f
    test qword ptr [rsp + 18*8], 3
    jz 1f
    swapgs
    mov rax, qword ptr [rip + AK_KERNEL_CR3]
    mov cr3, rax
    mov rdi, rsp
    and rsp, -16
    mov rax, offset ak_user_trap
    call rax
    ud2
1:
    // 内核态：按值判断 CR3（回用户态前装上进程的 CR3 到 iretq、SYSCALL 进来到换 CR3 之间是进程的），
    // 不是内核的就换上，r14 记着原来的值，返回前换回去
    mov r14, cr3
    mov rax, qword ptr [rip + AK_KERNEL_CR3]
    cmp r14, rax
    je 4f
    mov cr3, rax
    lock inc qword ptr [rip + AK_IST_CR3_WINDOW]
4:
    // 开了 FSGSBASE（这个 CPU 的 [D + 8] 是 1）：存下进来时的 GS 基址（r13），装上内核的，返回前装回去，
    // 不用判断在不在窗口里（用户态能自己写 GS 基址，按值判断不再可靠；和 Linux 的 paranoid_entry 一样）
    cmp qword ptr [rsp + 23*8], 0
    je 6f
    rdgsbase r13
    mov rax, [rsp + 22*8]
    wrgsbase rax
    mov ebx, 2
    cmp r13, rax
    je 2f
    lock inc qword ptr [rip + AK_IST_GS_WINDOW]
    jmp 2f
6:
    // 再按值判断 GS（可能正好在 swapgs 前后的窗口里）
    mov ecx, 0xC0000101
    rdmsr
    shl rdx, 32
    or rax, rdx
    xor ebx, ebx
    cmp rax, [rsp + 22*8]
    je 2f
    swapgs
    mov ebx, 1
    lock inc qword ptr [rip + AK_IST_GS_WINDOW]
2:
    mov rdi, rsp
    mov r12, rsp
    and rsp, -16
    mov rax, offset ak_kernel_trap
    call rax
    mov rsp, r12
    cmp ebx, 2
    jne 7f
    wrgsbase r13
    jmp 3f
7:
    test ebx, ebx
    jz 3f
    swapgs
3:
    // 换回进来时的 CR3（还在别名地址上，栈也是别名地址：用户的 CR3 下照样能跑到 iretq）
    mov rax, cr3
    cmp rax, r14
    je 5f
    mov cr3, r14
5:
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16
    iretq

    // NMI（IST2）：进来时 rsp = D - 40（硬件帧，没有错误码）；[D + 24] = W，NMI 工作栈的数据区：
    // [W + 8] NEST，[W + 16] PENDING，[W + 24] 内核 GS 的值；外层 NMI 的帧复制在 [W - 40, W)
    .global ak_nmi_entry
ak_nmi_entry:
    test qword ptr [rsp + 8], 3
    jnz 4f
    push rax
    lea rax, [rip + ak_nmi_window]
    cmp [rsp + 8], rax
    jb 2f
    lea rax, [rip + ak_nmi_window_end]
    cmp [rsp + 8], rax
    jae 2f
    // 打断了外层 NMI 的收尾：让外层回到 repeat 再跑一遍
    lea rax, [rip + ak_nmi_repeat]
    mov [rsp + 8], rax
    lock inc qword ptr [rip + AK_NMI_REDIRECTS]
    pop rax
    iretq
2:
    mov rax, [rsp + 48 + 24]
    cmp qword ptr [rax + 8], 0
    je 3f
    // 嵌套：外层还在跑，记一笔，外层收尾时再跑一遍
    mov qword ptr [rax + 16], 1
    lock inc qword ptr [rip + AK_NMI_NESTED]
    pop rax
    iretq
3:
    pop rax
4:
    // 第一层：置 NEST，把硬件帧和 rax/rbx 复制到工作栈，切过去
    push rax
    push rbx
    mov rax, [rsp + 56 + 24]
    mov qword ptr [rax + 8], 1
    mov rbx, [rsp + 16]
    mov [rax - 40], rbx
    mov rbx, [rsp + 24]
    mov [rax - 32], rbx
    mov rbx, [rsp + 32]
    mov [rax - 24], rbx
    mov rbx, [rsp + 40]
    mov [rax - 16], rbx
    mov rbx, [rsp + 48]
    mov [rax - 8], rbx
    mov rbx, [rsp + 8]
    mov [rax - 48], rbx
    mov rbx, [rsp]
    mov [rax - 56], rbx
    lea rsp, [rax - 56]
    pop rbx
    pop rax
    // rsp = W - 40
ak_nmi_body:
    cld
    push 0
    push 2
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    // rsp = W - 176
    // 开了 FSGSBASE（[W + 32] 是 1）：存下 GS 基址（rbx），装上内核的，返回前装回去；r12d 记着在不在窗口里
    xor r12d, r12d
    cmp qword ptr [rsp + 176 + 32], 0
    je 5f
    rdgsbase rbx
    mov rax, [rsp + 176 + 24]
    wrgsbase rax
    cmp rbx, rax
    je 1f
    mov r12d, 1
    jmp 1f
5:
    mov ecx, 0xC0000101
    rdmsr
    shl rdx, 32
    or rax, rdx
    cmp rax, [rsp + 176 + 24]
    je 1f
    swapgs
    mov r12d, 1
1:
    // CR3 也按值判断（打断用户态、或者回用户态前后的窗口里是进程的）：r14 记着原来的值
    mov r14, cr3
    mov rax, qword ptr [rip + AK_KERNEL_CR3]
    cmp r14, rax
    je 3f
    mov cr3, rax
3:
    mov qword ptr [rsp + 176 + 16], 0
    mov rdi, rsp
    mov esi, r12d
    mov r13, rsp
    and rsp, -16
    mov rax, offset ak_nmi
    call rax
    mov rsp, r13
    mov rax, cr3
    cmp rax, r14
    je 4f
    mov cr3, r14
4:
    cmp qword ptr [rsp + 176 + 32], 0
    je 6f
    wrgsbase rbx
    jmp 2f
6:
    test r12d, r12d
    jz 2f
    swapgs
2:
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16
    // 收尾窗口（rsp = W - 40，寄存器和 GS 都已经是被打断时的）：这里来的嵌套 NMI 改道到 repeat
    .global ak_nmi_window
ak_nmi_window:
    cmp qword ptr [rsp + 40 + 16], 0
    jne ak_nmi_repeat
    mov qword ptr [rsp + 40 + 8], 0
    iretq
ak_nmi_repeat:
    mov qword ptr [rsp + 40 + 8], 1
    .global ak_nmi_window_end
ak_nmi_window_end:
    lock inc qword ptr [rip + AK_NMI_REPEATS]
    jmp ak_nmi_body

    // NMI 嵌套测试里的 int3（内核态的 #BP 只有从这里来的才处理完返回）
    .global ak_nmi_test_int3
ak_nmi_test_int3:
    int3
    .global ak_nmi_int3_ret
ak_nmi_int3_ret:
    ret

    // 启动处理器的 NMI 栈、NMI 工作栈、#MC 栈（双重错误和 #DB 的在 boot.rs），每块下面一页保护页
    .section .bss
    .balign 4096
    .global ak_ist_nmi_guard
ak_ist_nmi_guard:
    .skip 4096
    .skip 16 * 1024
    .global ak_ist_nmi_top
ak_ist_nmi_top:
    .global ak_nmi_work_guard
ak_nmi_work_guard:
    .skip 4096
    .skip 32 * 1024
    .global ak_nmi_work_top
ak_nmi_work_top:
    .global ak_ist_mc_guard
ak_ist_mc_guard:
    .skip 4096
    .skip 16 * 1024
    .global ak_ist_mc_top
ak_ist_mc_top:
"#
);

extern "C" {
    static ist_df_top: u8;
    static ist_pf_top: u8;
    static ak_ist_nmi_top: u8;
    static ak_nmi_work_top: u8;
    static ak_ist_mc_top: u8;
    static ak_ist_nmi_guard: u8;
    static ak_nmi_work_guard: u8;
    static ak_ist_mc_guard: u8;
    static ak_nmi_int3_ret: u8;
    fn ak_nmi_test_int3();
    fn ak_syscall_entry();
    pub fn ak_edge_enter_bad_ss(ctx: *mut crate::process::UserCtx) -> u64;
}

// 汇编里直接 `lock inc` 的计数
#[no_mangle]
pub static AK_NMI_NESTED: AtomicU64 = AtomicU64::new(0);
#[no_mangle]
pub static AK_NMI_REDIRECTS: AtomicU64 = AtomicU64::new(0);
#[no_mangle]
pub static AK_NMI_REPEATS: AtomicU64 = AtomicU64::new(0);
/// IST 上的异常（#DB / #DF / #MC）在内核态遇到用户 GS 的次数
#[no_mangle]
pub static AK_IST_GS_WINDOW: AtomicU64 = AtomicU64::new(0);
/// IST 上的异常（#DB / #DF / #MC）在内核态遇到进程的 CR3 的次数（换 CR3 前后的窗口里）
#[no_mangle]
pub static AK_IST_CR3_WINDOW: AtomicU64 = AtomicU64::new(0);

/// 每个 CPU 处理了多少次 NMI（调 [`ak_nmi`] 的次数；嵌套合并的不另算）
pub static NMIS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 其中打断用户态的
pub static NMIS_USER: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 其中打在内核态、GS 却是用户的（swapgs 前后的窗口里，偏执入口换过 GS）
pub static NMIS_WINDOW: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// NMI 处理里 GS 基址不对的次数（应该永远是 0）
pub static GS_BAD: AtomicU64 = AtomicU64::new(0);
/// 进用户态回来以后每 CPU 数据不一致的次数（[`CHECKS`] 打开时检查，应该是 0）
pub static PERCPU_BAD: AtomicU64 = AtomicU64::new(0);
/// 中断打断了正在 IST 栈或中转栈上跑的代码的次数（应该是 0）
pub static IRQ_ON_IST: AtomicU64 = AtomicU64::new(0);
/// iretq 回用户态在 ring 0 出错、按用户态陷入处理的次数
pub static BAD_IRETS: AtomicU64 = AtomicU64::new(0);
/// 跨过 SYSCALL 的单步在内核入口第一条指令上的 #DB（忽略掉）
pub static ENTRY_DB: AtomicU64 = AtomicU64::new(0);
/// 内核态的测试 int3（NMI 嵌套测试用）
pub static KERNEL_BP: AtomicU64 = AtomicU64::new(0);
/// 用户态的机器检查（进程被杀）
pub static MCE_USER: AtomicU64 = AtomicU64::new(0);
/// 不是这个 CPU 的机器检查（广播来的：没有打开报告的有效银行），接着跑
pub static MCE_IGNORED: AtomicU64 = AtomicU64::new(0);
/// 有 VAL 没有 EN 的银行（清掉、不算）
pub static MCE_NOT_ENABLED: AtomicU64 = AtomicU64::new(0);
static LAST_MCE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// `user_trap` 的返回码：用户态被打断但进程没出错（不是这个 CPU 的机器检查），进程接着跑
/// （32 以上、又不是系统调用的码都按“被中断打断”处理，见 process.rs）
pub const RESUME_CODE: u64 = 0x200;

/// 打开额外的一致性检查（edgetest 用；平时关着，省掉每次进出用户态的 rdmsr）
pub static CHECKS: AtomicBool = AtomicBool::new(false);
/// 崩溃了：其余 CPU 收到 NMI 后停下
static STOP: AtomicBool = AtomicBool::new(false);
/// 测试钩子：这个 CPU 下一次 NMI 里先给自己发一个 NMI，再执行一次 int3（返回时解除 NMI 屏蔽）
static NEST_REQ: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
pub static NEST_DONE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 测试钩子：这个 CPU 下一次 NMI 里把 CR2 写成别的值（相当于 NMI 处理里缺了一次页）
pub static CR2_CLOBBER: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// NMI 返回前发现 CR2 变了、改回被打断时的值的次数
pub static NMI_CR2_RESTORED: AtomicU64 = AtomicU64::new(0);

/// 每个 CPU 的 IST 栈、NMI 工作栈和中转栈的范围 [低, 高)，中断栈检查用
static mut RANGES: [[(u64, u64); 6]; MAX_CPUS] = [[(0, 0); 6]; MAX_CPUS];

/// 一个 CPU 的各块栈的栈顶和大小
pub struct Stacks {
    pub rsp0: (u64, u64),
    pub df: (u64, u64),
    pub nmi: (u64, u64),
    pub nmi_work: (u64, u64),
    pub mc: (u64, u64),
    pub db: (u64, u64),
}

fn sym(p: *const u8) -> u64 {
    p as u64
}

/// 启动处理器的栈：都在内核映像里，下面有保护页（L2 沙箱的 guest 是映像的副本，也用这一套）。
pub fn bsp_stacks(rsp0: u64) -> Stacks {
    let top = |p: *const u8| p as u64;
    Stacks {
        rsp0: (rsp0, 64 << 10),
        df: (top(core::ptr::addr_of!(ist_df_top)), 16 << 10),
        nmi: (top(core::ptr::addr_of!(ak_ist_nmi_top)), 16 << 10),
        nmi_work: (top(core::ptr::addr_of!(ak_nmi_work_top)), 32 << 10),
        mc: (top(core::ptr::addr_of!(ak_ist_mc_top)), 16 << 10),
        // boot.rs 里原来给缺页用的那块 IST 栈（缺页不再走 IST，见上面）
        db: (top(core::ptr::addr_of!(ist_pf_top)), 32 << 10),
    }
}

/// 其余 CPU 的栈：从 kstack.rs 分（每块下面都是不映射的保护区），启动它之前由启动处理器调用。
pub fn ap_stacks() -> Stacks {
    let s = |n: usize| (crate::kstack::alloc_forever(n), n as u64);
    Stacks {
        rsp0: s(16 << 10),
        df: s(16 << 10),
        nmi: s(16 << 10),
        nmi_work: s(32 << 10),
        mc: s(16 << 10),
        db: s(16 << 10),
    }
}

/// 启动处理器那几块保护页（paging.rs 把它们设成不映射）
pub fn bsp_guard_pages() -> [u64; 3] {
    [
        sym(core::ptr::addr_of!(ak_ist_nmi_guard)),
        sym(core::ptr::addr_of!(ak_nmi_work_guard)),
        sym(core::ptr::addr_of!(ak_ist_mc_guard)),
    ]
}

pub const BSP_GUARD_NAMES: [&str; 3] = ["NMI stack", "NMI work stack", "machine-check stack"];

/// 第 `c` 个 CPU 内核 GS 的值（它的每 CPU 数据的别名地址，见 sched::set_gs）
fn kgs(c: usize) -> u64 {
    crate::paging::alias(crate::sched::cpu(c) as *const crate::sched::PerCpu as u64)
}

/// 填好第 `c` 个 CPU 各块 IST 栈顶上的数据区，返回 TSS 里 IST1–IST7 的值。
/// 都是别名地址：CPU 在用户的 CR3 下往 IST 栈上压帧，入口代码在换 CR3 之前就要读这些数据区。
pub fn setup(c: usize, s: &Stacks) -> [u64; 7] {
    use crate::paging::alias;
    let g = kgs(c);
    let data = |top: u64| -> u64 {
        let d = (top & !15) - DATA;
        unsafe {
            core::ptr::write_bytes(d as *mut u8, 0, DATA as usize);
            (d as *mut u64).write(g);
        }
        alias(d)
    };
    let df = data(s.df.0);
    let mc = data(s.mc.0);
    let db = data(s.db.0);
    let nmi = data(s.nmi.0);
    let w = data(s.nmi_work.0);
    // FSGSBASE 的开关（[D + 8]、[W + 32]）在这个 CPU 打开 CR4.FSGSBASE 时才置上（见 [`cpu_init`]）
    unsafe {
        (*core::ptr::addr_of_mut!(IST_DATA))[c] = [df, mc, db, w];
    }
    unsafe {
        // [D + 24] = W；[W + 8] NEST、[W + 16] PENDING 清零，[W + 24] 内核 GS
        ((nmi + 24) as *mut u64).write(w);
        ((w + 24) as *mut u64).write(g);
        let r = &mut (*core::ptr::addr_of_mut!(RANGES))[c];
        for (i, (top, size)) in [s.rsp0, s.df, s.nmi, s.nmi_work, s.mc, s.db]
            .iter()
            .enumerate()
        {
            r[i] = (alias(top - size), alias(*top));
        }
    }
    let mut ist = [0u64; 7];
    ist[(IST_DF - 1) as usize] = df;
    ist[(IST_NMI - 1) as usize] = nmi;
    ist[(IST_MC - 1) as usize] = mc;
    ist[(IST_DB - 1) as usize] = db;
    ist
}

fn cpuid(leaf: u32) -> (u32, u32, u32, u32) {
    let r = core::arch::x86_64::__cpuid_count(leaf, 0);
    (r.eax, r.ebx, r.ecx, r.edx)
}

fn mca() -> bool {
    let (_, _, _, edx) = cpuid(1);
    edx & (1 << 7) != 0 && edx & (1 << 14) != 0
}

fn mc_banks() -> u32 {
    if mca() {
        (unsafe { crate::io::rdmsr(MCG_CAP) } & 0xff) as u32
    } else {
        0
    }
}

/// 每个 CPU 上线时调一次：打开机器检查（CR4.MCE；没开的话 #MC 直接让 CPU 关机，也就是三重错误），
/// 让所有 MCA 银行报告错误（MCG_CTL / MCi_CTL 全 1）并清掉旧的状态；RDTSCP 的 TSC_AUX 设成 CPU 编号
/// （用户程序用 `rdtscp` 知道自己在哪个 CPU 上，edgetest 数迁移用）。
pub fn cpu_init(c: usize) {
    unsafe {
        let (_, _, _, edx) = cpuid(1);
        // Intel 广播机器检查：读银行之前会合（见 [`mce_rendezvous`]）
        if c == 0 && mca() && cpuid(0).1 == u32::from_le_bytes(*b"Genu") {
            MC_RENDEZVOUS.store(true, Ordering::Relaxed);
        }
        if mca() {
            let cap = crate::io::rdmsr(MCG_CAP);
            if cap & (1 << 8) != 0 {
                crate::io::wrmsr(MCG_CTL, u64::MAX);
            }
            for i in 0..(cap & 0xff) as u32 {
                crate::io::wrmsr(0x400 + 4 * i, u64::MAX);
                crate::io::wrmsr(0x401 + 4 * i, 0);
            }
            crate::io::wrmsr(MCG_STATUS, 0);
        }
        if edx & (1 << 7) != 0 {
            crate::io::write_cr4(crate::io::read_cr4() | (1 << 6));
        }
        let (_, _, _, edx81) = cpuid(0x8000_0001);
        if edx81 & (1 << 27) != 0 {
            crate::io::wrmsr(MSR_TSC_AUX, c as u64);
        }
        // FSGSBASE（CPUID.7.0:EBX[0]）：用户态能用 rd/wrfsbase、rd/wrgsbase（不用陷进内核改 TLS 指针），
        // 偏执入口不用 rdmsr；内核命令行 `fsgsbase=off` 关掉
        let ebx7 = core::arch::x86_64::__cpuid_count(7, 0).ebx;
        if ebx7 & 1 != 0 && !NO_FSGSBASE.load(Ordering::Relaxed) {
            crate::io::write_cr4(crate::io::read_cr4() | (1 << 16));
            let d = (*core::ptr::addr_of!(IST_DATA))[c];
            for a in &d[..3] {
                ((a + 8) as *mut u64).write(1);
            }
            ((d[3] + 32) as *mut u64).write(1);
            FSGSBASE_CPUS.fetch_add(1, Ordering::Relaxed);
            if c == 0 {
                FSGSBASE.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// 每个 CPU 的 IST 数据区（#DF、#MC、#DB 的 D 和 NMI 工作栈的 W，别名地址）
static mut IST_DATA: [[u64; 4]; MAX_CPUS] = [[0; 4]; MAX_CPUS];
/// 开了 FSGSBASE（启动处理器上；别的 CPU 和它一样）
static FSGSBASE: AtomicBool = AtomicBool::new(false);
/// 打开了 FSGSBASE 的 CPU 数
pub static FSGSBASE_CPUS: AtomicU64 = AtomicU64::new(0);
/// 内核命令行 `fsgsbase=off`
pub static NO_FSGSBASE: AtomicBool = AtomicBool::new(false);

/// 用户态能不能自己读写 FS / GS 基址（CR4.FSGSBASE 开着）：进出用户态时要把它们存回线程
pub fn fsgsbase_on() -> bool {
    FSGSBASE.load(Ordering::Relaxed)
}

/// 机器检查隔离掉的坏页数（[`user_trap_fixup`]）
pub static MCE_POISONED: AtomicU64 = AtomicU64::new(0);
/// 轮询读到的可纠正错误数（[`mce_poll`]）
pub static MCE_CORRECTED: AtomicU64 = AtomicU64::new(0);
/// 最近一次可纠正错误：(CPU, 银行, 状态, 地址)
static LAST_CE: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// 轮询这个 CPU 的 MCA 银行里的可纠正错误（有效、不是 UC 的；它们不触发 #MC，和 Linux 的 machine_check_poll
/// 一样定时读、记下、清掉）。返回这次读到几个。只在普通的内核线程里调（关着中断读写 MSR）。
pub fn mce_poll(c: usize) -> u32 {
    if !mca() {
        return 0;
    }
    let mut n = 0;
    let irq = crate::sync::irq_save();
    unsafe {
        for i in 0..mc_banks() {
            let st = crate::io::rdmsr(0x401 + 4 * i);
            if st & (1 << 63) == 0 || st & (1 << 61) != 0 {
                continue;
            }
            let addr = if st & (1 << 58) != 0 {
                crate::io::rdmsr(0x402 + 4 * i)
            } else {
                0
            };
            crate::io::wrmsr(0x401 + 4 * i, 0);
            LAST_CE[0].store(c as u64, Ordering::Relaxed);
            LAST_CE[1].store(i as u64, Ordering::Relaxed);
            LAST_CE[2].store(st, Ordering::Relaxed);
            LAST_CE[3].store(addr, Ordering::Relaxed);
            n += 1;
        }
    }
    crate::sync::irq_restore(irq);
    if n > 0 {
        MCE_CORRECTED.fetch_add(n as u64, Ordering::Relaxed);
        let (c, b, st, a) = last_corrected();
        crate::println!(
            "[mce]  corrected error on cpu {c}: bank {b} status={st:#x} addr={a:#x} ({} so far)",
            MCE_CORRECTED.load(Ordering::Relaxed)
        );
    }
    n
}

/// 最近一次可纠正错误：(CPU, 银行, 状态, 地址)
pub fn last_corrected() -> (u64, u64, u64, u64) {
    (
        LAST_CE[0].load(Ordering::Relaxed),
        LAST_CE[1].load(Ordering::Relaxed),
        LAST_CE[2].load(Ordering::Relaxed),
        LAST_CE[3].load(Ordering::Relaxed),
    )
}

/// 每个 CPU 一个轮询可纠正错误的线程（钉在那个 CPU 上），隔 `ms` 毫秒读一遍银行
pub fn start_mce_poll(ms: u64) {
    if !mca() || ms == 0 {
        return;
    }
    for c in 0..crate::sched::ncpus() {
        crate::sched::spawn(&alloc::format!("mce-poll{c}"), 3, Some(c), move || loop {
            crate::sched::sleep_ms(ms);
            mce_poll(c);
        });
    }
}

/// 一次机器检查的记录
#[derive(Clone, Copy, Default, Debug)]
pub struct Mce {
    pub bank: u32,
    pub status: u64,
    pub addr: u64,
    pub mcg_status: u64,
}

impl Mce {
    /// 处理器现场坏了（PCC）：不能只杀进程
    pub fn fatal(&self) -> bool {
        self.status & (1 << 57) != 0
    }
}

/// 读出第一个有效（VAL）且打开了报告（EN）的 MCA 银行，清掉所有有效银行的状态和 MCG_STATUS
/// （不清 MCIP 的话下一次机器检查会直接关机）。有 VAL 没有 EN 的银行不算（Linux 也不管它们：
/// Intel 把一个 CPU 上的机器检查广播给所有 CPU 时，别的 CPU 上就是这样的银行，或者干脆没有有效银行）。
/// 找到的那个另外记一份（[`last_mce`]），崩溃转储用：银行在这里已经清了。
pub fn mce_take() -> Mce {
    let mut m = Mce::default();
    unsafe {
        if !mca() {
            return m;
        }
        m.mcg_status = crate::io::rdmsr(MCG_STATUS);
        let mut found = false;
        for i in 0..mc_banks() {
            let st = crate::io::rdmsr(0x401 + 4 * i);
            if st & (1 << 63) == 0 {
                continue;
            }
            if st & (1 << 60) == 0 {
                MCE_NOT_ENABLED.fetch_add(1, Ordering::Relaxed);
                crate::io::wrmsr(0x401 + 4 * i, 0);
                continue;
            }
            if !found {
                found = true;
                m.bank = i;
                m.status = st;
                // ADDRV（bit 58）才有地址
                if st & (1 << 58) != 0 {
                    m.addr = crate::io::rdmsr(0x402 + 4 * i);
                }
            }
            crate::io::wrmsr(0x401 + 4 * i, 0);
        }
        crate::io::wrmsr(MCG_STATUS, 0);
    }
    if m.status != 0 {
        LAST_MCE[0].store(m.bank as u64, Ordering::Relaxed);
        LAST_MCE[1].store(m.status, Ordering::Relaxed);
        LAST_MCE[2].store(m.addr, Ordering::Relaxed);
        LAST_MCE[3].store(m.mcg_status, Ordering::Relaxed);
    }
    m
}

/// 最近一次 [`mce_take`] 找到的机器检查（崩溃转储用；处理器现场坏了的用户态机器检查先读走了银行）
pub fn last_mce() -> Mce {
    Mce {
        bank: LAST_MCE[0].load(Ordering::Relaxed) as u32,
        status: LAST_MCE[1].load(Ordering::Relaxed),
        addr: LAST_MCE[2].load(Ordering::Relaxed),
        mcg_status: LAST_MCE[3].load(Ordering::Relaxed),
    }
}

// ------------------------------------------------------------------ 机器检查的会合（Monarch）
//
// Intel 把机器检查广播给所有 CPU，银行可能是几个 CPU 共用的（一个核的两个线程、整个封装的非核心部分）：
// 各读各的话，共用银行上的错误谁先读到算谁的，可能被一个跟它无关的 CPU 先读走、清掉。和 Linux 的
// `mce_start` / `mce_end` 一样：
// 1. 进来的 CPU 报到（CALLIN 加一，拿到自己的序号），等所有 CPU 都到（最多 [`MC_TIMEOUT_MS`]，
//    非广播的机器检查别的 CPU 不会来，到时间就按已经到的算）；
// 2. 按序号一个一个地读、清自己的银行（第一个到的——Monarch——先读，共用银行上的错误归它）；
// 3. Monarch 等大家都读完，看所有 CPU 的记录里最重的：有处理器现场坏了的（PCC）或者打在内核态的，
//    记下“要停机”，然后放大家走；
// 4. 每个 CPU 按自己读到的记录处理（用户态的杀进程、不是自己的接着跑、内核态的停机）；要停机、
//    自己又没有要处理的错误的 CPU 原地等停机的 NMI。最后一个出去的清掉计数。
// 只在 Intel 的 CPU 上会合（AMD 不广播，每个 CPU 的 #MC 是它自己的）。

/// 等别的 CPU 报到、轮到自己读银行、等 Monarch 放行，各最多多久
const MC_TIMEOUT_MS: u64 = 500;
/// 会合打开着（Intel，开机时判断）
static MC_RENDEZVOUS: AtomicBool = AtomicBool::new(false);
static MC_CALLIN: AtomicU64 = AtomicU64::new(0);
/// 读完银行的 CPU 数（也是下一个该读的序号减一）
static MC_READ: AtomicU64 = AtomicU64::new(0);
static MC_OUT: AtomicU64 = AtomicU64::new(0);
/// Monarch 放行的次数（每轮加一）
static MC_GEN: AtomicU64 = AtomicU64::new(0);
/// 这一轮报到的 CPU 数（Monarch 定）
static MC_ARRIVED: AtomicU64 = AtomicU64::new(0);
/// 这一轮有人的记录要停机
static MC_PANIC: AtomicBool = AtomicBool::new(false);
/// 每个 CPU 这一轮读到的：(状态, 是不是要停机的)
static MC_REC: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 会合了几轮、最近一轮几个 CPU 到了、Monarch 是哪个 CPU、等超时的次数（edgetest 看）
pub static MCE_ROUNDS: AtomicU64 = AtomicU64::new(0);
pub static MCE_LAST_ARRIVED: AtomicU64 = AtomicU64::new(0);
pub static MCE_LAST_MONARCH: AtomicU64 = AtomicU64::new(0);
pub static MCE_RV_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

/// 自旋等 `cond`，最多 [`MC_TIMEOUT_MS`]（按 TSC，不靠时钟中断）；超时返回 false
fn mc_wait(cond: impl Fn() -> bool) -> bool {
    let per_ms = crate::clock::tsc_per_ms().max(1);
    let end = unsafe { core::arch::x86_64::_rdtsc() } + MC_TIMEOUT_MS * per_ms;
    while !cond() {
        if unsafe { core::arch::x86_64::_rdtsc() } > end {
            MCE_RV_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

/// 机器检查的入口（内核态和用户态都从这里读银行）：多 CPU 的 Intel 上先会合，按顺序读银行，
/// 返回这个 CPU 自己读到的记录。`kernel` 是被打断的是不是内核态（内核态的有效记录要停机）。
pub fn mce_rendezvous(kernel: bool) -> Mce {
    let n = crate::sched::ncpus().min(MAX_CPUS) as u64;
    if n < 2 || !MC_RENDEZVOUS.load(Ordering::Relaxed) {
        return mce_take();
    }
    let c = cpu_by_apic();
    let gen = MC_GEN.load(Ordering::Acquire);
    let order = MC_CALLIN.fetch_add(1, Ordering::AcqRel) + 1;
    mc_wait(|| MC_CALLIN.load(Ordering::Acquire) >= n);
    // 轮到自己再读（序号 1 的 Monarch 先读）
    mc_wait(|| MC_READ.load(Ordering::Acquire) >= order - 1);
    let m = mce_take();
    let stop = !mce_not_ours(&m) && (m.fatal() || kernel || m.mcg_status & 1 == 0 && m.status == 0);
    MC_REC[c].store(m.status | stop as u64, Ordering::Relaxed);
    if stop {
        MC_PANIC.store(true, Ordering::Release);
    }
    MC_READ.fetch_add(1, Ordering::AcqRel);
    if order == 1 {
        // Monarch：等报到了的都读完（晚到的不等），看最重的，放行
        let arrived = MC_CALLIN.load(Ordering::Acquire);
        mc_wait(|| MC_READ.load(Ordering::Acquire) >= arrived);
        MC_ARRIVED.store(arrived, Ordering::Relaxed);
        MCE_ROUNDS.fetch_add(1, Ordering::Relaxed);
        MCE_LAST_ARRIVED.store(arrived, Ordering::Relaxed);
        MCE_LAST_MONARCH.store(c as u64, Ordering::Relaxed);
        MC_GEN.fetch_add(1, Ordering::AcqRel);
    } else {
        mc_wait(|| MC_GEN.load(Ordering::Acquire) != gen);
    }
    let panic = MC_PANIC.load(Ordering::Acquire);
    // 最后一个出去的清掉这一轮的计数
    let arrived = MC_ARRIVED.load(Ordering::Relaxed).max(1);
    if MC_OUT.fetch_add(1, Ordering::AcqRel) + 1 >= arrived {
        MC_CALLIN.store(0, Ordering::Release);
        MC_READ.store(0, Ordering::Release);
        MC_OUT.store(0, Ordering::Release);
        MC_PANIC.store(false, Ordering::Release);
    }
    if panic && !stop {
        // 别的 CPU 的记录要停机：它停机时经 NMI 让这个 CPU 也停下（等一会儿，不算超时）
        let per_ms = crate::clock::tsc_per_ms().max(1);
        let end = unsafe { core::arch::x86_64::_rdtsc() } + 4 * MC_TIMEOUT_MS * per_ms;
        while unsafe { core::arch::x86_64::_rdtsc() } < end {
            core::hint::spin_loop();
        }
    }
    m
}

/// 这次机器检查不是这个 CPU 的（没有打开报告的有效银行）、而且能从被打断的地方接着跑（MCG_STATUS.RIPV）
fn mce_not_ours(m: &Mce) -> bool {
    m.status == 0 && m.mcg_status & 1 != 0
}

/// 地址是不是规范的（第 47 位往上全是它的符号扩展）
pub fn canonical(a: u64) -> bool {
    ((a as i64) << 16 >> 16) as u64 == a
}

/// 不靠 GS 找出当前 CPU 的编号（本地 APIC ID 对照每 CPU 数据里记的）：NMI 和检查里用，
/// 这样 GS 万一不对也能发现，而不是先崩在读 GS 上。
fn cpu_by_apic() -> usize {
    if !crate::apic::enabled() {
        return 0;
    }
    let id = crate::apic::id();
    let n = crate::sched::ncpus().min(MAX_CPUS);
    (0..n)
        .find(|&i| crate::sched::cpu(i).apic_id == id)
        .unwrap_or(0)
}

fn gs_base() -> u64 {
    unsafe { crate::io::rdmsr(MSR_GS_BASE) }
}

fn gs0() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, gs:[0]", out(reg) v, options(nostack, readonly, preserves_flags)) };
    v
}

/// NMI 处理函数（在 NMI 工作栈上，GS 已经是内核的）。只做不拿锁的事。
/// `swapped`：进来时 GS 是用户的、入口换过。
#[no_mangle]
extern "C" fn ak_nmi(f: &mut Frame, swapped: u32) {
    // 被打断的可能是缺页处理还没读 CR2 的那几条指令：NMI 处理里要是缺了页（CR2 被改写），
    // 返回前改回来（和 Linux 的 nmi_cr2 一样）
    let cr2 = read_cr2();
    let c = cpu_by_apic();
    if STOP.load(Ordering::Relaxed) {
        crate::io::halt_forever();
    }
    nmi_body(f, swapped, c);
    if CR2_CLOBBER[c].swap(false, Ordering::AcqRel) {
        write_cr2(cr2 ^ 0x5a5a_5000);
    }
    if read_cr2() != cr2 {
        write_cr2(cr2);
        NMI_CR2_RESTORED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn read_cr2() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

pub fn write_cr2(v: u64) {
    unsafe { asm!("mov cr2, {}", in(reg) v, options(nomem, nostack, preserves_flags)) };
}

fn nmi_body(f: &mut Frame, swapped: u32, c: usize) {
    NMIS[c].fetch_add(1, Ordering::Relaxed);
    if f.cs & 3 == 3 {
        NMIS_USER[c].fetch_add(1, Ordering::Relaxed);
    } else if swapped != 0 {
        NMIS_WINDOW[c].fetch_add(1, Ordering::Relaxed);
    }
    let want = kgs(c);
    if gs_base() != want || gs0() != want {
        GS_BAD.fetch_add(1, Ordering::Relaxed);
    }
    if NEST_REQ[c].swap(false, Ordering::AcqRel) {
        // 先给自己发一个 NMI（NMI 还屏蔽着，它挂起），再来一次 int3：int3 返回的 iretq 解除屏蔽，
        // 挂起的 NMI 马上进来，正好嵌套在这一层里
        crate::apic::send_nmi(crate::sched::cpu(c).apic_id);
        nmi_test_int3();
        NEST_DONE[c].fetch_add(1, Ordering::Relaxed);
    }
}

fn nmi_test_int3() {
    unsafe { ak_nmi_test_int3() }
}

/// 内核态的异常（idt.rs 的 `isr_common` 和上面的偏执入口调过来）：只有两种是预期的、处理完返回，
/// 其余的打印、写崩溃记录、停机（crash.rs）。
#[no_mangle]
extern "C" fn ak_kernel_trap(f: &mut Frame) {
    match f.vector {
        // NMI 嵌套测试里的 int3
        3 if f.rip == sym(core::ptr::addr_of!(ak_nmi_int3_ret)) => {
            KERNEL_BP.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // 用户程序带着 TF 执行 SYSCALL：有的 CPU 在内核入口第一条指令上报单步（这时 GS 还是用户的，
        // 偏执入口已经处理）。FMASK 已经清了 TF，忽略这一次就行
        1 if f.rip == crate::paging::alias(ak_syscall_entry as *const () as u64) => {
            f.rflags &= !(1 << 8);
            unsafe {
                asm!("mov {0}, 0xFFFF0FF0", "mov dr6, {0}", out(reg) _, options(nomem, nostack))
            };
            ENTRY_DB.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // 机器检查不是这个 CPU 的（广播来的）、能接着跑：忽略
        18 if mce_not_ours(&mce_rendezvous(true)) => {
            MCE_IGNORED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        _ => {}
    }
    crate::crash::exception(f)
}

/// `iretq` 回用户态时在 ring 0 出错（idt.rs 的桩已经 `swapgs`）：出错的“现场”其实是 iret 帧里
/// 要回去的用户态，取出用户的 RIP / RFLAGS / RSP，按用户态陷入处理（杀进程），内核照常运行。
#[no_mangle]
extern "C" fn ak_bad_iret(f: &mut Frame) -> ! {
    BAD_IRETS.fetch_add(1, Ordering::Relaxed);
    unsafe {
        let fr = f.rsp as *const u64;
        f.rip = fr.read();
        f.cs = fr.add(1).read();
        f.rflags = fr.add(2).read();
        f.rsp = fr.add(3).read();
        f.ss = fr.add(4).read();
    }
    crate::process::user_trap(f)
}

/// 用户态陷入时按向量补充现场（process.rs 的 `user_trap` 调），返回给进程运行时的码（平时就是向量号）：
/// #MC 读出银行状态放进错误码和 cr2，处理器现场坏了的话整个内核停机，不是这个 CPU 的（广播）
/// 就当成被中断打断、进程接着跑；#DB 清 DR6。
pub fn user_trap_fixup(f: &Frame, error: &mut u64, cr2: &mut u64) -> u64 {
    match f.vector {
        18 => {
            let m = mce_rendezvous(false);
            if mce_not_ours(&m) {
                MCE_IGNORED.fetch_add(1, Ordering::Relaxed);
                return RESUME_CODE;
            }
            if m.fatal() || m.mcg_status & 1 == 0 && m.status == 0 {
                crate::crash::exception(f);
            }
            MCE_USER.fetch_add(1, Ordering::Relaxed);
            // 不可纠正、银行里有物理地址（ADDRV）：那一页不再分配出去（坏页隔离；用它的进程这就被杀掉）
            if m.status & (1 << 61) != 0 && m.status & (1 << 58) != 0 && crate::mm::poison(m.addr) {
                MCE_POISONED.fetch_add(1, Ordering::Relaxed);
            }
            *error = m.status;
            *cr2 = m.addr;
        }
        1 => unsafe {
            asm!("mov {0}, 0xFFFF0FF0", "mov dr6, {0}", out(reg) _, options(nomem, nostack));
        },
        _ => {}
    }
    f.vector
}

/// 崩溃时让其余 CPU 停下（NMI 不受关中断影响），免得它们继续往控制台和磁盘写。
pub fn stop_other_cpus() {
    if crate::apic::enabled() && crate::sched::ncpus() > 1 {
        STOP.store(true, Ordering::SeqCst);
        crate::apic::send_nmi_others();
    }
}

/// 测试：在内核态 `swapgs` 换成用户的 GS（关着中断，和 SYSCALL 入口、回用户态前的窗口一样），
/// 给自己发一个 NMI、空转等它进来，再换回来。返回窗口里处理了几次 NMI。
pub fn nmi_in_swapgs_window() -> u64 {
    let c = cpu_by_apic();
    let me = crate::sched::cpu(c).apic_id;
    let w = &NMIS_WINDOW[c];
    let before = w.load(Ordering::Relaxed);
    let irq = crate::sync::irq_save();
    unsafe {
        asm!("swapgs", options(nomem, nostack, preserves_flags));
        // send_nmi 和下面的空转都不碰 GS
        crate::apic::send_nmi(me);
        for _ in 0..200_000 {
            if w.load(Ordering::Relaxed) != before {
                break;
            }
            core::hint::spin_loop();
        }
        asm!("swapgs", options(nomem, nostack, preserves_flags));
    }
    crate::sync::irq_restore(irq);
    w.load(Ordering::Relaxed) - before
}

/// 测试钩子：第 `c` 个 CPU 的下一次 NMI 做一次嵌套
pub fn request_nest(c: usize) {
    NEST_REQ[c].store(true, Ordering::Release);
}

// ------------------------------------------------------------------ 一致性检查

/// `Process::enter` 从用户态回来以后（还关着中断）：GS 基址必须是这个 CPU 的每 CPU 数据，
/// 每 CPU 数据里的编号和现场指针必须是这个 CPU、这个进程的（进程可能上一次在别的 CPU 上跑）。
pub fn after_user(ctx: *const crate::process::UserCtx) {
    if !CHECKS.load(Ordering::Relaxed) {
        return;
    }
    let c = cpu_by_apic();
    let me = crate::sched::this_percpu();
    if gs_base() != kgs(c) || gs0() != kgs(c) || me.user_ctx != ctx as u64 || me.index != c {
        PERCPU_BAD.fetch_add(1, Ordering::Relaxed);
    }
}

/// 内核态被中断（idt.rs 的 `ak_irq`）：被打断的栈不应该是这个 CPU 的 IST 栈或中转栈
/// （那些地方都关着中断跑，离开之前不开中断）。
pub fn check_irq_stack(rsp: u64) {
    if !CHECKS.load(Ordering::Relaxed) {
        return;
    }
    let c = crate::sched::this_cpu();
    let r = unsafe { &(*core::ptr::addr_of!(RANGES))[c] };
    if r.iter().any(|&(lo, hi)| rsp >= lo && rsp < hi) {
        IRQ_ON_IST.fetch_add(1, Ordering::Relaxed);
    }
}

/// 一行统计（edgetest 打印）
pub fn summary() -> alloc::string::String {
    let n = crate::sched::ncpus();
    let per: alloc::vec::Vec<alloc::string::String> = (0..n)
        .map(|c| {
            alloc::format!(
                "{}/{}/{}",
                NMIS[c].load(Ordering::Relaxed),
                NMIS_USER[c].load(Ordering::Relaxed),
                NMIS_WINDOW[c].load(Ordering::Relaxed)
            )
        })
        .collect();
    alloc::format!(
        "nmis(total/user/in swapgs window) {} nested {} redirected {} repeats {} ist_gs_fixed {} gs_bad {} percpu_bad {} irq_on_ist {} bad_irets {} entry_db {} kernel_bp {} mce_user {} mce_ignored {}",
        per.join(" "),
        AK_NMI_NESTED.load(Ordering::Relaxed),
        AK_NMI_REDIRECTS.load(Ordering::Relaxed),
        AK_NMI_REPEATS.load(Ordering::Relaxed),
        AK_IST_GS_WINDOW.load(Ordering::Relaxed),
        GS_BAD.load(Ordering::Relaxed),
        PERCPU_BAD.load(Ordering::Relaxed),
        IRQ_ON_IST.load(Ordering::Relaxed),
        BAD_IRETS.load(Ordering::Relaxed),
        ENTRY_DB.load(Ordering::Relaxed),
        KERNEL_BP.load(Ordering::Relaxed),
        MCE_USER.load(Ordering::Relaxed),
        MCE_IGNORED.load(Ordering::Relaxed),
    )
}
