//! ak-kernel：AI Native Agent 内核。
//!
//! 启动流程：PVH 入口 → 长模式 → GDT/TSS、每 CPU 数据、串口、异常、堆 → 物理内存（帧分配器）和
//! 内核自己的四级页表 → SYSCALL → ACPI（MADT）→ 本地 APIC / IOAPIC / APIC 定时器 → 调度器 →
//! VMX 探测 → 启动其余 CPU（SMP）→ 打开时钟中断 → 设备（中断驱动）、akfs v2 磁盘 → 内置节点 agent。
//! 节点 agent 通过 COM2、网卡或 virtio-vsock 连接控制面，注册后接收任务和 AI Agent Hook；每个任务
//! （AgentScript 程序或者 ring 3 的 ELF 程序）跑在自己的内核线程里，几个任务同时跑
//! （任务槽默认等于 CPU 数，命令行 `slots=N` 可以改）。
#![no_std]
#![no_main]

extern crate alloc;

mod acpi;
mod apic;
mod boot;
mod clock;
mod crash;
mod edgetest;
mod elf;
mod entry;
mod gdt;
mod heap;
mod idt;
mod io;
mod irq;
mod kstack;
mod l2;
mod l2test;
mod linux;
mod memtest;
mod mm;
mod nat;
mod net;
mod paging;
mod pci;
mod podnet;
mod process;
mod pvh;
mod rng;
mod rt;
mod rtc;
mod rwsem;
mod sandbox;
mod sched;
mod schedtest;
mod selftest;
// 上联网卡上的节点端口（NodePort）
mod uplinkport;
#[macro_use]
mod serial;
mod smp;
mod svm;
mod swap;
mod sync;
mod syscall;
mod uproc;
mod utimer;
mod vcpu;
mod vdso;
mod vfs;
mod virtio_blk;
mod virtio_net;
mod virtio_pci;
mod virtio_rng;
mod virtio_vsock;
mod vmx;

use ak_agent::{Agent, NodeInfo, Platform};
use ak_proto::akfs2::{Cred, FsError};
use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;

struct KernelPlatform {
    /// 进行中的不阻塞 http 请求
    conns: alloc::vec::Vec<(u32, net::HttpConn)>,
    next_conn: u32,
    /// 之后的磁盘操作用的身份（agent 按 Pod 的 runAsUser 设置）
    cred: Cred,
}

fn disk_err(path: &str, e: FsError) -> String {
    match e {
        FsError::Io(m) if m.contains("no disk") => m,
        e => alloc::format!("{path}: {e}"),
    }
}

impl Platform for KernelPlatform {
    fn uptime_secs(&mut self) -> u64 {
        clock::millis() / 1000
    }
    fn millis(&mut self) -> u64 {
        clock::millis()
    }
    fn wall_secs(&mut self) -> u64 {
        clock::unix_secs()
    }
    fn free_mem_mb(&mut self) -> u64 {
        free_mem_bytes() >> 20
    }
    fn mem_pressure(&mut self) -> bool {
        // 空闲内存不到总量的 10%（至少 16 MiB）就算紧张
        free_mem_bytes() < (mm::total_bytes() / 10).max(16 << 20)
    }
    fn console(&mut self, s: &str) {
        print!("{s}");
    }
    fn idle(&mut self) {
        self.poll_io();
        core::hint::spin_loop();
    }
    fn poll_io(&mut self) {
        // 推进网络栈（收包、TCP 定时器、ARP、DHCP 续租）
        if let Some(n) = net::get() {
            n.poll();
        }
        if let Some(p) = podnet::get() {
            p.poll();
        }
    }
    fn ip(&mut self) -> Option<String> {
        net::get()
            .and_then(|n| n.ip)
            .map(|ip| alloc::format!("{ip}"))
    }
    fn http(
        &mut self,
        method: &str,
        url: &str,
        body: &str,
        ip: Option<[u8; 4]>,
        source: &str,
    ) -> Result<(u16, String), String> {
        net::http(method, url, body, ip, source)
    }
    fn http_async(&self) -> bool {
        true
    }
    fn http_begin(
        &mut self,
        method: &str,
        url: &str,
        body: &str,
        ip: Option<[u8; 4]>,
        source: &str,
    ) -> Result<u32, String> {
        let c = net::http_begin(method, url, body, ip, source)?;
        self.next_conn += 1;
        self.conns.push((self.next_conn, c));
        Ok(self.next_conn)
    }
    fn http_abort(&mut self, id: u32) {
        if let Some(i) = self.conns.iter().position(|(k, _)| *k == id) {
            let (_, mut c) = self.conns.remove(i);
            c.abort();
        }
    }
    fn http_poll(&mut self, id: u32) -> Option<Result<(u16, String), String>> {
        let Some(i) = self.conns.iter().position(|(k, _)| *k == id) else {
            return Some(Err("unknown http request".into()));
        };
        let r = self.conns[i].1.step()?;
        self.conns.remove(i);
        Some(r)
    }
    fn resolve(&mut self, name: &str) -> Result<[u8; 4], String> {
        net::get().ok_or("this node has no network")?.resolve(name)
    }
    fn set_dns(&mut self, port: u16) {
        if let Some(n) = net::get() {
            n.cluster_dns = n.cp.map(|a| smoltcp::wire::IpEndpoint::new(a, port));
        }
    }
    fn set_pod_ip(&mut self, ip: &str) {
        if let Some(p) = podnet::get() {
            p.set_ip(ip);
        }
    }
    fn listen(&mut self, ip: &str, port: u16, proto: ak_agent::Proto) -> Result<(), String> {
        podnet::get()
            .ok_or_else(|| String::from("this node has no pod network"))?
            .listen(ip, port, proto)
    }
    fn unlisten(&mut self, ip: &str, port: u16) {
        if let Some(p) = podnet::get() {
            p.unlisten(ip, port);
        }
    }
    fn fs_cred(&mut self, uid: u32, gid: u32) {
        self.cred = Cred { uid, gid };
    }
    fn disk_read(&mut self, path: &str) -> Result<Option<alloc::vec::Vec<u8>>, String> {
        match vfs::read_file(path, self.cred) {
            Ok(d) => Ok(Some(d)),
            Err(FsError::NotFound) => Ok(None),
            Err(e) => Err(disk_err(path, e)),
        }
    }
    fn disk_write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        vfs::write_file(path, data, self.cred).map_err(|e| disk_err(path, e))
    }
    fn disk_delete(&mut self, path: &str) -> Result<bool, String> {
        match vfs::remove(path, self.cred) {
            Ok(()) => Ok(true),
            Err(FsError::NotFound) => Ok(false),
            Err(e) => Err(disk_err(path, e)),
        }
    }
    fn disk_list(&mut self, prefix: &str) -> Result<alloc::vec::Vec<(String, u64)>, String> {
        // 前缀以 / 结尾时就是这个目录下的所有文件（递归）
        let dir = match prefix.rfind('/') {
            Some(0) | None => "/",
            Some(i) => &prefix[..i],
        };
        match vfs::walk_files(dir) {
            Ok(v) => Ok(v
                .into_iter()
                .filter(|(n, _)| n.starts_with(prefix))
                .collect()),
            Err(FsError::NotFound) | Err(FsError::NotDir) => Ok(Vec::new()),
            Err(e) => Err(disk_err(prefix, e)),
        }
    }
    fn disk_mkdir(&mut self, path: &str, mode: u32) -> Result<(), String> {
        vfs::mkdir(path, mode, Cred::ROOT, true).map_err(|e| disk_err(path, e))
    }
    fn disk_readdir(&mut self, path: &str) -> Option<Result<Vec<String>, String>> {
        Some(
            vfs::readdir(path, self.cred)
                .map(|v| {
                    v.into_iter()
                        .map(|e| {
                            if e.dir {
                                alloc::format!("{}/", e.name)
                            } else {
                                e.name
                            }
                        })
                        .collect()
                })
                .map_err(|e| disk_err(path, e)),
        )
    }
    fn crash_reported(&mut self) {
        vfs::with_root(|r| {
            if let Some(r) = r {
                r.crash_reported();
            }
        });
    }
    fn power(&mut self, action: &str) -> Result<(), String> {
        // 先让网络栈把“POWERED”那一行送出去
        let t0 = clock::millis();
        while clock::millis() - t0 < 300 {
            if let Some(n) = net::get() {
                n.poll();
            }
        }
        println!("[acpi] power {action} requested by the control plane");
        // 回写缓存里的数据先落盘（和卸载一样）
        if let Err(e) = vfs::sync_all() {
            println!("[disk] sync before power {action}: {e}");
        }
        match action {
            "reboot" => acpi::reboot(),
            _ => acpi::power_off(),
        }
    }
    fn accept(&mut self) -> Option<ak_agent::Incoming> {
        podnet::get()
            .and_then(|p| p.accept())
            .or_else(uplinkport::accept)
    }
    fn respond(&mut self, conn: u32, code: u16, body: &str) {
        if conn & uplinkport::CONN_BIT != 0 {
            uplinkport::respond(conn, code, body);
            return;
        }
        if let Some(p) = podnet::get() {
            p.respond(conn, code, body);
        }
    }
    // 节点端口（NodePort）开在上联网卡的地址和 Pod 网络上节点的地址上
    fn node_port_open(
        &mut self,
        port: u16,
        proto: ak_agent::Proto,
    ) -> Result<alloc::vec::Vec<String>, String> {
        let mut addrs = alloc::vec::Vec::new();
        let mut errs = alloc::vec::Vec::new();
        if let Some(p) = podnet::get() {
            match p.listen("", port, proto) {
                Ok(()) => addrs.extend(p.node_ip()),
                Err(e) => errs.push(e),
            }
        }
        if net::get().is_some_and(|n| n.ip.is_some()) {
            match uplinkport::listen(port, proto) {
                Ok(a) => addrs.push(a),
                Err(e) => errs.push(e),
            }
        }
        if addrs.is_empty() {
            return Err(if errs.is_empty() {
                String::from("this node has no network address")
            } else {
                errs.join("; ")
            });
        }
        Ok(addrs)
    }
    fn node_port_close(&mut self, port: u16, udp: bool) {
        if let Some(p) = podnet::get() {
            p.unlisten_proto("", port, udp);
        }
        uplinkport::unlisten(port, udp);
    }
    // 每个 Pod 一个网络命名空间（podnet.rs）
    fn netns_up(&mut self, ip4: &str, ip6: &str) {
        if let Some(p) = podnet::get() {
            if let Err(e) = p.netns_up(ip4, ip6) {
                println!("[pod]  netns {ip4}: {e}");
            }
        }
    }
    fn netns_down(&mut self, ip4: &str) {
        if let Some(p) = podnet::get() {
            p.netns_down(ip4);
        }
    }
    fn netns_use(&mut self, ip4: Option<&str>) {
        if let Some(p) = podnet::get() {
            p.netns_use(ip4);
        }
    }
    fn resolve6(&mut self, name: &str) -> Result<[u8; 16], String> {
        net::get().ok_or("this node has no network")?.resolve6(name)
    }
    fn pod_loopback(&self) -> bool {
        true
    }
}

