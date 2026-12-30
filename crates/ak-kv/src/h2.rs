//! HTTP/2（RFC 9113）服务端，只做 gRPC 要用的部分：明文、事先知道对方说 HTTP/2（h2c prior knowledge，
//! etcdctl 用 `http://` 地址时就是这样）；SETTINGS、HEADERS / CONTINUATION、DATA、WINDOW_UPDATE、PING、
//! RST_STREAM、GOAWAY；HPACK 见 `hpack.rs`；收发两个方向的流量控制；一条连接上很多并发的流。
//!
//! 每条连接一个读线程（调 [`serve`] 的线程）：解帧、解 HPACK，按流把事件交给上层的回调（回调在读线程
//! 上跑，要快，费时的活交给别的线程）；收到的数据马上补发 WINDOW_UPDATE。
//!
//! 写没有专门的线程：要写的线程通过 [`Out`] 把命令（头部、数据、尾部）放进队列，队列空闲时它自己当
//! “写的人”，把队列里攒着的命令全拿出来，按对方给的窗口和最大帧长切帧、编 HPACK，一次系统调用写出去，
//! 写的时候别人放进来的命令它接着写（合并写，省掉每个回答两次线程切换）。读线程手里还有没处理完的帧时
//! 先不写（“塞住”），处理完、要等新数据之前再一起写，这样 PING 的确认、WINDOW_UPDATE 和读线程上直接
//! 答的回答合在一次系统调用里。
use crate::hpack;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const PRIORITY: u8 = 2;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const PUSH_PROMISE: u8 = 5;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
const CONTINUATION: u8 = 9;

const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY_FLAG: u8 = 0x20;

const PROTOCOL_ERROR: u32 = 1;
const FRAME_SIZE_ERROR: u32 = 6;
const COMPRESSION_ERROR: u32 = 9;

/// 我们收的帧最大多长（SETTINGS_MAX_FRAME_SIZE 的默认值，不改）
const MAX_FRAME: usize = 16384;
/// 我们给每个流的接收窗口（SETTINGS_INITIAL_WINDOW_SIZE）和整条连接的接收窗口
const STREAM_WINDOW: u32 = 1 << 20;
const CONN_WINDOW: u32 = 16 << 20;

/// 看连接开头是不是 HTTP/2 的连接序言（只看不读走）。HTTP/1.1 的请求行不会以 `PRI` 开头。
pub fn is_preface(s: &TcpStream) -> io::Result<bool> {
    let mut b = [0u8; 3];
    for _ in 0..5000 {
        let n = s.peek(&mut b)?;
        if n == 0 {
            return Ok(false);
        }
        if n >= 3 {
            return Ok(&b == b"PRI");
        }
        if !PREFACE.starts_with(&b[..n]) {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(false)
}

fn frame_head(out: &mut Vec<u8>, len: usize, kind: u8, flags: u8, sid: u32) {
    out.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&(sid & 0x7fff_ffff).to_be_bytes());
}

fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, sid: u32, payload: &[u8]) {
    frame_head(out, payload.len(), kind, flags, sid);
    out.extend_from_slice(payload);
}

fn window_update(sid: u32, inc: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(13);
    frame(&mut b, WINDOW_UPDATE, 0, sid, &inc.to_be_bytes());
    b
}

fn goaway(last: u32, code: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(8);
    p.extend_from_slice(&last.to_be_bytes());
    p.extend_from_slice(&code.to_be_bytes());
    let mut b = Vec::new();
    frame(&mut b, GOAWAY, 0, 0, &p);
    b
}

