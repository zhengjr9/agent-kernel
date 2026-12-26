//! akv-bench：对 etcd v3 的 JSON 网关接口压测（akv 和 etcd 都有这个接口，所以同一个客户端、同样的
//! 请求可以打两边）。每个客户端一个线程、一条长连接，一个请求回来再发下一个（和 etcd 的 benchmark
//! 工具一样的闭环模型）。
//!
//! ```text
//! akv-bench --endpoints 127.0.0.1:2379,127.0.0.1:22379 --clients 100 --total 100000 put --key-size 8 --val-size 256 --key-space 100000
//! akv-bench --endpoints … --clients 100 --total 100000 range --key foo --consistency l
//! akv-bench --endpoints … --clients 100 --total 100000 txn-put   (一个 compare + put 的事务)
//! ```
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
fn b64(data: &[u8]) -> String {
    let mut o = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        o.push(B64[(n >> 18) as usize & 63] as char);
        o.push(B64[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        o.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    o
}

struct Conn {
    w: TcpStream,
    r: BufReader<TcpStream>,
    host: String,
}

impl Conn {
    fn open(addr: &str) -> std::io::Result<Conn> {
        let s = TcpStream::connect(addr)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        Ok(Conn {
            w: s.try_clone()?,
            r: BufReader::with_capacity(64 * 1024, s),
            host: addr.to_string(),
        })
    }
    /// 发一个 POST，读回答，返回状态码。
    fn post(&mut self, path: &str, body: &str, out: &mut Vec<u8>) -> std::io::Result<u16> {
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.host,
            body.len()
        );
        self.w.write_all(req.as_bytes())?;
        let mut line = String::new();
        self.r.read_line(&mut line)?;
        let code: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let mut len = 0usize;
        let mut chunked = false;
        loop {
            let mut h = String::new();
            if self.r.read_line(&mut h)? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }
        out.clear();
        if chunked {
            loop {
                let mut sz = String::new();
                self.r.read_line(&mut sz)?;
                let n = usize::from_str_radix(sz.trim(), 16).unwrap_or(0);
                if n == 0 {
                    let mut crlf = String::new();
                    self.r.read_line(&mut crlf)?;
                    break;
                }
                let at = out.len();
                out.resize(at + n + 2, 0);
                self.r.read_exact(&mut out[at..])?;
                out.truncate(at + n);
            }
        } else {
            out.resize(len, 0);
            self.r.read_exact(out)?;
        }
        Ok(code)
    }
}

fn rng(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut flags = std::collections::BTreeMap::new();
    let mut op = String::from("put");
    let mut i = 0;
    while i < args.len() {
        if let Some(k) = args[i].strip_prefix("--") {
            if let Some((k, v)) = k.split_once('=') {
                flags.insert(k.to_string(), v.to_string());
            } else if i + 1 < args.len() {
                flags.insert(k.to_string(), args[i + 1].clone());
                i += 1;
            }
        } else {
            op = args[i].clone();
        }
        i += 1;
    }
    let get = |k: &str, d: &str| flags.get(k).cloned().unwrap_or_else(|| d.to_string());
    let endpoints: Vec<String> = get("endpoints", "127.0.0.1:2379")
        .split(',')
        .map(|e| e.trim_start_matches("http://").to_string())
        .collect();
    let clients: usize = get("clients", "100").parse().unwrap();
    let total: u64 = get("total", "100000").parse().unwrap();
    let key_size: usize = get("key-size", "8").parse().unwrap();
    let val_size: usize = get("val-size", "256").parse().unwrap();
    let key_space: u64 = get("key-space", "100000").parse().unwrap();
    let seq = get("sequential-keys", "false") == "true";
    let range_key = get("key", "foo");
    let serializable = get("consistency", "l") == "s";
    let value = b64(&vec![b'v'; val_size]);

    if op == "range" {
        // 先写进去一个值
        let mut c = Conn::open(&endpoints[0]).expect("connect");
        let mut out = Vec::new();
        let body = format!(
            "{{\"key\":\"{}\",\"value\":\"{}\"}}",
            b64(range_key.as_bytes()),
            value
        );
        c.post("/v3/kv/put", &body, &mut out).expect("seed put");
    }

    let next = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let mut handles = Vec::new();
    for t in 0..clients {
        let ep = endpoints[t % endpoints.len()].clone();
        let next = next.clone();
        let errors = errors.clone();
        let value = value.clone();
        let op = op.clone();
        let range_key = range_key.clone();
        handles.push(std::thread::spawn(move || {
            let mut lat: Vec<u32> = Vec::with_capacity((total as usize / clients) + 16);
            let mut conn = Conn::open(&ep).expect("connect");
            let mut out = Vec::with_capacity(4096);
            let mut st = 0x9e37_79b9_7f4a_7c15u64 ^ ((t as u64 + 1) * 0x2545_f491);
            loop {
                let n = next.fetch_add(1, Ordering::Relaxed);
                if n >= total {
                    break;
                }
                let k = if seq { n % key_space } else { rng(&mut st) % key_space };
                let mut key = format!("{k:0width$}", width = key_size);
                key.truncate(key_size.max(1));
                let (path, body) = match op.as_str() {
                    "put" => ("/v3/kv/put", format!("{{\"key\":\"{}\",\"value\":\"{value}\"}}", b64(key.as_bytes()))),
                    "range" => (
                        "/v3/kv/range",
                        format!("{{\"key\":\"{}\"{}}}", b64(range_key.as_bytes()), if serializable { ",\"serializable\":true" } else { "" }),
                    ),
                    "txn-put" => (
                        "/v3/kv/txn",
                        format!(
                            "{{\"compare\":[{{\"target\":\"MOD\",\"result\":\"GREATER\",\"key\":\"{k}\",\"mod_revision\":\"-1\"}}],\"success\":[{{\"request_put\":{{\"key\":\"{k}\",\"value\":\"{value}\"}}}}]}}",
                            k = b64(key.as_bytes())
                        ),
                    ),
                    o => panic!("unknown op {o}"),
                };
                let t0 = Instant::now();
                match conn.post(path, &body, &mut out) {
                    Ok(200) => lat.push(t0.elapsed().as_micros().min(u32::MAX as u128) as u32),
                    Ok(_) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(50));
                        if let Ok(c) = Conn::open(&ep) {
                            conn = c;
                        }
                    }
                }
            }
            lat
        }));
    }
    let mut all: Vec<u32> = Vec::with_capacity(total as usize);
    for h in handles {
        all.extend(h.join().unwrap());
    }
    let secs = start.elapsed().as_secs_f64();
    all.sort_unstable();
    let pct = |p: f64| -> f64 {
        if all.is_empty() {
            return 0.0;
        }
        let i = ((all.len() as f64 * p).ceil() as usize).clamp(1, all.len()) - 1;
        all[i] as f64 / 1000.0
    };
    let avg = if all.is_empty() {
        0.0
    } else {
        all.iter().map(|x| *x as f64).sum::<f64>() / all.len() as f64 / 1000.0
    };
    println!(
        "op={op} clients={clients} total={total} ok={} errors={} seconds={secs:.3} requests_per_sec={:.0} avg_ms={avg:.3} p50_ms={:.3} p90_ms={:.3} p99_ms={:.3} p999_ms={:.3} max_ms={:.3}",
        all.len(),
        errors.load(Ordering::Relaxed),
        all.len() as f64 / secs,
        pct(0.50),
        pct(0.90),
        pct(0.99),
        pct(0.999),
        pct(1.0),
    );
}
