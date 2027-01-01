//! 大内存的自检（`memtest=1`，`scripts/bigmem-test.sh`）：内核的虚拟地址布局和物理内存有多大无关。
//!
//! - 内核栈区在高半区自己的一个 PML4 项里（KASLR 每次开机随机挑，`nokaslr` 时是第 257 项），和直接映射（低半区）、别名都不重叠；
//! - 线程栈、AP 的栈都带保护区：分一批栈，每块的栈顶下面映射着、保护区不映射，进程的页表里
//!   看到的是同一个映射（栈区那一项是共用的），一块也没有退回到堆上；一个线程跑在这样的栈上；
//! - 内存超过 512 GiB 时：直接映射覆盖了全部内存（1 GiB 页），512 GiB 以上的页帧能分出来、
//!   按恒等地址读写；帧分配器的位图不在堆上（放在 4 GiB 以上的一段内存里）；
//!   进程的页表里没有直接映射；堆扩展先在 512 GiB 以下（退回到堆上的栈要按别名地址交给 CPU）。
//!
//! 栈溢出本身（踩到保护区，变成双重错误、报“内核栈溢出”）是 `crashtest=kstack`，脚本在大内存上也跑一遍。
use crate::paging::{self, ALIAS_SPAN, DIRECT_MAX, KSTACK_SPAN};
use crate::{kstack, mm};
use alloc::format;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

struct Tally {
    ok: u32,
    n: u32,
}

impl Tally {
    fn check(&mut self, what: &str, good: bool, detail: &str) {
        self.n += 1;
        if good {
            self.ok += 1;
        }
        crate::println!(
            "[memtest] {} {what}{}{detail}",
            if good { "ok  " } else { "FAIL" },
            if detail.is_empty() { "" } else { ": " }
        );
    }
}

/// 跑完全部检查。`more` 为 true 时（命令行还有 `selftest=1`）返回，让自检接着跑；否则按结果退出 QEMU。
pub fn run(regions: &[crate::pvh::Region], more: bool) {
    let mut t = Tally { ok: 0, n: 0 };
    layout(&mut t);
    stacks(&mut t);
    big(&mut t, regions);
    crate::println!("[memtest] large memory: {}/{} pass", t.ok, t.n);
    let ok = t.ok == t.n;
    if !ok || !more {
        crate::io::qemu_exit(if ok { 0x10 } else { 0x11 });
    }
}

fn layout(t: &mut Tally) {
    let (b, e) = (kstack::base(), kstack::base() + kstack::SIZE);
    let (kv, alias) = (paging::kstack_va(), paging::alias_base());
    t.check(
        "kernel stack area is in its own higher-half PML4 slot, apart from the direct map and the alias",
        b >= kv
            && e <= kv + KSTACK_SPAN
            && (e <= alias || b >= alias + ALIAS_SPAN)
            && b > DIRECT_MAX
            && paging::alias(b) == b
            && paging::unalias(b) == b,
        &format!(
            "stacks {b:#x}..{e:#x}, direct map 0..{:#x} (ram top {:#x}), alias {alias:#x}..{:#x}",
            DIRECT_MAX,
            mm::top(),
            alias + ALIAS_SPAN
        ),
    );
}

fn stacks(t: &mut Tally) {
    const N: usize = 64;
    let fallbacks = kstack::HEAP_FALLBACKS.load(Ordering::Relaxed);
    let v: Vec<kstack::Stack> = (0..N).map(|_| kstack::alloc(kstack::MAX_STACK)).collect();
    let user = paging::AddressSpace::new();
    let mut good = 0;
    for s in &v {
        let top = s.top();
        let low = top - kstack::MAX_STACK as u64;
        let k = |va: u64| paging::kernel_translate(va);
        let mapped = k(top - 8).is_some() && k(low).is_some();
        // 保护区：栈下面一页、保护区底部都不映射，缺页诊断认得出来
        let guard = k(low - 4096).is_none()
            && k(top - kstack::SLOT).is_none()
            && kstack::in_guard(low - 8)
            && kstack::in_guard(top - kstack::SLOT);
        // 进程的页表里同一个地址是同一页（CPU 在用户的 CR3 下往中转栈上压帧、进用户态的汇编也在这个栈上）
        let same = user.as_ref().is_some_and(|a| {
            paging::translate_raw(a.cr3(), top - 8).map(|x| x.0) == k(top - 8).map(|x| x.0)
                && paging::translate_raw(a.cr3(), low - 4096).is_none()
        });
        if kstack::guarded(s)
            && (paging::kstack_va()..paging::kstack_va() + KSTACK_SPAN).contains(&top)
            && mapped
            && guard
            && same
        {
            good += 1;
        }
    }
    let used = kstack::slots_used();
    drop(v);
    t.check(
        "kernel stacks have guard pages: mapped below the top, unmapped guard area, same mapping in a process page table",
        good == N,
        &format!("{good}/{N} stacks, {used} slot(s) in use"),
    );
    // 线程（和 AP 的启动栈、中转栈、IST 栈）都没有退回到堆上
    static RSP: AtomicU64 = AtomicU64::new(0);
    crate::sched::spawn("memtest", 1, None, || {
        let rsp: u64;
        unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack)) };
        RSP.store(rsp, Ordering::SeqCst);
    });
    for _ in 0..500 {
        if RSP.load(Ordering::SeqCst) != 0 {
            break;
        }
        crate::sched::sleep_ms(2);
    }
    let rsp = RSP.load(Ordering::SeqCst);
    t.check(
        "a kernel thread runs on a guarded stack; no stack fell back to the heap",
        (kstack::base()..kstack::base() + kstack::SIZE).contains(&rsp)
            && kstack::HEAP_FALLBACKS.load(Ordering::Relaxed) == 0
            && fallbacks == 0,
        &format!(
            "thread rsp {rsp:#x}, {} heap fallback(s), {} cpu(s)",
            kstack::HEAP_FALLBACKS.load(Ordering::Relaxed),
            crate::sched::NCPUS.load(Ordering::Relaxed)
        ),
    );
}

