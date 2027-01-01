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
/// VPID（16 位控制字段）
const VPID_FIELD: u64 = 0x0000;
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
        /// 这个 vCPU 的 VMCS（物理地址）、EPTP、VPID（0 是不开）、开不开抢占定时器
        vmcs: u64,
        eptp: u64,
        vpid: u16,
        ptimer: bool,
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

    let vmcs: &mut Region = match &mode {
        Mode::Sandbox { vmcs, .. } => &mut *(*vmcs as *mut Region),
        Mode::Selftest => &mut *core::ptr::addr_of_mut!(VMCS),
    };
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
        Mode::Sandbox { eptp, .. } => *eptp,
    };
    let (vpid, ptimer) = match &mode {
        Mode::Sandbox { vpid, ptimer, .. } => (*vpid, *ptimer),
        Mode::Selftest => (0, false),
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
    } | if ptimer { 1 << 6 } else { 0 }
        // 虚拟 NMI（bit 5，要求 NMI 退出也开着）：L1 往 guest 里注入的 NMI 由处理器记着 guest 的 NMI 屏蔽
        // （guest 状态的 interruptibility bit 3，guest 执行 IRET 时清掉），也才能开 NMI 窗口退出
        | if sandbox && allowed1(pin_msr, 3) && allowed1(pin_msr, 5) {
            1 << 5
        } else {
            0
        };
    let pin = adjust(nmi_exit, pin_msr);
    if sandbox {
        VNMI.store(
            pin & (1 << 5) != 0 && pin & (1 << 3) != 0,
            Ordering::Relaxed,
        );
        NMI_WIN.store(allowed1(proc_msr, 22), Ordering::Relaxed);
    }
    w(PIN_CTLS, pin as u64);
    // HLT 退出（7）、所有端口 I/O 都退出（24）、二级控制（31）；不开 MSR 位图 → 所有 MSR 访问都退出
    w(
        PROC_CTLS,
        adjust((1 << 7) | (1 << 24) | (1 << 31), proc_msr) as u64,
    );
    // EPT（1）；沙箱的 vCPU 有 VPID 时开 VPID（5）：guest 的 TLB 项带着自己的标签，进出 guest 不用全刷
    let ctls2 = (1 << 1) | if vpid != 0 { 1 << 5 } else { 0 };
    w(PROC_CTLS2, adjust(ctls2, IA32_VMX_PROCBASED_CTLS2) as u64);
    if vpid != 0 {
        w(VPID_FIELD, vpid as u64);
    }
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

    // 宿主状态：VM exit 回到这里（沙箱的 vCPU 换了 CPU 时 write_host_state 再写一遍每个 CPU 不同的那些）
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
//
// 每个 vCPU（sandbox.rs 的槽 × vcpu.rs 的 MAX_VCPUS）一个 VMCS、一个 VPID，每个槽一张 EPT（sandbox.rs 维护）。
// 每个 CPU 都 VMXON 成功时（[`multi`]），vCPU 的线程不绑 CPU：一个 VMCS 只在跑它的线程所在的 CPU 上是 active 的——
// 调度器把这个线程换下去时（`sched_out`，在原来的 CPU 上、关着中断）VMCLEAR 它，线程在别的 CPU 上接着跑时
// VMPTRLD、重写每个 CPU 不同的宿主状态（TR、GDTR、GS 基址……）、VMLAUNCH（VMCLEAR 以后 launch 状态是 clear），
// 并且 INVVPID / INVEPT（这个 CPU 上可能还有这个 vCPU 以前留下的 TLB 项）。不是每个 CPU 都开了 VMX 时
// 退回老的做法：一个槽、线程绑在启动处理器上（几个 vCPU 的话在那个 CPU 上轮流跑，VMPTRLD 换着用）。

