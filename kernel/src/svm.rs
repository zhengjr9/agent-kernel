//! AMD-V（SVM）嵌套虚拟化：本内核作为 L1 hypervisor，用 VMRUN 运行一个 L2 guest。
//! guest 程序和自检步骤见 `l2.rs`；这里负责 VMCB、嵌套页表（NPT）和退出处理。
//!
//! 这条路径在 GitHub Actions 的 AMD EPYC 机器上用 KVM（nested=1）验证；QEMU TCG 的 `-cpu max` 也模拟 SVM。
use crate::io::*;
use crate::l2::{self, Page, GUEST_PAGES};
use core::arch::asm;
use core::arch::x86_64::__cpuid;

const MSR_EFER: u32 = 0xC000_0080;
const MSR_VM_CR: u32 = 0xC001_0114;
const MSR_VM_HSAVE_PA: u32 = 0xC001_0117;
const EFER_SVME: u64 = 1 << 12;
const VM_CR_SVMDIS: u64 = 1 << 4;

pub const EXIT_HLT: u64 = 0x78;
pub const EXIT_SHUTDOWN: u64 = 0x7F;
pub const EXIT_VMMCALL: u64 = 0x81;
pub const EXIT_NPF: u64 = 0x400;
pub const EXIT_INVALID: u64 = u64::MAX;

static mut HSAVE: Page = Page([0; 4096]);
static mut VMCB: Page = Page([0; 4096]);
static mut IOPM: [Page; 3] = [Page([0; 4096]), Page([0; 4096]), Page([0; 4096])];
static mut MSRPM: [Page; 2] = [Page([0; 4096]), Page([0; 4096])];
// 嵌套页表：PML4 → PDPT → PD → PT（4 KiB 页）
static mut NPT: [Page; 4] = [
    Page([0; 4096]),
    Page([0; 4096]),
    Page([0; 4096]),
    Page([0; 4096]),
];

pub struct SvmStatus {
    /// on / unsupported / disabled
    pub state: &'static str,
    pub nested_paging: bool,
    pub next_rip: bool,
    pub asids: u32,
}

fn is_amd() -> bool {
    #[allow(unused_unsafe)]
    let c = unsafe { __cpuid(0) };
    // "AuthenticAMD"
    c.ebx == 0x6874_7541 && c.edx == 0x6974_6e65 && c.ecx == 0x444d_4163
}

/// 检测并打开 SVM（EFER.SVME + 主机保存区）。
pub fn probe_and_enable() -> SvmStatus {
    let off = |s| SvmStatus {
        state: s,
        nested_paging: false,
        next_rip: false,
        asids: 0,
    };
    if !is_amd() {
        return off("unsupported");
    }
    #[allow(unused_unsafe)]
    let ext = unsafe { __cpuid(0x8000_0001) };
    if ext.ecx & (1 << 2) == 0 {
        return off("unsupported");
    }
    unsafe {
        if rdmsr(MSR_VM_CR) & VM_CR_SVMDIS != 0 {
            return off("disabled");
        }
        #[allow(unused_unsafe)]
        let f = __cpuid(0x8000_000A);
        wrmsr(MSR_EFER, rdmsr(MSR_EFER) | EFER_SVME);
        wrmsr(MSR_VM_HSAVE_PA, core::ptr::addr_of!(HSAVE) as u64);
        SvmStatus {
            state: "on",
            nested_paging: f.edx & 1 != 0,
            next_rip: f.edx & (1 << 3) != 0,
            asids: f.ebx,
        }
    }
}

// ------------------------------------------------------------------ VMCB 读写

unsafe fn vmcb() -> *mut u8 {
    core::ptr::addr_of_mut!(VMCB) as *mut u8
}
unsafe fn w16(off: usize, v: u16) {
    (vmcb().add(off) as *mut u16).write_volatile(v)
}
unsafe fn w32(off: usize, v: u32) {
    (vmcb().add(off) as *mut u32).write_volatile(v)
}
unsafe fn w64(off: usize, v: u64) {
    (vmcb().add(off) as *mut u64).write_volatile(v)
}
unsafe fn r64(off: usize) -> u64 {
    (vmcb().add(off) as *const u64).read_volatile()
}

