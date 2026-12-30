//! 集群外的 TCP 连接经控制面转出去（`EGRESS task= op= conn= data= wait=`）：节点没有上联网卡时（串口链路），
//! 镜像容器的 Linux 程序 `connect` 到 Pod 网络以外的 IPv4 地址，节点把连接交给这里（kernel/src/linuxrelay.rs），
//! akd 在它这台机器上连过去，字节经节点链路来回。
//!
//! - `open`：按 Pod 的 NetworkPolicy 出站规则再查一遍，后台线程连（5 秒超时），回连接号；
//! - `send`：写出去；`recv`：有数据就回，没有时最多等 `wait` 毫秒（读在每条连接自己的后台线程里，攒在缓冲区）；
//!   对方关了回 `eof`；`shut`：关写方向；`close`：关掉；
//! - 每条连接只属于开它的任务和节点；Pod 结束、换了节点时剩下的连接关掉（[`reap`]，调度器每轮调）。
//!
//! 调用都在后台线程里回答（不拿着集群状态的锁等网络）：节点那边一个任务同时只有一个调用在等回答。
use crate::state::State;
use ak_proto::{Line, Msg};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 一个任务最多同时开几条
const MAX_PER_TASK: usize = 64;
/// 缓冲区里最多攒这么多字节没读走就不再从对方读（TCP 的流量控制顶回去）
const MAX_BUF: usize = 1 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

struct Buf {
    data: Vec<u8>,
    eof: bool,
    err: Option<String>,
}

struct Conn {
    node: String,
    task: u64,
    stream: TcpStream,
    buf: Arc<(Mutex<Buf>, Condvar)>,
}

static CONNS: Mutex<BTreeMap<u64, Conn>> = Mutex::new(BTreeMap::new());
static NEXT: Mutex<u64> = Mutex::new(1);

fn answer(tx: &mpsc::Sender<String>, task: u64, r: Result<Vec<u8>, String>) {
    let l = Line::new("ANSWER").num("task", task);
    let _ = tx.send(match r {
        Ok(d) => l.text("text", &ak_proto::hex_encode(&d)).finish(),
        Err(e) => l.text("error", &e).finish(),
    });
}

fn reader(mut s: TcpStream, buf: Arc<(Mutex<Buf>, Condvar)>) {
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        // 对方发得太快、Pod 读得慢：等缓冲区空一些
        {
            let (m, cv) = &*buf;
            let mut g = m.lock().unwrap();
            while g.data.len() >= MAX_BUF && !g.eof {
                g = cv.wait_timeout(g, Duration::from_millis(100)).unwrap().0;
            }
            if g.eof {
                return;
            }
        }
        let r = s.read(&mut chunk);
        let (m, cv) = &*buf;
        let mut g = m.lock().unwrap();
        match r {
            Ok(0) => g.eof = true,
            Ok(k) => g.data.extend_from_slice(&chunk[..k]),
            Err(e) => {
                g.eof = true;
                g.err = Some(e.to_string());
            }
        }
        let done = g.eof;
        cv.notify_all();
        if done {
            return;
        }
    }
}

