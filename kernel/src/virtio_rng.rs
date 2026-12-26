//! virtio-rng（熵源设备，QEMU `-device virtio-rng-pci`，modern 接口）：开机取 256 字节给内核随机数生成器
//! （rng.rs）做种子，之后每启动一个用户进程再补 32 字节。
//!
//! 一条队列：放一块设备可写的缓冲区，通知设备，等它在已用环里交回来（写了多少字节）。
use crate::virtio_pci::{Queue, Transport};

struct Rng {
    _t: Transport,
    q: Queue,
    buf: u64,
}

static mut DEV: Option<Rng> = None;

fn dev() -> Option<&'static mut Rng> {
    unsafe { (*core::ptr::addr_of_mut!(DEV)).as_mut() }
}

/// 从设备读最多 `out.len()`（≤ 4096）字节，返回读到多少。
fn read(r: &mut Rng, out: &mut [u8]) -> usize {
    let n = out.len().min(4096) as u32;
    if r.q.push(&[(r.buf, n, true)]).is_none() {
        return 0;
    }
    r.q.notify();
    let t0 = crate::clock::millis();
    loop {
        if let Some((_, len)) = r.q.pop() {
            let len = (len as usize).min(out.len());
            unsafe { core::ptr::copy_nonoverlapping(r.buf as *const u8, out.as_mut_ptr(), len) };
            return len;
        }
        if crate::clock::millis() - t0 > 200 {
            return 0;
        }
        core::hint::spin_loop();
    }
}

/// 找设备、取种子；返回 (取到的字节数, PCI 位置)（没有设备时 None）。
pub fn init() -> Option<(usize, alloc::string::String)> {
    let mut t = Transport::find(0x1044, 0x1005, 0)?;
    let at = t.bdf();
    t.negotiate(0)?;
    let q = t.queue(0, 16)?;
    t.driver_ok();
    let buf = crate::mm::alloc_zeroed()?;
    let mut r = Rng { _t: t, q, buf };
    let mut seed = [0u8; 256];
    let mut got = 0;
    for _ in 0..16 {
        if got >= seed.len() {
            break;
        }
        got += read(&mut r, &mut seed[got..]);
    }
    if got > 0 {
        crate::rng::seed_hw(&seed[..got], "virtio-rng");
    }
    unsafe { *core::ptr::addr_of_mut!(DEV) = Some(r) };
    Some((got, at))
}

/// 再从设备补一点熵（启动用户进程时调用）。
/// 几个任务线程可能同时启动用户进程：设备的队列一次只给一个用
static LOCK: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

pub fn reseed() {
    let _g = LOCK.lock();
    if let Some(r) = dev() {
        let mut b = [0u8; 32];
        let n = read(r, &mut b);
        if n > 0 {
            crate::rng::mix(&b[..n]);
        }
    }
}
