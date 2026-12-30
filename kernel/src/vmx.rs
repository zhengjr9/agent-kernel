//! Intel VMX 嵌套虚拟化：检测并开启 VMX（VMXON），再用 VMCS + EPT 运行一个 L2 guest。
//! guest 程序和自检步骤见 `l2.rs`；这里负责 VMCS、EPT 和 VM exit 处理。
//!
//! QEMU TCG 不模拟 VMX，这条路径只能在 Intel 机器的 KVM（nested=1）上验证，
//! GitHub Actions 分到 Intel Xeon 机器时由 nested-virt job 覆盖。
use crate::io::*;
use crate::l2::{self, Page, GUEST_PAGES};
use core::arch::asm;
use core::arch::x86_64::__cpuid;

const IA32_FEATURE_CONTROL: u32 = 0x3a;
const IA32_VMX_BASIC: u32 = 0x480;
const IA32_VMX_CR0_FIXED0: u32 = 0x486;
const IA32_VMX_CR0_FIXED1: u32 = 0x487;
const IA32_VMX_CR4_FIXED0: u32 = 0x488;
const IA32_VMX_CR4_FIXED1: u32 = 0x489;
const CR4_VMXE: u64 = 1 << 13;

#[repr(C, align(4096))]
struct Region([u8; 4096]);
static mut VMXON_REGION: Region = Region([0; 4096]);

pub struct VmxStatus {
    /// on / unsupported / locked / failed
    pub state: &'static str,
    pub revision: u32,
    /// CPUID.1:ECX[31]：本内核运行在另一个 hypervisor 之上（即处于嵌套环境）
    pub under_hypervisor: bool,
}

pub fn probe_and_enable() -> VmxStatus {
    // 旧版 Rust 里 __cpuid 是 unsafe，新版是安全函数，两边都要能编译
    #[allow(unused_unsafe)]
    let c = unsafe { __cpuid(1) };
    let under_hypervisor = c.ecx & (1 << 31) != 0;
    if c.ecx & (1 << 5) == 0 {
        return VmxStatus {
            state: "unsupported",
            revision: 0,
            under_hypervisor,
        };
    }
    unsafe {
        let fc = rdmsr(IA32_FEATURE_CONTROL);
        if fc & 1 != 0 {
            if fc & 4 == 0 {
                return VmxStatus {
                    state: "locked",
                    revision: 0,
                    under_hypervisor,
                };
            }
        } else {
            wrmsr(IA32_FEATURE_CONTROL, fc | 1 | 4);
        }
        let revision = (rdmsr(IA32_VMX_BASIC) & 0x7fff_ffff) as u32;
        let cr0 = (read_cr0() | rdmsr(IA32_VMX_CR0_FIXED0)) & rdmsr(IA32_VMX_CR0_FIXED1);
        write_cr0(cr0);
        let cr4 =
            ((read_cr4() | CR4_VMXE) | rdmsr(IA32_VMX_CR4_FIXED0)) & rdmsr(IA32_VMX_CR4_FIXED1);
        write_cr4(cr4);
        let region = &mut *core::ptr::addr_of_mut!(VMXON_REGION);
        region.0[..4].copy_from_slice(&revision.to_le_bytes());
        // 恒等映射：虚拟地址即物理地址
        let phys: u64 = region.0.as_ptr() as u64;
        let failed: u8;
        asm!("vmxon [{p}]", "setbe {f}", p = in(reg) &phys, f = out(reg_byte) failed, options(nostack));
        VmxStatus {
            state: if failed == 0 { "on" } else { "failed" },
            revision,
            under_hypervisor,
        }
    }
}

// ------------------------------------------------------------------ L2 guest（VMCS + EPT）

const IA32_VMX_PINBASED_CTLS: u32 = 0x481;
const IA32_VMX_PROCBASED_CTLS: u32 = 0x482;
const IA32_VMX_EXIT_CTLS: u32 = 0x483;
const IA32_VMX_ENTRY_CTLS: u32 = 0x484;
const IA32_VMX_PROCBASED_CTLS2: u32 = 0x48B;
const IA32_VMX_EPT_VPID_CAP: u32 = 0x48C;
const IA32_VMX_TRUE_PINBASED_CTLS: u32 = 0x48D;
const IA32_VMX_TRUE_PROCBASED_CTLS: u32 = 0x48E;
const IA32_VMX_TRUE_EXIT_CTLS: u32 = 0x48F;
const IA32_VMX_TRUE_ENTRY_CTLS: u32 = 0x490;
const IA32_FS_BASE: u32 = 0xC000_0100;
const IA32_GS_BASE: u32 = 0xC000_0101;