/// 段寄存器在 VMCB 里的格式：selector、压缩属性、limit、base。
unsafe fn seg(off: usize, sel: u16, attrib: u16, limit: u32, base: u64) {
    w16(off, sel);
    w16(off + 2, attrib);
    w32(off + 4, limit);
    w64(off + 8, base);
}

// 控制区
const C_INTERCEPT_MISC1: usize = 0x00C;
const C_INTERCEPT_MISC2: usize = 0x010;
const C_IOPM_PA: usize = 0x040;
const C_MSRPM_PA: usize = 0x048;
const C_ASID: usize = 0x058;
const C_TLB_CONTROL: usize = 0x05C;
const C_EXITCODE: usize = 0x070;
const C_EXITINFO2: usize = 0x080;
const C_NP_ENABLE: usize = 0x090;
const C_NCR3: usize = 0x0B0;
const C_CLEAN: usize = 0x0C0;
const C_NEXT_RIP: usize = 0x0C8;
// 保存区
const S_ES: usize = 0x400;
const S_CS: usize = 0x410;
const S_SS: usize = 0x420;
const S_DS: usize = 0x430;
const S_FS: usize = 0x440;
const S_GS: usize = 0x450;
const S_GDTR: usize = 0x460;
const S_LDTR: usize = 0x470;
const S_IDTR: usize = 0x480;
const S_TR: usize = 0x490;
const S_EFER: usize = 0x4D0;
const S_CR4: usize = 0x548;
const S_CR3: usize = 0x550;
const S_CR0: usize = 0x558;
const S_DR7: usize = 0x560;
const S_DR6: usize = 0x568;
const S_RFLAGS: usize = 0x570;
const S_RIP: usize = 0x578;
const S_RSP: usize = 0x5D8;
const S_RAX: usize = 0x5F8;
const S_GPAT: usize = 0x668;

// 拦截位
const I_HLT: u32 = 1 << 24;
const I_SHUTDOWN: u32 = 1 << 31;
const I_VMRUN: u32 = 1 << 0;
const I_VMMCALL: u32 = 1 << 1;

/// 建嵌套页表：guest 物理 [0, 64 KiB) → GUEST_MEM。NPT 访问按用户态处理，所以表项要带 U 位。
unsafe fn build_npt(mem: u64) -> u64 {
    let npt = &mut *core::ptr::addr_of_mut!(NPT);
    let entry = |p: u64| p | 0x7; // P | RW | US
    let pa = |p: &Page| p.0.as_ptr() as u64;
    let (pdpt, pd, pt) = (pa(&npt[1]), pa(&npt[2]), pa(&npt[3]));
    for p in npt.iter_mut() {
        p.0.fill(0);
    }
    (npt[0].0.as_mut_ptr() as *mut u64).write(entry(pdpt));
    (npt[1].0.as_mut_ptr() as *mut u64).write(entry(pd));
    (npt[2].0.as_mut_ptr() as *mut u64).write(entry(pt));
    let ptp = npt[3].0.as_mut_ptr() as *mut u64;
    for i in 0..GUEST_PAGES {
        ptp.add(i).write(entry(mem + (i as u64) * 4096));
    }
    pa(&npt[0])
}

