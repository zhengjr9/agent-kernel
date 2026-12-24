//! 嵌套虚拟化：检测并开启 Intel VMX，让本内核可以作为 L1 hypervisor 运行 L2 microVM。
//!
//! 当前阶段做到 VMXON（进入 VMX root 模式）并把能力上报给调度器；
//! VMCS 配置与 L2 guest 启动见 docs/DESIGN.md 的路线图。
use crate::io::*;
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
