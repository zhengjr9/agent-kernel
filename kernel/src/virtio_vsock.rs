//! virtio-vsock：控制面链路的第三种走法（另外两种是 COM2 串口和 virtio-net 上的 TCP）。
//!
//! QEMU：`-device vhost-vsock-pci,guest-cid=<CID>`（宿主机要有 /dev/vhost-vsock），内核命令行
//! `vsock=<端口>`（连宿主机 CID 2 的这个端口）或 `vsock=<CID>:<端口>`。宿主机那边由
//! scripts/vsock-bridge.py 在 AF_VSOCK 上监听，把每条连接转到 akd 的节点网关（TCP）。
//!
//! 设备只有 modern 接口（virtio_pci.rs）。三条队列：0 收、1 发、2 事件。每个包前面是 44 字节的头
//! （源/目的 CID 和端口、长度、类型 STREAM、操作、`buf_alloc` / `fwd_cnt` 流控计数）。
//! 这里只做客户端：发 REQUEST 建连，RW 收发数据，按对方通告的缓冲区大小做信用流控，
//! 消费了一半缓冲区就发 CREDIT_UPDATE；对方 RST / SHUTDOWN 或者事件队列报告传输复位时重连。
//! 和 TcpLink 一样：没连上时输出先攒着（最多 1 MiB）。
use crate::virtio_pci::{Queue, Transport};
use alloc::collections::VecDeque;
use alloc::vec::Vec;

const HDR: usize = 44;
const RXBUF: usize = 4096;
const NRX: usize = 32;
const BUF_ALLOC: u32 = (NRX * (RXBUF - HDR)) as u32;
const HOST_CID: u64 = 2;

const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;
const TYPE_STREAM: u16 = 1;

#[derive(Clone, Copy, PartialEq, Debug)]
enum St {
    Idle,
    Connecting,
    Connected,
}

pub struct VsockLink {
    _t: Transport,
    rx: Queue,
    tx: Queue,
    ev: Queue,
    rx_bufs: Vec<(u16, u64)>,
    ev_buf: u64,
    tx_buf: u64,
    pub cid: u64,
    peer_cid: u64,
    peer_port: u32,
    local_port: u32,
    st: St,
    /// 对方的接收缓冲区和它已经消费的字节数（流控）
    peer_alloc: u32,
    peer_fwd: u32,
    /// 我们发出去的、收到并消费了的字节数
    tx_cnt: u32,
    fwd_cnt: u32,
    fwd_told: u32,
    retry_at: u64,
    since: u64,
    out: VecDeque<u8>,
    inb: VecDeque<u8>,
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn get16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn get32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn get64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// 有没有 vsock 设备（启动日志和 HELLO 的设备列表用），返回 guest CID。
pub fn probe() -> Option<u64> {
    let mut t = Transport::find(0x1053, 0x1053, 0)?;
    t.negotiate(0)?;
    let cid = t.cfg_u64(0);
    Some(cid)
}

impl VsockLink {
    /// `spec` 是 `端口` 或 `CID:端口`。
    pub fn new(spec: &str) -> Option<VsockLink> {
        let (cid, port) = match spec.split_once(':') {
            Some((c, p)) => (c.parse().ok()?, p.parse().ok()?),
            None => (HOST_CID, spec.parse().ok()?),
        };
        let mut t = Transport::find(0x1053, 0x1053, 0)?;
        t.negotiate(0)?;
        let rx = t.queue(0, 64)?;
        let tx = t.queue(1, 64)?;
        let ev = t.queue(2, 8)?;
        t.driver_ok();
        let me = t.cfg_u64(0);
        let mut l = VsockLink {
            _t: t,
            rx,
            tx,
            ev,
            rx_bufs: Vec::new(),
            ev_buf: crate::mm::alloc_zeroed()?,
            tx_buf: crate::mm::alloc_zeroed()?,
            cid: me,
            peer_cid: cid,
            peer_port: port,
            local_port: 40000 + (crate::rng::u64() % 20000) as u32,
            st: St::Idle,
            peer_alloc: 0,
            peer_fwd: 0,
            tx_cnt: 0,
            fwd_cnt: 0,
            fwd_told: 0,
            retry_at: 0,
            since: 0,
            out: VecDeque::new(),
            inb: VecDeque::new(),
        };
        for _ in 0..NRX {
            let b = crate::mm::alloc_zeroed()?;
            let h = l.rx.push(&[(b, RXBUF as u32, true)])?;
            l.rx_bufs.push((h, b));
        }
        l.rx.notify();
        let eb = l.ev_buf;
        l.ev.push(&[(eb, 8, true)])?;
        l.ev.notify();
        Some(l)
    }

    fn header(&self, op: u16, len: u32) -> [u8; HDR] {
        let mut h = [0u8; HDR];
        put64(&mut h, 0, self.cid);
        put64(&mut h, 8, self.peer_cid);
        put32(&mut h, 16, self.local_port);
        put32(&mut h, 20, self.peer_port);
        put32(&mut h, 24, len);
        put16(&mut h, 28, TYPE_STREAM);
        put16(&mut h, 30, op);
        put32(&mut h, 36, BUF_ALLOC);
        put32(&mut h, 40, self.fwd_cnt);
        h
    }

