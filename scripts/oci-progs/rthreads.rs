// oci-test.sh 用的多线程 Rust 程序（标准库）：rustc -O -C target-feature=+crt-static rthreads.rs
// thread::spawn、Mutex、Condvar、mpsc 通道、Arc、thread::sleep、join、线程本地变量、两个线程来回传话。
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    static TL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn main() {
    let n = 4;
    let counter = Arc::new(Mutex::new(0u64));
    let (tx, rx) = mpsc::channel();
    let mut hs = Vec::new();
    for i in 0..n {
        let c = counter.clone();
        let tx = tx.clone();
        hs.push(thread::spawn(move || {
            TL.with(|t| t.set(i as u64 * 100));
            let mut local = 0u64;
            for _ in 0..1000 {
                *c.lock().unwrap() += 1;
                local += 1;
            }
            // 每个线程做一点计算（几个 CPU 上并行）
            let mut x = 0u64;
            for k in 0..2_000_000u64 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(k);
            }
            std::hint::black_box(x);
            thread::sleep(Duration::from_millis(20));
            let tl = TL.with(|t| t.get());
            tx.send((i, local, tl, format!("{:?}", thread::current().id()))).unwrap();
            i * 10
        }));
    }
    drop(tx);
    let mut got: Vec<(usize, u64, u64, String)> = rx.iter().collect();
    got.sort();
    let rets: Vec<usize> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    let ids: std::collections::BTreeSet<&String> = got.iter().map(|g| &g.3).collect();
    println!(
        "threads: {} messages, counter {}, joins {:?}, distinct thread ids {}, thread-locals {:?}",
        got.len(),
        *counter.lock().unwrap(),
        rets,
        ids.len(),
        got.iter().map(|g| g.2).collect::<Vec<_>>()
    );
    // 两个线程用 Mutex + Condvar 来回传 200 次
    let pair = Arc::new((Mutex::new(0u32), Condvar::new()));
    let p2 = pair.clone();
    let t0 = Instant::now();
    let h = thread::spawn(move || {
        let (m, cv) = &*p2;
        for k in 0..100 {
            let mut v = m.lock().unwrap();
            while *v != 2 * k + 1 {
                v = cv.wait(v).unwrap();
            }
            *v += 1;
            cv.notify_all();
        }
    });
    {
        let (m, cv) = &*pair;
        for k in 0..100 {
            let mut v = m.lock().unwrap();
            while *v != 2 * k {
                v = cv.wait(v).unwrap();
            }
            *v += 1;
            cv.notify_all();
        }
        let mut v = m.lock().unwrap();
        while *v != 200 {
            v = cv.wait(v).unwrap();
        }
    }
    h.join().unwrap();
    println!("ping-pong: 200 handoffs in {} ms", t0.elapsed().as_millis());
    // 线程 panic 被 join 拿到
    let r = thread::spawn(|| -> u32 { panic!("expected panic in a thread") }).join();
    println!("panicking thread joined: is_err={}", r.is_err());
    println!("rust threads ok");
}
