//! 最简单的用户程序：打印参数、环境变量和身份；`exit=N` 指定退出码，`echo` 把标准输入原样输出。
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