/// 节点的 `EGRESS`
pub fn on_egress(s: &State, node: &str, m: &Msg, tx: &mpsc::Sender<String>) {
    let Some(task) = m.get_u64("task") else {
        return;
    };
    let tx = tx.clone();
    let Some(t) = s
        .tasks
        .get(&task)
        .filter(|t| t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running)
    else {
        return answer(&tx, task, Err("task is not running on this node".into()));
    };
    let op = m.get("op").unwrap_or("").to_string();
    let conn = m.get_u64("conn").unwrap_or(0);
    let data = ak_proto::hex_decode(m.get("data").unwrap_or("")).unwrap_or_default();
    let wait = Duration::from_millis(m.get_u64("wait").unwrap_or(0).min(2_000));
    if op == "open" {
        let to = String::from_utf8_lossy(&data).to_string();
        let addr: SocketAddr = match to.parse() {
            Ok(a) => a,
            Err(_) => return answer(&tx, task, Err(format!("bad address {to:?}"))),
        };
        let SocketAddr::V4(v4) = addr else {
            return answer(&tx, task, Err("only IPv4".into()));
        };
        // NetworkPolicy 的出站规则（节点已经查过，这里再查一遍）
        if let Some(list) = crate::netpol::egress_list(s, t) {
            if !ak_proto::policy::allows(&list.join(","), v4.ip().octets(), v4.port()) {
                return answer(&tx, task, Err("denied by NetworkPolicy egress".into()));
            }
        }
        if CONNS
            .lock()
            .unwrap()
            .values()
            .filter(|c| c.task == task)
            .count()
            >= MAX_PER_TASK
        {
            return answer(&tx, task, Err("too many connections".into()));
        }
        let node = node.to_string();
        std::thread::spawn(move || {
            let r = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT);
            let s = match r {
                Ok(s) => s,
                Err(e) => {
                    let why = match e.kind() {
                        std::io::ErrorKind::ConnectionRefused => "connection refused".to_string(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                            "connection timed out".to_string()
                        }
                        _ => format!("unreachable: {e}"),
                    };
                    return answer(&tx, task, Err(why));
                }
            };
            let _ = s.set_nodelay(true);
            let buf = Arc::new((
                Mutex::new(Buf {
                    data: Vec::new(),
                    eof: false,
                    err: None,
                }),
                Condvar::new(),
            ));
            let id = {
                let mut n = NEXT.lock().unwrap();
                *n += 1;
                *n
            };
            if let Ok(rs) = s.try_clone() {
                let b = buf.clone();
                std::thread::spawn(move || reader(rs, b));
            }
            eprintln!("[egress] task {task} on {node}: connection {id} to {addr}");
            CONNS.lock().unwrap().insert(
                id,
                Conn {
                    node,
                    task,
                    stream: s,
                    buf,
                },
            );
            answer(&tx, task, Ok(id.to_string().into_bytes()));
        });
        return;
    }
    // 别的操作：连接得是这个任务的
    let (stream, buf) = {
        let g = CONNS.lock().unwrap();
        match g.get(&conn).filter(|c| c.task == task && c.node == node) {
            Some(c) => (c.stream.try_clone().ok(), c.buf.clone()),
            None if op == "close" => return answer(&tx, task, Ok(Vec::new())),
            None => return answer(&tx, task, Err("no such connection".into())),
        }
    };
    std::thread::spawn(move || match op.as_str() {
        "send" => {
            let r = match stream {
                Some(mut s) => s.write_all(&data).map_err(|e| e.to_string()),
                None => Err("connection closed".into()),
            };
            answer(&tx, task, r.map(|_| Vec::new()));
        }
        "recv" => {
            let deadline = Instant::now() + wait;
            let (m, cv) = &*buf;
            let mut g = m.lock().unwrap();
            while g.data.is_empty() && !g.eof {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                g = cv.wait_timeout(g, deadline - now).unwrap().0;
            }
            if !g.data.is_empty() {
                let d = std::mem::take(&mut g.data);
                cv.notify_all();
                drop(g);
                answer(&tx, task, Ok(d));
            } else if g.eof {
                let e = g.err.clone().unwrap_or_else(|| "eof".into());
                drop(g);
                answer(
                    &tx,
                    task,
                    Err(if e == "eof" { e } else { format!("reset: {e}") }),
                );
            } else {
                drop(g);
                answer(&tx, task, Ok(Vec::new()));
            }
        }
        "shut" => {
            if let Some(s) = stream {
                let _ = s.shutdown(Shutdown::Write);
            }
            answer(&tx, task, Ok(Vec::new()));
        }
        "close" => {
            close(conn);
            answer(&tx, task, Ok(Vec::new()));
        }
        _ => answer(&tx, task, Err(format!("unknown egress op {op:?}"))),
    });
}

fn close(id: u64) {
    if let Some(c) = CONNS.lock().unwrap().remove(&id) {
        let _ = c.stream.shutdown(Shutdown::Both);
        let (m, cv) = &*c.buf;
        m.lock().unwrap().eof = true;
        cv.notify_all();
    }
}

/// 任务不在了（结束、删掉、换了节点）的连接关掉
pub fn reap(s: &State) {
    let gone: Vec<u64> = CONNS
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, c)| {
            !s.tasks.get(&c.task).is_some_and(|t| {
                t.phase == crate::state::Phase::Running && t.node.as_deref() == Some(&c.node)
            })
        })
        .map(|(id, _)| *id)
        .collect();
    for id in gone {
        close(id);
    }
}

/// 现在开着的连接数（测试用）
pub fn open_count() -> usize {
    CONNS.lock().unwrap().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_buffers_until_eof() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            c.write_all(b"hello").unwrap();
        });
        let s = TcpStream::connect(a).unwrap();
        let buf = Arc::new((
            Mutex::new(Buf {
                data: Vec::new(),
                eof: false,
                err: None,
            }),
            Condvar::new(),
        ));
        let b = buf.clone();
        let r = std::thread::spawn(move || reader(s, b));
        h.join().unwrap();
        r.join().unwrap();
        let g = buf.0.lock().unwrap();
        assert_eq!(g.data, b"hello");
        assert!(g.eof && g.err.is_none());
    }
}
