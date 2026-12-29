//! futex 的等待队列（和硬件无关的部分）：键是（地址空间，用户地址），每个等着的线程一项。
//! 内核在 `FUTEX_WAIT` 时检查用户内存里的值、放进队列、睡到被标成“叫醒了”或者超时；
//! `FUTEX_WAKE` 按到达的先后标记最多 n 个（位掩码有交集的）；`FUTEX_REQUEUE` 把剩下的挪到另一个地址上。
use alloc::vec::Vec;

/// 一个等着的线程
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Waiter {
    pub space: u64,
    pub addr: u64,
    pub tid: u32,
    pub bitset: u32,
    pub woken: bool,
}

#[derive(Default, Debug)]
pub struct Table {
    q: Vec<Waiter>,
}

impl Table {
    pub fn new() -> Table {
        Table::default()
    }

    pub fn wait(&mut self, space: u64, addr: u64, tid: u32, bitset: u32) {
        self.q.retain(|w| w.tid != tid);
        self.q.push(Waiter {
            space,
            addr,
            tid,
            bitset,
            woken: false,
        });
    }

    /// 被叫醒了没有（还在队列里时）
    pub fn woken(&self, tid: u32) -> bool {
        self.q.iter().any(|w| w.tid == tid && w.woken)
    }

    /// 离开队列（叫醒、超时、被信号打断以后）
    pub fn leave(&mut self, tid: u32) {
        self.q.retain(|w| w.tid != tid);
    }

    /// 叫醒最多 `n` 个，返回叫醒了几个
    pub fn wake(&mut self, space: u64, addr: u64, n: u32, bitset: u32) -> u32 {
        let mut k = 0;
        for w in self.q.iter_mut() {
            if k >= n {
                break;
            }
            if !w.woken && w.space == space && w.addr == addr && w.bitset & bitset != 0 {
                w.woken = true;
                k += 1;
            }
        }
        k
    }

    /// 叫醒最多 `n` 个，再把最多 `m` 个还在等的挪到 `to`；返回叫醒的加挪走的个数
    pub fn requeue(&mut self, space: u64, addr: u64, n: u32, to: u64, m: u32) -> u32 {
        let woke = self.wake(space, addr, n, u32::MAX);
        let mut moved = 0;
        for w in self.q.iter_mut() {
            if moved >= m {
                break;
            }
            if !w.woken && w.space == space && w.addr == addr {
                w.addr = to;
                moved += 1;
            }
        }
        woke + moved
    }

    /// 一个地址空间没了（进程结束、execve）：它的等待项全部去掉
    pub fn drop_space(&mut self, space: u64) {
        self.q.retain(|w| w.space != space);
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }
}

/// `FUTEX_WAKE_OP` 的操作：对 `old` 做 op，返回新值；以及比较条件是否成立
pub fn wake_op(encoded: u32, old: u32) -> (u32, bool) {
    let op = (encoded >> 28) & 7;
    let cmp = (encoded >> 24) & 15;
    let mut oparg = (encoded >> 12) & 0xfff;
    let cmparg = encoded & 0xfff;
    if encoded & (8 << 28) != 0 {
        oparg = 1u32.checked_shl(oparg).unwrap_or(0);
    }
    let new = match op {
        0 => oparg,
        1 => old.wrapping_add(oparg),
        2 => old | oparg,
        3 => old & !oparg,
        4 => old ^ oparg,
        _ => old,
    };
    let ok = match cmp {
        0 => old == cmparg,
        1 => old != cmparg,
        2 => (old as i32) < cmparg as i32,
        3 => (old as i32) <= cmparg as i32,
        4 => (old as i32) > cmparg as i32,
        5 => (old as i32) >= cmparg as i32,
        _ => false,
    };
    (new, ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_wake_requeue() {
        let mut t = Table::new();
        t.wait(1, 0x100, 10, u32::MAX);
        t.wait(1, 0x100, 11, u32::MAX);
        t.wait(1, 0x100, 12, 0x2);
        t.wait(2, 0x100, 13, u32::MAX);
        assert_eq!(t.wake(1, 0x100, 1, u32::MAX), 1);
        assert!(t.woken(10) && !t.woken(11));
        // 位掩码没有交集的不叫醒
        assert_eq!(t.wake(1, 0x100, 5, 0x1), 1);
        assert!(t.woken(11) && !t.woken(12));
        // 别的地址空间的同一个地址不受影响
        assert!(!t.woken(13));
        t.leave(10);
        t.leave(11);
        t.wait(1, 0x100, 14, u32::MAX);
        assert_eq!(t.requeue(1, 0x100, 0, 0x200, 10), 2);
        assert_eq!(t.wake(1, 0x200, 10, u32::MAX), 2);
        assert!(t.woken(12) && t.woken(14));
        t.drop_space(1);
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn wake_op_encoding() {
        // FUTEX_OP(FUTEX_OP_SET, 0, FUTEX_OP_CMP_GT, 1)：glibc 的老条件变量
        let enc = (4 << 24) | 1;
        assert_eq!(wake_op(enc, 2), (0, true));
        assert_eq!(wake_op(enc, 1), (0, false));
        // ADD 1，CMP EQ 0
        let enc = (1 << 28) | (1 << 12);
        assert_eq!(wake_op(enc, 0), (1, true));
    }
}
