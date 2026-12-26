//! ak-kernel：AI Native Agent 内核。
//!
//! 启动流程：PVH 入口 → 长模式 → 串口/异常/堆 → VMX 探测 → 内置节点 agent 主循环。
//! 节点 agent 通过 COM2 连接控制面，注册后接收任务和 AI Agent Hook。
#![no_std]
#![no_main]

extern crate alloc;

mod boot;
mod clock;
mod crash;
mod elf;
mod gdt;
mod heap;
mod idt;
mod io;
mod l2;
mod mm;
mod net;
mod paging;
mod pci;
mod podnet;
mod process;
mod pvh;
mod rtc;
mod sandbox;
#[macro_use]
mod serial;
mod svm;
mod utimer;
mod vfs;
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
    uptime: rtc::Uptime,
    /// 进行中的不阻塞 http 请求
    conns: alloc::vec::Vec<(u32, net::HttpConn)>,
    next_conn: u32,
}

impl Platform for KernelPlatform {
    fn uptime_secs(&mut self) -> u64 {
        self.uptime.secs()
    }
    fn free_mem_mb(&mut self) -> u64 {
        free_mem_bytes() >> 20
    }
    fn console(&mut self, s: &str) {
        print!("{s}");
    }
    fn idle(&mut self) {
        // 没事做时推进网络栈（TCP 定时器、ARP、DHCP 续租）
        if let Some(n) = net::get() {
            n.poll();
        }
        if let Some(p) = podnet::get() {
            p.poll();
        }
        core::hint::spin_loop();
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
    serial::init(serial::COM1);
    serial::init(serial::COM2);
    println!();
    println!(
        "ak-kernel {} — AI Native Agent kernel (x86_64)",
        env!("CARGO_PKG_VERSION")
    );
    gdt::init();
    idt::init();
    heap::HEAP.init();
    clock::init();
    let boot = pvh::parse(start_info);
    // 物理内存：帧分配器管全部可用内存，内核换上自己的四级页表，堆从此可以向帧分配器扩展
    mm::init(&boot.regions, &[(boot.start_info, boot.start_info + 4096)]);
    paging::init(&boot.regions);
    heap::HEAP.enable_growth();
    process::init();
    utimer::init();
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
    println!(
        "[mem]  4-level paging: identity map up to {:#x}, W^X kernel sections, guard pages, lapic timer {} ticks/ms",
        mm::top().max(4 << 30),
        utimer::ticks_per_ms()
    );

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
        let sectors = b.sectors;
        match ak_proto::akfs::Fs::mount(b) {
            Ok(fs) => {
                let (total, used) = fs.usage();
                let files = fs.list("/").len();
                println!(
                    "[disk] virtio-blk {} MiB, akfs: {files} file(s), {} KiB used",
                    sectors * 512 >> 20,
                    used >> 10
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
        cpus: 1,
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
        selftest();
    }
    let mut agent = Agent::new(info);
    if let Some(rt) = runtime {
        agent.isolator = Some(alloc::boxed::Box::new(rt));
    }
    let mut plat = KernelPlatform {
        uptime: rtc::Uptime::new(),
        conns: alloc::vec::Vec::new(),
        next_conn: 0,
    };
    match cp {
        Some(eps) if net::get().is_some() => {
            let mut link = net::TcpLink::new(eps);
            loop {
                agent.poll(&mut link, &mut plat);
            }
        }
        _ => {
            let mut link = serial::Com2Link;
            loop {
                agent.poll(&mut link, &mut plat);
            }
        }
    }
}

/// 启动自检：在内核里直接跑一段 AgentScript，然后通过 isa-debug-exit 退出 QEMU。
fn selftest() -> ! {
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
    let ok = e.result.is_ok() && e.out == "20! = 2432902008176640000 ";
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

/// 节点的空闲内存：帧分配器里的空闲页加上堆里还没用掉的部分。
pub fn free_mem_bytes() -> u64 {
    mm::free_bytes() + (heap::HEAP.capacity() - heap::HEAP.used()) as u64
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crash::panic(info)
}