extern "C" {
    /// boot.rs 的临时 IDT 接住的 NMI 数
    static ak_early_nmis: u64;
}

/// 启动最早的时候（还没有堆，直接读 PVH 的 start_info）命令行里有没有 `word` 这个参数
fn early_arg(start_info: u64, word: &[u8]) -> bool {
    let cmdline = unsafe { core::ptr::read_volatile((start_info + 24) as *const u64) };
    if cmdline == 0 || cmdline >= 1 << 30 {
        return false;
    }
    // 还没有堆：按词比较，不分配
    let (mut start, mut i) = (0u64, 0u64);
    loop {
        let c = unsafe { core::ptr::read_volatile((cmdline + i) as *const u8) };
        if c == 0 || c == b' ' || i >= 4096 {
            let n = i - start;
            if n == word.len() as u64
                && (0..n).all(|k| unsafe {
                    core::ptr::read_volatile((cmdline + start + k) as *const u8) == word[k as usize]
                })
            {
                return true;
            }
            if c == 0 || i >= 4096 {
                return false;
            }
            start = i + 1;
        }
        i += 1;
    }
}

/// 命令行有 `earlynmi=1` 时（直接读 PVH 的 start_info，这时还没有堆）经 xAPIC 的 ICR 给自己发一个 NMI，
/// 等临时 IDT 的处理计上数。启动页表把 APIC 那 2 MiB 映射成了不可缓存（boot.rs）。
fn early_nmi_test(start_info: u64) -> bool {
    let cmdline = unsafe { core::ptr::read_volatile((start_info + 24) as *const u64) };
    if cmdline == 0 || cmdline >= 1 << 30 {
        return false;
    }
    let want = b"earlynmi=1";
    let mut found = false;
    let mut i = 0u64;
    unsafe {
        while i < 4096 && core::ptr::read_volatile((cmdline + i) as *const u8) != 0 {
            if (0..want.len() as u64).all(|k| {
                core::ptr::read_volatile((cmdline + i + k) as *const u8) == want[k as usize]
            }) {
                found = true;
                break;
            }
            i += 1;
        }
        if !found {
            return false;
        }
        let apic = 0xFEE0_0000u64;
        // 软件打开 APIC（SVR 第 8 位），按自己的 APIC ID 发 NMI（物理目的、送达方式 NMI、assert）。
        // 不用目的简写 self：Intel SDM 里 self 只配 Fixed 送达方式，真机和硬件虚拟化的 APIC 可能不送 NMI
        let svr = (apic + 0xF0) as *mut u32;
        core::ptr::write_volatile(svr, core::ptr::read_volatile(svr) | 0x1FF);
        let id = core::ptr::read_volatile((apic + 0x20) as *const u32) >> 24;
        core::ptr::write_volatile((apic + 0x310) as *mut u32, id << 24);
        core::ptr::write_volatile((apic + 0x300) as *mut u32, 0x0000_4400);
        let mut spins = 0u64;
        while core::ptr::read_volatile(core::ptr::addr_of!(ak_early_nmis)) == 0
            && spins < 100_000_000
        {
            core::hint::spin_loop();
            spins += 1;
        }
    }
    true
}

