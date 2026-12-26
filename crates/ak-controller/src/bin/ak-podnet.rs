//! ak-podnet：跨宿主机 Pod 网络在一台宿主机上的交换机（没有控制面的机器上用；有 akd 的机器用
//! `akd --pod-net … --pod-net-overlay … --pod-net-peer …`）。这台机器上的内核节点把 Pod 网卡接到
//! `--listen`，交换机之间经 `--overlay` 互发 VXLAN 包（见 `overlay.rs`）。
use ak_controller::overlay;

const HELP: &str = "ak-podnet [选项]
  --listen ADDR   本机内核节点接的地址（UDP，默认 127.0.0.1:47100；scripts/run-node.sh 设 AK_PODNET=ADDR）
  --overlay ADDR  覆盖端口（UDP，比如 0.0.0.0:4789），别的宿主机的交换机把 VXLAN 包发到这里
  --peer LIST     别的宿主机上交换机的覆盖端口，`10.0.0.1:4789,10.0.0.3:4789`（可以写几次）
  --vni N         VXLAN 的 VNI（默认 1，所有宿主机要一样）
  --key FILE      覆盖网络的预共享密钥文件（所有宿主机要一样，和 akd 的 --pod-net-key 一样；也可用环境变量
                  AK_PODNET_KEY_FILE 或 AK_PODNET_KEY）。有了它宿主机之间的包用 ChaCha20-Poly1305 加密和认证，
                  不收明文包；没有它是明文。一行一个密钥，第一行用来发，第二行（可选）也收；每 2 秒重新读一次
环境变量：
  AK_PODNET_STATS_SECS=N  每 N 秒（有变化时）打一行覆盖网络的计数（默认 30，0 不打）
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
        key: None,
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
            "--key" => cfg.key = Some(ak_controller::overlay_crypto::KeySource::File(val().into())),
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
    if cfg.key.is_some() && cfg.overlay.is_none() {
        die("--key needs --overlay (it encrypts the traffic between hosts)");
    }
    if cfg.key.is_none() && cfg.overlay.is_some() {
        cfg.key = ak_controller::overlay_crypto::KeySource::from_env();
    }
    if let Err(e) = overlay::serve(cfg) {
        die(&e);
    }
}
