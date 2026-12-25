//! ak-node-sim：和内核用的是同一份 `ak-agent`，只是链路换成 TCP、时钟换成宿主时钟。
use ak_agent::{Agent, Link, NodeInfo, Platform};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

struct TcpLink {
    s: TcpStream,
    buf: [u8; 4096],
    pending: std::collections::VecDeque<u8>,
    closed: bool,
}

impl Link for TcpLink {
    fn read_byte(&mut self) -> Option<u8> {
        if self.pending.is_empty() && !self.closed {
            match self.s.read(&mut self.buf) {
                Ok(0) => self.closed = true,
                Ok(n) => self.pending.extend(&self.buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => self.closed = true,
            }
        }
        self.pending.pop_front()
    }
    fn write_str(&mut self, s: &str) {
        let _ = self.s.set_nonblocking(false);
        if self.s.write_all(s.as_bytes()).is_err() {
            self.closed = true;
        }
        let _ = self.s.set_nonblocking(true);
    }
}

struct Host(Instant);

impl Platform for Host {
    fn uptime_secs(&mut self) -> u64 {
        self.0.elapsed().as_secs()
    }
    fn free_mem_mb(&mut self) -> u64 {
        256
    }
    fn console(&mut self, s: &str) {
        eprint!("{s}");
    }
    fn idle(&mut self) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn main() {
    let mut name = String::from("sim-0");
    let mut server = String::from("127.0.0.1:7000");
    let mut vmx = String::from("unsupported");
    let mut virt: Option<String> = None;
    let mut token: Option<String> = std::env::var("AK_NODE_TOKEN").ok();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--name" => name = args.next().expect("--name NAME"),
            "--server" => server = args.next().expect("--server ADDR"),
            "--vmx" => vmx = args.next().expect("--vmx on|off|unsupported"),
            "--virt" => virt = Some(args.next().expect("--virt vmx|svm|none")),
            "--token" => token = Some(args.next().expect("--token TOKEN")),
            _ => {
                eprintln!(
                    "ak-node-sim [--name sim-0] [--server 127.0.0.1:7000] [--vmx on|unsupported] [--virt vmx|svm|none]"
                );
                std::process::exit(2);
            }
        }
    }
    loop {
        match TcpStream::connect(&server) {
            Ok(s) => {
                s.set_nonblocking(true).unwrap();
                eprintln!("[sim] {name} connected to {server}");
                let mut link = TcpLink {
                    s,
                    buf: [0; 4096],
                    pending: Default::default(),
                    closed: false,
                };
                let mut plat = Host(Instant::now());
                let info = NodeInfo {
                    name: name.clone(),
                    cpus: 1,
                    mem_mb: 256,
                    vmx: vmx.clone(),
                    nested: false,
                    virt: virt.clone().unwrap_or_else(|| {
                        if vmx == "on" {
                            "vmx".into()
                        } else {
                            "none".into()
                        }
                    }),
                    l2: "skip".into(),
                    arch: "x86_64",
                    token: token.clone(),
                };
                let mut agent = Agent::new(info);
                while !link.closed {
                    agent.poll(&mut link, &mut plat);
                }
                eprintln!("[sim] connection lost, reconnecting");
            }
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    }
}