/// 头部：名字是固定的几个，值是字符串
pub type Headers = Vec<(&'static str, String)>;

enum Cmd {
    Headers { sid: u32, h: Headers, end: bool },
    Data { sid: u32, data: Vec<u8>, end: bool },
    Many(Vec<Cmd>),
    Raw(Vec<u8>),
    Reset { sid: u32, code: Option<u32> },
    PeerWindow { sid: u32, inc: u32 },
    PeerSettings(Vec<(u16, u32)>),
    Close,
}

#[derive(Default)]
struct Queue {
    cmds: Vec<Cmd>,
    /// 有人正在写
    busy: bool,
    /// 连接断了：之后的写都丢掉
    dead: bool,
}

struct Conn {
    q: Mutex<Queue>,
    w: Mutex<Writer>,
    /// 读线程在处理已经收到的帧：放进来的命令先攒着，读线程处理完再写
    corked: AtomicBool,
}

/// 往一条连接上写东西的句柄（可以复制、可以送到别的线程）。连接断了以后的写静默丢掉（返回 false）。
#[derive(Clone)]
pub struct Out {
    c: Arc<Conn>,
}

impl Out {
    fn send(&self, cmd: Cmd) -> bool {
        {
            let mut q = self.c.q.lock().unwrap();
            if q.dead {
                return false;
            }
            q.cmds.push(cmd);
            if q.busy || self.c.corked.load(Ordering::SeqCst) {
                return true; // 正在写的人（或者读线程）会把它一起写出去
            }
            q.busy = true;
        }
        self.drain()
    }
    /// 拔掉塞子，把攒着的写出去（读线程要等新数据之前调）
    fn uncork(&self) {
        self.c.corked.store(false, Ordering::SeqCst);
        {
            let mut q = self.c.q.lock().unwrap();
            if q.busy || q.dead || q.cmds.is_empty() {
                return;
            }
            q.busy = true;
        }
        self.drain();
    }
    fn cork(&self) {
        self.c.corked.store(true, Ordering::SeqCst);
    }
    /// 当写的人：把队列写空为止
    fn drain(&self) -> bool {
        let mut w = self.c.w.lock().unwrap();
        loop {
            let cmds = {
                let mut q = self.c.q.lock().unwrap();
                if q.cmds.is_empty() || q.dead {
                    q.busy = false;
                    return !q.dead;
                }
                std::mem::take(&mut q.cmds)
            };
            if !w.process(cmds) {
                let mut q = self.c.q.lock().unwrap();
                q.dead = true;
                q.busy = false;
                q.cmds.clear();
                return false;
            }
        }
    }
    pub fn headers(&self, sid: u32, h: Headers, end: bool) -> bool {
        self.send(Cmd::Headers { sid, h, end })
    }
    pub fn data(&self, sid: u32, data: Vec<u8>, end: bool) -> bool {
        self.send(Cmd::Data { sid, data, end })
    }
    /// 一次送一个完整的回答：头部、数据、尾部
    pub fn response(&self, sid: u32, h: Headers, data: Vec<u8>, trailers: Headers) -> bool {
        self.send(Cmd::Many(vec![
            Cmd::Headers { sid, h, end: false },
            Cmd::Data {
                sid,
                data,
                end: false,
            },
            Cmd::Headers {
                sid,
                h: trailers,
                end: true,
            },
        ]))
    }
    /// 我们这边中止一个流（RST_STREAM）
    pub fn reset(&self, sid: u32, code: u32) {
        self.send(Cmd::Reset {
            sid,
            code: Some(code),
        });
    }
}

// ------------------------------------------------------------------ 写

enum Item {
    Headers(Headers, bool),
    Data(Vec<u8>, usize, bool),
}

struct WStream {
    window: i64,
    queue: VecDeque<Item>,
}

struct Writer {
    sock: crate::tls::Sock,
    enc: hpack::Encoder,
    conn_window: i64,
    init_window: i64,
    max_frame: usize,
    streams: HashMap<u32, WStream>,
    /// 对方中止了的流：之后给它的东西都丢掉
    reset: HashSet<u32>,
    out: Vec<u8>,
}

impl Writer {
    fn write_headers(&mut self, sid: u32, h: &Headers, end: bool) {
        let list: Vec<(&str, &str, bool)> = h
            .iter()
            .map(|(n, v)| (*n, v.as_str(), *n != "grpc-message"))
            .collect();
        let mut block = Vec::new();
        self.enc.encode(&list, &mut block);
        let mut first = true;
        let mut rest: &[u8] = &block;
        loop {
            let n = rest.len().min(self.max_frame);
            let (chunk, tail) = rest.split_at(n);
            let last = tail.is_empty();
            let mut flags = if last { END_HEADERS } else { 0 };
            let kind = if first {
                if end {
                    flags |= END_STREAM;
                }
                HEADERS
            } else {
                CONTINUATION
            };
            frame(&mut self.out, kind, flags, sid, chunk);
            first = false;
            rest = tail;
            if last {
                break;
            }
        }
    }

    fn handle(&mut self, c: Cmd) -> bool {
        match c {
            Cmd::Many(v) => {
                for c in v {
                    self.handle(c);
                }
            }
            Cmd::Headers { sid, h, end } => {
                if self.reset.contains(&sid) {
                    return true;
                }
                let init = self.init_window;
                let st = self.streams.entry(sid).or_insert_with(|| WStream {
                    window: init,
                    queue: VecDeque::new(),
                });
                if st.queue.is_empty() {
                    if end {
                        self.streams.remove(&sid);
                    }
                    self.write_headers(sid, &h, end);
                } else {
                    st.queue.push_back(Item::Headers(h, end));
                }
            }
            Cmd::Data { sid, data, end } => {
                if self.reset.contains(&sid) {
                    return true;
                }
                let init = self.init_window;
                self.streams
                    .entry(sid)
                    .or_insert_with(|| WStream {
                        window: init,
                        queue: VecDeque::new(),
                    })
                    .queue
                    .push_back(Item::Data(data, 0, end));
            }
            Cmd::Raw(b) => self.out.extend_from_slice(&b),
            Cmd::Reset { sid, code } => {
                self.streams.remove(&sid);
                self.reset.insert(sid);
                if let Some(code) = code {
                    frame(&mut self.out, RST_STREAM, 0, sid, &code.to_be_bytes());
                }
            }
            Cmd::PeerWindow { sid, inc } => {
                if sid == 0 {
                    self.conn_window += inc as i64;
                } else if let Some(st) = self.streams.get_mut(&sid) {
                    st.window += inc as i64;
                }
            }
            Cmd::PeerSettings(list) => {
                for (id, v) in list {
                    match id {
                        // HEADER_TABLE_SIZE
                        1 => self.enc.set_limit(v as usize),
                        // INITIAL_WINDOW_SIZE：已有的流按差值调整
                        4 => {
                            let delta = v as i64 - self.init_window;
                            self.init_window = v as i64;
                            for st in self.streams.values_mut() {
                                st.window += delta;
                            }
                        }
                        // MAX_FRAME_SIZE
                        5 => self.max_frame = (v as usize).clamp(MAX_FRAME, 1 << 24),
                        _ => {}
                    }
                }
            }
            Cmd::Close => return false,
        }
        true
    }

    /// 按窗口把排着队的数据切成帧
    fn flush_data(&mut self) {
        let sids: Vec<u32> = self
            .streams
            .iter()
            .filter(|(_, s)| !s.queue.is_empty())
            .map(|(k, _)| *k)
            .collect();
        for sid in sids {
            let mut done = false;
            while let Some(st) = self.streams.get_mut(&sid) {
                let Some(item) = st.queue.front_mut() else {
                    break;
                };
                match item {
                    Item::Headers(..) => {
                        let Some(Item::Headers(h, end)) = st.queue.pop_front() else {
                            unreachable!()
                        };
                        self.write_headers(sid, &h, end);
                        if end {
                            done = true;
                            break;
                        }
                    }
                    Item::Data(buf, off, end) => {
                        let left = buf.len() - *off;
                        let n = left
                            .min(self.max_frame)
                            .min(self.conn_window.max(0) as usize)
                            .min(st.window.max(0) as usize);
                        if n == 0 && left > 0 {
                            break; // 窗口用完了：等 WINDOW_UPDATE
                        }
                        let fin = n == left && *end;
                        frame(
                            &mut self.out,
                            DATA,
                            if fin { END_STREAM } else { 0 },
                            sid,
                            &buf[*off..*off + n],
                        );
                        *off += n;
                        st.window -= n as i64;
                        self.conn_window -= n as i64;
                        if *off == buf.len() {
                            st.queue.pop_front();
                            if fin {
                                done = true;
                                break;
                            }
                        }
                    }
                }
            }
            if done {
                self.streams.remove(&sid);
            }
        }
    }

    /// 处理一批命令并写出去；连接该关了（Close 或者写失败）时返回 false
    fn process(&mut self, cmds: Vec<Cmd>) -> bool {
        let mut go = true;
        for c in cmds {
            if go {
                go = self.handle(c);
            }
        }
        self.flush_data();
        if !self.out.is_empty() {
            if self.sock.write_all(&self.out).is_err() {
                go = false;
            }
            self.out.clear();
            if self.out.capacity() > (4 << 20) {
                self.out.shrink_to(64 * 1024);
            }
        }
        if !go {
            self.sock.shutdown();
        }
        go
    }
}

// ------------------------------------------------------------------ 读线程

/// 交给上层的一个流上的事件
pub enum Event<'a> {
    /// DATA 帧的内容（去掉了填充）
    Data(&'a [u8]),
    /// 对方发完了（END_STREAM）
    End,
    /// 对方中止了这个流，或者连接断了
    Reset,
}

pub type Sink = Box<dyn FnMut(Event)>;

struct RStream {
    sink: Sink,
    /// 收了、还没补窗口的字节数
    unacked: u32,
}

fn read_frame<R: Read>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<(u8, u8, u32)> {
    let mut h = [0u8; 9];
    r.read_exact(&mut h)?;
    let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    buf.resize(len, 0);
    r.read_exact(buf)?;
    let sid = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff;
    Ok((h[3], h[4], sid))
}

/// 去掉 PADDED 的填充（和 HEADERS 的优先级字段）
fn unpad(p: &[u8], flags: u8, prio: bool) -> io::Result<&[u8]> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad padding");
    let (mut p, pad) = if flags & PADDED != 0 {
        let n = *p.first().ok_or_else(bad)? as usize;
        (&p[1..], n)
    } else {
        (p, 0)
    };
    if prio && flags & PRIORITY_FLAG != 0 {
        p = p.get(5..).ok_or_else(bad)?;
    }
    if pad > p.len() {
        return Err(bad());
    }
    Ok(&p[..p.len() - pad])
}

