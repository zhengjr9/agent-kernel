//! 进出内核的边界测试（edgetest.rs 用）：第一个参数选做什么。
//!
//! - `stress N`：N 轮，每轮在所有通用寄存器（rax / rcx / r11 以外）和 16 个 XMM 寄存器里放上已知的值，
//!   做一次系统调用、再空转一会儿（让时钟中断和 NMI 打进来），检查值都没变；每 8 轮睡 1 毫秒，
//!   让线程换 CPU，用 `rdtscp`（内核把 TSC_AUX 设成 CPU 编号）记下跑过哪些 CPU、换了几次；
//! - `int3` / `ud2`：断点、非法指令（应该被杀，退出码 133 / 132）；
//! - `tf`：设 TF 单步（#DB，应该被杀，133）；
//! - `tfsys`：设 TF 后紧接着 SYSCALL（有的 CPU 在内核入口报单步，内核应该忽略），应该正常退出；
//! - `spin`：一直在用户态空转（机器检查测试用）。
#![no_std]
#![no_main]
use ak_user::println;
use core::arch::{asm, global_asm};

global_asm!(
    r#"
    .section .text
    .global edge_regcheck
// edge_regcheck(rdi = 种子, rsi = 系统调用号或 -1, rdx = 空转圈数) -> rax：0 表示所有寄存器原样
edge_regcheck:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    push rdi
    push rsi
    push rdx
    sub rsp, 512
    mov rax, 0x1111111111111111
    mov rbx, rdi
    add rbx, rax
    mov rbp, rbx
    add rbp, rax
    mov rsi, rbp
    add rsi, rax
    mov rdx, rsi
    add rdx, rax
    mov r8, rdx
    add r8, rax
    mov r9, r8
    add r9, rax
    mov r10, r9
    add r10, rax
    mov r12, r10
    add r12, rax
    mov r13, r12
    add r13, rax
    mov r14, r13
    add r14, rax
    mov r15, r14
    add r15, rax
    mov [rsp + 256], rbx
    mov [rsp + 264], rbp
    mov [rsp + 272], rdi
    mov [rsp + 280], rsi
    mov [rsp + 288], rdx
    mov [rsp + 296], r8
    mov [rsp + 304], r9
    mov [rsp + 312], r10
    mov [rsp + 320], r12
    mov [rsp + 328], r13
    mov [rsp + 336], r14
    mov [rsp + 344], r15
    movq xmm0, rbx
    pshufd xmm0, xmm0, 68
    movdqa [rsp + 0], xmm0
    movq xmm1, rbp
    pshufd xmm1, xmm1, 68
    movdqa [rsp + 16], xmm1
    movq xmm2, rdi
    pshufd xmm2, xmm2, 68
    movdqa [rsp + 32], xmm2
    movq xmm3, rsi
    pshufd xmm3, xmm3, 68
    movdqa [rsp + 48], xmm3
    movq xmm4, rdx
    pshufd xmm4, xmm4, 68
    movdqa [rsp + 64], xmm4
    movq xmm5, r8
    pshufd xmm5, xmm5, 68
    movdqa [rsp + 80], xmm5
    movq xmm6, r9
    pshufd xmm6, xmm6, 68
    movdqa [rsp + 96], xmm6
    movq xmm7, r10
    pshufd xmm7, xmm7, 68
    movdqa [rsp + 112], xmm7
    movq xmm8, r12
    pshufd xmm8, xmm8, 68
    movdqa [rsp + 128], xmm8
    movq xmm9, r13
    pshufd xmm9, xmm9, 68
    movdqa [rsp + 144], xmm9
    movq xmm10, r14
    pshufd xmm10, xmm10, 68
    movdqa [rsp + 160], xmm10
    movq xmm11, r15
    pshufd xmm11, xmm11, 68
    movdqa [rsp + 176], xmm11
    movq xmm12, rbx
    pshufd xmm12, xmm12, 27
    movdqa [rsp + 192], xmm12
    movq xmm13, rbp
    pshufd xmm13, xmm13, 27
    movdqa [rsp + 208], xmm13
    movq xmm14, rdi
    pshufd xmm14, xmm14, 27
    movdqa [rsp + 224], xmm14
    movq xmm15, rsi
    pshufd xmm15, xmm15, 27
    movdqa [rsp + 240], xmm15
    mov rax, [rsp + 520]
    cmp rax, -1
    je 2f
    syscall
    jmp 3f
2:
    mov rax, [rsp + 512]
1:
    dec rax
    jnz 1b
3:
    xor r11, r11
    mov rcx, rbx
    xor rcx, [rsp + 256]
    or r11, rcx
    mov rcx, rbp
    xor rcx, [rsp + 264]
    or r11, rcx
    mov rcx, rdi
    xor rcx, [rsp + 272]
    or r11, rcx
    mov rcx, rsi
    xor rcx, [rsp + 280]
    or r11, rcx
    mov rcx, rdx
    xor rcx, [rsp + 288]
    or r11, rcx
    mov rcx, r8
    xor rcx, [rsp + 296]
    or r11, rcx
    mov rcx, r9
    xor rcx, [rsp + 304]
    or r11, rcx
    mov rcx, r10
    xor rcx, [rsp + 312]
    or r11, rcx
    mov rcx, r12
    xor rcx, [rsp + 320]
    or r11, rcx
    mov rcx, r13
    xor rcx, [rsp + 328]
    or r11, rcx
    mov rcx, r14
    xor rcx, [rsp + 336]
    or r11, rcx
    mov rcx, r15
    xor rcx, [rsp + 344]
    or r11, rcx
    pcmpeqb xmm0, [rsp + 0]
    pmovmskb ecx, xmm0
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm1, [rsp + 16]
    pmovmskb ecx, xmm1
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm2, [rsp + 32]
    pmovmskb ecx, xmm2
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm3, [rsp + 48]
    pmovmskb ecx, xmm3
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm4, [rsp + 64]
    pmovmskb ecx, xmm4
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm5, [rsp + 80]
    pmovmskb ecx, xmm5
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm6, [rsp + 96]
    pmovmskb ecx, xmm6
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm7, [rsp + 112]
    pmovmskb ecx, xmm7
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm8, [rsp + 128]
    pmovmskb ecx, xmm8
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm9, [rsp + 144]
    pmovmskb ecx, xmm9
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm10, [rsp + 160]
    pmovmskb ecx, xmm10
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm11, [rsp + 176]
    pmovmskb ecx, xmm11
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm12, [rsp + 192]
    pmovmskb ecx, xmm12
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm13, [rsp + 208]
    pmovmskb ecx, xmm13
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm14, [rsp + 224]
    pmovmskb ecx, xmm14
    xor ecx, 0xffff
    or r11, rcx
    pcmpeqb xmm15, [rsp + 240]
    pmovmskb ecx, xmm15
    xor ecx, 0xffff
    or r11, rcx
    mov rax, r11
    add rsp, 512
    pop rdx
    pop rsi
    pop rdi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    ret

"#
);

