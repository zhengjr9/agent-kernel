//! 内核随机数：ChaCha20 的密钥流做生成器，种子来自 virtio-rng（有的话）、RDSEED/RDRAND（CPU 支持的话）
//! 和 TSC 抖动。用户程序经系统调用 `random` 取，内核自己（比如以后的 TCP 初始序号）也可以用。
//!
//! 每取一次就用生成器的输出换掉密钥（快速密钥擦除），之前的输出不能从现在的状态倒推回去。
use core::sync::atomic::{AtomicBool, Ordering};

struct State {
    key: [u32; 8],
    counter: u64,
}

static mut ST: State = State {
    key: [0; 8],
    counter: 0,
};
static SEEDED_HW: AtomicBool = AtomicBool::new(false);
/// 种子来源（启动日志和 HELLO 的设备列表用）
static mut SOURCES: [&str; 4] = [""; 4];

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

/// 一个 ChaCha20 块（64 字节）
fn block(key: &[u32; 8], counter: u64) -> [u8; 64] {
    let mut s = [0u32; 16];
    s[..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    s[4..12].copy_from_slice(key);
    s[12] = counter as u32;
    s[13] = (counter >> 32) as u32;
    let init = s;
    for _ in 0..10 {
        quarter(&mut s, 0, 4, 8, 12);
        quarter(&mut s, 1, 5, 9, 13);
        quarter(&mut s, 2, 6, 10, 14);
        quarter(&mut s, 3, 7, 11, 15);
        quarter(&mut s, 0, 5, 10, 15);
        quarter(&mut s, 1, 6, 11, 12);
        quarter(&mut s, 2, 7, 8, 13);
        quarter(&mut s, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[i * 4..i * 4 + 4].copy_from_slice(&s[i].wrapping_add(init[i]).to_le_bytes());
    }
    out
}

/// 多个 CPU 上的线程都会取随机数（几个用户进程同时启动、系统调用 `random`）：状态由一把关中断的自旋锁保护
static LOCK: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

fn st() -> &'static mut State {
    unsafe { &mut *core::ptr::addr_of_mut!(ST) }
}

/// 把一段熵混进密钥。
pub fn mix(data: &[u8]) {
    let _g = LOCK.lock();
    let s = st();
    for (i, b) in data.iter().enumerate() {
        let k = &mut s.key[(i / 4) % 8];
        *k = k.rotate_left(8) ^ (*b as u32) ^ (i as u32).wrapping_mul(0x9e37_79b9);
    }
    // 用一个块的输出重新派生密钥，让每一位输入都扩散到整个密钥
    let b = block(&s.key, s.counter ^ 0xA5A5_5A5A_0000_0000);
    for i in 0..8 {
        s.key[i] = u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
    }
}

fn note(src: &'static str) {
    unsafe {
        let s = &mut *core::ptr::addr_of_mut!(SOURCES);
        if let Some(slot) = s.iter_mut().find(|x| x.is_empty() || **x == src) {
            *slot = src;
        }
    }
}

pub fn sources() -> alloc::vec::Vec<&'static str> {
    unsafe {
        (*core::ptr::addr_of!(SOURCES))
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// 开机时：TSC 抖动 + RDSEED / RDRAND。
pub fn init() {
    let mut buf = [0u8; 256];
    for chunk in buf.chunks_mut(8) {
        // 两次读 TSC 之间做点不定长的事，取低位
        let a = crate::clock::rdtsc();
        for _ in 0..(a & 63) {
            core::hint::spin_loop();
        }
        let b = crate::clock::rdtsc();
        chunk.copy_from_slice(&(a ^ b.rotate_left(17)).to_le_bytes());
    }
    mix(&buf);
    note("tsc");
    let c1 = core::arch::x86_64::__cpuid(1);
    let c7 = core::arch::x86_64::__cpuid_count(7, 0);
    let mut hw = [0u8; 64];
    let mut got = false;
    for chunk in hw.chunks_mut(8) {
        let mut v: u64 = 0;
        let mut ok: u8 = 0;
        unsafe {
            if c7.ebx & (1 << 18) != 0 {
                core::arch::asm!("rdseed {}", "setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack));
            } else if c1.ecx & (1 << 30) != 0 {
                core::arch::asm!("rdrand {}", "setc {}", out(reg) v, out(reg_byte) ok, options(nomem, nostack));
            }
        }
        if ok != 0 {
            got = true;
            chunk.copy_from_slice(&v.to_le_bytes());
        }
    }
    if got {
        mix(&hw);
        note(if c7.ebx & (1 << 18) != 0 {
            "rdseed"
        } else {
            "rdrand"
        });
    }
}

/// virtio-rng 送来的种子。
pub fn seed_hw(data: &[u8], src: &'static str) {
    mix(data);
    note(src);
    SEEDED_HW.store(true, Ordering::Relaxed);
}

pub fn fill(out: &mut [u8]) {
    let _g = LOCK.lock();
    let s = st();
    // 每次都先混一点新的 TSC
    s.key[0] ^= crate::clock::rdtsc() as u32;
    for chunk in out.chunks_mut(64) {
        s.counter += 1;
        let b = block(&s.key, s.counter);
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    // 快速密钥擦除
    s.counter += 1;
    let b = block(&s.key, s.counter);
    for i in 0..8 {
        s.key[i] = u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
    }
}

pub fn u64() -> u64 {
    let mut b = [0u8; 8];
    fill(&mut b);
    u64::from_le_bytes(b)
}