// VMCS 字段编码（SDM 附录 B）
const GUEST_ES_SEL: u64 = 0x0800; // 依次 ES CS SS DS FS GS LDTR TR，步长 2
const HOST_ES_SEL: u64 = 0x0C00;
const HOST_CS_SEL: u64 = 0x0C02;
const HOST_SS_SEL: u64 = 0x0C04;
const HOST_DS_SEL: u64 = 0x0C06;
const HOST_FS_SEL: u64 = 0x0C08;
const HOST_GS_SEL: u64 = 0x0C0A;
const HOST_TR_SEL: u64 = 0x0C0C;
const EPT_POINTER: u64 = 0x201A;
const GUEST_PHYS_ADDR: u64 = 0x2400;
const VMCS_LINK_PTR: u64 = 0x2800;
const GUEST_DEBUGCTL: u64 = 0x2802;
const GUEST_EFER: u64 = 0x2806;
const HOST_EFER: u64 = 0x2C02;
const PIN_CTLS: u64 = 0x4000;
const PROC_CTLS: u64 = 0x4002;
const EXCEPTION_BITMAP: u64 = 0x4004;
const EXIT_CTLS: u64 = 0x400C;
const ENTRY_CTLS: u64 = 0x4012;
const ENTRY_INTR_INFO: u64 = 0x4016;
/// VM-exit interruption information（退出原因 0：异常或 NMI）
const EXIT_INTR_INFO: u64 = 0x4404;
const REASON_EXCEPTION_NMI: u64 = 0;
const PROC_CTLS2: u64 = 0x401E;
const VM_INSTR_ERROR: u64 = 0x4400;
const EXIT_REASON: u64 = 0x4402;
const EXIT_INSTR_LEN: u64 = 0x440C;
const GUEST_ES_LIMIT: u64 = 0x4800; // 依次 ES CS SS DS FS GS LDTR TR GDTR IDTR，步长 2
const GUEST_ES_AR: u64 = 0x4814; // 依次 ES CS SS DS FS GS LDTR TR，步长 2
const GUEST_INTERRUPTIBILITY: u64 = 0x4824;
const GUEST_ACTIVITY: u64 = 0x4826;
const GUEST_SYSENTER_CS: u64 = 0x482A;
const HOST_SYSENTER_CS: u64 = 0x4C00;
const CR0_MASK: u64 = 0x6000;
const CR4_MASK: u64 = 0x6002;
const CR0_SHADOW: u64 = 0x6004;
const CR4_SHADOW: u64 = 0x6006;
const GUEST_CR0: u64 = 0x6800;
const GUEST_CR3: u64 = 0x6802;
const GUEST_CR4: u64 = 0x6804;
const GUEST_ES_BASE: u64 = 0x6806; // 依次 ES CS SS DS FS GS LDTR TR GDTR IDTR，步长 2
const GUEST_DR7: u64 = 0x681A;
const GUEST_RSP: u64 = 0x681C;
const GUEST_RIP: u64 = 0x681E;
const GUEST_RFLAGS: u64 = 0x6820;
const GUEST_PENDING_DBG: u64 = 0x6822;
const GUEST_SYSENTER_ESP: u64 = 0x6824;
const GUEST_SYSENTER_EIP: u64 = 0x6826;
const HOST_CR0: u64 = 0x6C00;
const HOST_CR3: u64 = 0x6C02;
const HOST_CR4: u64 = 0x6C04;
const HOST_FS_BASE: u64 = 0x6C06;
const HOST_GS_BASE: u64 = 0x6C08;
const HOST_TR_BASE: u64 = 0x6C0A;
const HOST_GDTR_BASE: u64 = 0x6C0C;
const HOST_IDTR_BASE: u64 = 0x6C0E;
const HOST_SYSENTER_ESP: u64 = 0x6C10;
const HOST_SYSENTER_EIP: u64 = 0x6C12;

