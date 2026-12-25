//! L1 内核跑 L2 guest 时共用的部分：guest 内存、guest 代码、guest 页表、自检判定。
//!
//! L2 guest 跑在 32 位保护模式（开 4 MiB 大页分页），它看到的“物理内存”由第二层页表决定
//! （AMD 叫 NPT，Intel 叫 EPT）：只把 guest 物理地址 0..64 KiB 映射到这里的 `GUEST_MEM`，
//! 其余地址都不存在。自检分三步，每一步都靠一次 VM exit 回到内核：
//!
//! 1. guest 计算 1+2+…+100，执行 hypercall（AMD `vmmcall` / Intel `vmcall`），EAX 应为 5050；
//! 2. guest 读 guest 物理地址 0x400000（guest 页表有映射，第二层页表没有）→ NPF / EPT violation，
//!    说明 L2 碰不到 L1 的内存；
//! 3. guest 执行 `hlt`。

#[repr(C, align(4096))]
pub struct Page(pub [u8; 4096]);

pub const GUEST_PAGES: usize = 16; // guest 物理内存 64 KiB
pub const GUEST_ENTRY: u64 = 0x1000;
pub const GUEST_PD: u64 = 0x2000;
pub const GUEST_STACK: u64 = 0x8000;
pub const UNMAPPED_GPA: u64 = 0x40_0000;
pub const EXPECTED_SUM: u64 = 5050;
/// `mov eax, [0x400000]` 的长度，第 2 次退出后跳过它
pub const LOAD_LEN: u64 = 5;
/// hypercall 指令长度（vmmcall / vmcall 都是 3 字节）
pub const HYPERCALL_LEN: u64 = 3;

pub static mut GUEST_MEM: [Page; GUEST_PAGES] = [const { Page([0; 4096]) }; GUEST_PAGES];

/// guest 代码，放在 guest 物理地址 0x1000。
///
/// ```text
/// 0x00  31 C0             xor  eax, eax
/// 0x02  B9 64 00 00 00    mov  ecx, 100
/// 0x07  01 C8             add  eax, ecx
/// 0x09  E2 FC             loop 0x07
/// 0x0B  0F 01 D9|C1       vmmcall | vmcall   ; 第 1 次退出：EAX = 5050
/// 0x0E  A1 00 00 40 00    mov  eax, [0x400000] ; 第 2 次退出：第二层页表里没有这个地址
/// 0x13  F4                hlt                ; 第 3 次退出
/// ```
fn code(intel: bool) -> [u8; 20] {
    [
        0x31,
        0xC0,
        0xB9,
        0x64,
        0x00,
        0x00,
        0x00,
        0x01,
        0xC8,
        0xE2,
        0xFC,
        0x0F,
        0x01,
        if intel { 0xC1 } else { 0xD9 },
        0xA1,
        0x00,
        0x00,
        0x40,
        0x00,
        0xF4,
    ]
}

/// 清空 guest 内存，写入代码和 guest 自己的页表，返回 guest 内存的物理地址。
pub unsafe fn prepare(intel: bool) -> u64 {
    let mem = core::ptr::addr_of_mut!(GUEST_MEM) as *mut u8;
    core::ptr::write_bytes(mem, 0, GUEST_PAGES * 4096);
    let c = code(intel);
    core::ptr::copy_nonoverlapping(c.as_ptr(), mem.add(GUEST_ENTRY as usize), c.len());
    // guest 页表（32 位、4 MiB 大页）：恒等映射 guest 虚拟 [0, 8 MiB)。
    // 0x400000 在 guest 页表里有映射，所以访问它不会在 guest 内部 #PF，而是在第二层页表缺页。
    let pd = mem.add(GUEST_PD as usize) as *mut u32;
    pd.write(0x0000_0083); // P | RW | PS
    pd.add(1).write(0x0040_0083);
    mem as u64
}

/// 每次启动的 L2 自检结果。
pub struct Report {
    /// 三次退出的名字
    pub exits: [&'static str; 3],
    pub sum: u64,
    pub fault_gpa: u64,
    pub ok: bool,
    /// 失败时的补充信息（如 VMX 指令错误号、未预期的退出原因）
    pub detail: u64,
}

impl Report {
    pub fn new() -> Report {
        Report {
            exits: ["-"; 3],
            sum: 0,
            fault_gpa: 0,
            ok: false,
            detail: 0,
        }
    }
    pub fn judge(&mut self, hypercall: &str, fault: &str, halt: &str) {
        self.ok = self.exits == [hypercall, fault, halt]
            && self.sum == EXPECTED_SUM
            && self.fault_gpa == UNMAPPED_GPA;
    }
}
