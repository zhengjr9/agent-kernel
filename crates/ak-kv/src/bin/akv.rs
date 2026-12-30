//! akv：etcd 风格的复制键值存储的服务端。参数尽量和 etcd 一样：
//!
//! ```text
//! akv --name 1 --data-dir /var/lib/akv/1 \
//!     --listen-client-urls http://127.0.0.1:2379 --listen-peer-urls http://127.0.0.1:2380 \
//!     --initial-cluster 1=http://127.0.0.1:2380,2=http://127.0.0.1:22380,3=http://127.0.0.1:32380 \
//!     --initial-cluster-state new
//! ```
//!
//! 成员的名字是数字时就是成员编号，否则编号由副本地址算出来（和 `member add` 一样）。
//! `--initial-cluster-clients 1=http://127.0.0.1:2379,…` 告诉每个副本别的成员的客户端地址（转发租约续期用）。
use ak_kv::node::{member_id, Node, NodeConfig};
use std::collections::BTreeMap;
use std::time::Duration;

fn strip(u: &str) -> String {
    u.trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/')
        .to_string()
}

fn parse_cluster(s: &str) -> Vec<(String, String)> {
    s.split(',')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            p.split_once('=')
                .map(|(n, u)| (n.trim().to_string(), strip(u.trim())))
        })
        .collect()
}

/// etcd 的周期压缩的保留时间：带单位（`1h`、`30m`、`10s`、`500ms`）或者纯数字（小时）
fn parse_retention(s: &str) -> Option<Duration> {
    let s = s.trim();
    if let Ok(h) = s.parse::<f64>() {
        return (h > 0.0).then(|| Duration::from_secs_f64(h * 3600.0));
    }
    let (num, unit) = s.split_at(s.find(|c: char| c.is_ascii_alphabetic())?);
    let n: f64 = num.parse().ok()?;
    let secs = match unit {
        "ms" => n / 1000.0,
        "s" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        _ => return None,
    };
    (secs > 0.0).then(|| Duration::from_secs_f64(secs))
}