// 退出原因（SDM 附录 C）
pub const REASON_TRIPLE_FAULT: u64 = 2;
pub const REASON_HLT: u64 = 12;
pub const REASON_VMCALL: u64 = 18;
pub const REASON_EPT_VIOLATION: u64 = 48;
pub const REASON_EPT_MISCONFIG: u64 = 49;
/// 自己定义：VMLAUNCH/VMRESUME 本身失败（没进 guest），detail 里是 VM 指令错误号
const REASON_ENTRY_FAILED: u64 = 0xFFFF;

static mut VMCS: Region = Region([0; 4096]);
static mut EPT: [Page; 4] = [
    Page([0; 4096]),
    Page([0; 4096]),
    Page([0; 4096]),
    Page([0; 4096]),
];

unsafe fn vmwrite(field: u64, v: u64) -> bool {
    let bad: u8;
    asm!("vmwrite {f}, {v}", "setbe {b}", f = in(reg) field, v = in(reg) v, b = out(reg_byte) bad, options(nostack));
    bad == 0
}

unsafe fn vmread(field: u64) -> u64 {
    let v: u64;
    asm!("vmread {v}, {f}", f = in(reg) field, v = out(reg) v, options(nostack));
    v
}

/// 按能力 MSR 调整控制位：低 32 位是必须为 1 的位，高 32 位是允许为 1 的位。
unsafe fn adjust(want: u32, msr: u32) -> u32 {
    let cap = rdmsr(msr);
    (want | cap as u32) & (cap >> 32) as u32
}

fn allowed1(msr: u32, bit: u32) -> bool {
    unsafe { (rdmsr(msr) >> 32) & (1 << bit) as u64 != 0 }
}

/// EPT：guest 物理 [0, 64 KiB) → GUEST_MEM，其余缺页（EPT violation）。返回 EPTP。
unsafe fn build_ept(mem: u64, wb: bool) -> u64 {
    let ept = &mut *core::ptr::addr_of_mut!(EPT);
    for p in ept.iter_mut() {
        p.0.fill(0);
    }
    let pa = |p: &Page| p.0.as_ptr() as u64;
    let (pdpt, pd, pt) = (pa(&ept[1]), pa(&ept[2]), pa(&ept[3]));
    (ept[0].0.as_mut_ptr() as *mut u64).write(pdpt | 0x7); // R W X
    (ept[1].0.as_mut_ptr() as *mut u64).write(pd | 0x7);
    (ept[2].0.as_mut_ptr() as *mut u64).write(pt | 0x7);
    let memtype = if wb { 6u64 } else { 0 };
    let ptp = ept[3].0.as_mut_ptr() as *mut u64;
    for i in 0..GUEST_PAGES {
        ptp.add(i)
            .write((mem + (i as u64) * 4096) | 0x7 | (memtype << 3));
    }
    pa(&ept[0]) | (3 << 3) | memtype // 4 级页表；EPT 结构的内存类型
}

#[derive(Clone, Copy)]
struct HostSeg {
    cs: u16,
    ss: u16,
    ds: u16,
    es: u16,
    fs: u16,
    gs: u16,
}

unsafe fn host_segments() -> HostSeg {
    let (cs, ss, ds, es, fs, gs): (u16, u16, u16, u16, u16, u16);
    asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack));
    asm!("mov {0:x}, ss", out(reg) ss, options(nomem, nostack));
    asm!("mov {0:x}, ds", out(reg) ds, options(nomem, nostack));
    asm!("mov {0:x}, es", out(reg) es, options(nomem, nostack));
    asm!("mov {0:x}, fs", out(reg) fs, options(nomem, nostack));
    asm!("mov {0:x}, gs", out(reg) gs, options(nomem, nostack));
    HostSeg {
        cs,
        ss,
        ds,
        es,
        fs,
        gs,
    }
}

unsafe fn descriptor_table_base(idt: bool) -> u64 {
    let mut buf = [0u8; 10];
    if idt {
        asm!("sidt [{}]", in(reg) buf.as_mut_ptr(), options(nostack));
    } else {
        asm!("sgdt [{}]", in(reg) buf.as_mut_ptr(), options(nostack));
    }
    u64::from_le_bytes(buf[2..10].try_into().unwrap())
}

