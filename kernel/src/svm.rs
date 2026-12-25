//! AMD-V（SVM）嵌套虚拟化：本内核作为 L1 hypervisor，用 VMRUN 运行一个 L2 guest。
//!
//! L2 guest 跑在 32 位保护模式（开 4 MiB 大页分页），它看到的“物理内存”由嵌套页表（NPT）决定：
//! 只把 guest 物理地址 0..64 KiB 映射到内核里的一块专用缓冲区，其余地址都不存在。
//! 自检分三步，每一步都靠 #VMEXIT 回到内核：
//!
//! 1. guest 计算 1+2+…+100，执行 `vmmcall` → 退出码 VMMCALL，guest 的 EAX 应为 5050；
//! 2. guest 读 guest 物理地址 0x400000（没映射）→ 退出码 NPF，说明 guest 碰不到宿主内存；
//! 3. guest 执行 `hlt` → 退出码 HLT。
//!
//! 这条路径在 GitHub Actions 的 AMD EPYC 机器上用 KVM（nested=1）验证；QEMU TCG 也能模拟 SVM。
use crate::io::*;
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

#[repr(C, align(4096))]
struct Page([u8; 4096]);

const GUEST_PAGES: usize = 16; // guest 物理内存 64 KiB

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
static mut GUEST_MEM: [Page; GUEST_PAGES] = [const { Page([0; 4096]) }; GUEST_PAGES];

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
const C_EXITINFO1: usize = 0x078;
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

/// L2 guest 的 32 位代码，放在 guest 物理地址 0x1000。
///
/// ```text
/// 0x00  31 C0             xor  eax, eax
/// 0x02  B9 64 00 00 00    mov  ecx, 100
/// 0x07  01 C8             add  eax, ecx
/// 0x09  E2 FC             loop 0x07
/// 0x0B  0F 01 D9          vmmcall            ; 第 1 次退出：EAX = 5050
/// 0x0E  A1 00 00 40 00    mov  eax, [0x400000] ; 第 2 次退出：NPF，这个地址没映射
/// 0x13  F4                hlt                ; 第 3 次退出
/// ```
const GUEST_CODE: [u8; 20] = [
    0x31, 0xC0, 0xB9, 0x64, 0x00, 0x00, 0x00, 0x01, 0xC8, 0xE2, 0xFC, 0x0F, 0x01, 0xD9, 0xA1, 0x00,
    0x00, 0x40, 0x00, 0xF4,
];
const GUEST_ENTRY: u64 = 0x1000;
const GUEST_PD: u64 = 0x2000;
const UNMAPPED_GPA: u64 = 0x40_0000;

/// 建嵌套页表：guest 物理 [0, 64 KiB) → GUEST_MEM。NPT 访问按用户态处理，所以表项要带 U 位。
unsafe fn build_npt() -> u64 {
    let npt = &mut *core::ptr::addr_of_mut!(NPT);
    let mem = core::ptr::addr_of_mut!(GUEST_MEM) as u64;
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

unsafe fn setup_guest(nested_paging: bool) {
    let v = vmcb();
    core::ptr::write_bytes(v, 0, 4096);
    let mem = core::ptr::addr_of_mut!(GUEST_MEM) as *mut u8;
    core::ptr::write_bytes(mem, 0, GUEST_PAGES * 4096);
    core::ptr::copy_nonoverlapping(
        GUEST_CODE.as_ptr(),
        mem.add(GUEST_ENTRY as usize),
        GUEST_CODE.len(),
    );
    // guest 自己的页表（32 位、4 MiB 大页）：恒等映射 guest 虚拟 [0, 8 MiB)。
    // 0x400000 在 guest 页表里是有映射的，所以访问它不会在 guest 内部 #PF，
    // 而是在第二层（嵌套页表）找不到 → NPF 退出到本内核。
    let pd = mem.add(GUEST_PD as usize) as *mut u32;
    pd.write(0x0000_0083); // P | RW | PS
    pd.add(1).write(0x0040_0083);

    w32(C_INTERCEPT_MISC1, I_HLT | I_SHUTDOWN);
    w32(C_INTERCEPT_MISC2, I_VMRUN | I_VMMCALL);
    w64(C_IOPM_PA, core::ptr::addr_of!(IOPM) as u64);
    w64(C_MSRPM_PA, core::ptr::addr_of!(MSRPM) as u64);
    w32(C_ASID, 1);
    (v.add(C_TLB_CONTROL)).write_volatile(1);
    if nested_paging {
        w64(C_NP_ENABLE, 1);
        w64(C_NCR3, build_npt());
    }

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
    w64(S_CR3, GUEST_PD);
    w64(S_CR4, 0x10); // PSE
    w64(S_DR6, 0xFFFF_0FF0);
    w64(S_DR7, 0x400);
    w64(S_RFLAGS, 0x2);
    w64(S_RIP, GUEST_ENTRY);
    w64(S_RSP, 0x8000);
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

pub struct TestReport {
    pub exits: [u64; 3],
    pub sum: u64,
    pub npf_gpa: u64,
    pub ok: bool,
}

/// 运行 L2 自检（需要先 `probe_and_enable` 成功且支持嵌套页表）。
pub fn run_selftest(st: &SvmStatus) -> TestReport {
    let mut r = TestReport {
        exits: [0; 3],
        sum: 0,
        npf_gpa: 0,
        ok: false,
    };
    if st.state != "on" || !st.nested_paging {
        return r;
    }
    unsafe {
        setup_guest(true);
        r.exits[0] = vmrun();
        r.sum = r64(S_RAX) & 0xFFFF_FFFF;
        if r.exits[0] != EXIT_VMMCALL {
            return r;
        }
        skip(3, st.next_rip);
        r.exits[1] = vmrun();
        r.npf_gpa = r64(C_EXITINFO2);
        let _fault_code = r64(C_EXITINFO1);
        if r.exits[1] != EXIT_NPF {
            return r;
        }
        // NPF 不提供 next_rip，按指令长度跳过
        w64(S_RIP, r64(S_RIP) + 5);
        r.exits[2] = vmrun();
    }
    r.ok =
        r.exits == [EXIT_VMMCALL, EXIT_NPF, EXIT_HLT] && r.sum == 5050 && r.npf_gpa == UNMAPPED_GPA;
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
