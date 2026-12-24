//! akd：控制面守护进程（API server + 调度器 + 节点网关）。
use ak_controller::{api, gateway, new_state, scheduler};
use std::net::TcpListener;
use std::thread;

fn main() {
    let mut nodes = String::from("127.0.0.1:7000");
    let mut api_addr = String::from("127.0.0.1:8080");
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--nodes" => nodes = args.next().expect("--nodes ADDR"),
            "--api" => api_addr = args.next().expect("--api ADDR"),
            "-h" | "--help" => {
                println!("akd [--nodes 127.0.0.1:7000] [--api 127.0.0.1:8080]\n  AK_LLM_CMD=<shell 命令>  ask 工具的模型后端（stdin 是问题，stdout 是答案）");
                return;
            }
            o => {
                eprintln!("unknown argument {o}");
                std::process::exit(2);
            }
        }
    }
    let st = new_state();
    let gw = TcpListener::bind(&nodes).unwrap_or_else(|e| panic!("bind {nodes}: {e}"));
    let http = TcpListener::bind(&api_addr).unwrap_or_else(|e| panic!("bind {api_addr}: {e}"));
    eprintln!("[akd] node gateway on {nodes}, API on http://{api_addr}");
    {
        let st = st.clone();
        thread::spawn(move || gateway::serve(gw, st));
    }
    {
        let st = st.clone();
        thread::spawn(move || scheduler::run(st));
    }
    api::serve(http, st);
}