extern "C" {
    fn edge_regcheck(seed: u64, nr: u64, spin: u64) -> u64;
}

fn rdtscp_ok() -> bool {
    let r = core::arch::x86_64::__cpuid_count(0x8000_0001, 0);
    r.edx & (1 << 27) != 0
}

fn cpu() -> u32 {
    let aux: u32;
    unsafe { asm!("rdtscp", out("eax") _, out("edx") _, out("ecx") aux, options(nomem, nostack)) };
    aux
}

fn stress(rounds: u64) -> i32 {
    let tsc = rdtscp_ok();
    let mut seen = 0u64;
    let mut last = u32::MAX;
    let mut moves = 0u64;
    let mut seed = ak_user::getpid() as u64 * 0x9E37_79B9_7F4A_7C15;
    for i in 0..rounds {
        seed = seed.rotate_left(7) ^ i;
        let a = unsafe { edge_regcheck(seed, ak_user::SYS_GETPID, 0) };
        let b = unsafe { edge_regcheck(!seed, u64::MAX, 20_000) };
        if a != 0 || b != 0 {
            println!(
                "edge: register corrupted in round {i}: syscall diff {a:#x}, spin diff {b:#x}"
            );
            return 1;
        }
        if tsc {
            let c = cpu();
            if c < 64 {
                seen |= 1 << c;
            }
            if last != u32::MAX && c != last {
                moves += 1;
            }
            last = c;
        }
        if i % 8 == 7 {
            ak_user::sleep_ms(1);
        }
    }
    println!(
        "edge: stress ok: {rounds} rounds, registers and xmm intact, cpus {seen:#x}, migrations {moves}"
    );
    0
}

fn main(args: &[&str], _env: &[&str]) -> i32 {
    let what = args.get(1).copied().unwrap_or("stress");
    unsafe {
        match what {
            "stress" => return stress(args.get(2).and_then(|n| n.parse().ok()).unwrap_or(100)),
            "int3" => asm!("int3"),
            "ud2" => asm!("ud2"),
            "tf" => asm!(
                "pushfq",
                "or qword ptr [rsp], 0x100",
                "popfq",
                "nop",
                "nop",
                "nop"
            ),
            "tfsys" => {
                let r: i64;
                asm!("pushfq", "or qword ptr [rsp], 0x100", "popfq", "syscall",
                     inlateout("rax") ak_user::SYS_GETPID as i64 => r, lateout("rcx") _, lateout("r11") _);
                println!("edge: survived a single step across syscall (getpid = {r})");
                return 0;
            }
            "spin" => {
                println!("edge: spinning in user mode");
                let mut x = 0u64;
                loop {
                    x = core::hint::black_box(x.wrapping_add(1));
                }
            }
            _ => {
                println!("edge: unknown test {what}");
                return 2;
            }
        }
    }
    println!("edge: {what} did not trap");
    3
}

ak_user::entry!(main);