unsafe fn setup_guest() {
    let v = vmcb();
    core::ptr::write_bytes(v, 0, 4096);
    let mem = l2::prepare(false);

    w32(C_INTERCEPT_MISC1, I_HLT | I_SHUTDOWN);
    w32(C_INTERCEPT_MISC2, I_VMRUN | I_VMMCALL);
    w64(C_IOPM_PA, core::ptr::addr_of!(IOPM) as u64);
    w64(C_MSRPM_PA, core::ptr::addr_of!(MSRPM) as u64);
    w32(C_ASID, 1);
    (v.add(C_TLB_CONTROL)).write_volatile(1);
    w64(C_NP_ENABLE, 1);
    w64(C_NCR3, build_npt(mem));

    // 32 位保护模式，平坦段
    let code32 = 0x0C9B; // P DPL0 S code/read accessed, D=1 G=1
    let data32 = 0x0C93;
    seg(S_CS, 0x08, code32, 0xFFFF_FFFF, 0);
    for off in [S_DS, S_ES, S_SS, S_FS, S_GS] {
        seg(off, 0x10, data32, 0xFFFF_FFFF, 0);
    }
    seg(S_GDTR, 0, 0, 0, 0);
    seg(S_IDTR, 0, 0, 0, 0); // guest 一旦出异常就三重错误 → SHUTDOWN 退出
    seg(S_LDTR, 0, 0x0082, 0, 0);
    seg(S_TR, 0, 0x008B, 0x67, 0);
    w64(S_EFER, EFER_SVME);
    w64(S_CR0, 0x8000_0031); // PG | PE | ET | NE
    w64(S_CR3, l2::GUEST_PD);
    w64(S_CR4, 0x10); // PSE
    w64(S_DR6, 0xFFFF_0FF0);
    w64(S_DR7, 0x400);
    w64(S_RFLAGS, 0x2);
    w64(S_RIP, l2::GUEST_ENTRY);
    w64(S_RSP, l2::GUEST_STACK);
    w64(S_RAX, 0);
    w64(S_GPAT, 0x0007_0406_0007_0406);
}

/// 运行 guest 直到下一次 #VMEXIT，返回退出码。
unsafe fn vmrun() -> u64 {
    w32(C_CLEAN, 0);
    let pa = vmcb() as u64;
    // VMRUN 只保存/恢复 RAX、RSP、RIP 等少数寄存器，其余通用寄存器都当作被 guest 改掉了
    asm!(
        "push rbx",
        "push rbp",
        "clgi",
        "vmrun rax",
        "stgi",
        "pop rbp",
        "pop rbx",
        inout("rax") pa => _,
        out("rcx") _, out("rdx") _, out("rsi") _, out("rdi") _,
        out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        out("r12") _, out("r13") _, out("r14") _, out("r15") _,
    );
    r64(C_EXITCODE)
}

unsafe fn skip(len: u64, next_rip: bool) {
    let rip = if next_rip && r64(C_NEXT_RIP) != 0 {
        r64(C_NEXT_RIP)
    } else {
        r64(S_RIP) + len
    };
    w64(S_RIP, rip);
}

/// 运行 L2 自检（需要先 `probe_and_enable` 成功且支持嵌套页表）。
pub fn run_selftest(st: &SvmStatus) -> l2::Report {
    let mut r = l2::Report::new();
    if st.state != "on" || !st.nested_paging {
        return r;
    }
    unsafe {
        setup_guest();
        let e = vmrun();
        r.exits[0] = exit_name(e);
        r.sum = r64(S_RAX) & 0xFFFF_FFFF;
        if e != EXIT_VMMCALL {
            r.detail = e;
            return r;
        }
        skip(l2::HYPERCALL_LEN, st.next_rip);
        let e = vmrun();
        r.exits[1] = exit_name(e);
        r.fault_gpa = r64(C_EXITINFO2);
        if e != EXIT_NPF {
            r.detail = e;
            return r;
        }
        // NPF 不提供 next_rip，按指令长度跳过
        w64(S_RIP, r64(S_RIP) + l2::LOAD_LEN);
        let e = vmrun();
        r.exits[2] = exit_name(e);
        r.detail = e;
    }
    r.judge("VMMCALL", "NPF", "HLT");
    r
}

pub fn exit_name(code: u64) -> &'static str {
    match code {
        EXIT_HLT => "HLT",
        EXIT_SHUTDOWN => "SHUTDOWN",
        EXIT_VMMCALL => "VMMCALL",
        EXIT_NPF => "NPF",
        EXIT_INVALID => "INVALID",
        _ => "other",
    }
}