#[no_mangle]
pub extern "C" fn kmain(start_info: u64) -> ! {
    // KASLR：装 GDT / IDT 之前（它们按别名地址装）用随机数挑别名和内核栈区的位置；`nokaslr` 关掉
    let nokaslr = early_arg(start_info, b"nokaslr");
    rng::init();
    let (kaslr_alias, kaslr_stacks) = paging::kaslr_init(nokaslr);
    // GS 基址指向每 CPU 数据（调度器、锁都靠它），所以最先做
    // 先换上带 TSS 和用户态段的 GDT（重新装段寄存器会清掉 GS 基址），再把 GS 基址指向每 CPU 数据
    // （调度器、锁、系统调用入口都靠它）
    gdt::init_bsp();
    sched::set_gs(0, 0);
    serial::init(serial::COM1);
    serial::init(serial::COM2);
    println!();
    println!(
        "ak-kernel {} — AI Native Agent kernel (x86_64)",
        env!("CARGO_PKG_VERSION")
    );
    let (sa, sk) = paging::kaslr_slide();
    println!(
        "[kaslr] {}: alias {kaslr_alias:#x} (slide {sa:#x}), kernel stacks {kaslr_stacks:#x} (slide {sk:#x})",
        if nokaslr { "off (nokaslr)" } else { "on" }
    );
    // 测试：装 IDT 之前给自己发一个 NMI（boot.rs 的临时 IDT 接住它）
    let early_test = early_nmi_test(start_info);
    idt::init();
    let early = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(ak_early_nmis)) };
    if early > 0 || early_test {
        println!(
            "[boot] {early} NMI(s) before the IDT was loaded, handled by the early boot IDT{}",
            if early_test {
                " (earlynmi=1 sent one)"
            } else {
                ""
            }
        );
    }
    heap::HEAP.init();
    clock::init();
    let boot = pvh::parse(start_info);
    clock::init_wall();
    // 物理内存：帧分配器管全部可用内存，内核换上自己的四级页表，堆从此可以向帧分配器扩展
    let mut keep = alloc::vec![(boot.start_info, boot.start_info + 4096)];
    keep.extend(boot.modules.iter().map(|&(a, n)| (a, a + n)));
    mm::init(&boot.regions, &keep);
    if boot.arg("fsgsbase") == Some("off") {
        entry::NO_FSGSBASE.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    if boot.arg("pcid") == Some("off") {
        paging::NO_PCID.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    if boot.arg("gbpages") == Some("off") {
        paging::NO_1G.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    paging::init(&boot.regions);
    // 4 GiB 以上的内存：页表建好以后帧分配器换一张管全部内存的位图
    mm::init_high(&boot.regions, &keep);
    // 内核的符号表（run-node.sh 用 nm 生成、经 QEMU 的 -initrd 交进来）：崩溃时回溯带函数名
    for &(a, n) in &boot.modules {
        crash::set_symbols(a, n);
    }
    // 机器检查（CR4.MCE、MCA 银行）和 TSC_AUX；AP 上线时各自再调一次（smp.rs）
    entry::cpu_init(0);
    heap::HEAP.enable_growth();
    process::init();
    rng::init();
    // Linux 程序的 vDSO（时钟校准和墙上时间都好了）
    vdso::init();
    let name = String::from(boot.arg("node").unwrap_or("node-0"));
    // 命令行里的 token 是加入集群的凭据，不打印到控制台
    let shown: alloc::vec::Vec<&str> = boot
        .cmdline
        .split_whitespace()
        .map(|a| {
            if a.starts_with("token=") {
                "token=***"
            } else {
                a
            }
        })
        .collect();
    println!("[boot] cmdline: {:?}", shown.join(" "));
    let (ks, ke) = mm::kernel_image();
    println!(
        "[mem]  ram {} MiB in {} region(s), {} MiB usable frames, {} MiB free, kernel image {:#x}..{:#x}, heap {} MiB static + growth",
        boot.ram_bytes >> 20,
        boot.regions.iter().filter(|r| r.kind == 1).count(),
        mm::total_bytes() >> 20,
        mm::free_bytes() >> 20,
        ks,
        ke,
        heap::HEAP_SIZE >> 20
    );
    let (g1, m2) = paging::direct_pages();
    println!(
        "[mem]  4-level paging: identity map up to {:#x} ({g1} x 1 GiB + {m2} x 2 MiB pages above 4 GiB), W^X kernel sections, guard pages{}",
        mm::top().max(4 << 30),
        if paging::pcid_on() {
            ", PCID (user TLB entries kept across kernel entries)"
        } else {
            ""
        }
    );
    if entry::fsgsbase_on() {
        println!("[cpu]  FSGSBASE on: user programs use rd/wrfsbase and rd/wrgsbase, paranoid entries save and restore GS without rdmsr");
    }

    // 中断：ACPI MADT → 本地 APIC（有 x2APIC 就用）+ IOAPIC，屏蔽 8259；`irq=poll` 不开中断（全轮询），
    // `apic=xapic` 不用 x2APIC
    apic::mask_pic();
    let has_acpi = acpi::init(boot.rsdp);
    let madt = acpi::madt();
    let ncpu_madt = madt.as_ref().map(|m| m.cpus.len()).unwrap_or(1);
    let apic_on =
        boot.arg("irq") != Some("poll") && apic::init_bsp(madt, boot.arg("apic") != Some("xapic"));
    if apic_on {
        sched::set_gs(0, apic::id());
        let per_ms = apic::calibrate_timer();
        println!(
            "[cpu]  acpi={has_acpi} madt_cpus={ncpu_madt} apic={} bsp_apic_id={} apic_timer={} kHz (div 16)",
            apic::mode(),
            apic::id(),
            per_ms
        );
    } else {
        // 没有周期时钟中断：用户程序的时间片靠 LAPIC 的一次性计时器（只在用户态时开着，见 utimer.rs）
        utimer::init();
        println!("[cpu]  acpi={has_acpi} madt_cpus={ncpu_madt} apic=off: polling, cooperative scheduling only, user time slices {}",
            if utimer::available() { "on the one-shot lapic timer" } else { "only at system calls" });
    }
    sched::init_bsp();
    if apic_on {
        // 单次模式自检一下：5 ms 后来一次时钟中断
        let before = idt::count(apic::VEC_TIMER);
        apic::timer_oneshot(5_000);
        let t0 = clock::millis();
        unsafe { core::arch::asm!("sti") };
        while idt::count(apic::VEC_TIMER) == before && clock::millis() < t0 + 1000 {
            core::hint::spin_loop();
        }
        unsafe { core::arch::asm!("cli") };
        println!(
            "[cpu]  one-shot APIC timer fired after {} ms: {}",
            clock::millis() - t0,
            if idt::count(apic::VEC_TIMER) > before {
                "ok"
            } else {
                "no interrupt"
            }
        );
    }

    let v = vmx::probe_and_enable();
    println!(
        "[vmx]  state={} revision={:#x} under_hypervisor={}",
        v.state, v.revision, v.under_hypervisor
    );

    // Intel 用 VMCS + EPT、AMD 用 VMCB + NPT，各跑一个被第二层页表隔离的 L2 guest 自检（见 l2.rs）
    let (virt, l2, hw) = if v.state == "on" {
        vmx::note_on(&v);
        let r = vmx::run_selftest(&v);
        report_l2("vmx", &r);
        ("vmx", if r.ok { "pass" } else { "fail" }, "on")
    } else {
        let s = svm::probe_and_enable();
        println!(
            "[svm]  state={} nested_paging={} next_rip={} asids={}",
            s.state, s.nested_paging, s.next_rip, s.asids
        );
        if s.state == "on" && !s.nested_paging {
            println!("[svm]  no nested paging, skipping the L2 self-test");
            ("svm", "skip", "on")
        } else if s.state == "on" {
            let r = svm::run_selftest(&s);
            report_l2("svm", &r);
            ("svm", if r.ok { "pass" } else { "fail" }, "on")
        } else {
            ("none", "skip", v.state)
        }
    };
    // L2 自检通过后装上沙箱运行时：Pod 写 runtimeClassName: l2 的任务会在 L2 guest 里跑
    let mut runtime = None;
    let mut l2 = l2;
    if l2 == "pass" {
        let backend = if virt == "vmx" {
            sandbox::Backend::Vmx
        } else {
            sandbox::Backend::Svm
        };
        // 槽数（同时跑几个 L2 guest）：按 CPU 数（guest 在任何 CPU 上跑），模板和私有页池加起来
        // 最多占一半内存，命令行 `l2slots=N` 可以改；Intel 上不是每个 CPU 都开了 VMX 时只用一个
        // （在启动处理器上，其余 CPU 起来以后才知道，见下面的 vmx::smp_ready）
        let want = match boot.arg("l2slots").and_then(|n| n.parse::<usize>().ok()) {
            Some(n) => n,
            None => {
                let room = (boot.ram_bytes / 2).saturating_sub(sandbox::GUEST_SIZE);
                ncpu_madt.min((room / sandbox::POOL_SIZE) as usize).max(1)
            }
        };
        // 每个 guest 几个 vCPU（`l2vcpus=N`，默认 1）：多于 1 个时 guest 开机时启动 AP，同一个命名空间的
        // 另一个 L2 任务可以加入在跑的 guest、在它的另一个 vCPU 上跑
        let vcpus = boot
            .arg("l2vcpus")
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(1);
        match sandbox::L2Runtime::new(backend, v.revision, boot.ram_bytes, want, vcpus) {
            Ok(mut r) => {
                // 按 Pod 的 CPU 定 vCPU 数时每个 guest 最多几个（`l2maxvcpus=N`，默认 4；另外不超过 CPU 数）
                if let Some(m) = boot.arg("l2maxvcpus").and_then(|n| n.parse::<usize>().ok()) {
                    r.set_max_vcpus(m);
                }
                // 一个 vCPU 上最多几个任务（`l2threads=N`，默认 2）：同一个命名空间的任务没有空 vCPU 可加入时，
                // 在已经有任务的 vCPU 上当 guest 的第二个线程（guest 按自己的 APIC 定时器抢占着轮流跑）
                if let Some(t) = boot.arg("l2threads").and_then(|n| n.parse::<usize>().ok()) {
                    r.set_threads(t);
                }
                // AMD：guest 的定时器比 L1 的时钟中断先到期时临时改 L1 的 APIC 定时器把 guest 踢出来（`l2kick=0` 关掉）
                svm::KICK.store(
                    boot.arg("l2kick") != Some("0"),
                    core::sync::atomic::Ordering::Relaxed,
                );
                // AMD 上 guest 的 AP 从实模式蹦床启动（`l2tramp=0` 退回半虚拟化的启动记录）
                sandbox::set_realmode_ap(boot.arg("l2tramp") != Some("0"));
                if boot.arg("l2tramp") == Some("spin") {
                    sandbox::realmode_canary_spin();
                }
                runtime = Some(r);
            }
            Err(e) => {
                println!("[l2]   sandbox runtime unavailable: {e}");
                l2 = "skip";
            }
        }
    }
    let vmtest = boot.arg("vmtest") == Some("1");
    if vmtest {
        if let Some(rt) = runtime.as_mut() {
            l2 = l2_task_selftest(rt);
        }
        println!(
            "[vmtest] {} (virt={virt} l2={l2})",
            if l2 == "pass" { "PASS" } else { "FAIL" }
        );
    }

    // 其余 CPU：MADT 里列出的都启动（命令行 `cpus=N` 最多用 N 个），然后打开所有 CPU 的时钟中断
    let want = boot
        .arg("cpus")
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(sched::MAX_CPUS)
        .max(1);
    let ncpus = smp::start_aps(want);
    // `nohz=0`：别的 CPU 空闲时也不停时钟（默认停掉，见 sched.rs 的“无时钟空闲”）
    sched::set_nohz(boot.arg("nohz") != Some("0"));
    // `irqaff=spread|bsp|CPU 列表`：设备中断发给哪些 CPU（见 irq.rs）
    irq::configure(boot.arg("irqaff"));
    sched::start();
    // Intel：每个 CPU 都 VMXON 成功了没有（决定 L2 guest 能不能在任何 CPU 上跑、几个槽能不能用）
    if virt == "vmx" && v.state == "on" {
        println!(
            "[vmx]  {}",
            vmx::smp_ready(
                boot.arg("l2vmx") == Some("single"),
                boot.arg("l2ptimer") != Some("0")
            )
        );
    }
    // guest 只能在启动处理器上跑时（Intel 不是每个 CPU 都开了 VMX，或者 `l2vmx=single`）一个 guest 只给一个 vCPU：
    // 几个 vCPU 挤在一个 CPU 上没有并行，guest 里的自旋锁的持有者被抢占时别的 vCPU 只能空转等它
    // （没有 PAUSE 退出），Intel 的 KVM 机器上见过这样卡住
    if let Some(r) = runtime.as_mut() {
        use ak_agent::Isolator;
        if !r.any_cpu() && (r.vcpus > 1 || r.max_vcpus > 1) {
            println!(
                "[l2]   guests run on the boot cpu only: 1 vCPU per guest (l2vcpus={} and l2maxvcpus={} apply when guests can use every cpu)",
                r.vcpus, r.max_vcpus
            );
            r.vcpus = 1;
            r.set_max_vcpus(1);
        }
    }
    if let Some(r) = runtime.as_ref() {
        use ak_agent::Isolator;
        println!(
            "[l2]   sandbox runtime ready (runtimeClassName: l2, {} guest slot(s){})",
            r.usable(),
            if r.any_cpu() {
                ", any cpu"
            } else {
                ", boot cpu"
            }
        );
        println!(
            "[l2]   {} vCPU(s) per guest{}",
            r.vcpus,
            if r.vcpus > 1 {
                " (guest SMP: INIT/SIPI and IPIs through an emulated x2APIC; tasks of one namespace share a guest)"
            } else {
                ""
            }
        );
        println!(
            "[l2]   up to {} task(s) per guest vCPU (same namespace; the guest kernel preempts them on its own APIC timer, {} ms slices); the guest may switch its local APIC to xAPIC (MMIO, emulated)",
            r.threads,
            sandbox::SLICE_MS
        );
        println!(
            "[l2]   a pod's limits.cpu / requests.cpu sets its guest's vCPUs (rounded up, at most {} and the node's {} cpu(s)); emulated local APIC timer (one-shot, periodic, TSC-deadline), LVT and NMI delivery",
            r.max_vcpus,
            sched::ncpus()
        );
    }
    // 可纠正的机器检查错误：每个 CPU 定时轮询 MCA 银行（`mcepoll=毫秒`，默认 10 秒，0 关掉）
    entry::start_mce_poll(
        boot.arg("mcepoll")
            .and_then(|v| v.parse().ok())
            .unwrap_or(10_000),
    );
    if apic_on {
        println!(
            "[smp]  {ncpus} cpu(s) online, preemptive scheduler at {} Hz, {} ms time slices",
            sched::HZ,
            sched::TICK_MS * sched::SLICE_TICKS as u64
        );
    } else {
        println!("[smp]  {ncpus} cpu(s) online, cooperative scheduler (no timer interrupts)");
    }
    // 打在 L2 里的 NMI（其余 CPU 起来以后才测得了）：另一个 CPU 一直往启动处理器（L2 在它上面）发 NMI，
    // guest 里跑一段长的计算；NMI 退出到 L1 处理，guest 接着跑，结果不变
    if vmtest && l2 == "pass" {
        if let Some(rt) = runtime.as_mut() {
            l2 = l2_nmi_selftest(rt);
            println!(
                "[vmtest] {} (NMIs while in L2)",
                if l2 == "pass" { "PASS" } else { "FAIL" }
            );
        }
    }
    // 几个 L2 guest 同时跑（AMD：每个槽自己的第二层页表、私有页池和 VMCB，在别的 CPU 上），
    // guest 里的长计算被时钟中断打断退出到 L1（调度器能抢占它）
    if vmtest && l2 == "pass" {
        if let Some(rt) = runtime.as_mut() {
            l2 = l2_multi_selftest(rt);
            println!(
                "[vmtest] {} (several L2 guests at once)",
                if l2 == "pass" { "PASS" } else { "FAIL" }
            );
        }
    }
    // 多 vCPU 的 L2 guest（`l2vcpus=N`）：guest 自己启动 AP（INIT/SIPI 经模拟的 x2APIC），
    // 同一组的第二个任务加入在跑的 guest、在 AP 上和 vCPU 0 的任务同时跑
    if vmtest && l2 == "pass" {
        if let Some(rt) = runtime.as_mut() {
            l2 = l2_smp_selftest(rt);
            println!(
                "[vmtest] {} (a multi-vCPU L2 guest)",
                if l2 == "pass" { "PASS" } else { "FAIL" }
            );
        }
    }
    // guest 自己的本地 APIC 定时器、LVT、NMI 投递，guest 里的 sleep；按 Pod 的 CPU 定 vCPU 数
    if vmtest && l2 == "pass" {
        if let Some(rt) = runtime.as_mut() {
            l2 = l2test::timer(rt);
            println!(
                "[vmtest] {} (the L2 guest's own APIC timer and NMIs)",
                if l2 == "pass" { "PASS" } else { "FAIL" }
            );
            if l2 == "pass" {
                l2 = l2test::vcpus(rt);
                println!(
                    "[vmtest] {} (guest vCPUs from the pod's cpu)",
                    if l2 == "pass" { "PASS" } else { "FAIL" }
                );
            }
            // 同一个 vCPU 上两个任务（guest 的线程、按 guest 的定时器抢占）、xAPIC 的 MMIO、忙着时定时器的精度、
            // `par` 的线在别的 vCPU 上
            let more: [(fn(&mut sandbox::L2Runtime) -> &'static str, &str); 5] = [
                (l2test::threads, "two tasks on one guest vCPU"),
                (l2test::xapic, "the guest's local APIC in xAPIC mode (MMIO)"),
                (l2test::tprec, "the guest's timer while it is busy"),
                (l2test::par, "par lanes on the guest's other vCPUs"),
                (l2test::ckpt, "checkpoints of tasks in the L2 guest"),
            ];
            for (f, what) in more {
                if l2 == "pass" {
                    l2 = f(rt);
                    println!(
                        "[vmtest] {} ({what})",
                        if l2 == "pass" { "PASS" } else { "FAIL" }
                    );
                }
            }
        }
    }
    // 网卡（virtio-net）：有就用 DHCP 拿地址；命令行带 cp=IP:端口 时控制面链路走 TCP
    let cp = boot.arg("cp").and_then(net::parse_endpoints);
    let net = if boot.arg("selftest") == Some("1") && cp.is_none() {
        None
    } else {
        net::init(if cp.is_some() { 30_000 } else { 5_000 })
    };
    match &net {
        Some(n) => {
            let m = n.mac();
            println!(
                "[net]  virtio-net {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, ip {}, tsc {} kHz",
                m[0],
                m[1],
                m[2],
                m[3],
                m[4],
                m[5],
                n.ip.map(|i| alloc::format!("{i}"))
                    .unwrap_or_else(|| "none".into()),
                clock::tsc_per_ms()
            )
        }
        None => println!("[net]  no network card"),
    }
    let podnet = podnet::init();
    // 开机时找到的设备（HELLO 的 dev=，控制面变成节点标签）
    let mut devices: Vec<String> = Vec::new();
    if net.is_some() {
        devices.push("virtio-net".into());
    }
    if podnet {
        devices.push("virtio-net-pod".into());
    }
    if apic_on || utimer::available() {
        devices.push("lapic-timer".into());
    }
    match acpi::init_power() {
        Some(a) => {
            println!(
                "[acpi] RSDP rev {} at {:#x}, {} tables, PM1a_CNT {:#x}, S5 SLP_TYP {}/{}, reset {:?}",
                a.revision, a.rsdp, a.tables, a.pm1a_cnt, a.slp_typa, a.slp_typb, a.reset
            );
            devices.push("acpi".into());
        }
        None => println!("[acpi] no ACPI tables (power off falls back to isa-debug-exit)"),
    }
    match virtio_rng::init() {
        Some((n, at)) => {
            println!("[rng]  virtio-rng: {n} bytes of seed (pci {at})");
            devices.push("virtio-rng".into());
        }
        None => println!(
            "[rng]  no virtio-rng; seeded from {}",
            rng::sources().join(" + ")
        ),
    }
    if let Some(cid) = virtio_vsock::probe() {
        println!("[vsock] virtio-vsock, guest cid {cid}");
        devices.push("virtio-vsock".into());
    }
    // 本地磁盘：有 virtio-blk 就挂上 akfs v2（空盘格式化，v1 盘迁移，没做完的事务重放）
    let mut disk_mb = 0;
    let mut crash = None;
    // 交换区：第 0 页开头是 `AKSWAP01` 的那块盘（swap.rs）；别的第一块盘是 akfs 的数据盘
    let mut data_disk = None;
    linux::configure_memory(
        boot.arg("swapbehavior"),
        boot.arg("overcommit"),
        boot.arg("overcommit_ratio"),
    );
    for i in 0..virtio_blk::MAX_DEVS {
        let Some(mut b) = virtio_blk::VirtioBlk::probe_nth(i) else {
            break;
        };
        if swap::is_swap(&mut b) && !swap::enabled() {
            let mb = b.sectors * 512 >> 20;
            let slots = swap::init(b);
            println!(
                "[swap] virtio-blk #{i}: {mb} MiB swap area ({slots} pages; swapbehavior {}, overcommit {})",
                if linux::swap_behavior_none() { "NoSwap" } else { "LimitedSwap" },
                linux::overcommit_mode()
            );
            devices.push("swap".into());
        } else if data_disk.is_none() {
            data_disk = Some(b);
        }
    }
    linux::start_reclaim();
    if let Some(b) = data_disk {
        let (sectors, flush, irq) = (b.sectors, b.flush, b.irq);
        match vfs::mount_disk(b) {
            Ok(info) => {
                let root = vfs::root().expect("disk just mounted");
                let (total, used) = root.usage();
                let (files, dirs) = root.counts();
                println!(
                    "[disk] virtio-blk {} MiB, akfs: {files} file(s), {dirs} dir(s), {} KiB used (v2, journaled{}), {}",
                    sectors * 512 >> 20,
                    used >> 10,
                    if flush { ", flush" } else { "" },
                    if irq { "MSI-X interrupts" } else { "polled" }
                );
                if info.formatted {
                    println!("[disk] empty disk: formatted as akfs v2");
                }
                if let Some(n) = info.migrated {
                    println!("[disk] migrated {n} file(s) from an akfs v1 disk to v2");
                }
                if info.replayed {
                    println!("[disk] replayed an unfinished journal transaction");
                }
                if let Some((ts, text)) = root.crash_record() {
                    println!(
                        "[crash] the previous boot crashed (at unix time {ts}); reporting it to the control plane:"
                    );
                    for l in text.lines().take(6) {
                        println!("[crash]   {l}");
                    }
                    crash = Some(text);
                }
                disk_mb = (total >> 20).max(1);
                devices.push("virtio-blk".into());
            }
            Err(e) => println!("[disk] virtio-blk: {e}"),
        }
    }
    vfs::mount_run();
    println!("[vfs]  mounts: {}", vfs::describe());
    let ip = net
        .as_ref()
        .and_then(|n| n.ip)
        .map(|i| alloc::format!("{i}"));

    let info = NodeInfo {
        name,
        cpus: ncpus as u32,
        mem_mb: boot.ram_bytes >> 20,
        vmx: String::from(hw),
        nested: v.under_hypervisor,
        virt: String::from(virt),
        l2: String::from(l2),
        arch: "x86_64",
        token: boot.arg("token").map(String::from),
        ip,
        // Pod 网络的名字（`podnet=NAME`）：接在同一个交换机、或者经覆盖网络互联的交换机上的节点用同一个名字
        // （默认就是 `l2`）；不同名字的节点不直连，经控制面转发
        podnet: podnet.then(
            || match boot.arg("podnet").filter(|n| ak_proto::valid_net_name(n)) {
                Some(n) => &*alloc::boxed::Box::leak(alloc::format!("l2/{n}").into_boxed_str()),
                None => "l2",
            },
        ),
        disk_mb,
        devices,
        features: ["usermode", "elf64", "akfs2", "vfs", "oci"]
            .iter()
            .map(|s| String::from(*s))
            .collect(),
    };
    match &cp {
        Some(eps) => println!(
            "[agent] node agent '{}' starting, control plane on tcp {}",
            info.name,
            eps.iter()
                .map(|e| alloc::format!("{e}"))
                .collect::<alloc::vec::Vec<_>>()
                .join(",")
        ),
        None => println!(
            "[agent] node agent '{}' starting, control plane on COM2",
            info.name
        ),
    }
    println!(
        "[dev]  {} ({} MiB free)",
        info.devices.join(", "),
        free_mem_bytes() >> 20
    );
    if let Some(t) = boot.arg("fstest") {
        selftest::fs_crash_test(
            t,
            boot.arg("fsn").and_then(|n| n.parse().ok()).unwrap_or(200),
        );
    }
    if let Some(t) = boot.arg("crashtest") {
        selftest::crash_test(t);
    }
    // 进出内核的边界情况（NMI 风暴、偏执入口、iretq 出错、#DB / int3 / #MC，见 edgetest.rs）
    if let Some(t) = boot.arg("edgetest") {
        edgetest::run(t, &boot);
    }
    if let Some(t) = boot.arg("acpitest") {
        println!("[acpitest] {t} through ACPI");
        let r = if t == "reboot" {
            acpi::reboot()
        } else {
            acpi::power_off()
        };
        println!("[acpitest] FAIL: {r:?}");
        io::qemu_exit(0x11);
    }
    // 大内存的自检（内核栈区、保护页、直接映射、帧分配器的位图，见 memtest.rs）
    if boot.arg("memtest") == Some("1") {
        memtest::run(&boot.regions, boot.arg("selftest") == Some("1"));
    }
    if boot.arg("selftest") == Some("1") {
        if vmtest && l2 != "pass" {
            io::qemu_exit(0x11);
        }
        selftest(&boot, boot.arg("schedtest") != Some("0"));
    }
    let mut agent = Agent::new(info);
    agent.crash = crash;
    if let Some(rt) = runtime {
        agent.isolator = Some(alloc::boxed::Box::new(rt));
    }
    // 任务槽：默认每个 CPU 一个，`slots=N` 可以改（CPU 密集的任务多于 CPU 时轮流跑）
    agent.slots = boot
        .arg("slots")
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(ncpus as u32)
        .clamp(1, 64);
    agent.hello_extra.push(("irq", String::from(apic::mode())));
    println!(
        "[agent] {} task slot(s); each task runs in its own kernel thread",
        agent.slots
    );
    agent.procs = Some(alloc::boxed::Box::new(syscall::KernelProcs::new()));
    let plat = KernelPlatform {
        conns: alloc::vec::Vec::new(),
        next_conn: 0,
        cred: Cred::ROOT,
    };
    // 统计线程：隔一会儿（`stats=秒`，默认 20）在控制台打一行中断和调度的计数
    let every = boot
        .arg("stats")
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(20)
        .max(1);
    sched::spawn("stats", 3, None, move || loop {
        println!("[irq]  {}", irq::summary());
        println!("[sched] {}", sched::top(4));
        sched::sleep_ms(every * 1000);
    });
    // 链路和 Pod 网卡都有中断时，等待的线程不用频繁醒来轮询
    let pod_irq = podnet::get().is_none_or(|p| p.irq());
    let vsock = boot.arg("vsock").map(String::from);
    if let Some(spec) = &vsock {
        match virtio_vsock::VsockLink::new(spec) {
            Some(link) => {
                println!(
                    "[agent] control plane on vsock {spec} (guest cid {}, polled)",
                    link.cid
                );
                ak_agent::serve(agent, link, plat, &rt::RT)
            }
            None => {
                println!("[vsock] no usable virtio-vsock device for vsock={spec}, falling back")
            }
        }
    }
    match cp {
        Some(eps) if net::get().is_some() => {
            let link_irq = net::get().is_some_and(|n| n.irq());
            rt::DEVICE_IRQS.store(link_irq && pod_irq, core::sync::atomic::Ordering::Relaxed);
            println!(
                "[agent] control link on virtio-net ({})",
                if link_irq {
                    "MSI-X interrupts"
                } else {
                    "polled"
                }
            );
            let link = net::TcpLink::new(eps);
            ak_agent::serve(agent, link, plat, &rt::RT)
        }
        _ => {
            // 串口链路：收到数据时来中断（IRQ 3）
            let irq = irq::serial(serial::COM2, 3);
            rt::DEVICE_IRQS.store(irq && pod_irq, core::sync::atomic::Ordering::Relaxed);
            println!(
                "[agent] control link on COM2 ({})",
                if irq { "interrupt-driven" } else { "polled" }
            );
            ak_agent::serve(agent, serial::Com2Link, plat, &rt::RT)
        }
    }
}

/// 启动自检：调度器和中断的自检（`schedtest.rs`，`schedtest=0` 跳过），内存管理、页表、用户态进程和
/// 系统调用（`selftest.rs`），再在内核里直接跑一段 AgentScript，然后通过 isa-debug-exit 退出 QEMU
/// （全部通过 0x10，否则 0x11）。
fn selftest(boot: &pvh::BootInfo, sched: bool) -> ! {
    let sched_ok = !sched || schedtest::run();
    let sys_ok = selftest::run_all(boot);
    let src = ": fact dup 1 > if dup 1 - recurse * then ; \"20! = \" emit 20 fact .";
    let e = ak_vm::eval(
        src,
        &[],
        alloc::vec::Vec::new(),
        &ak_vm::Limits::default(),
        &mut ak_vm::NoHost,
    );
    println!(
        "[selftest] {} -> {:?} fuel={}",
        e.out, e.result, e.fuel_used
    );
    let ok = e.result.is_ok() && e.out == "20! = 2432902008176640000 " && sched_ok && sys_ok;
    println!("[irq]  {}", irq::summary());
    println!("[selftest] {}", if ok { "PASS" } else { "FAIL" });
    io::qemu_exit(if ok { 0x10 } else { 0x11 });
    io::halt_forever()
}

/// 在 L2 沙箱里跑一个真正的 AgentScript 任务，工具调用经 hypercall 回到这里。
fn l2_task_selftest(rt: &mut sandbox::L2Runtime) -> &'static str {
    use ak_agent::Isolator;
    if l2_task_once(rt) != "pass" {
        return "fail";
    }
    // 第二个任务从干净的模板开始（上一个任务写过的页都收回了）
    struct NoHost;
    impl ak_vm::Host for NoHost {
        fn call(
            &mut self,
            tool: ak_vm::Tool,
            _args: alloc::vec::Vec<ak_vm::Value>,
        ) -> Result<Option<ak_vm::Value>, String> {
            Err(alloc::format!("{} not available", tool.name()))
        }
    }
    match rt.run(
        "\"again: \" emit 6 7 * .",
        &[],
        &ak_vm::Limits::default(),
        &mut NoHost,
    ) {
        Ok(e) if e.result.is_ok() && e.out == "again: 42 " => {
            println!(
                "[l2task] second task {:?} copied={}KiB tasks={} -> pass",
                e.out,
                rt.last_private_pages * 4,
                rt.tasks
            );
            "pass"
        }
        other => {
            println!(
                "[l2task] second task failed: {:?}",
                other.map(|e| (e.out, e.result))
            );
            "fail"
        }
    }
}

fn l2_nmi_selftest(rt: &mut sandbox::L2Runtime) -> &'static str {
    use ak_agent::Isolator;
    use core::sync::atomic::{AtomicBool, Ordering};
    if sched::ncpus() < 2 || !apic::enabled() {
        println!("[l2nmi] skipped (needs 2 cpus with a local APIC)");
        return "pass";
    }
    static RUNNING: AtomicBool = AtomicBool::new(false);
    static SENT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let before = sandbox::L2_NMI_EXITS.load(Ordering::Relaxed);
    RUNNING.store(true, Ordering::SeqCst);
    // guest 不绑 CPU（VMX 每个 CPU 都开着时、SVM 一直如此），多 vCPU 的 guest 里空闲的 vCPU 停在 L1：
    // 往此刻在 guest 里的 CPU 发（发送线程自己不绑 CPU，不发给自己）
    sched::spawn("l2-nmi", 1, None, move || {
        while RUNNING.load(Ordering::SeqCst) {
            let m =
                sandbox::L2_IN_GUEST.load(Ordering::SeqCst) & !(1u64 << sched::this_cpu().min(63));
            if m != 0 {
                let c = m.trailing_zeros() as usize;
                if c < sched::ncpus() {
                    apic::send_nmi(sched::cpu(c).apic_id);
                    SENT.fetch_add(1, Ordering::Relaxed);
                }
            }
            sched::sleep_ms(2);
        }
    });
    struct NoHost;
    impl ak_vm::Host for NoHost {
        fn call(
            &mut self,
            tool: ak_vm::Tool,
            _args: alloc::vec::Vec<ak_vm::Value>,
        ) -> Result<Option<ak_vm::Value>, String> {
            Err(alloc::format!("{} not available", tool.name()))
        }
    }
    // 跑得久一点（KVM 上约 0.2 秒，每 2 ms 一个 NMI），guest 在 L1 里处理退出、被抢占的时候来的 NMI 不算
    let src = "0 3000000 0 do i + loop \"sum: \" emit .";
    let lim = ak_vm::Limits {
        fuel: 500_000_000,
        ..ak_vm::Limits::default()
    };
    let r = rt.run(src, &[], &lim, &mut NoHost);
    RUNNING.store(false, Ordering::SeqCst);
    let exits = sandbox::L2_NMI_EXITS.load(Ordering::Relaxed) - before;
    let ok = matches!(&r, Ok(e) if e.result.is_ok() && e.out == "sum: 4499998500000 ") && exits > 0;
    println!(
        "[l2nmi] {:?}: {} NMIs sent to the L2 cpu, {exits} NMI exits handled in L1 -> {}",
        r.as_ref().map(|e| (e.out.clone(), e.result.clone())),
        SENT.load(Ordering::Relaxed),
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

fn l2_multi_selftest(rt: &mut sandbox::L2Runtime) -> &'static str {
    use ak_agent::Isolator;
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    struct NoHost;
    impl ak_vm::Host for NoHost {
        fn call(
            &mut self,
            tool: ak_vm::Tool,
            _args: alloc::vec::Vec<ak_vm::Value>,
        ) -> Result<Option<ak_vm::Value>, String> {
            Err(alloc::format!("{} not available", tool.name()))
        }
    }
    if rt.slots < 2 || sched::ncpus() < 2 || !rt.any_cpu() {
        println!(
            "[l2multi] skipped ({} slot(s), {} cpu(s), any cpu: {})",
            rt.slots,
            sched::ncpus(),
            rt.any_cpu()
        );
        return "pass";
    }
    let Some(other) = rt.split() else {
        println!("[l2multi] no free slot -> fail");
        return "fail";
    };
    // 运行时句柄只在这个线程里用（Box<dyn Isolator> 不是 Send）
    struct SendIso(alloc::boxed::Box<dyn Isolator>);
    unsafe impl Send for SendIso {}
    static DONE: AtomicUsize = AtomicUsize::new(0);
    static OK: AtomicUsize = AtomicUsize::new(0);
    static CPU: AtomicUsize = AtomicUsize::new(usize::MAX);
    static INTR0: AtomicU64 = AtomicU64::new(0);
    // 循环要长到两个 guest 一定同时在跑、中间至少来一次时钟中断（10 ms 一次）：KVM 上（宿主机原生速度）
    // 30 万次只要十几毫秒，所以用 120 万次（TCG 下几秒）
    let lim = ak_vm::Limits {
        fuel: 50_000_000,
        ..ak_vm::Limits::default()
    };
    let intr0 = sandbox::L2_INTR_EXITS.load(Ordering::Relaxed);
    INTR0.store(intr0, Ordering::Relaxed);
    let boxed = SendIso(other);
    let lim2 = lim.clone();
    sched::spawn("l2-slot1", 1, Some(1), move || {
        let mut b = boxed;
        CPU.store(sched::this_cpu(), Ordering::Relaxed);
        let r = b.0.run(
            "0 1200000 0 do i 2 * + loop \"slot1: \" emit .",
            &[],
            &lim2,
            &mut NoHost,
        );
        if matches!(&r, Ok(e) if e.result.is_ok() && e.out == "slot1: 1439998800000 ") {
            OK.fetch_add(1, Ordering::Relaxed);
        } else {
            println!("[l2multi] slot 1: {:?}", r.map(|e| (e.out, e.result)));
        }
        drop(b);
        DONE.fetch_add(1, Ordering::Release);
    });
    let r = rt.run(
        "0 1200000 0 do i + loop \"slot0: \" emit .",
        &[],
        &lim,
        &mut NoHost,
    );
    let main_ok = matches!(&r, Ok(e) if e.result.is_ok() && e.out == "slot0: 719999400000 ");
    if !main_ok {
        println!("[l2multi] slot 0: {:?}", r.map(|e| (e.out, e.result)));
    }
    while DONE.load(Ordering::Acquire) == 0 {
        sched::sleep_ms(5);
    }
    let both = sandbox::L2_MAX_RUNNING.load(Ordering::Relaxed);
    let intr = sandbox::L2_INTR_EXITS.load(Ordering::Relaxed) - intr0;
    let cpu = CPU.load(Ordering::Relaxed);
    // 句柄扔掉以后槽空出来，可以再分
    let again = rt.split().is_some();
    let ok =
        main_ok && OK.load(Ordering::Relaxed) == 1 && both >= 2 && cpu == 1 && intr > 0 && again;
    println!(
        "[l2multi] {} slot(s): two guests at once (max running {both}), the second on cpu {cpu}, {intr} timer-interrupt exits to L1, slot reusable: {again} -> {}",
        rt.slots,
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

fn l2_smp_selftest(rt: &mut sandbox::L2Runtime) -> &'static str {
    use ak_agent::Isolator;
    use core::sync::atomic::{AtomicUsize, Ordering};
    if rt.vcpus < 2 {
        println!("[l2smp] skipped (1 vCPU per guest; l2vcpus=N gives more)");
        return "pass";
    }
    // 工具调用回到 L1：两个任务各调一次 node
    struct NodeHost(u32, &'static str);
    impl ak_vm::Host for NodeHost {
        fn call(
            &mut self,
            tool: ak_vm::Tool,
            _args: alloc::vec::Vec<ak_vm::Value>,
        ) -> Result<Option<ak_vm::Value>, String> {
            self.0 += 1;
            match tool {
                ak_vm::Tool::Node => Ok(Some(ak_vm::Value::Str(self.1.into()))),
                _ => Err(alloc::format!("{} not available", tool.name())),
            }
        }
    }
    struct SendIso(alloc::boxed::Box<dyn Isolator>);
    unsafe impl Send for SendIso {}
    static DONE: AtomicUsize = AtomicUsize::new(0);
    static OK: AtomicUsize = AtomicUsize::new(0);
    let (sipi0, ipi0, inj0) = (
        vcpu::SIPIS.load(Ordering::Relaxed),
        vcpu::IPIS.load(Ordering::Relaxed),
        vcpu::INJECTED.load(Ordering::Relaxed),
    );
    let Some(a) = rt.split_for("smp-test") else {
        println!("[l2smp] no free slot -> fail");
        return "fail";
    };
    let lim = ak_vm::Limits {
        fuel: 80_000_000,
        ..ak_vm::Limits::default()
    };
    let lim2 = lim.clone();
    let boxed = SendIso(a);
    // 任务 A：开一个 2 vCPU 的 guest，在 vCPU 0 上跑一段长计算（guest 不能在任何 CPU 上跑时绑在启动处理器上）
    let pin = if rt.any_cpu() { None } else { Some(0) };
    sched::spawn("l2-smp-a", 1, pin, move || {
        let mut b = boxed;
        let mut h = NodeHost(0, "from-vcpu0");
        let r = b.0.run(
            "0 1500000 0 do i + loop \"A: \" emit . node emit",
            &[],
            &lim2,
            &mut h,
        );
        if matches!(&r, Ok(e) if e.result.is_ok() && e.out == "A: 1124999250000 from-vcpu0")
            && h.0 == 1
        {
            OK.fetch_add(1, Ordering::Relaxed);
        } else {
            println!("[l2smp] task A: {:?}", r.map(|e| (e.out, e.result)));
        }
        drop(b);
        DONE.fetch_add(1, Ordering::Release);
    });
    // 任务 B：等 A 的 guest 开机，加入它（别的组加入不了），在 AP 上跑
    let t0 = clock::millis();
    let joined = loop {
        if let Some(j) = rt.join("smp-test") {
            break Some(j);
        }
        if DONE.load(Ordering::Acquire) > 0 || clock::millis() > t0 + 20_000 {
            break None;
        }
        sched::sleep_ms(1);
    };
    let Some(mut j) = joined else {
        println!("[l2smp] could not join the running guest -> fail");
        return "fail";
    };
    let other_group = rt.join("someone-else").is_none();
    let slot = j.slot_of().unwrap_or(0);
    let mut h = NodeHost(0, "from-vcpu1");
    let r = j.run(
        "0 1500000 0 do i 2 * + loop \"B: \" emit . node emit",
        &[],
        &lim,
        &mut h,
    );
    let b_ok = matches!(&r, Ok(e) if e.result.is_ok() && e.out == "B: 2249998500000 from-vcpu1")
        && h.0 == 1;
    if !b_ok {
        println!("[l2smp] task B: {:?}", r.map(|e| (e.out, e.result)));
    }
    drop(j);
    while DONE.load(Ordering::Acquire) == 0 {
        sched::sleep_ms(5);
    }
    let aps = sandbox::L2Runtime::aps_online(slot);
    let both = sandbox::L2_MAX_TASK_VCPUS.load(Ordering::Relaxed);
    let sipis = vcpu::SIPIS.load(Ordering::Relaxed) - sipi0;
    let ipis = vcpu::IPIS.load(Ordering::Relaxed) - ipi0;
    let inj = vcpu::INJECTED.load(Ordering::Relaxed) - inj0;
    // guest 拆掉以后槽空出来
    let again = rt.split().is_some();
    let ok = b_ok
        && OK.load(Ordering::Relaxed) == 1
        && other_group
        && both >= 2
        && sipis >= 1
        && ipis >= 1
        && inj >= 2
        && again;
    println!(
        "[l2smp] {} vCPUs per guest: AP online via INIT/SIPI ({sipis} SIPI, {aps} AP(s) online), {ipis} IPI(s) between vCPUs, {inj} interrupt(s) injected, two tasks on two vCPUs of one guest at once (max {both}), other namespace kept out: {other_group}, {} TLB shootdown(s), {} vCPU migration(s), slot reusable: {again} -> {}",
        rt.vcpus,
        vcpu::SHOOTDOWNS.load(Ordering::Relaxed),
        (0..vcpu::NV)
            .map(|v| vcpu::VCPUS[v].migrations.load(Ordering::Relaxed))
            .sum::<u64>(),
        if ok { "pass" } else { "fail" }
    );
    if ok {
        "pass"
    } else {
        "fail"
    }
}

fn l2_task_once(rt: &mut sandbox::L2Runtime) -> &'static str {
    use ak_agent::Isolator;
    struct TestHost(u32);
    impl ak_vm::Host for TestHost {
        fn call(
            &mut self,
            tool: ak_vm::Tool,
            _args: alloc::vec::Vec<ak_vm::Value>,
        ) -> Result<Option<ak_vm::Value>, String> {
            self.0 += 1;
            match tool {
                ak_vm::Tool::Node => Ok(Some(ak_vm::Value::Str("l1-host".into()))),
                _ => Err(alloc::format!("{} not available", tool.name())),
            }
        }
    }
    let src = ": fact dup 1 > if dup 1 - recurse * then ; \"in L2: \" emit 20 fact . node emit";
    let mut h = TestHost(0);
    let lim = ak_vm::Limits::default();
    match rt.run(src, &[], &lim, &mut h) {
        Ok(e) => {
            let ok = e.result.is_ok() && e.out == "in L2: 2432902008176640000 l1-host" && h.0 == 1;
            println!(
                "[l2task] {:?} -> {:?} fuel={} tool_calls={} copied={}KiB -> {}",
                e.out,
                e.result,
                e.fuel_used,
                h.0,
                rt.last_private_pages * 4,
                if ok { "pass" } else { "fail" }
            );
            if ok {
                "pass"
            } else {
                "fail"
            }
        }
        Err(e) => {
            println!("[l2task] error: {e}");
            "fail"
        }
    }
}

fn report_l2(tag: &str, r: &l2::Report) {
    println!(
        "[{tag}]  L2 guest exits: {} {} {}; sum(1..100)={} fault_gpa={:#x} detail={:#x} -> {}",
        r.exits[0],
        r.exits[1],
        r.exits[2],
        r.sum,
        r.fault_gpa,
        r.detail,
        if r.ok { "pass" } else { "fail" }
    );
}

/// 节点的空闲内存：帧分配器里的空闲页加上堆里还没用掉的部分。
pub fn free_mem_bytes() -> u64 {
    mm::free_bytes() + (heap::HEAP.capacity() - heap::HEAP.used()) as u64
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crash::panic(info)
}