const REASON_IO: u64 = 30;
const REASON_EXTERNAL_INTERRUPT: u64 = 1;
const REASON_INTERRUPT_WINDOW: u64 = 7;
const REASON_RDMSR: u64 = 31;
const REASON_WRMSR: u64 = 32;
const REASON_PREEMPTION_TIMER: u64 = 52;
const EXIT_QUALIFICATION: u64 = 0x6400;
/// IDT-vectoring information（退出时正在送的事件）和它的错误码
const IDT_VECTORING_INFO: u64 = 0x4408;
const IDT_VECTORING_ERROR: u64 = 0x440A;
const ENTRY_EXCEPTION_ERROR: u64 = 0x4018;
const ENTRY_INSTR_LEN: u64 = 0x401A;
/// VMX 抢占定时器的值（32 位 guest 状态字段）
const PREEMPTION_TIMER_VALUE: u64 = 0x482E;
const IA32_VMX_MISC: u32 = 0x485;
const INTR_VALID: u64 = 1 << 31;
const NONE: usize = usize::MAX;

use crate::vcpu::NV;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

static mut SB_VMCS: [Region; NV] = [const { Region([0; 4096]) }; NV];
/// 每个 vCPU：VMCS 现在 active 在哪个 CPU 上（NONE 是 clear 的）、launch 过没有、下次进入前要不要刷 TLB
static LOADED: [AtomicUsize; NV] = [const { AtomicUsize::new(NONE) }; NV];
static LAUNCHED: [AtomicBool; NV] = [const { AtomicBool::new(false) }; NV];
static NEED_FLUSH: [AtomicBool; NV] = [const { AtomicBool::new(true) }; NV];
/// 最近一次退出的指令长度（线程被换下去、VMCS 被 VMCLEAR 以后再跳过指令时用）
static LAST_LEN: [AtomicU64; NV] = [const { AtomicU64::new(0) }; NV];
/// 每个 CPU 当前的（VMPTRLD 过的）沙箱 VMCS 的物理地址（0 是没有）
static CUR: [AtomicU64; crate::sched::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::sched::MAX_CPUS];
/// 每个 CPU 上每个槽刷到了第二层页表的哪个版本（sandbox::slpt_gen）
static FLUSHED: [[AtomicU64; crate::sandbox::MAX_SLOTS]; crate::sched::MAX_CPUS] =
    [const { [const { AtomicU64::new(u64::MAX) }; crate::sandbox::MAX_SLOTS] };
        crate::sched::MAX_CPUS];

/// 启动处理器 VMXON 成功了、VMCS 的版本号
static VMX_ON: AtomicBool = AtomicBool::new(false);
static REVISION: AtomicU32 = AtomicU32::new(0);
/// VMXON 成功的应用处理器数
pub static VMX_APS: AtomicUsize = AtomicUsize::new(0);
/// 每个 CPU 都开了 VMX：L2 guest 能在任何 CPU 上跑（见上）
static MULTI: AtomicBool = AtomicBool::new(false);
static VPID_ON: AtomicBool = AtomicBool::new(false);
/// 抢占定时器的初值（0 是不用）
static PTIMER: AtomicU32 = AtomicU32::new(0);
/// 抢占定时器每 2^X 个 TSC 周期减一（IA32_VMX_MISC 的低 5 位）
static PT_SHIFT: AtomicU32 = AtomicU32::new(0);
/// 开了虚拟 NMI（能往 guest 里注入 NMI）、能开 NMI 窗口退出
static VNMI: AtomicBool = AtomicBool::new(false);
static NMI_WIN: AtomicBool = AtomicBool::new(false);
const REASON_NMI_WINDOW: u64 = 8;
/// guest interruptibility：STI 阻断、MOV SS 阻断、NMI 阻断（虚拟 NMI 时是 guest 的 NMI 屏蔽）
const BLOCK_STI_MOVSS: u64 = 3;
const BLOCK_NMI: u64 = 1 << 3;

fn vmcs_pa(v: usize) -> u64 {
    unsafe { core::ptr::addr_of!(SB_VMCS[v]) as u64 }
}