/// 配置 VMCS；返回 false 表示 CPU 不支持需要的控制位（比如没有 EPT）。
/// VMCS 里 guest 的样子：启动自检用的 32 位小 guest，或者跑 Agent 任务的 64 位内核副本。
enum Mode<'a> {
    Selftest,
    Sandbox {
        e: &'a crate::sandbox::Entry,
        base: u64,
        size: u64,
    },
}

unsafe fn setup_vmcs(revision: u32, mode: Mode) -> Result<(), u64> {
    let true_ctls = rdmsr(IA32_VMX_BASIC) & (1 << 55) != 0;
    let (pin_msr, proc_msr, exit_msr, entry_msr) = if true_ctls {
        (
            IA32_VMX_TRUE_PINBASED_CTLS,
            IA32_VMX_TRUE_PROCBASED_CTLS,
            IA32_VMX_TRUE_EXIT_CTLS,
            IA32_VMX_TRUE_ENTRY_CTLS,
        )
    } else {
        (
            IA32_VMX_PINBASED_CTLS,
            IA32_VMX_PROCBASED_CTLS,
            IA32_VMX_EXIT_CTLS,
            IA32_VMX_ENTRY_CTLS,
        )
    };
    // 需要：二级控制（bit 31）→ 开 EPT（bit 1）；HLT 退出（bit 7）
    if !allowed1(proc_msr, 31) || !allowed1(IA32_VMX_PROCBASED_CTLS2, 1) {
        return Err(1);
    }
    let ept_cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
    if ept_cap & (1 << 6) == 0 {
        return Err(2); // 不支持 4 级 EPT
    }
    let wb = ept_cap & (1 << 14) != 0;
    let sandbox = matches!(mode, Mode::Sandbox { .. });
    // 64 位 guest 要求能设 “IA-32e mode guest” 和 “load IA32_EFER”
    if sandbox && (!allowed1(entry_msr, 9) || !allowed1(entry_msr, 15)) {
        return Err(6);
    }
    let load_host_efer = allowed1(exit_msr, 21);

    let vmcs = &mut *core::ptr::addr_of_mut!(VMCS);
    vmcs.0.fill(0);
    vmcs.0[..4].copy_from_slice(&revision.to_le_bytes());
    let pa: u64 = vmcs.0.as_ptr() as u64;
    let bad: u8;
    asm!("vmclear [{p}]", "setbe {b}", p = in(reg) &pa, b = out(reg_byte) bad, options(nostack));
    if bad != 0 {
        return Err(3);
    }
    let bad: u8;
    asm!("vmptrld [{p}]", "setbe {b}", p = in(reg) &pa, b = out(reg_byte) bad, options(nostack));
    if bad != 0 {
        return Err(4);
    }

    let ept = match &mode {
        Mode::Selftest => build_ept(l2::prepare(true), wb),
        Mode::Sandbox { base, size, .. } => build_sandbox_ept(*base, *size, wb),
    };
    let mut ok = true;
    let mut w = |f: u64, v: u64| ok &= vmwrite(f, v);

    // 控制域：沙箱 guest 开 NMI 退出（bit 3）：打在 L2 里的 NMI 由 L1 处理（崩溃时停 CPU 的 NMI 也停得下来）；
    // 外部中断退出（bit 0，不在退出时应答）：时钟中断让 guest 退出，中断留在本地 APIC 里，L1 开中断时处理，
    // 调度器可以在这时抢占这个线程
    let nmi_exit = if sandbox && allowed1(pin_msr, 3) {
        1 << 3
    } else {
        0
    } | if sandbox && allowed1(pin_msr, 0) {
        1
    } else {
        0
    };
    w(PIN_CTLS, adjust(nmi_exit, pin_msr) as u64);
    // HLT 退出（7）、所有端口 I/O 都退出（24）、二级控制（31）；不开 MSR 位图 → 所有 MSR 访问都退出
    w(
        PROC_CTLS,
        adjust((1 << 7) | (1 << 24) | (1 << 31), proc_msr) as u64,
    );
    w(PROC_CTLS2, adjust(1 << 1, IA32_VMX_PROCBASED_CTLS2) as u64);
    // 退出后宿主是 64 位（9）；能的话退出时恢复宿主 EFER（21）
    let exit_ctls = (1 << 9) | if load_host_efer { 1 << 21 } else { 0 };
    w(EXIT_CTLS, adjust(exit_ctls, exit_msr) as u64);
    // 沙箱 guest：IA-32e 模式（9）+ 进入时加载 guest EFER（15）
    let entry_ctls = if sandbox { (1 << 9) | (1 << 15) } else { 0 };
    w(ENTRY_CTLS, adjust(entry_ctls, entry_msr) as u64);
    w(EXCEPTION_BITMAP, 0);
    w(ENTRY_INTR_INFO, 0);
    w(EPT_POINTER, ept);
    w(CR0_MASK, 0);
    w(CR4_MASK, 0);

    // 宿主状态：VM exit 回到这里
    let hs = host_segments();
    let sel = |s: u16| (s & !7) as u64;
    w(HOST_CS_SEL, sel(hs.cs));
    w(HOST_SS_SEL, sel(hs.ss));
    w(HOST_DS_SEL, sel(hs.ds));
    w(HOST_ES_SEL, sel(hs.es));
    w(HOST_FS_SEL, sel(hs.fs));
    w(HOST_GS_SEL, sel(hs.gs));
    w(HOST_TR_SEL, 0x18);
    w(HOST_CR0, read_cr0());
    w(HOST_CR3, read_cr3());
    w(HOST_CR4, read_cr4());
    w(HOST_FS_BASE, rdmsr(IA32_FS_BASE));
    w(HOST_GS_BASE, rdmsr(IA32_GS_BASE));
    // VM exit 要求宿主 TR 非零：用内核自己的 TSS（gdt.rs，选择子 0x18）
    w(HOST_TR_BASE, crate::gdt::tss_addr());
    w(HOST_GDTR_BASE, descriptor_table_base(false));
    w(HOST_IDTR_BASE, descriptor_table_base(true));
    w(HOST_SYSENTER_CS, 0);
    w(HOST_SYSENTER_ESP, 0);
    w(HOST_SYSENTER_EIP, 0);
    if load_host_efer {
        w(HOST_EFER, rdmsr(0xC000_0080));
    }
    if let Mode::Sandbox { e, .. } = mode {
        let cr0 = (e.cr0 | rdmsr(IA32_VMX_CR0_FIXED0)) & rdmsr(IA32_VMX_CR0_FIXED1);
        let cr4 = (e.cr4 | rdmsr(IA32_VMX_CR4_FIXED0)) & rdmsr(IA32_VMX_CR4_FIXED1);
        w(GUEST_CR0, cr0);
        w(CR0_SHADOW, cr0);
        w(GUEST_CR3, e.cr3);
        w(GUEST_CR4, cr4);
        w(CR4_SHADOW, cr4);
        w(GUEST_EFER, e.efer);
        // ES CS SS DS FS GS LDTR TR；CS 是 64 位代码段（L=1）
        let sels = [0x10u64, 0x08, 0x10, 0x10, 0x10, 0x10, 0, 0x18];
        let ars = [
            0xC093u64, 0xA09B, 0xC093, 0xC093, 0xC093, 0xC093, 0x1_0000, 0x008B,
        ];
        for i in 0..8u64 {
            w(GUEST_ES_SEL + 2 * i, sels[i as usize]);
            w(GUEST_ES_AR + 2 * i, ars[i as usize]);
            w(
                GUEST_ES_LIMIT + 2 * i,
                if i == 6 {
                    0
                } else if i == 7 {
                    0x67
                } else {
                    0xFFFF_FFFF
                },
            );
            w(GUEST_ES_BASE + 2 * i, 0);
        }
        w(GUEST_ES_LIMIT + 16, e.gdt.1 as u64);
        w(GUEST_ES_BASE + 16, e.gdt.0);
        w(GUEST_ES_LIMIT + 18, e.idt.1 as u64);
        w(GUEST_ES_BASE + 18, e.idt.0);
        w(GUEST_DR7, 0x400);
        w(GUEST_DEBUGCTL, 0);
        w(GUEST_RSP, e.rsp);
        w(GUEST_RIP, e.rip);
        w(GUEST_RFLAGS, 0x2);
        w(GUEST_PENDING_DBG, 0);
        w(GUEST_INTERRUPTIBILITY, 0);
        w(GUEST_ACTIVITY, 0);
        w(GUEST_SYSENTER_CS, 0);
        w(GUEST_SYSENTER_ESP, 0);
        w(GUEST_SYSENTER_EIP, 0);
        w(VMCS_LINK_PTR, u64::MAX);
        return if ok { Ok(()) } else { Err(5) };
    }

    // guest 状态：32 位保护模式、4 MiB 大页分页、平坦段
    let cr0 = (0x8000_0031u64 | rdmsr(IA32_VMX_CR0_FIXED0)) & rdmsr(IA32_VMX_CR0_FIXED1);
    let cr4 = (0x10u64 | rdmsr(IA32_VMX_CR4_FIXED0)) & rdmsr(IA32_VMX_CR4_FIXED1);
    w(GUEST_CR0, cr0);
    w(CR0_SHADOW, cr0);
    w(GUEST_CR3, l2::GUEST_PD);
    w(GUEST_CR4, cr4);
    w(CR4_SHADOW, cr4);
    // ES CS SS DS FS GS LDTR TR
    let sels = [0x10u64, 0x08, 0x10, 0x10, 0x10, 0x10, 0, 0x18];
    let ars = [
        0xC093u64, 0xC09B, 0xC093, 0xC093, 0xC093, 0xC093, 0x1_0000, 0x008B,
    ];
    let limits = [
        0xFFFF_FFFFu64,
        0xFFFF_FFFF,
        0xFFFF_FFFF,
        0xFFFF_FFFF,
        0xFFFF_FFFF,
        0xFFFF_FFFF,
        0,
        0x67,
    ];
    for i in 0..8u64 {
        w(GUEST_ES_SEL + 2 * i, sels[i as usize]);
        w(GUEST_ES_AR + 2 * i, ars[i as usize]);
        w(GUEST_ES_LIMIT + 2 * i, limits[i as usize]);
        w(GUEST_ES_BASE + 2 * i, 0);
    }
    for i in 8..10u64 {
        // GDTR、IDTR：guest 没有 IDT，出异常就三重错误 → 退出
        w(GUEST_ES_LIMIT + 2 * i, 0);
        w(GUEST_ES_BASE + 2 * i, 0);
    }
    w(GUEST_DR7, 0x400);
    w(GUEST_DEBUGCTL, 0);
    w(GUEST_RSP, l2::GUEST_STACK);
    w(GUEST_RIP, l2::GUEST_ENTRY);
    w(GUEST_RFLAGS, 0x2);
    w(GUEST_PENDING_DBG, 0);
    w(GUEST_INTERRUPTIBILITY, 0);
    w(GUEST_ACTIVITY, 0);
    w(GUEST_SYSENTER_CS, 0);
    w(GUEST_SYSENTER_ESP, 0);
    w(GUEST_SYSENTER_EIP, 0);
    w(VMCS_LINK_PTR, u64::MAX);
    if ok {
        Ok(())
    } else {
        Err(5)
    }
}