fn big(t: &mut Tally, regions: &[crate::pvh::Region]) {
    let top = mm::top();
    let (g1, m2) = paging::direct_pages();
    // 直接映射覆盖全部内存：每 64 GiB 查一页，加上最后一页
    let mut probes: Vec<u64> = (1..=top / (64 << 30))
        .map(|i| (i * (64 << 30)) - 4096)
        .collect();
    probes.push(top - 4096);
    // 内存表里的洞（比如 4 GiB 以下的 PCI 洞）不查
    let ram = |pa: u64| {
        regions
            .iter()
            .any(|r| r.kind == 1 && r.addr <= pa && pa + 4096 <= r.addr + r.size)
    };
    probes.retain(|&pa| ram(pa));
    let mapped = probes
        .iter()
        .all(|&pa| paging::kernel_translate(pa).map(|x| x.0) == Some(pa));
    t.check(
        "the direct map covers all memory (identity, every 64 GiB probed)",
        mapped && paging::direct_top() >= top,
        &format!(
            "{} page(s) probed, ram top {top:#x} ({} GiB), {g1} x 1 GiB + {m2} x 2 MiB pages above 4 GiB, {} MiB usable frames",
            probes.len(),
            top >> 30,
            mm::total_bytes() >> 20
        ),
    );
    if top <= 4 << 30 {
        t.check(
            "frame bitmap on the kernel heap (memory below 4 GiB)",
            mm::bitmap_at() == 0,
            "",
        );
        return;
    }
    let at = mm::bitmap_at();
    let need = (top / 4096).div_ceil(8);
    t.check(
        "frame bitmap for all memory lives in physical memory above 4 GiB, not on the heap",
        at >= 4 << 30
            && !mm::is_free(at)
            && !mm::is_free(at + need - 1)
            && mm::total_bytes() > top / 2,
        &format!("bitmap at {at:#x}, {} KiB", need >> 10),
    );
    if top <= ALIAS_SPAN {
        return;
    }
    // 512 GiB 以上的页帧：分配从高往低，先拿到的就是最高的那些；按恒等地址写满、读回来
    let mut got = Vec::new();
    let mut high = Vec::new();
    for _ in 0..4096 {
        let Some(pa) = mm::alloc() else { break };
        got.push(pa);
        if pa >= ALIAS_SPAN {
            high.push(pa);
        }
        if high.len() >= 16 {
            break;
        }
    }
    let rw = high.len() == 16
        && high.iter().all(|&pa| unsafe {
            let p = pa as *mut u64;
            for i in 0..512 {
                p.add(i).write_volatile(pa ^ i as u64);
            }
            (0..512).all(|i| p.add(i).read_volatile() == pa ^ i as u64)
        });
    let highest = high.iter().copied().max().unwrap_or(0);
    for pa in got {
        mm::free(pa);
    }
    t.check(
        "frames above 512 GiB are allocated and read/written through the direct map",
        rw,
        &format!(
            "{} frame(s) above 512 GiB, highest {highest:#x}",
            high.len()
        ),
    );
    // 进程的页表里没有直接映射（低半区归用户）：512 GiB 以上的物理地址在那里不映射
    let user = paging::AddressSpace::new();
    t.check(
        "process page tables do not contain the direct map above 512 GiB",
        user.is_some_and(|a| {
            paging::translate_raw(a.cr3(), highest).is_none()
                && paging::translate_raw(a.cr3(), top - 4096).is_none()
        }),
        "",
    );
    // 堆扩展先在 512 GiB 以下：一次要 33 MiB（比 32 MiB 的静态区大，一定是扩展出来的；比自检的 40 MiB 小，
    // 自检那一项照样要扩展），地址在别名能覆盖的范围里
    const BIG: usize = 33 << 20;
    let grown = crate::heap::HEAP.grown();
    let v: Vec<u8> = alloc::vec![0x5a; BIG];
    let p = v.as_ptr() as u64;
    t.check(
        "kernel heap growth prefers memory below 512 GiB (a stack that falls back to the heap is given to the CPU by alias)",
        p + BIG as u64 <= ALIAS_SPAN && v[BIG - 1] == 0x5a && crate::heap::HEAP.grown() > grown,
        &format!(
            "33 MiB at {p:#x}, heap {} MiB",
            crate::heap::HEAP.capacity() >> 20
        ),
    );
}
