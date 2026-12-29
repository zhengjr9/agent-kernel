// oci-test.sh 用的 Rust 标准库名字解析测试（+crt-static 的静态程序）：
//   rdns 名字:端口 路径    to_socket_addrs 打出解析结果，再 TcpStream::connect("名字:端口") 发 HTTP/1.0 GET、打出响应体
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 {
        eprintln!("usage: rdns host:port path");
        std::process::exit(2);
    }
    match a[1].to_socket_addrs() {
        Ok(addrs) => {
            let v: Vec<String> = addrs.map(|x| x.to_string()).collect();
            println!("rdns: {} resolves to {}", a[1], v.join(" "));
        }
        Err(e) => {
            println!("rdns: cannot resolve {}: {e}", a[1]);
            std::process::exit(1);
        }
    }
    let mut s = match TcpStream::connect(&a[1]) {
        Ok(s) => s,
        Err(e) => {
            println!("rdns: connect {}: {e}", a[1]);
            std::process::exit(1);
        }
    };
    let host = a[1].rsplit_once(':').map(|x| x.0).unwrap_or(&a[1]);
    // 一次写完（write! 会分几次写，服务端第一次 recv 只看到一半）
    let req = format!("GET {} HTTP/1.0\r\nHost: {host}\r\n\r\n", a[2]);
    s.write_all(req.as_bytes()).unwrap();
    let mut b = String::new();
    s.read_to_string(&mut b).unwrap();
    let body = b.split_once("\r\n\r\n").map(|x| x.1).unwrap_or(&b);
    print!("rdns: TcpStream::connect({:?}) got: {body}", a[1]);
}