/// 进入 guest 直到下一次 VM exit。返回 (退出原因, guest 的 RAX)。
/// VMX 不保存 guest 的通用寄存器，退出时它们就是 guest 的值，所以全部当作被改掉。
unsafe fn enter(launched: bool) -> (u64, u64) {
    let failed: u64;
    let rax: u64;
    asm!(
        "push rbp",
        "push rbx",
        "mov rax, 0x6C14", // HOST_RSP
        "vmwrite rax, rsp",
        "lea rdx, [rip + 2f]",
        "mov rax, 0x6C16", // HOST_RIP
        "vmwrite rax, rdx",
        "test ecx, ecx",
        "jnz 3f",
        "vmlaunch",
        "jmp 4f",
        "3:",
        "vmresume",
        "4:",
        "mov r8, 1", // 没进 guest
        "jmp 5f",
        "2:",
        "xor r8, r8", // 正常 VM exit
        "5:",
        "pop rbx",
        "pop rbp",
        inout("rcx") launched as u64 => _,
        out("rax") rax, out("rdx") _, out("rsi") _, out("rdi") _,
        out("r8") failed, out("r9") _, out("r10") _, out("r11") _,
        out("r12") _, out("r13") _, out("r14") _, out("r15") _,
    );
    if failed != 0 {
        return (REASON_ENTRY_FAILED, 0);
    }
    (vmread(EXIT_REASON) & 0xFFFF, rax)
}