    /// 发一个包（同步：等设备把发送缓冲区交回来）。
    fn send(&mut self, op: u16, data: &[u8]) -> bool {
        let h = self.header(op, data.len() as u32);
        let n = HDR + data.len();
        unsafe {
            core::ptr::copy_nonoverlapping(h.as_ptr(), self.tx_buf as *mut u8, HDR);
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (self.tx_buf + HDR as u64) as *mut u8,
                data.len(),
            );
        }
        if self.tx.push(&[(self.tx_buf, n as u32, false)]).is_none() {
            return false;
        }
        self.tx.notify();
        let t0 = crate::clock::millis();
        while self.tx.pop().is_none() {
            if crate::clock::millis() - t0 > 1000 {
                return false;
            }
            core::hint::spin_loop();
        }
        if op == OP_RW {
            self.tx_cnt = self.tx_cnt.wrapping_add(data.len() as u32);
        }
        self.fwd_told = self.fwd_cnt;
        true
    }

    fn reset(&mut self, why: &str) {
        if self.st == St::Connected {
            crate::println!("[vsock] control plane connection lost ({why}), reconnecting");
        }
        self.st = St::Idle;
        self.retry_at = crate::clock::millis() + 1000;
        self.local_port = 40000 + (crate::rng::u64() % 20000) as u32;
    }

    fn pump(&mut self) {
        // 事件队列：传输复位（比如虚拟机被迁移）
        while self.ev.pop().is_some() {
            self.reset("transport reset");
            let eb = self.ev_buf;
            let _ = self.ev.push(&[(eb, 8, true)]);
            self.ev.notify();
        }
        let mut reposted = false;
        while let Some((head, len)) = self.rx.pop() {
            let Some(&(_, buf)) = self.rx_bufs.iter().find(|(h, _)| *h == head) else {
                continue;
            };
            let pkt =
                unsafe { core::slice::from_raw_parts(buf as *const u8, (len as usize).min(RXBUF)) };
            if pkt.len() >= HDR {
                self.packet(pkt);
            }
            // 原样再放回去
            if let Some(h) = self.rx.push(&[(buf, RXBUF as u32, true)]) {
                if let Some(e) = self.rx_bufs.iter_mut().find(|(_, b)| *b == buf) {
                    e.0 = h;
                }
            }
            reposted = true;
        }
        if reposted {
            self.rx.notify();
        }
        let now = crate::clock::millis();
        match self.st {
            St::Idle if now >= self.retry_at => {
                self.since = now;
                self.st = St::Connecting;
                self.tx_cnt = 0;
                self.fwd_cnt = 0;
                self.send(OP_REQUEST, &[]);
            }
            St::Connecting if now > self.since + 3000 => self.reset("no response"),
            St::Connected => {
                // 对方还剩多少接收缓冲区
                while !self.out.is_empty() {
                    let room = self
                        .peer_alloc
                        .wrapping_sub(self.tx_cnt.wrapping_sub(self.peer_fwd))
                        as usize;
                    if room == 0 {
                        self.send(OP_CREDIT_REQUEST, &[]);
                        break;
                    }
                    let n = self.out.len().min(room).min(RXBUF - HDR);
                    let chunk: Vec<u8> = self.out.drain(..n).collect();
                    if !self.send(OP_RW, &chunk) {
                        self.reset("send failed");
                        break;
                    }
                }
                if self.fwd_cnt.wrapping_sub(self.fwd_told) > BUF_ALLOC / 2 {
                    self.send(OP_CREDIT_UPDATE, &[]);
                }
            }
            _ => {}
        }
    }

    fn packet(&mut self, p: &[u8]) {
        let (src_cid, dst_port, src_port) = (get64(p, 0), get32(p, 20), get32(p, 16));
        let len = get32(p, 24) as usize;
        let op = get16(p, 30);
        if src_cid != self.peer_cid || dst_port != self.local_port || src_port != self.peer_port {
            return;
        }
        self.peer_alloc = get32(p, 36);
        self.peer_fwd = get32(p, 40);
        match op {
            OP_RESPONSE if self.st == St::Connecting => {
                self.st = St::Connected;
                crate::println!(
                    "[vsock] connected to control plane at vsock {}:{} (guest cid {})",
                    self.peer_cid,
                    self.peer_port,
                    self.cid
                );
            }
            OP_RW => {
                let data = &p[HDR..(HDR + len).min(p.len())];
                self.inb.extend(data);
            }
            OP_CREDIT_REQUEST => {
                self.send(OP_CREDIT_UPDATE, &[]);
            }
            OP_RST | OP_SHUTDOWN => {
                if op == OP_SHUTDOWN {
                    self.send(OP_RST, &[]);
                }
                self.reset("closed by the host");
            }
            _ => {}
        }
    }
}

impl ak_agent::Link for VsockLink {
    fn read_byte(&mut self) -> Option<u8> {
        if self.inb.is_empty() {
            self.pump();
        }
        let b = self.inb.pop_front()?;
        self.fwd_cnt = self.fwd_cnt.wrapping_add(1);
        Some(b)
    }
    fn write_str(&mut self, s: &str) {
        self.out.extend(s.as_bytes());
        while self.out.len() > 1024 * 1024 {
            self.out.pop_front();
        }
        self.pump();
    }
}