// ------------------------------------------------------------------ L2 沙箱（sandbox.rs 的 AMD 后端）

const C_EXITINFO1: usize = 0x078;
const I_IOIO: u32 = 1 << 27;
const I_MSR: u32 = 1 << 28;
const EXIT_IOIO: u64 = 0x7B;
const EXIT_MSR: u64 = 0x7C;

// PML4 + PDPT + PD + 32 个 PT（4 KiB 页，64 MiB）
const SB_PT_PAGES: usize = 32;
static mut SB_NPT: [Page; 3 + SB_PT_PAGES] = [const { Page([0; 4096]) }; 3 + SB_PT_PAGES];
static mut SB_IOPM: [Page; 3] = [Page([0xFF; 4096]), Page([0xFF; 4096]), Page([0xFF; 4096])];
static mut SB_MSRPM: [Page; 2] = [Page([0xFF; 4096]), Page([0xFF; 4096])];

/// 嵌套页表：guest 物理 [0, size) → 宿主物理 [base, base+size)，4 KiB 页。
unsafe fn build_sandbox_npt(base: u64, size: u64) -> u64 {
    let t = &mut *core::ptr::addr_of_mut!(SB_NPT);
    for p in t.iter_mut() {
        p.0.fill(0);
    }
    let pa = |p: &Page| p.0.as_ptr() as u64;
    (t[0].0.as_mut_ptr() as *mut u64).write(pa(&t[1]) | 0x7);
    (t[1].0.as_mut_ptr() as *mut u64).write(pa(&t[2]) | 0x7);
    let tables = ((size >> 21) as usize).min(SB_PT_PAGES);
    for i in 0..tables {
        let pt = pa(&t[3 + i]);
        (t[2].0.as_mut_ptr() as *mut u64).add(i).write(pt | 0x7);
        let pte = t[3 + i].0.as_mut_ptr() as *mut u64;
        for j in 0..512u64 {
            pte.add(j as usize)
                .write((base + ((i as u64) << 21) + (j << 12)) | 0x7);
        }
    }
    pa(&t[0])
}

/// 准备一个 64 位长模式的 guest：页表、GDT、IDT 都是 guest 自己那份内核副本里的。
pub unsafe fn sandbox_setup(e: &crate::sandbox::Entry, base: u64, size: u64) -> Result<(), u64> {
    let v = vmcb();
    core::ptr::write_bytes(v, 0, 4096);
    w32(C_INTERCEPT_MISC1, I_HLT | I_SHUTDOWN | I_IOIO | I_MSR);
    w32(C_INTERCEPT_MISC2, I_VMRUN | I_VMMCALL);
    w64(C_IOPM_PA, core::ptr::addr_of!(SB_IOPM) as u64);
    w64(C_MSRPM_PA, core::ptr::addr_of!(SB_MSRPM) as u64);
    w32(C_ASID, 1);
    v.add(C_TLB_CONTROL).write_volatile(1);
    w64(C_NP_ENABLE, 1);
    w64(C_NCR3, build_sandbox_npt(base, size));

    let code64 = 0x0A9B; // P DPL0 code，L=1 G=1
    let data = 0x0C93;
    seg(S_CS, 0x08, code64, 0xFFFF_FFFF, 0);
    for off in [S_DS, S_ES, S_SS, S_FS, S_GS] {
        seg(off, 0x10, data, 0xFFFF_FFFF, 0);
    }
    seg(S_GDTR, 0, 0, e.gdt.1 as u32, e.gdt.0);
    seg(S_IDTR, 0, 0, e.idt.1 as u32, e.idt.0);
    seg(S_LDTR, 0, 0x0082, 0, 0);
    seg(S_TR, 0, 0x008B, 0x67, 0);
    w64(S_EFER, e.efer | EFER_SVME);
    w64(S_CR0, e.cr0);
    w64(S_CR3, e.cr3);
    w64(S_CR4, e.cr4);
    w64(S_DR6, 0xFFFF_0FF0);
    w64(S_DR7, 0x400);
    w64(S_RFLAGS, 0x2);
    w64(S_RIP, e.rip);
    w64(S_RSP, e.rsp);
    w64(S_RAX, 0);
    w64(S_GPAT, 0x0007_0406_0007_0406);
    Ok(())
}