fn id_of(name: &str, peer: &str) -> u64 {
    name.parse().unwrap_or_else(|_| member_id(peer))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut flags: BTreeMap<String, String> = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].trim_start_matches('-').to_string();
        if let Some((k, v)) = a.split_once('=') {
            flags.insert(k.to_string(), v.to_string());
        } else if i + 1 < args.len() && !args[i + 1].starts_with("--") {
            flags.insert(a, args[i + 1].clone());
            i += 1;
        } else {
            flags.insert(a, "true".into());
        }
        i += 1;
    }
    let get = |k: &str, d: &str| flags.get(k).cloned().unwrap_or_else(|| d.to_string());
    if flags.contains_key("help") || flags.contains_key("h") {
        println!("usage: akv --name N --data-dir DIR --listen-client-urls URL --listen-peer-urls URL --initial-cluster N=URL,... [--initial-cluster-state new|existing] [--initial-cluster-clients N=URL,...] [--snapshot-count 100000] [--heartbeat-interval 100] [--election-timeout 1000] [--auto-compaction-mode revision|periodic] [--auto-compaction-retention 100000|1h] [--auto-promote-learners] [--max-request-bytes 1572864] [--peer-token TOKEN] [--cert-file F --key-file F [--trusted-ca-file F] [--client-cert-auth]] [--peer-cert-file F --peer-key-file F --peer-trusted-ca-file F [--peer-client-cert-auth]] [--experimental-enable-lease-checkpoint [--experimental-lease-checkpoint-interval 5m]] [--restore-snapshot FILE] [--unsafe-no-fsync]");
        return;
    }
    let name = get("name", "1");
    let peer = strip(&get("listen-peer-urls", "127.0.0.1:2380"));
    let client = strip(&get("listen-client-urls", "127.0.0.1:2379"));
    let id = id_of(&name, &peer);
    let cluster = parse_cluster(&get("initial-cluster", &format!("{name}=http://{peer}")));
    let clients: BTreeMap<String, String> = parse_cluster(&get("initial-cluster-clients", ""))
        .into_iter()
        .collect();
    let mut initial = BTreeMap::new();
    for (n, p) in &cluster {
        let mid = id_of(n, p);
        let c = if mid == id {
            client.clone()
        } else {
            clients.get(n).cloned().unwrap_or_default()
        };
        initial.insert(mid, (p.clone(), c));
    }
    let hb: u64 = get("heartbeat-interval", "100").parse().unwrap_or(100);
    let el: u64 = get("election-timeout", "1000").parse().unwrap_or(1000);
    let cfg = NodeConfig {
        id,
        name: name.clone(),
        data_dir: get("data-dir", &format!("{name}.akv")).into(),
        listen_peer: peer.clone(),
        client_addr: client.clone(),
        initial,
        join: get("initial-cluster-state", "new") == "existing",
        tick: Duration::from_millis(hb.max(1)),
        election_ticks: (el / hb.max(1)).max(2) as u32,
        snapshot_count: get("snapshot-count", "100000").parse().unwrap_or(100_000),
        cluster_id: member_id(&get("initial-cluster-token", "akv-cluster")),
        no_sync: flags.contains_key("unsafe-no-fsync"),
        peer_token: flags
            .get("peer-token")
            .cloned()
            .or_else(|| std::env::var("AKV_PEER_TOKEN").ok())
            .unwrap_or_default(),
    };
    let periodic = get("auto-compaction-mode", "revision") == "periodic";
    let retention_s = get(
        "auto-compaction-retention",
        if periodic { "1h" } else { "100000" },
    );
    let retention: i64 = if periodic {
        0 // 周期压缩：按修订号个数的自动压缩关掉
    } else {
        retention_s.parse().unwrap_or(100_000)
    };
    // TLS：和 etcd 一样的参数
    let client_https = get("listen-client-urls", "").starts_with("https://");
    let peer_https = get("listen-peer-urls", "").starts_with("https://");
    ak_kv::tls::set_schemes(client_https, peer_https);
    let die = |e: String| -> ! {
        eprintln!("akv: {e}");
        std::process::exit(1)
    };
    let peer_tls = if peer_https {
        let (c, k) = (get("peer-cert-file", ""), get("peer-key-file", ""));
        let ca = get("peer-trusted-ca-file", "");
        if c.is_empty() || k.is_empty() || ca.is_empty() {
            die(
                "https peer URLs need --peer-cert-file, --peer-key-file and --peer-trusted-ca-file"
                    .into(),
            );
        }
        let server = ak_kv::tls::server_config(
            &c,
            &k,
            Some(&ca),
            flags.contains_key("peer-client-cert-auth"),
        )
        .unwrap_or_else(|e| die(e));
        let client = ak_kv::tls::client_config(&ca, Some((&c, &k)), &[]).unwrap_or_else(|e| die(e));
        Some(ak_kv::node::PeerTls { server, client })
    } else {
        None
    };
    let client_tls = if client_https {
        let (c, k) = (get("cert-file", ""), get("key-file", ""));
        if c.is_empty() || k.is_empty() {
            die("https client URLs need --cert-file and --key-file".into());
        }
        let ca = flags.get("trusted-ca-file").cloned();
        let require = flags.contains_key("client-cert-auth");
        if require && ca.is_none() {
            die("--client-cert-auth needs --trusted-ca-file".into());
        }
        Some(ak_kv::tls::server_config(&c, &k, ca.as_deref(), require).unwrap_or_else(|e| die(e)))
    } else {
        None
    };
    // 从 etcd / akv 的快照文件恢复（数据目录要是空的），然后照常起来
    if let Some(f) = flags.get("restore-snapshot") {
        let data = std::fs::read(f).unwrap_or_else(|e| die(format!("read {f}: {e}")));
        let m = ak_kv::bolt::restore_file(&data).unwrap_or_else(|e| die(format!("{f}: {e}")));
        eprintln!(
            "[akv] restoring {f}: revision {}, compacted at {}, {} keys",
            m.rev,
            m.compact_rev,
            m.key_count()
        );
        ak_kv::node::restore_data_dir(&cfg, &m).unwrap_or_else(|e| die(e.to_string()));
    }
    let (node, shared) = match Node::open_tls(cfg, peer_tls) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("akv: {e}");
            std::process::exit(1);
        }
    };
    shared.mvcc.write().unwrap().retention = retention;
    if periodic {
        match parse_retention(&retention_s) {
            Some(d) => *shared.ext.periodic_compaction.lock().unwrap() = Some(d),
            None => {
                eprintln!("akv: bad --auto-compaction-retention {retention_s}");
                std::process::exit(1);
            }
        }
    }
    use std::sync::atomic::Ordering;
    shared.ext.auto_promote.store(
        flags.contains_key("auto-promote-learners"),
        Ordering::Relaxed,
    );
    if flags.contains_key("experimental-enable-lease-checkpoint")
        || flags.contains_key("enable-lease-checkpoint")
    {
        let iv = flags
            .get("experimental-lease-checkpoint-interval")
            .or_else(|| flags.get("lease-checkpoint-interval"))
            .map(|s| {
                parse_retention(if s.parse::<f64>().is_ok() { "x" } else { s })
                    .unwrap_or_else(|| die(format!("bad lease checkpoint interval {s}")))
            })
            .unwrap_or(Duration::from_secs(300));
        *shared.ext.lease_checkpoint.lock().unwrap() = Some(iv);
    }
    if let Some(b) = flags.get("max-request-bytes").and_then(|v| v.parse().ok()) {
        shared.ext.max_request_bytes.store(b, Ordering::Relaxed);
    }
    let l = match std::net::TcpListener::bind(&client) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("akv: listen {client}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("[akv] member {id:x} ({name}) serving clients on {client}, peers on {peer}");
    if client_https {
        // 转给主副本的请求：按客户端的 CA 校验对方，带上自己的证书（开了 client-cert-auth 时要）
        let ca = get("trusted-ca-file", "");
        let ca = if ca.is_empty() {
            get("peer-trusted-ca-file", "")
        } else {
            ca
        };
        if !ca.is_empty() {
            let cfg = ak_kv::tls::client_config(
                &ca,
                Some((&get("cert-file", ""), &get("key-file", ""))),
                &[],
            )
            .unwrap_or_else(|e| die(e));
            let _ = shared.ext.client_tls.set(cfg);
        }
    }
    std::thread::spawn(move || ak_kv::server::serve_tls(l, shared, client_tls));
    node.run();
}
