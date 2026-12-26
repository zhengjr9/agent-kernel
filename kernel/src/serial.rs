//! 16550 串口：COM1 是控制台，COM2 是连到控制面的数据链路。
use crate::io::{inb, outb};
use core::fmt;

pub const COM1: u16 = 0x3f8;
pub const COM2: u16 = 0x2f8;

pub fn init(base: u16) {
    unsafe {
        outb(base + 1, 0x00); // 关中断
        outb(base + 3, 0x80); // DLAB
        outb(base, 0x01); // 115200 波特
        outb(base + 1, 0x00);
        outb(base + 3, 0x03); // 8N1
        outb(base + 2, 0xc7); // FIFO
        outb(base + 4, 0x0b);
    }
}

pub fn write_byte(base: u16, b: u8) {
    unsafe {
        let mut spins = 0u32;
        while inb(base + 5) & 0x20 == 0 && spins < 1_000_000 {
            spins += 1;
            core::hint::spin_loop();
        }
        outb(base, b);
    }
}

pub fn read_byte(base: u16) -> Option<u8> {
    unsafe {
        if inb(base + 5) & 1 != 0 {
            Some(inb(base))
        } else {
            None
        }
    }
}

pub struct Console;

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                write_byte(COM1, b'\r');
            }
            write_byte(COM1, b);
        }
        Ok(())
    }
}

/// 控制台锁：多个 CPU 同时打印时一行不会被拆开。
static CONSOLE: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

pub fn _print(args: fmt::Arguments) {
    use fmt::Write;
    let _g = CONSOLE.lock();
    let _ = Console.write_fmt(args);
}

/// panic 时用：本 CPU 可能正拿着控制台锁，拿不到也照样打印。
pub fn _print_force(args: fmt::Arguments) {
    use fmt::Write;
    let g = CONSOLE.try_lock();
    let _ = Console.write_fmt(args);
    drop(g);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        $crate::serial::_print(format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => {{ $crate::serial::_print(format_args!("{}\n", format_args!($($arg)*))); }};
}

/// 控制面链路（COM2）。
pub struct Com2Link;

impl ak_agent::Link for Com2Link {
    fn read_byte(&mut self) -> Option<u8> {
        read_byte(COM2)
    }
    fn write_str(&mut self, s: &str) {
        for b in s.bytes() {
            write_byte(COM2, b);
        }
    }
}