/// VMRUN，进入前放回 guest 的通用寄存器，退出后存下来（RAX 由 VMCB 保存）。
unsafe fn vmrun_regs() -> u64 {
    w32(C_CLEAN, 0);
    let regs = core::ptr::addr_of_mut!(crate::sandbox::GUEST_REGS) as u64;
    let pa = vmcb() as u64;
    asm!(
        "push rbp",
        "push rbx",
        "push rdi",
        "mov rax, rsi",
        "mov rbx, [rdi + 8]",
        "mov rcx, [rdi + 16]",
        "mov rdx, [rdi + 24]",
        "mov rsi, [rdi + 32]",
        "mov rbp, [rdi + 48]",
        "mov r8, [rdi + 64]",
        "mov r9, [rdi + 72]",
        "mov r10, [rdi + 80]",
        "mov r11, [rdi + 88]",
        "mov r12, [rdi + 96]",
        "mov r13, [rdi + 104]",
        "mov r14, [rdi + 112]",
        "mov r15, [rdi + 120]",
        "mov rdi, [rdi + 40]",
        "clgi",
        "vmrun rax",
        "stgi",
        "push rdi",
        "mov rdi, [rsp + 8]",
        "mov [rdi + 8], rbx",
        "mov [rdi + 16], rcx",
        "mov [rdi + 24], rdx",
        "mov [rdi + 32], rsi",
        "mov [rdi + 48], rbp",
        "mov [rdi + 64], r8",
        "mov [rdi + 72], r9",
        "mov [rdi + 80], r10",
        "mov [rdi + 88], r11",
        "mov [rdi + 96], r12",
        "mov [rdi + 104], r13",
        "mov [rdi + 112], r14",
        "mov [rdi + 120], r15",
        "pop rax",
        "mov [rdi + 40], rax",
        "pop rdi",
        "pop rbx",
        "pop rbp",
        inout("rdi") regs => _,
        inout("rsi") pa => _,
        out("rax") _, out("rcx") _, out("rdx") _,
        out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        out("r12") _, out("r13") _, out("r14") _, out("r15") _,
    );
    r64(C_EXITCODE)
}

pub fn sandbox_run() -> crate::sandbox::Exit {
    use crate::sandbox::Exit;
    unsafe {
        loop {
            let code = vmrun_regs();
            // guest 的串口（COM1）由这里模拟：输出转到 L1 控制台，guest 崩溃时能看到它的 panic 信息
            if code == EXIT_IOIO {
                let info = r64(C_EXITINFO1);
                let port = info >> 16 & 0xFFFF;
                let input = info & 1 != 0;
                if (0x3F8..0x400).contains(&port) {
                    if input {
                        let v = if port == 0x3FD { 0x60 } else { 0 };
                        w64(S_RAX, (r64(S_RAX) & !0xFF) | v);
                    } else if port == 0x3F8 {
                        crate::sandbox::guest_console(r64(S_RAX) as u8);
                    }
                    w64(S_RIP, r64(C_EXITINFO2));
                    continue;
                }
            }
            return match code {
                EXIT_VMMCALL => Exit::Hypercall,
                EXIT_HLT => Exit::Hlt,
                EXIT_IOIO => Exit::Io(r64(C_EXITINFO1) >> 16 & 0xFFFF),
                EXIT_MSR => Exit::Msr,
                EXIT_NPF => Exit::Fault(r64(C_EXITINFO2)),
                EXIT_SHUTDOWN => Exit::Shutdown,
                c => Exit::Other(c),
            };
        }
    }
}

pub fn sandbox_skip_hypercall() {
    unsafe { w64(S_RIP, r64(S_RIP) + 3) }
}
