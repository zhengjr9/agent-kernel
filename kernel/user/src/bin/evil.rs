//! 隔离测试：故意做用户态不该做的事，内核应该杀掉这个进程、自己照常运行。
//! 第一个参数选做什么：kwrite（写内核内存）、kread（读内核内存）、kexec（跳到内核代码）、
//! null、cli、hlt、io、msr、stack（无限递归）、spin（死循环，测 CPU 时间上限）、
//! bigmem（一直要内存，测内存上限）、badptr（把内核地址传给系统调用，应该得到 -EFAULT）、
//! peek ADDR（读另一个进程的地址）。
#![no_std]
#![no_main]
use ak_user::println;
use core::arch::asm;

#[inline(never)]
#[allow(unconditional_recursion)]
fn recurse(n: u64) -> u64 {
    let pad = [n; 64];
    core::hint::black_box(&pad);
    recurse(n + 1) + pad[3]
}

fn main(args: &[&str], _env: &[&str]) -> i32 {
    let what = args.get(1).copied().unwrap_or("kwrite");
    println!("evil: trying {what}");
    unsafe {
        match what {
            "kwrite" => core::ptr::write_volatile(0x100000 as *mut u64, 0xdead_beef),
            "kread" => {
                let v = core::ptr::read_volatile(0x200000 as *const u64);
                println!("evil: read kernel memory {v:#x}");
            }
            "kexec" => {
                let f: extern "C" fn() = core::mem::transmute(0x101000usize);
                f();
            }
            "null" => core::ptr::write_volatile(core::ptr::null_mut::<u64>(), 1),
            "cli" => asm!("cli"),
            "hlt" => asm!("hlt"),
            "io" => asm!("out dx, al", in("dx") 0xf4u16, in("al") 0u8),
            "msr" => asm!("rdmsr", in("ecx") 0xC000_0080u32, out("eax") _, out("edx") _),
            "stack" => {
                println!("{}", recurse(0));
            }
            "spin" => {
                let mut x = 0u64;
                loop {
                    x = core::hint::black_box(x.wrapping_add(1));
                }
            }
            "bigmem" => {
                let mut total = 0u64;
                loop {
                    let r = ak_user::grow(1 << 20);
                    if r < 0 {
                        println!("evil: grow failed after {} MiB: {r}", total >> 20);
                        return 2;
                    }
                    // 真的写一下，确认内存可用
                    core::ptr::write_volatile(r as *mut u64, total);
                    total += 1 << 20;
                }
            }
            "badptr" => {
                let r = ak_user::syscall6(ak_user::SYS_WRITE, 1, 0x100000, 64, 0, 0, 0);
                let w = ak_user::syscall6(ak_user::SYS_READ, 0, 0x200000, 64, 0, 0, 0);
                println!("evil: write(kernel ptr) = {r}, read(into kernel ptr) = {w}");
                return if r == -ak_user::EFAULT && w == -ak_user::EFAULT {
                    0
                } else {
                    1
                };
            }
            "peek" => {
                let a = args
                    .get(2)
                    .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok());
                let v = core::ptr::read_volatile(a.unwrap_or(0) as *const u64);
                println!("evil: peeked {v:#x}");
            }
            _ => {
                println!("evil: unknown mode");
                return 1;
            }
        }
    }
    println!("evil: survived {what} (this should not happen)");
    0
}
ak_user::entry!(main);