pub fn exit_name(reason: u64) -> &'static str {
    match reason {
        REASON_TRIPLE_FAULT => "TRIPLE_FAULT",
        REASON_HLT => "HLT",
        REASON_VMCALL => "VMCALL",
        REASON_EPT_VIOLATION => "EPT_VIOLATION",
        REASON_EPT_MISCONFIG => "EPT_MISCONFIG",
        REASON_ENTRY_FAILED => "ENTRY_FAILED",
        33 => "INVALID_GUEST_STATE",
        _ => "other",
    }
}

/// 运行 L2 自检（需要 `probe_and_enable` 返回 on）。
pub fn run_selftest(st: &VmxStatus) -> l2::Report {
    let mut r = l2::Report::new();
    if st.state != "on" {
        return r;
    }
    unsafe {
        if let Err(e) = setup_vmcs(st.revision, Mode::Selftest) {
            r.exits[0] = "SETUP_FAILED";
            r.detail = e;
            return r;
        }
        let fail = |r: &mut l2::Report, reason: u64| {
            r.detail = if reason == REASON_ENTRY_FAILED {
                vmread(VM_INSTR_ERROR)
            } else {
                reason
            };
        };
        let (e, rax) = enter(false);
        r.exits[0] = exit_name(e);
        r.sum = rax & 0xFFFF_FFFF;
        if e != REASON_VMCALL {
            fail(&mut r, e);
            return r;
        }
        let rip = vmread(GUEST_RIP);
        vmwrite(GUEST_RIP, rip + vmread(EXIT_INSTR_LEN));
        let (e, _) = enter(true);
        r.exits[1] = exit_name(e);
        r.fault_gpa = vmread(GUEST_PHYS_ADDR);
        if e != REASON_EPT_VIOLATION {
            fail(&mut r, e);
            return r;
        }
        let rip = vmread(GUEST_RIP);
        vmwrite(GUEST_RIP, rip + l2::LOAD_LEN);
        let (e, _) = enter(true);
        r.exits[2] = exit_name(e);
        fail(&mut r, e);
    }
    r.judge("VMCALL", "EPT_VIOLATION", "HLT");
    r
}

