//! ak-podnet：跨宿主机 Pod 网络在一台宿主机上的交换机（没有控制面的机器上用；有 akd 的机器用
//! `akd --pod-net … --pod-net-overlay … --pod-net-peer …`）。这台机器上的内核节点把 Pod 网卡接到
//! `--listen`，交换机之间经 `--overlay` 互发 VXLAN 包（见 `overlay.rs`）。
use ak_controller::overlay;

const HELP: &str = "ak-podnet [选项]
  --listen ADDR   本机内核节点接的地址（UDP，默认 127.0.0.1:47100；scripts/run-node.sh 设 AK_PODNET=ADDR）
  --overlay ADDR  覆盖端口（UDP，比如 0.0.0.0:4789），别的宿主机的交换机把 VXLAN 包发到这里
  --peer LIST     别的宿主机上交换机的覆盖端口，`10.0.0.1:4789,10.0.0.3:4789`（可以写几次）
  --vni N         VXLAN 的 VNI（默认 1，所有宿主机要一样）
";

fn die(msg: &str) -> ! {
    eprintln!("ak-podnet: {msg}");
    std::process::exit(2);
}

fn main() {
    let mut cfg = overlay::Config {
        local: "127.0.0.1:47100".into(),
        overlay: None,
        peers: Vec::new(),
        vni: overlay::DEFAULT_VNI,
        name: "ak-podnet".into(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || {
            args.next()
                .unwrap_or_else(|| die(&format!("{a} needs a value")))
        };
        match a.as_str() {
            "--listen" => cfg.local = val(),
            "--overlay" => cfg.overlay = Some(val()),
            "--peer" => cfg
                .peers
                .extend(overlay::parse_peers(&val()).unwrap_or_else(|e| die(&e))),
            "--vni" => {
                cfg.vni = val()
                    .parse()
                    .ok()
                    .filter(|v| *v < 1 << 24)
                    .unwrap_or_else(|| die("--vni needs a number below 16777216"))
            }
            "-h" | "--help" => {
                print!("{HELP}");
                return;
            }
            o => die(&format!("unknown option {o}\n{HELP}")),
        }
    }
    if !cfg.peers.is_empty() && cfg.overlay.is_none() {
        die("--peer needs --overlay (the address peers send to)");
    }
    if let Err(e) = overlay::serve(cfg) {
        die(&e);
    }
}
