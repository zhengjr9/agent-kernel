//! ak-kernel：AI Native Agent 内核。
//!
//! 启动流程：PVH 入口 → 长模式 → 串口/异常/堆 → VMX 探测 → 内置节点 agent 主循环。
//! 节点 agent 通过 COM2 连接控制面，注册后接收任务和 AI Agent Hook。
#![no_std]
#![no_main]

extern crate alloc;

mod boot;
mod heap;
mod idt;
mod io;
mod l2;
mod pvh;
mod rtc;
#[macro_use]
mod serial;
mod svm;
mod vmx;

use ak_agent::{Agent, NodeInfo, Platform};
use alloc::string::String;
use core::panic::PanicInfo;

struct KernelPlatform {
    uptime: rtc::Uptime,
}

impl Platform for KernelPlatform {
    fn uptime_secs(&mut self) -> u64 {
        self.uptime.secs()
    }
    fn free_mem_mb(&mut self) -> u64 {
        ((heap::HEAP_SIZE - heap::HEAP.used()) / (1024 * 1024)) as u64
    }
    fn console(&mut self, s: &str) {
        print!("{s}");
    }
    fn idle(&mut self) {
        core::hint::spin_loop();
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
    idt::init();
    heap::HEAP.init();
    let boot = pvh::parse(start_info);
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
    let vmtest = boot.arg("vmtest") == Some("1");
    if vmtest {
        println!(
            "[vmtest] {} (virt={virt} l2={l2})",
            if l2 == "pass" { "PASS" } else { "FAIL" }
        );
    }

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
    };
    println!(
        "[agent] node agent '{}' starting, control plane on COM2",
        info.name
    );
    if boot.arg("selftest") == Some("1") {
        if vmtest && l2 != "pass" {
            io::qemu_exit(0x11);
        }
        selftest();
    }
    let mut agent = Agent::new(info);
    let mut link = serial::Com2Link;
    let mut plat = KernelPlatform {
        uptime: rtc::Uptime::new(),
    };
    loop {
        agent.poll(&mut link, &mut plat);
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
    println!("\n!!! kernel panic: {info}");
    io::qemu_exit(0x7e);
    io::halt_forever()
}