// ------------------------------------------------------------------ L2 沙箱（sandbox.rs 的 Intel 后端）

const REASON_IO: u64 = 30;
const REASON_EXTERNAL_INTERRUPT: u64 = 1;
const REASON_RDMSR: u64 = 31;
const REASON_WRMSR: u64 = 32;
const EXIT_QUALIFICATION: u64 = 0x6400;

/// EPT：第二层页表由 sandbox 维护（写时复制，4 KiB 粒度），这里只拼 EPTP。
unsafe fn build_sandbox_ept(_base: u64, _size: u64, wb: bool) -> u64 {
    let memtype = if wb { 6u64 } else { 0 };
    crate::sandbox::slpt_root(0) | (3 << 3) | memtype
}

/// EPT 支持回写内存类型吗
pub fn ept_wb() -> bool {
    unsafe { rdmsr(IA32_VMX_EPT_VPID_CAP) & (1 << 14) != 0 }
}

/// 让缓存的 guest 物理地址映射失效（改了 EPT 之后、换任务时）。
pub fn invept() {
    unsafe {
        let cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
        if cap & (1 << 20) == 0 {
            return; // 不支持 INVEPT：EPT 违例本身会让出错地址的映射失效
        }
        let all = cap & (1 << 26) != 0;
        let desc: [u64; 2] = [
            crate::sandbox::slpt_root(0) | (3 << 3) | if ept_wb() { 6 } else { 0 },
            0,
        ];
        let kind: u64 = if all { 2 } else { 1 };
        asm!("invept {k}, [{d}]", k = in(reg) kind, d = in(reg) desc.as_ptr(), options(nostack));
    }
}

pub unsafe fn sandbox_setup(
    revision: u32,
    e: &crate::sandbox::Entry,
    base: u64,
    size: u64,
) -> Result<(), u64> {
    setup_vmcs(revision, Mode::Sandbox { e, base, size })
}

