//! 集群外的 TCP 连接经控制面转出去：节点没有上联网卡（控制链路是串口，或者网卡没拿到地址）时，
//! Linux 镜像容器 `connect` 到 Pod 网络以外的 IPv4 地址不走 NAT（nat.rs，没有网卡就没法发），改由 akd 在
//! 它那台机器上连过去（`EGRESS`，见 `Host::egress` 和控制面的 egress.rs），字节在节点链路上来回。
//!
//! - socket 还是 linuxnet.rs 的 TCP socket（描述符、poll / epoll、FIONREAD、shutdown 照旧），只是没有 smoltcp 的
//!   连接，收发都是对控制面的调用：`send` 一次调用写出去，`recv` 每次最多等 200 毫秒再看（中间看信号）；
//! - NetworkPolicy 的出站规则在节点上检查（和 NAT 一样，不允许的马上 ECONNREFUSED）；
//! - socket 关掉时（最后一个引用没了）连接号放进待关的队列，下一次经控制面的调用时一起关；Pod 结束时
//!   控制面关掉它剩下的连接。
//!
//! 对方看到的源地址是 akd 那台机器的地址（相当于在控制面上做 masquerade）；只有 TCP（UDP 在这种节点上照旧丢掉）。
use super::{deliverable, host, pod, LProc};
use ak_linux::errno::*;
use ak_linux::fs::{POLLHUP, POLLIN, POLLOUT};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

/// 阻塞的 recv 每次让控制面最多等这么久
const RECV_WAIT_MS: u64 = 200;
/// poll 最多隔这么久问一次控制面有没有新数据
const POLL_EVERY_MS: u64 = 20;

static CLOSING: crate::sync::SpinLock<Vec<u64>> = crate::sync::SpinLock::new(Vec::new());

pub struct Relay {
    conn: u64,
    inq: VecDeque<u8>,
    eof: bool,
    err: i32,
    last_poll: u64,
}

impl Drop for Relay {
    fn drop(&mut self) {
        CLOSING.lock().push(self.conn);
    }
}

/// 要不要经控制面转：发往集群外的 IPv4 地址，节点没有上联网卡
pub fn wanted(dst: [u8; 4]) -> bool {
    crate::nat::external(dst) && !crate::nat::has_uplink()
}

fn call(lp: LProc, op: &str, conn: u64, data: &[u8], wait: u64) -> Result<Vec<u8>, String> {
    let p = pod(lp.sh);
    p.io.host_busy += 1;
    // 先关掉已经不用的连接
    let closing: Vec<u64> = core::mem::take(&mut *CLOSING.lock());
    for c in closing {
        let _ = host(lp.sh).egress("close", c, &[], 0);
    }
    // 要等控制面（recv 最多等 `wait` 毫秒）：等的时候放开 Pod 锁
    let r = super::hcall(lp.sh, |h| h.egress(op, conn, data, wait));
    pod(lp.sh).io.host_busy -= 1;
    r
}

fn errno_of(e: &str) -> i32 {
    if e.contains("refused") {
        ECONNREFUSED
    } else if e.contains("timed out") || e.contains("timeout") {
        ETIMEDOUT
    } else if e.contains("unreachable") || e.contains("no route") {
        ENETUNREACH
    } else if e.contains("denied") {
        ECONNREFUSED
    } else {
        ECONNRESET
    }
}

impl Relay {
    /// `connect`：NetworkPolicy 允许的话让控制面连过去
    pub fn open(lp: LProc, pod_ip: [u8; 4], dst: [u8; 4], port: u16) -> Result<Relay, i32> {
        if !crate::nat::allowed(pod_ip, dst, port, true) {
            return Err(ECONNREFUSED);
        }
        let to = alloc::format!("{}.{}.{}.{}:{port}", dst[0], dst[1], dst[2], dst[3]);
        let r = call(lp, "open", 0, to.as_bytes(), 0).map_err(|e| errno_of(&e))?;
        let conn = core::str::from_utf8(&r)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .ok_or(EIO)?;
        crate::println!(
            "[nat]  pod {}.{}.{}.{} -> {to} tcp via the control plane (connection {conn})",
            pod_ip[0],
            pod_ip[1],
            pod_ip[2],
            pod_ip[3]
        );
        Ok(Relay {
            conn,
            inq: VecDeque::new(),
            eof: false,
            err: 0,
            last_poll: 0,
        })
    }

    pub fn send(&mut self, lp: LProc, data: &[u8]) -> Result<usize, i32> {
        if self.err != 0 {
            return Err(EPIPE);
        }
        match call(lp, "send", self.conn, data, 0) {
            Ok(_) => Ok(data.len()),
            Err(e) => {
                self.err = errno_of(&e);
                Err(EPIPE)
            }
        }
    }

    pub fn shut(&mut self, lp: LProc) {
        let _ = call(lp, "shut", self.conn, &[], 0);
    }

    /// 问一次控制面（最多等 `wait` 毫秒），收到的放进队列
    fn fetch(&mut self, lp: LProc, wait: u64) {
        if self.eof || self.err != 0 {
            return;
        }
        match call(lp, "recv", self.conn, &[], wait) {
            Ok(d) => self.inq.extend(d),
            Err(e) if e.contains("eof") => self.eof = true,
            Err(e) => {
                self.err = errno_of(&e);
                self.eof = true;
            }
        }
    }

    pub fn recv(&mut self, lp: LProc, len: usize, nb: bool, peek: bool) -> Result<Vec<u8>, i32> {
        loop {
            if !self.inq.is_empty() {
                let k = len.min(self.inq.len());
                return Ok(if peek {
                    self.inq.iter().take(k).copied().collect()
                } else {
                    self.inq.drain(..k).collect()
                });
            }
            if self.eof {
                return if self.err != 0 && self.err != ECONNRESET {
                    Err(self.err)
                } else {
                    Ok(Vec::new())
                };
            }
            if lp.t().kill || deliverable(lp).is_some() {
                return Err(EINTR);
            }
            self.fetch(lp, if nb { 0 } else { RECV_WAIT_MS });
            if nb && self.inq.is_empty() && !self.eof {
                return Err(EAGAIN);
            }
        }
    }

    pub fn poll(&mut self, lp: LProc, shut_wr: bool) -> u16 {
        let now = crate::clock::millis();
        if self.inq.is_empty() && !self.eof && now >= self.last_poll + POLL_EVERY_MS {
            self.last_poll = now;
            self.fetch(lp, 0);
        }
        let mut r = 0;
        if !self.inq.is_empty() || self.eof {
            r |= POLLIN;
        }
        if self.eof && self.err != 0 {
            r |= POLLHUP;
        }
        if !shut_wr && self.err == 0 {
            r |= POLLOUT;
        }
        r
    }

    pub fn pending(&self) -> usize {
        self.inq.len()
    }
}
