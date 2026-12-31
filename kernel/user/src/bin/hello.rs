//! 最简单的用户程序：打印参数、环境变量和身份；`exit=N` 指定退出码，`echo` 把标准输入原样输出，
//! `busy=N` 做 N 轮只碰进程自己的系统调用（getpid、读时钟、随机数、扩大堆并写一下、写标准输出），
//! 内核处理它们不拿节点 agent 的大锁（kernel-test.sh 看节点日志里拿锁的次数）。
#![no_std]
#![no_main]
use ak_user::{print, println};

fn main(args: &[&str], env: &[&str]) -> i32 {
    let (uid, gid) = ak_user::getuid();
    println!(
        "hello from user mode: pid={} uid={uid} gid={gid}",
        ak_user::getpid()
    );
    print!("args:");
    for a in args {
        print!(" {a}");
    }
    println!();
    for e in env {
        if e.starts_with("GREETING=") {
            println!("env {e}");
        }
    }
    let mut code = 0;
    for a in args {
        if let Some(n) = a.strip_prefix("exit=") {
            code = n.parse().unwrap_or(1);
        }
        if let Some(n) = a.strip_prefix("busy=") {
            let n: u64 = n.parse().unwrap_or(0);
            let mut sum = 0u64;
            for i in 0..n {
                sum = sum.wrapping_add(ak_user::getpid() as u64);
                sum = sum.wrapping_add(ak_user::time(0) as u64);
                let mut r = [0u8; 8];
                ak_user::random(&mut r);
                sum = sum.wrapping_add(u64::from_le_bytes(r) & 1);
                if i % 64 == 0 {
                    let p = ak_user::grow(4096);
                    if p > 0 {
                        unsafe { core::ptr::write_volatile(p as *mut u64, i) };
                    }
                }
                if i % 1024 == 0 {
                    print!(".");
                }
            }
            println!();
            println!("busy: {n} rounds done ({})", sum & 0xff);
        }
        if *a == "echo" {
            let mut b = [0u8; 256];
            loop {
                let n = ak_user::read(0, &mut b);
                if n <= 0 {
                    break;
                }
                print!(
                    "stdin: {}",
                    core::str::from_utf8(&b[..n as usize]).unwrap_or("?")
                );
            }
        }
    }
    code
}
ak_user::entry!(main);