/// VMLAUNCH / VMRESUME，进入前放回 guest 的全部通用寄存器（含 RAX），退出后存下来。
/// 返回 false 表示进入失败（没进 guest）。
unsafe fn enter_regs(launched: bool) -> bool {
    let regs = crate::sandbox::regs_ptr(0) as u64;
    asm!(
        "push rbp",
        "push rbx",
        "push rdi",
        "mov rax, 0x6C14", // HOST_RSP
        "vmwrite rax, rsp",
        "lea rdx, [rip + 2f]",
        "mov rax, 0x6C16", // HOST_RIP
        "vmwrite rax, rdx",
        "test esi, esi", // mov 不改标志位，下面一路带到 jnz
        "mov rax, [rdi]",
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
        "jnz 3f",
        "vmlaunch",
        "jmp 4f",
        "3:",
        "vmresume",
        "4:",
        // 进入失败：寄存器里是 guest 的值，记下失败后恢复
        "mov rdi, [rsp]",
        "mov qword ptr [rdi + 56], 1",
        "jmp 5f",
        "2:",
        "push rdi",
        "mov rdi, [rsp + 8]",
        "mov [rdi], rax",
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
        "mov qword ptr [rdi + 56], 0",
        "5:",
        "pop rdi",
        "pop rbx",
        "pop rbp",
        inout("rdi") regs => _,
        inout("rsi") launched as u64 => _,
        out("rax") _, out("rcx") _, out("rdx") _,
        out("r8") _, out("r9") _, out("r10") _, out("r11") _,
        out("r12") _, out("r13") _, out("r14") _, out("r15") _,
    );
    (*crate::sandbox::regs_ptr(0)).0[7] == 0
}

pub fn sandbox_run(first: bool) -> crate::sandbox::Exit {
    use crate::sandbox::Exit;
    let mut launched = !first;
    unsafe {
        loop {
            if !enter_regs(launched) {
                return Exit::Other(0x1_0000 | vmread(VM_INSTR_ERROR));
            }
            launched = true;
            let reason = vmread(EXIT_REASON) & 0xFFFF;
            // NMI 退出：NMI 没有交给任何人（VMX 不会再投递它），L1 自己走一遍 NMI 处理函数（int 2，
            // 走 IDT 的 NMI 门和它的 IST 栈），然后接着跑 guest
            if reason == REASON_EXCEPTION_NMI {
                let info = vmread(EXIT_INTR_INFO);
                if info & (1 << 31) != 0 && (info >> 8) & 7 == 2 {
                    crate::sandbox::L2_NMI_EXITS
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    asm!("int 2", options(nostack));
                    continue;
                }
            }
            // guest 的串口（COM1）在这里模拟，输出转到 L1 控制台
            if reason == REASON_IO {
                let q = vmread(EXIT_QUALIFICATION);
                let port = q >> 16 & 0xFFFF;
                let input = q & 8 != 0;
                if (0x3F8..0x400).contains(&port) && q & 0x30 == 0 {
                    let regs = &mut (*crate::sandbox::regs_ptr(0)).0;
                    if input {
                        let v = if port == 0x3FD { 0x60 } else { 0 };
                        regs[0] = (regs[0] & !0xFF) | v;
                    } else if port == 0x3F8 {
                        crate::sandbox::guest_console(regs[0] as u8);
                    }
                    let rip = vmread(GUEST_RIP);
                    vmwrite(GUEST_RIP, rip + vmread(EXIT_INSTR_LEN));
                    continue;
                }
                return Exit::Io(port);
            }
            return match reason {
                REASON_EXTERNAL_INTERRUPT => Exit::Interrupt,
                REASON_VMCALL => Exit::Hypercall,
                REASON_HLT => Exit::Hlt,
                REASON_RDMSR | REASON_WRMSR => Exit::Msr,
                REASON_EPT_VIOLATION => Exit::Fault(vmread(GUEST_PHYS_ADDR)),
                REASON_TRIPLE_FAULT => Exit::Shutdown,
                r => Exit::Other(r),
            };
        }
    }
}

pub fn sandbox_skip_hypercall() {
    unsafe {
        let rip = vmread(GUEST_RIP);
        vmwrite(GUEST_RIP, rip + vmread(EXIT_INSTR_LEN));
    }
}
