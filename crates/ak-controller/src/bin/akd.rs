//! akd：控制面守护进程（API server + 控制器 + 调度器 + 节点网关）。
use ak_controller::{api, auth, gateway, ha, new_state, persist, scheduler};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;

const HELP: &str = "akd [选项]
  --nodes ADDR        节点网关监听地址（默认 127.0.0.1:7000）
  --api ADDR          HTTP API 监听地址（默认 127.0.0.1:8080；明文，适合本机）
  --https ADDR        HTTPS API 监听地址（比如 0.0.0.0:6443；kubectl 只在 HTTPS 上发送令牌）
  --tls-cert FILE     HTTPS 证书链（PEM）
  --tls-key FILE      HTTPS 私钥（PEM，PKCS#8 / RSA / EC）
  --data-dir DIR      持久化目录：状态写入 DIR/state.json，启动时读回
  --token-file FILE   开启认证：每行 `令牌,用户名,组1|组2`；system:masters 组是管理员
  --node-token TOKEN  节点加入集群需要的引导令牌（也可用环境变量 AK_NODE_TOKEN）
  --id N              高可用：本副本的编号
  --peers LIST        高可用：所有副本的 API 地址，`1=10.0.0.1:8080,2=10.0.0.2:8080,3=…`（包括自己）
  --ha-token TOKEN    高可用：副本之间互相认证的共享令牌（也可用环境变量 AK_HA_TOKEN）
环境变量：
  AK_LLM_CMD=<shell 命令>  ask 工具的模型后端（stdin 是问题，stdout 是答案）";

fn main() {
    let mut nodes = String::from("127.0.0.1:7000");
    let mut api_addr = String::from("127.0.0.1:8080");
    let mut data_dir: Option<PathBuf> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut https: Option<String> = None;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut node_token = std::env::var("AK_NODE_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    let mut ha_id: Option<u64> = None;
    let mut peers: Option<String> = None;
    let mut ha_token = std::env::var("AK_HA_TOKEN").ok().filter(|t| !t.is_empty());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = |name: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{name} needs a value")))
        };
        match a.as_str() {
            "--nodes" => nodes = val("--nodes"),
            "--api" => api_addr = val("--api"),
            "--data-dir" => data_dir = Some(val("--data-dir").into()),
            "--token-file" => token_file = Some(val("--token-file").into()),
            "--node-token" => node_token = Some(val("--node-token")),
            "--https" => https = Some(val("--https")),
            "--tls-cert" => tls_cert = Some(val("--tls-cert").into()),
            "--tls-key" => tls_key = Some(val("--tls-key").into()),
            "--id" => {
                ha_id = Some(
                    val("--id")
                        .parse()
                        .unwrap_or_else(|_| die("--id needs a number")),
                )
            }
            "--peers" => peers = Some(val("--peers")),
            "--ha-token" => ha_token = Some(val("--ha-token")),
            "-h" | "--help" => {
                println!("{HELP}");
                return;
            }
            o => die(&format!("unknown argument {o}")),
        }
    }
    let st = new_state();
    {
        let mut s = st.lock().unwrap();
        if let Some(f) = &token_file {
            let text = std::fs::read_to_string(f)
                .unwrap_or_else(|e| die(&format!("read {}: {e}", f.display())));
            let toks = auth::AuthConfig::load_tokens(&text).unwrap_or_else(|e| die(&e));
            eprintln!(
                "[akd] authentication on: {} token(s), RBAC enforced",
                toks.len()
            );
            s.auth.tokens = Some(toks);
        } else {
            eprintln!("[akd] WARNING: no --token-file, API is open to anyone who can reach it");
        }
        if node_token.is_some() {
            eprintln!("[akd] nodes must present the bootstrap token to join");
        }
        s.auth.node_token = node_token;
    }
    if let Some(dir) = &data_dir {
        std::fs::create_dir_all(dir)
            .unwrap_or_else(|e| die(&format!("create {}: {e}", dir.display())));
        match persist::load(&st, dir) {
            Ok(true) => eprintln!(
                "[akd] restored state from {}",
                persist::state_file(dir).display()
            ),
            Ok(false) => eprintln!("[akd] no saved state in {}, starting fresh", dir.display()),
            Err(e) => die(&format!("restore state: {e}")),
        }
    }
    if st.lock().unwrap().auth.enabled() {
        auth::bootstrap(&mut st.lock().unwrap());
    }
    if let Some(p) = &peers {
        let peers = ha::parse_peers(p).unwrap_or_else(|e| die(&e));
        let id = ha_id.unwrap_or_else(|| die("--peers needs --id"));
        if !peers.iter().any(|(i, _)| *i == id) {
            die(&format!("--id {id} is not in --peers"));
        }
        let token = ha_token
            .clone()
            .unwrap_or_else(|| die("--peers needs --ha-token (or AK_HA_TOKEN)"));
        eprintln!(
            "[akd] high availability: replica {id} of {} (leader is elected by majority)",
            peers.len()
        );
        st.lock().unwrap().ha = Some(ha::HaState::new(ha::HaConfig {
            id,
            peers,
            token,
            dir: data_dir.clone(),
        }));
        let st = st.clone();
        thread::spawn(move || ha::run(st));
    }
    let gw = TcpListener::bind(&nodes).unwrap_or_else(|e| die(&format!("bind {nodes}: {e}")));
    let http =
        TcpListener::bind(&api_addr).unwrap_or_else(|e| die(&format!("bind {api_addr}: {e}")));
    eprintln!("[akd] node gateway on {nodes}, API on http://{api_addr}");
    {
        let st = st.clone();
        thread::spawn(move || gateway::serve(gw, st));
    }
    {
        let st = st.clone();
        thread::spawn(move || scheduler::run(st));
    }
    if let Some(dir) = data_dir {
        let st = st.clone();
        thread::spawn(move || persist::run(st, dir));
    }
    if let Some(addr) = https {
        let (Some(cert), Some(key)) = (&tls_cert, &tls_key) else {
            die("--https needs --tls-cert and --tls-key");
        };
        let cfg = api::tls_config(cert, key).unwrap_or_else(|e| die(&e));
        let l = TcpListener::bind(&addr).unwrap_or_else(|e| die(&format!("bind {addr}: {e}")));
        eprintln!("[akd] API on https://{addr}");
        let st = st.clone();
        thread::spawn(move || api::serve_tls(l, cfg, st));
    }
    api::serve(http, st);
}

fn die(msg: &str) -> ! {
    eprintln!("akd: {msg}");
    std::process::exit(2)
}
