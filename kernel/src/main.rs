//! ak-kernel：AI Native Agent 内核。
//!
//! 启动流程：PVH 入口 → 长模式 → 串口/异常/堆 → ACPI（MADT）→ 本地 APIC / IOAPIC / APIC 定时器 →
//! 调度器 → VMX 探测 → 启动其余 CPU（SMP）→ 打开时钟中断 → 设备（中断驱动）→ 内置节点 agent。
//! 节点 agent 通过 COM2 或网卡连接控制面，注册后接收任务和 AI Agent Hook；每个任务跑在自己的
//! 内核线程里，几个任务同时跑（任务槽默认等于 CPU 数，命令行 `slots=N` 可以改）。
#![no_std]
#![no_main]

extern crate alloc;

mod acpi;
mod apic;
mod boot;
mod clock;
mod heap;
mod idt;
mod io;
mod irq;
mod l2;
mod mmio;
mod net;
mod pci;
mod podnet;
mod pvh;
mod rt;
mod rtc;
mod sandbox;
mod sched;
mod selftest;
#[macro_use]
mod serial;
mod smp;
mod svm;
mod sync;
mod virtio_blk;
mod virtio_net;
mod vmx;

use ak_agent::{Agent, NodeInfo, Platform};
use alloc::string::String;
use core::panic::PanicInfo;

/// 节点本地磁盘（virtio-blk 上的 akfs），没有磁盘时是 None。
static mut DISK: Option<ak_proto::akfs::Fs<virtio_blk::VirtioBlk>> = None;

fn disk() -> Result<&'static mut ak_proto::akfs::Fs<virtio_blk::VirtioBlk>, String> {
    unsafe { (*core::ptr::addr_of_mut!(DISK)).as_mut() }
        .ok_or_else(|| String::from("this node has no disk"))
}

struct KernelPlatform {
    /// 进行中的不阻塞 http 请求
    conns: alloc::vec::Vec<(u32, net::HttpConn)>,
    next_conn: u32,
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
        ((heap::HEAP_SIZE - heap::HEAP.used()) / (1024 * 1024)) as u64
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
    fn disk_read(&mut self, path: &str) -> Result<Option<alloc::vec::Vec<u8>>, String> {
        disk()?.read(path)
    }
    fn disk_write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        disk()?.write(path, data)
    }
    fn disk_delete(&mut self, path: &str) -> Result<bool, String> {
        disk()?.delete(path)
    }
    fn disk_list(&mut self, prefix: &str) -> Result<alloc::vec::Vec<(String, u64)>, String> {
        Ok(disk()?
            .list(prefix)
            .into_iter()
            .map(|(n, l)| (n, l as u64))
            .collect())
    }
    fn accept(&mut self) -> Option<ak_agent::Incoming> {
        podnet::get()?.accept()
    }
    fn respond(&mut self, conn: u32, code: u16, body: &str) {
        if let Some(p) = podnet::get() {
            p.respond(conn, code, body);
        }
    }
}

#[no_mangle]
pub extern "C" fn kmain(start_info: u64) -> ! {
    // GS 基址指向每 CPU 数据（调度器、锁都靠它），所以最先做
    sched::set_gs(0, 0);
    serial::init(serial::COM1);
    serial::init(serial::COM2);
    println!();
    println!(
        "ak-kernel {} — AI Native Agent kernel (x86_64)",
        env!("CARGO_PKG_VERSION")
    );
    idt::init();
    heap::HEAP.init();
    clock::init();
    let boot = pvh::parse(start_info);
    clock::init_wall();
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
    println!(
        "[boot] ram {} MiB, kernel heap {} MiB",
        boot.ram_bytes >> 20,
        heap::HEAP_SIZE >> 20
    );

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
        println!("[cpu]  acpi={has_acpi} madt_cpus={ncpu_madt} apic=off: polling, cooperative scheduling only");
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
        match sandbox::L2Runtime::new(backend, v.revision, boot.ram_bytes) {
            Ok(r) => {
                println!("[l2]   sandbox runtime ready (runtimeClassName: l2)");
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
    sched::start();
    if apic_on {
        println!(
            "[smp]  {ncpus} cpu(s) online, preemptive scheduler at {} Hz, {} ms time slices",
            sched::HZ,
            sched::TICK_MS * sched::SLICE_TICKS as u64
        );
    } else {
        println!("[smp]  {ncpus} cpu(s) online, cooperative scheduler (no timer interrupts)");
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
    // 本地磁盘：有 virtio-blk 就挂上 akfs（没有就格式化）
    let mut disk_mb = 0;
    if let Some(b) = virtio_blk::VirtioBlk::probe() {
        let (sectors, irq) = (b.sectors, b.irq);
        match ak_proto::akfs::Fs::mount(b) {
            Ok(fs) => {
                let (total, used) = fs.usage();
                let files = fs.list("/").len();
                println!(
                    "[disk] virtio-blk {} MiB, akfs: {files} file(s), {} KiB used, {}",
                    sectors * 512 >> 20,
                    used >> 10,
                    if irq { "MSI-X interrupts" } else { "polled" }
                );
                disk_mb = (total >> 20).max(1);
                unsafe { *core::ptr::addr_of_mut!(DISK) = Some(fs) };
            }
            Err(e) => println!("[disk] virtio-blk: {e}"),
        }
    }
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
    if boot.arg("selftest") == Some("1") {
        if vmtest && l2 != "pass" {
            io::qemu_exit(0x11);
        }
        selftest(boot.arg("schedtest") != Some("0"));
    }
    let mut agent = Agent::new(info);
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
    let plat = KernelPlatform {
        conns: alloc::vec::Vec::new(),
        next_conn: 0,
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

/// 启动自检：调度器和中断的自检（`selftest.rs`），再在内核里直接跑一段 AgentScript，
/// 然后通过 isa-debug-exit 退出 QEMU。
fn selftest(sched: bool) -> ! {
    let sched_ok = !sched || selftest::run();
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
    let ok = e.result.is_ok() && e.out == "20! = 2432902008176640000 " && sched_ok;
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

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    serial::_print_force(format_args!(
        "\n!!! kernel panic on cpu {}: {info}\n",
        sched::this_cpu()
    ));
    io::qemu_exit(0x7e);
    io::halt_forever()
}