/// 在一条连接上跑 HTTP/2（连接序言还在 `r` 里）。每来一个新的流调一次 `open(流号, 请求头, 写句柄)`，
/// 它返回这个流之后的事件的回调。连接断了才返回。
pub fn serve<R: Read>(
    mut r: BufReader<R>,
    sock: crate::tls::Sock,
    mut open: impl FnMut(u32, Vec<(String, String)>, &Out) -> Sink,
) -> io::Result<()> {
    let mut pre = [0u8; 24];
    r.read_exact(&mut pre)?;
    if pre != PREFACE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad preface"));
    }
    let _ = sock.set_write_timeout(Some(Duration::from_secs(30)));
    let w = Writer {
        sock,
        enc: hpack::Encoder::new(),
        conn_window: 65535,
        init_window: 65535,
        max_frame: MAX_FRAME,
        streams: HashMap::new(),
        reset: HashSet::new(),
        out: Vec::with_capacity(64 * 1024),
    };
    let out = Out {
        c: Arc::new(Conn {
            q: Mutex::new(Queue::default()),
            w: Mutex::new(w),
            corked: AtomicBool::new(false),
        }),
    };
    // 我们的 SETTINGS：并发流的上限、每个流的接收窗口；再把连接的接收窗口开大
    let mut s = Vec::new();
    for (id, v) in [(3u16, 1u32 << 20), (4, STREAM_WINDOW)] {
        s.extend_from_slice(&id.to_be_bytes());
        s.extend_from_slice(&v.to_be_bytes());
    }
    let mut b = Vec::new();
    frame(&mut b, SETTINGS, 0, 0, &s);
    b.extend_from_slice(&window_update(0, CONN_WINDOW - 65535));
    let _ = out.send(Cmd::Raw(b));

    let mut dec = hpack::Decoder::new(4096);
    let mut streams: HashMap<u32, RStream> = HashMap::new();
    let mut max_sid = 0u32;
    let mut conn_unacked = 0u32;
    let mut buf = Vec::with_capacity(MAX_FRAME);
    // 还没收完的头部块：(流号, 内容, END_STREAM)
    let mut block: Option<(u32, Vec<u8>, bool)> = None;
    let res: io::Result<()> = (|| loop {
        // 缓冲里没有完整的帧了：下一次读可能要等，先把攒着的写出去
        let b = r.buffer();
        if b.len() < 9 || b.len() < 9 + u32::from_be_bytes([0, b[0], b[1], b[2]]) as usize {
            out.uncork();
        }
        let (kind, flags, sid) = read_frame(&mut r, &mut buf)?;
        out.cork();
        if let Some((bsid, _, _)) = &block {
            if kind != CONTINUATION || sid != *bsid {
                let _ = out.send(Cmd::Raw(goaway(max_sid, PROTOCOL_ERROR)));
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected CONTINUATION",
                ));
            }
        }
        match kind {
            DATA => {
                let n = buf.len() as u32;
                conn_unacked += n;
                if conn_unacked >= CONN_WINDOW / 4 {
                    let _ = out.send(Cmd::Raw(window_update(0, conn_unacked)));
                    conn_unacked = 0;
                }
                let data = unpad(&buf, flags, false)?;
                if let Some(st) = streams.get_mut(&sid) {
                    (st.sink)(Event::Data(data));
                    if flags & END_STREAM != 0 {
                        (st.sink)(Event::End);
                        streams.remove(&sid);
                    } else {
                        st.unacked += n;
                        if st.unacked >= STREAM_WINDOW / 4 {
                            let _ = out.send(Cmd::Raw(window_update(sid, st.unacked)));
                            st.unacked = 0;
                        }
                    }
                }
            }
            HEADERS | CONTINUATION => {
                if kind == HEADERS {
                    if sid == 0 {
                        let _ = out.send(Cmd::Raw(goaway(max_sid, PROTOCOL_ERROR)));
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "HEADERS on stream 0",
                        ));
                    }
                    let frag = unpad(&buf, flags, true)?.to_vec();
                    block = Some((sid, frag, flags & END_STREAM != 0));
                } else if let Some((_, b, _)) = block.as_mut() {
                    b.extend_from_slice(&buf);
                    if b.len() > 1 << 20 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "header block too large",
                        ));
                    }
                } else {
                    let _ = out.send(Cmd::Raw(goaway(max_sid, PROTOCOL_ERROR)));
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "stray CONTINUATION",
                    ));
                }
                if flags & END_HEADERS == 0 {
                    continue;
                }
                let (sid, b, end) = block.take().unwrap();
                // 每个头部块都要解（动态表要跟上），哪怕流已经没了
                let headers = match dec.decode(&b) {
                    Ok(h) => h,
                    Err(_) => {
                        let _ = out.send(Cmd::Raw(goaway(max_sid, COMPRESSION_ERROR)));
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "hpack error"));
                    }
                };
                if let Some(st) = streams.get_mut(&sid) {
                    // 请求的尾部
                    if end {
                        (st.sink)(Event::End);
                        streams.remove(&sid);
                    }
                } else if sid > max_sid && sid % 2 == 1 {
                    max_sid = sid;
                    let mut sink = open(sid, headers, &out);
                    if end {
                        sink(Event::End);
                    } else {
                        streams.insert(sid, RStream { sink, unacked: 0 });
                    }
                }
            }
            PRIORITY => {}
            RST_STREAM => {
                if let Some(mut st) = streams.remove(&sid) {
                    (st.sink)(Event::Reset);
                }
                let _ = out.send(Cmd::Reset { sid, code: None });
            }
            SETTINGS => {
                if flags & ACK != 0 {
                    continue;
                }
                if buf.len() % 6 != 0 {
                    let _ = out.send(Cmd::Raw(goaway(max_sid, FRAME_SIZE_ERROR)));
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "bad SETTINGS"));
                }
                let list: Vec<(u16, u32)> = buf
                    .chunks(6)
                    .map(|c| {
                        (
                            u16::from_be_bytes([c[0], c[1]]),
                            u32::from_be_bytes([c[2], c[3], c[4], c[5]]),
                        )
                    })
                    .collect();
                // 先让写线程用上新的设置，再确认
                let mut ack = Vec::new();
                frame(&mut ack, SETTINGS, ACK, 0, &[]);
                let _ = out.send(Cmd::Many(vec![Cmd::PeerSettings(list), Cmd::Raw(ack)]));
            }
            PING => {
                if flags & ACK == 0 && buf.len() == 8 {
                    let mut b = Vec::with_capacity(17);
                    frame(&mut b, PING, ACK, 0, &buf);
                    let _ = out.send(Cmd::Raw(b));
                }
            }
            GOAWAY => {}
            WINDOW_UPDATE => {
                if buf.len() == 4 {
                    let inc = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) & 0x7fff_ffff;
                    let _ = out.send(Cmd::PeerWindow { sid, inc });
                }
            }
            PUSH_PROMISE => {
                let _ = out.send(Cmd::Raw(goaway(max_sid, PROTOCOL_ERROR)));
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "PUSH_PROMISE from client",
                ));
            }
            _ => {} // 不认识的帧类型忽略（9113 5.5）
        }
    })();
    for (_, mut st) in streams.drain() {
        (st.sink)(Event::Reset);
    }
    out.uncork();
    let _ = out.send(Cmd::Close);
    match res {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// 一个最小的客户端：发序言和一个请求，读回答的帧
    #[test]
    fn request_response_over_a_socket() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            assert!(is_preface(&s).unwrap());
            let r = BufReader::new(crate::tls::Sock::Plain(s.try_clone().unwrap()));
            let _ = serve(r, crate::tls::Sock::Plain(s), |sid, h, out| {
                let path = h
                    .iter()
                    .find(|(n, _)| n == ":path")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let out = out.clone();
                let mut body = Vec::new();
                Box::new(move |e| match e {
                    Event::Data(d) => body.extend_from_slice(d),
                    Event::End => {
                        let mut reply = path.clone().into_bytes();
                        reply.extend_from_slice(&body);
                        out.response(
                            sid,
                            vec![(":status", "200".into())],
                            reply,
                            vec![("grpc-status", "0".into())],
                        );
                    }
                    Event::Reset => {}
                })
            });
        });
        let mut c = TcpStream::connect(addr).unwrap();
        let mut req = PREFACE.to_vec();
        frame(&mut req, SETTINGS, 0, 0, &[]);
        let mut enc = hpack::Encoder::new();
        let mut block = Vec::new();
        enc.encode(
            &[(":method", "POST", true), (":path", "/x/Y", true)],
            &mut block,
        );
        // 头部拆成 HEADERS + CONTINUATION，数据带填充
        frame(&mut req, HEADERS, 0, 1, &block[..2]);
        frame(&mut req, CONTINUATION, END_HEADERS, 1, &block[2..]);
        frame(
            &mut req,
            DATA,
            PADDED | END_STREAM,
            1,
            &[3, b'h', b'i', 0, 0, 0],
        );
        frame(&mut req, PING, 0, 0, &[7; 8]);
        c.write_all(&req).unwrap();
        let mut dec = hpack::Decoder::new(4096);
        let mut buf = Vec::new();
        let (mut got_ping, mut body, mut trailers) = (false, Vec::new(), Vec::new());
        while trailers.is_empty() || !got_ping {
            let (kind, flags, sid) = read_frame(&mut c, &mut buf).unwrap();
            match kind {
                PING => {
                    assert_eq!(flags, ACK);
                    assert_eq!(buf, [7; 8]);
                    got_ping = true;
                }
                DATA => body.extend_from_slice(&buf),
                HEADERS if flags & END_STREAM != 0 => {
                    assert_eq!(sid, 1);
                    trailers = dec.decode(&buf).unwrap();
                }
                HEADERS => {
                    assert_eq!(dec.decode(&buf).unwrap()[0].1, "200");
                }
                _ => {}
            }
        }
        assert_eq!(body, b"/x/Yhi");
        assert_eq!(trailers, vec![("grpc-status".into(), "0".into())]);
    }
}