/// 启动处理器 VMXON 成功以后（main.rs）记下来，应用处理器上线时照着开
pub fn note_on(st: &VmxStatus) {
    if st.state == "on" {
        REVISION.store(st.revision, Ordering::Relaxed);
        VMX_ON.store(true, Ordering::SeqCst);
    }
}

/// 应用处理器上线时（smp.rs）：启动处理器开了 VMX 的话这个 CPU 也开（IA32_FEATURE_CONTROL、
/// CR0 / CR4 的固定位、自己的 VMXON 区域）
pub fn enable_ap() {
    if !VMX_ON.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        let fc = rdmsr(IA32_FEATURE_CONTROL);
        if fc & 1 != 0 {
            if fc & 4 == 0 {
                return;
            }
        } else {
            wrmsr(IA32_FEATURE_CONTROL, fc | 1 | 4);
        }
        let revision = (rdmsr(IA32_VMX_BASIC) & 0x7fff_ffff) as u32;
        if revision != REVISION.load(Ordering::Relaxed) {
            return;
        }
        let Some(region) = crate::mm::alloc_zeroed() else {
            return;
        };
        (region as *mut u32).write(revision);
        write_cr0((read_cr0() | rdmsr(IA32_VMX_CR0_FIXED0)) & rdmsr(IA32_VMX_CR0_FIXED1));
        write_cr4(
            ((read_cr4() | CR4_VMXE) | rdmsr(IA32_VMX_CR4_FIXED0)) & rdmsr(IA32_VMX_CR4_FIXED1),
        );
        let failed: u8;
        asm!("vmxon [{p}]", "setbe {f}", p = in(reg) &region, f = out(reg_byte) failed, options(nostack));
        if failed == 0 {
            VMX_APS.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn invept_ok() -> bool {
    let cap = unsafe { rdmsr(IA32_VMX_EPT_VPID_CAP) };
    cap & (1 << 20) != 0 && cap & (3 << 25) != 0
}

/// 其余 CPU 都起来以后（main.rs）：每个 CPU 都 VMXON 成功、能 INVEPT 时打开多槽、任何 CPU 的模式；
/// `single` 为真（命令行 `l2vmx=single`）时强制用老的做法。返回说明用的一行。
pub fn smp_ready(single: bool, ptimer: bool) -> alloc::string::String {
    if !VMX_ON.load(Ordering::SeqCst) {
        return "off".into();
    }
    let n = crate::sched::ncpus();
    let aps = VMX_APS.load(Ordering::SeqCst);
    unsafe {
        let cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
        // VPID 要能 INVVPID（单个上下文或全部）
        let vpid =
            allowed1(IA32_VMX_PROCBASED_CTLS2, 5) && cap & (1 << 32) != 0 && cap & (3 << 41) != 0;
        VPID_ON.store(vpid, Ordering::SeqCst);
        let true_ctls = rdmsr(IA32_VMX_BASIC) & (1 << 55) != 0;
        let pin = if true_ctls {
            IA32_VMX_TRUE_PINBASED_CTLS
        } else {
            IA32_VMX_PINBASED_CTLS
        };
        if ptimer && allowed1(pin, 6) {
            // 大约 10 ms：TSC 每 2^X 个周期减一（X 是 IA32_VMX_MISC 的低 5 位）
            let shift = rdmsr(IA32_VMX_MISC) & 0x1F;
            PT_SHIFT.store(shift as u32, Ordering::SeqCst);
            let ticks = crate::clock::tsc_per_ms().max(1_000_000) * 10;
            PTIMER.store(
                (ticks >> shift).clamp(1000, u32::MAX as u64) as u32,
                Ordering::SeqCst,
            );
        }
    }
    let multi = !single && aps + 1 >= n && invept_ok();
    MULTI.store(multi, Ordering::SeqCst);
    alloc::format!(
        "{} on {}/{} cpu(s), vpid={}, preemption timer={}",
        if multi {
            "L2 guests on any cpu (VMCS migrates with VMCLEAR/VMPTRLD)"
        } else {
            "L2 guests on the boot cpu only"
        },
        aps + 1,
        n,
        if VPID_ON.load(Ordering::Relaxed) {
            "on"
        } else {
            "off"
        },
        if PTIMER.load(Ordering::Relaxed) != 0 {
            "on"
        } else {
            "off"
        },
    )
}

/// 每个 CPU 都开了 VMX、沙箱 guest 能在任何 CPU 上跑
pub fn multi() -> bool {
    MULTI.load(Ordering::Relaxed)
}

unsafe fn vmclear(pa: u64) -> bool {
    let bad: u8;
    asm!("vmclear [{p}]", "setbe {b}", p = in(reg) &pa, b = out(reg_byte) bad, options(nostack));
    bad == 0
}

unsafe fn vmptrld(pa: u64) -> bool {
    let bad: u8;
    asm!("vmptrld [{p}]", "setbe {b}", p = in(reg) &pa, b = out(reg_byte) bad, options(nostack));
    bad == 0
}

/// 调度器换下当前线程之前（sched.rs，原来的 CPU 上、关着中断）：这个 CPU 当前的沙箱 VMCS 是这个线程的，
/// VMCLEAR 它（数据写回内存、launch 状态变成 clear），线程到哪个 CPU 上都能再 VMPTRLD
pub fn sched_out() {
    if !MULTI.load(Ordering::Relaxed) {
        return;
    }
    let c = crate::sched::this_cpu();
    let pa = CUR[c].swap(0, Ordering::SeqCst);
    if pa == 0 {
        return;
    }
    unsafe { vmclear(pa) };
    let v = (pa.wrapping_sub(vmcs_pa(0)) / 4096) as usize;
    if v < NV {
        LOADED[v].store(NONE, Ordering::SeqCst);
        LAUNCHED[v].store(false, Ordering::SeqCst);
    }
}

/// vCPU `v` 不再有线程运行它（任务结束、bring-up 线程停下）：在这个 CPU 上 VMCLEAR，
/// 以后哪个 CPU 上的线程都能接着用它（老的做法里也一样，下次在启动处理器上重新 VMPTRLD）
pub fn sandbox_release(v: usize) {
    let irq = crate::sync::irq_save();
    let c = crate::sched::this_cpu();
    if LOADED[v].load(Ordering::SeqCst) == c {
        let pa = vmcs_pa(v);
        unsafe { vmclear(pa) };
        let _ = CUR[c].compare_exchange(pa, 0, Ordering::SeqCst, Ordering::SeqCst);
        LOADED[v].store(NONE, Ordering::SeqCst);
        LAUNCHED[v].store(false, Ordering::SeqCst);
    }
    crate::sync::irq_restore(irq);
}

/// 宿主状态里每个 CPU 不同的字段（vCPU 第一次在这个 CPU 上进入前写）
unsafe fn write_host_state() {
    vmwrite(HOST_CR0, read_cr0());
    vmwrite(HOST_CR3, read_cr3());
    vmwrite(HOST_CR4, read_cr4());
    vmwrite(HOST_FS_BASE, rdmsr(IA32_FS_BASE));
    vmwrite(HOST_GS_BASE, rdmsr(IA32_GS_BASE));
    vmwrite(HOST_TR_BASE, crate::gdt::tss_addr());
    vmwrite(HOST_GDTR_BASE, descriptor_table_base(false));
    vmwrite(HOST_IDTR_BASE, descriptor_table_base(true));
}

/// 关着中断调用：让 vCPU `v` 的 VMCS 成为这个 CPU 的当前 VMCS。别的 CPU 上 active 的话报错（不该发生：
/// 换下线程时已经 VMCLEAR 了）
unsafe fn ensure(v: usize) -> Result<(), u64> {
    let c = crate::sched::this_cpu();
    let pa = vmcs_pa(v);
    let at = LOADED[v].load(Ordering::SeqCst);
    if at == c {
        if CUR[c].load(Ordering::SeqCst) != pa {
            if !vmptrld(pa) {
                return Err(0x3_0001);
            }
            CUR[c].store(pa, Ordering::SeqCst);
        }
        return Ok(());
    }
    if at != NONE {
        return Err(0x3_0002);
    }
    if !vmptrld(pa) {
        return Err(0x3_0003);
    }
    CUR[c].store(pa, Ordering::SeqCst);
    LOADED[v].store(c, Ordering::SeqCst);
    LAUNCHED[v].store(false, Ordering::SeqCst);
    NEED_FLUSH[v].store(true, Ordering::SeqCst);
    write_host_state();
    Ok(())
}

/// 槽的 EPTP
fn eptp(slot: usize) -> u64 {
    let memtype = if ept_wb() { 6u64 } else { 0 };
    crate::sandbox::slpt_root(slot) | (3 << 3) | memtype
}

/// EPT 支持回写内存类型吗
pub fn ept_wb() -> bool {
    unsafe { rdmsr(IA32_VMX_EPT_VPID_CAP) & (1 << 14) != 0 }
}

/// 让这个 CPU 上缓存的槽 `slot` 的 guest 物理地址映射失效（改了 EPT 之后、换了 CPU、换了 guest）。
unsafe fn invept(slot: usize) {
    let cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
    if cap & (1 << 20) == 0 {
        return; // 不支持 INVEPT（这时不开多槽，见 smp_ready）
    }
    let kind: u64 = if cap & (1 << 25) != 0 { 1 } else { 2 };
    let desc: [u64; 2] = [eptp(slot), 0];
    asm!("invept {k}, [{d}]", k = in(reg) kind, d = in(reg) desc.as_ptr(), options(nostack));
}

/// 让这个 CPU 上 VPID `vpid` 的线性地址映射失效（vCPU 换到这个 CPU 上时）
unsafe fn invvpid(vpid: u16) {
    let cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
    let kind: u64 = if cap & (1 << 41) != 0 { 1 } else { 2 };
    let desc: [u64; 2] = [vpid as u64, 0];
    asm!("invvpid {k}, [{d}]", k = in(reg) kind, d = in(reg) desc.as_ptr(), options(nostack));
}

fn vpid_of(v: usize) -> u16 {
    if VPID_ON.load(Ordering::Relaxed) {
        1 + v as u16
    } else {
        0
    }
}

/// 准备 vCPU `v`（槽 `slot` 的 guest）：在这个 CPU 上 VMCLEAR、VMPTRLD、写好全部字段
pub unsafe fn sandbox_setup(
    revision: u32,
    v: usize,
    slot: usize,
    e: &crate::sandbox::Entry,
) -> Result<(), u64> {
    let irq = crate::sync::irq_save();
    let c = crate::sched::this_cpu();
    let pa = vmcs_pa(v);
    let r = if LOADED[v].load(Ordering::SeqCst) != NONE && LOADED[v].load(Ordering::SeqCst) != c {
        Err(0x3_0004)
    } else {
        let r = setup_vmcs(
            revision,
            Mode::Sandbox {
                e,
                vmcs: pa,
                eptp: eptp(slot),
                vpid: vpid_of(v),
                ptimer: PTIMER.load(Ordering::Relaxed) != 0,
            },
        );
        // setup_vmcs 做了 VMCLEAR + VMPTRLD：现在是这个 CPU 的当前 VMCS
        CUR[c].store(pa, Ordering::SeqCst);
        LOADED[v].store(c, Ordering::SeqCst);
        LAUNCHED[v].store(false, Ordering::SeqCst);
        NEED_FLUSH[v].store(true, Ordering::SeqCst);
        r
    };
    crate::sync::irq_restore(irq);
    r
}

/// VMLAUNCH / VMRESUME，进入前放回 guest 的全部通用寄存器（含 RAX），退出后存下来。
/// 返回 false 表示进入失败（没进 guest）。
unsafe fn enter_regs(v: usize, launched: bool) -> bool {
    crate::sandbox::L2_RUN_CPU.store(crate::sched::this_cpu(), Ordering::Relaxed);
    let regs = crate::sandbox::regs_ptr(v) as u64;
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
    (*crate::sandbox::regs_ptr(v)).0[7] == 0
}

/// 中断窗口退出（基于处理器的控制 bit 2）开关
unsafe fn window(on: bool) {
    let p = vmread(PROC_CTLS);
    let n = if on { p | (1 << 2) } else { p & !(1 << 2) };
    if n != p {
        vmwrite(PROC_CTLS, n);
    }
}

/// NMI 窗口退出（基于处理器的控制 bit 22）开关
unsafe fn nmi_window(on: bool) {
    if !NMI_WIN.load(Ordering::Relaxed) {
        return;
    }
    let p = vmread(PROC_CTLS);
    let n = if on { p | (1 << 22) } else { p & !(1 << 22) };
    if n != p {
        vmwrite(PROC_CTLS, n);
    }
}

/// 进入前：有 NMI 等着、guest 没有 NMI 阻断（也没有 STI / MOV SS 的阻断：SDM 26.3.1.5 不许这时注入 NMI）
/// 就注入 NMI（类型 2、向量 2，优先于外部中断），接不了就开 NMI 窗口退出。注入了返回 true。
/// 没有虚拟 NMI 的处理器上 NMI 一直挂着（不注入）
unsafe fn inject_nmi(v: usize) -> bool {
    if !crate::vcpu::nmi_pending(v) || !VNMI.load(Ordering::Relaxed) {
        nmi_window(false);
        return false;
    }
    let block = vmread(GUEST_INTERRUPTIBILITY);
    if block & (2 | BLOCK_NMI) != 0 {
        nmi_window(true);
        return false;
    }
    // 只有 STI 的阻断：它只管下一条指令（多半是 `sti; hlt` 的 HLT，HLT 退出跳过时清掉），下次进入再送；
    // 不开 NMI 窗口（有的处理器在 STI 阻断时也报 NMI 窗口，会一直退出）
    if block & BLOCK_STI_MOVSS != 0 {
        nmi_window(false);
        return false;
    }
    nmi_window(false);
    if !crate::vcpu::take_nmi(v) {
        return false;
    }
    vmwrite(ENTRY_INTR_INFO, 2 | 2 << 8 | INTR_VALID);
    true
}

/// 进入前：有待送的中断而 guest 能接（IF=1、没有 STI / MOV SS 的阻断）就注入；接不了就开中断窗口退出
unsafe fn inject(v: usize) {
    if vmread(ENTRY_INTR_INFO) & INTR_VALID != 0 {
        return; // 退出时没送完的事件已经放回去了
    }
    if inject_nmi(v) {
        return;
    }
    let Some(vec) = crate::vcpu::pending(v) else {
        window(false);
        return;
    };
    if vmread(GUEST_RFLAGS) & 0x200 != 0 && vmread(GUEST_INTERRUPTIBILITY) & 3 == 0 {
        // 类型 0（外部中断）
        vmwrite(ENTRY_INTR_INFO, vec as u64 | INTR_VALID);
        crate::vcpu::accept(v, vec);
        window(false);
    } else {
        window(true);
    }
}

/// 运行 vCPU `v` 直到一次 sandbox.rs 要处理的退出（NMI、串口、中断窗口在这里处理掉）。
/// 返回时中断是关着的，调用方按进来之前的样子恢复。
pub fn sandbox_run(v: usize) -> crate::sandbox::Exit {
    use crate::sandbox::Exit;
    let slot = v / crate::vcpu::MAX_VCPUS;
    unsafe {
        crate::sync::irq_save();
        loop {
            if let Err(e) = ensure(v) {
                return Exit::Other(e);
            }
            // 先置上 in_guest 再看第二层页表的版本：改表项的一方先加版本再看 in_guest（见 vcpu::shootdown）
            let moved = crate::vcpu::enter(v);
            let c = crate::sched::this_cpu();
            let gen = crate::sandbox::slpt_gen(slot);
            let fresh = NEED_FLUSH[v].swap(false, Ordering::SeqCst);
            if fresh || FLUSHED[c][slot].load(Ordering::SeqCst) != gen {
                invept(slot);
                FLUSHED[c][slot].store(gen, Ordering::SeqCst);
            }
            if (fresh || moved) && VPID_ON.load(Ordering::Relaxed) {
                invvpid(vpid_of(v));
            }
            // guest 的 APIC 定时器到期了就记进 IRR
            crate::vcpu::poll_timer(v);
            inject(v);
            let pt = PTIMER.load(Ordering::Relaxed);
            if pt != 0 {
                // guest 的定时器比抢占定时器先到期时，让抢占定时器在那时退出（定时器准到抢占定时器的精度）
                let left = crate::vcpu::timer_left_tsc(v)
                    .map(|t| (t >> PT_SHIFT.load(Ordering::Relaxed)).max(1))
                    .unwrap_or(u64::MAX);
                vmwrite(PREEMPTION_TIMER_VALUE, (pt as u64).min(left));
            }
            // 线程的 FS 基址可能变了（宿主退出时装回这个值）
            vmwrite(HOST_FS_BASE, rdmsr(IA32_FS_BASE));
            let ok = enter_regs(v, LAUNCHED[v].load(Ordering::SeqCst));
            crate::vcpu::exit(v);
            if !ok {
                return Exit::Other(0x1_0000 | vmread(VM_INSTR_ERROR));
            }
            LAUNCHED[v].store(true, Ordering::SeqCst);
            // 注入的中断（或 guest 自己的异常）送到一半退出了（比如压栈时碰到只读的模板页）：下次进入时重送
            let idt = vmread(IDT_VECTORING_INFO);
            if idt & INTR_VALID != 0 {
                // 送到一半的是 NMI：重送之前清掉 NMI 阻断（不然进入检查不过，SDM 26.3.1.5）
                if (idt >> 8) & 7 == 2 && VNMI.load(Ordering::Relaxed) {
                    let s = vmread(GUEST_INTERRUPTIBILITY);
                    vmwrite(GUEST_INTERRUPTIBILITY, s & !BLOCK_NMI);
                }
                vmwrite(ENTRY_INTR_INFO, idt & (INTR_VALID | 0xFFF));
                if idt & (1 << 11) != 0 {
                    vmwrite(ENTRY_EXCEPTION_ERROR, vmread(IDT_VECTORING_ERROR));
                }
                vmwrite(ENTRY_INSTR_LEN, vmread(EXIT_INSTR_LEN));
            }
            let reason = vmread(EXIT_REASON) & 0xFFFF;
            LAST_LEN[v].store(vmread(EXIT_INSTR_LEN), Ordering::Relaxed);
            // NMI 退出：NMI 没有交给任何人（VMX 不会再投递它），L1 自己走一遍 NMI 处理函数（int 2，
            // 走 IDT 的 NMI 门和它的 IST 栈），然后接着跑 guest
            if reason == REASON_EXCEPTION_NMI {
                let info = vmread(EXIT_INTR_INFO);
                if info & (1 << 31) != 0 && (info >> 8) & 7 == 2 {
                    crate::sandbox::L2_NMI_EXITS.fetch_add(1, Ordering::Relaxed);
                    asm!("int 2", options(nostack));
                    continue;
                }
            }
            // NMI 窗口开了（guest 的 IRET 解除了 NMI 阻断）：回到循环开头注入
            if reason == REASON_NMI_WINDOW {
                nmi_window(false);
                continue;
            }
            // 中断窗口开了：回到循环开头注入
            if reason == REASON_INTERRUPT_WINDOW {
                window(false);
                continue;
            }
            // guest 的串口（COM1）在这里模拟，输出转到 L1 控制台
            if reason == REASON_IO {
                let q = vmread(EXIT_QUALIFICATION);
                let port = q >> 16 & 0xFFFF;
                let input = q & 8 != 0;
                if (0x3F8..0x400).contains(&port) && q & 0x30 == 0 {
                    let regs = &mut (*crate::sandbox::regs_ptr(v)).0;
                    if input {
                        let x = if port == 0x3FD { 0x60 } else { 0 };
                        regs[0] = (regs[0] & !0xFF) | x;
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
                REASON_EXTERNAL_INTERRUPT | REASON_PREEMPTION_TIMER => Exit::Interrupt,
                REASON_VMCALL => Exit::Hypercall,
                REASON_HLT => Exit::Hlt,
                REASON_RDMSR => Exit::Msr(false),
                REASON_WRMSR => Exit::Msr(true),
                REASON_EPT_VIOLATION => {
                    // IRET 执行到一半碰到 EPT violation（“IRET 解除了 NMI 阻断”，退出限定的 bit 12）：IRET 会重新执行，
                    // NMI 阻断要放回去（SDM 27.2.3）
                    if VNMI.load(Ordering::Relaxed)
                        && vmread(EXIT_QUALIFICATION) & (1 << 12) != 0
                        && idt & INTR_VALID == 0
                    {
                        let s = vmread(GUEST_INTERRUPTIBILITY);
                        vmwrite(GUEST_INTERRUPTIBILITY, s | BLOCK_NMI);
                    }
                    Exit::Fault(vmread(GUEST_PHYS_ADDR))
                }
                REASON_TRIPLE_FAULT => Exit::Shutdown,
                r => Exit::Other(r),
            };
        }
    }
}

/// 跳过刚退出的那条指令（VMCALL、HLT、RDMSR / WRMSR），清掉 STI / MOV SS 的阻断
pub fn sandbox_skip(v: usize) {
    let irq = crate::sync::irq_save();
    unsafe {
        // 线程在两次退出之间可能被换下去过（VMCS 被 VMCLEAR 了）：先装回来
        if ensure(v).is_ok() {
            let rip = vmread(GUEST_RIP);
            vmwrite(GUEST_RIP, rip + LAST_LEN[v].load(Ordering::Relaxed));
            let s = vmread(GUEST_INTERRUPTIBILITY);
            if s & 3 != 0 {
                vmwrite(GUEST_INTERRUPTIBILITY, s & !3);
            }
        }
    }
    crate::sync::irq_restore(irq);
}

/// 模拟 MMIO 用：guest 的 RIP、CR3 和是不是 64 位代码段（CS 访问权限的 L 位，bit 13）。
/// 线程在两次退出之间可能被换下去过（VMCS 被 VMCLEAR 了）：先装回来
pub fn sandbox_insn_state(v: usize) -> (u64, u64, bool) {
    let irq = crate::sync::irq_save();
    let r = unsafe {
        if ensure(v).is_ok() {
            (
                vmread(GUEST_RIP),
                vmread(GUEST_CR3),
                vmread(GUEST_ES_AR + 2) & (1 << 13) != 0,
            )
        } else {
            (0, 0, false)
        }
    };
    crate::sync::irq_restore(irq);
    r
}

/// 模拟完一条指令（EPT violation 不报指令长度，长度是解码出来的）：RIP 往后挪 `len`，清掉 STI / MOV SS 的阻断
pub fn sandbox_advance(v: usize, len: u64) {
    let irq = crate::sync::irq_save();
    unsafe {
        if ensure(v).is_ok() {
            let rip = vmread(GUEST_RIP);
            vmwrite(GUEST_RIP, rip + len);
            let s = vmread(GUEST_INTERRUPTIBILITY);
            if s & 3 != 0 {
                vmwrite(GUEST_INTERRUPTIBILITY, s & !3);
            }
        }
    }
    crate::sync::irq_restore(irq);
}

/// VMX 抢占定时器开着没有（guest 忙着时它的定时器靠它准时）
pub fn ptimer_on() -> bool {
    PTIMER.load(Ordering::Relaxed) != 0
}
