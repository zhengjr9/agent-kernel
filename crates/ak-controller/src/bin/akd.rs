//! akd：控制面守护进程（API server + 控制器 + 调度器 + 节点网关）。
use ak_controller::{api, auth, gateway, ha, netsvc, new_state, persist, scheduler};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;

const HELP: &str = "akd [选项]
  --nodes ADDR        节点网关监听地址（默认 127.0.0.1:7000）
  --api ADDR          HTTP API 监听地址（默认 127.0.0.1:8080；明文，适合本机）
  --https ADDR        HTTPS API 监听地址（比如 0.0.0.0:6443；kubectl 只在 HTTPS 上发送令牌）
  --tls-cert FILE     HTTPS 证书链（PEM）
  --tls-key FILE      HTTPS 私钥（PEM，PKCS#8 / RSA / EC）
  --client-ca FILE    HTTPS 上认客户端证书：这个 CA（PEM）签的证书，CN 是用户名，O 是组
  --client-ca-key FILE  上面那个 CA 的私钥（PKCS#8 PEM，EC P-256 或 RSA）：批准的
                      CertificateSigningRequest（kubernetes.io/kube-apiserver-client）由它签发
  --cluster-ca FILE   签发 HTTPS 证书的 CA（PEM）：Pod 在 /var/run/secrets/kubernetes.io/serviceaccount/ca.crt 读到它
  --data-dir DIR      持久化目录：状态是 DIR/state.json 加追加写的改动日志 DIR/state.log，启动时读回
  --token-file FILE   开启认证：每行 `令牌,用户名,组1|组2`；system:masters 组是管理员
  --node-token TOKEN  节点加入集群需要的引导令牌（也可用环境变量 AK_NODE_TOKEN）
  --hook-keys FILE    校验 Hook 签名的密钥：一行一个 `名字 hmac-sha256 十六进制密钥` 或
                      `名字 ed25519 十六进制公钥`；注册 Hook 时带 sig=名字:签名（akctl hook add --sign）
  --require-signed-hooks  只收签名校验通过的 Hook（没签名的拒绝，不会下发到节点）
  --id N              高可用：本副本的编号
  --peers LIST        高可用：所有副本的 API 地址，`1=10.0.0.1:8080,2=10.0.0.2:8080,3=…`（包括自己）；
                      副本之间的 Raft 端口默认是 API 端口加 10000，也可以写成 `1=10.0.0.1:8080@10.0.0.1:2380`
  --ha-token TOKEN    高可用：副本之间互相认证的共享令牌（也可用环境变量 AK_HA_TOKEN）
  --join              高可用：加入已经在跑的集群（先用 `akctl ha add` 加成员，它会给出这里要用的
                      --peers：现在的成员加上自己）；先作为 learner 追上日志，追上以后主副本把它升为投票成员
  --dns ADDR          集群 DNS（UDP，比如 0.0.0.0:5353）：Service 名字解析成 ClusterIP，其他名字转发上游
  --dns-upstream ADDR 集群 DNS 的上游（默认 /etc/resolv.conf 的第一个 nameserver，端口 53）
  --ingress ADDR      Ingress 入口（HTTP，比如 0.0.0.0:8081）：按 Ingress 规则把请求转给 Service
  --ingress-https ADDR Ingress 的 HTTPS 入口：按 SNI 用 Ingress spec.tls 里 Secret 的证书
  --gateway-address IP  Gateway API：没写 spec.addresses 的 Gateway 用的监听地址（akd 在这个地址上开监听器的端口）
  --node-ports IP     NodePort Service 的节点端口开在这个地址上（比如 0.0.0.0；不写就不开）
  --lb-pool LIST      type: LoadBalancer 的地址池（`127.13.0.10-127.13.0.20,10.0.0.0/28`，还可以写在 ConfigMap
                      kube-system/akd-loadbalancer 的 addresses 里，两处合起来用）。akd 在分到的地址上监听
                      Service 的端口并转给端点，所以地址要在这台机器上（127.0.0.0/8 不用 root；真实部署把地址加到
                      网卡上或开 ip_nonlocal_bind，akd 自己不改网络配置）
  --egress-ca FILE    Agent 的 https:// 请求除了 Mozilla 根证书外再信任这些 CA（PEM；拉镜像时也信任它们）
  --csi-driver NAME=ENDPOINT  外部 CSI 驱动（可写多次）：ENDPOINT 是 unix:///路径.sock 或 tcp://主机:端口，
                      StorageClass 的 provisioner 写 NAME 时由它建卷（也可以用 CSIDriver 对象的注解
                      csi.ak.agent/endpoint 注册）
  --csi-dir DIR       CSI 卷在节点一侧 stage / publish 的目录（默认 --data-dir 下的 csi/，没有时在临时目录里）
  --image-cache DIR   OCI 镜像的缓存（按摘要存的清单、配置、层和叠好的根文件系统；默认 --data-dir 下的 images/，
                      没有 --data-dir 时在临时目录）
  --insecure-registry HOST[:PORT] 这个镜像仓库用明文 HTTP（可以写几次或用逗号分开；localhost / 127.* 本来就是）
  --pod-net ADDR      Pod 网络的二层交换机（UDP，比如 127.0.0.1:47100）：内核节点的第二块网卡接到这里
                      （scripts/run-node.sh 设 AK_PODNET=ADDR），节点之间在 10.244.0.0/16 里直连
  --pod-net-overlay ADDR 跨宿主机：这台机器的交换机的覆盖端口（UDP，比如 0.0.0.0:4789），
                      别的宿主机的交换机（akd 或 ak-podnet）把 VXLAN 包发到这里
  --pod-net-peer LIST 跨宿主机：别的宿主机上交换机的覆盖端口，`10.0.0.2:4789,10.0.0.3:4789`
  --pod-net-vni N     跨宿主机：VXLAN 的 VNI（默认 1，所有宿主机要一样）
  --pod-net-key FILE  跨宿主机：覆盖网络的预共享密钥文件（所有宿主机要一样；也可用环境变量
                      AK_PODNET_KEY_FILE，或者把内容直接放进 AK_PODNET_KEY）。有了它，宿主机之间的包用
                      ChaCha20-Poly1305 加密和认证，不收明文包；没有它覆盖网络是明文。文件里一行一个密钥
                      （至少 32 字节，`openssl rand -base64 32`），第一行用来发，第二行（可选）也收，
                      换密钥时用；文件每 2 秒重新读一次，改了马上生效
  --federation NAME   联邦控制面模式：不接节点、不跑工作负载控制器，管理成员集群（Cluster、PropagationPolicy、
                      OverridePolicy……，见 `akctl fed`）；NAME 是联邦的名字，写进成员里对象的 fed.ak.agent/managed-by 标签
  --pod-index-base N  第一个节点的 Pod 网段编号（默认 1，节点的网段是 10.244.<编号>.0/24 或 127.10.<编号>.0/24）；
                      几个集群的模拟节点在同一台机器上时给每个集群不重叠的起点
  --fed-gateway ADDR  成员集群：联邦网关监听地址（比如 0.0.0.0:7443）。别的成员经这里访问本集群导出的 Service
                      （双向 TLS，证书由联邦签发、写在 Secret fed-system/fed-gateway 里，加入联邦之前拒绝所有连接）
  --fed-tunnel ADDR   联邦控制面：拉模式的成员从这里连进来（TLS，证书由联邦 CA 签，名字 tunnel.fed.ak.agent）
  --fed-pull ADDR[,ADDR…] --fed-cluster NAME --fed-pull-token T --fed-ca FILE [--fed-pull-as USER[:GROUP,…]]
                      成员集群的拉模式：自己连到联邦的 --fed-tunnel（akctl fed join NAME --pull 给出令牌和 CA），
                      联邦经这条连接访问本集群的 API，按 --fed-pull-as 的身份执行（默认管理员）
  --hpa-sync-period SECS HorizontalPodAutoscaler 控制器一轮的间隔（默认 15）
  --max-requests-inflight N           API Priority and Fairness 的服务器并发（和下一个相加，默认 400）
  --max-mutating-requests-inflight N  同上（默认 200）
  --oidc-issuer-url URL  OpenID Connect 认证：签发者（https://，ID 令牌的 iss；公钥从它的发现文档取）
  --oidc-client-id ID   ID 令牌的 aud 要包含它（和 --oidc-issuer-url 一起用）
  --oidc-ca-file FILE   校验签发者 HTTPS 证书的 CA（默认系统根证书和 --egress-ca）
  --oidc-username-claim C  用户名取哪个声明（默认 sub）
  --oidc-username-prefix P 用户名前缀（默认：声明不是 email 时是 <issuer>#；- 表示不加）
  --oidc-groups-claim C    组取哪个声明（字符串或字符串数组）
  --oidc-groups-prefix P   组的前缀
  --oidc-required-claim K=V 令牌里必须有这个声明（可写多次）
  --oidc-signing-algs LIST 能用的签名算法（默认 RS256；还有 RS384、RS512、ES256、ES384）
  --audit-policy-file FILE  审计策略（audit.k8s.io/v1 的 Policy，YAML 或 JSON）
  --audit-log-path FILE 审计日志（一行一个 JSON 事件，`-` 是标准输出；要和 --audit-policy-file 一起用）
  --audit-log-maxsize MB  审计日志到这么大就换一个文件（默认 0，不换）
  --audit-log-maxbackup N 换下来的旧审计日志最多留几个（默认 0，都留）
环境变量：
  AK_LLM_CMD=<shell 命令>  ask 工具的模型后端（stdin 是问题，stdout 是答案）
  AK_PODNET_STATS_SECS=N   每 N 秒（有变化时）打一行覆盖网络的计数（默认 30，0 不打）";

fn main() {
    let mut nodes = String::from("127.0.0.1:7000");
    let mut api_addr = String::from("127.0.0.1:8080");
    let mut data_dir: Option<PathBuf> = None;
    let mut csi_dir: Option<PathBuf> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut https: Option<String> = None;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut client_ca: Option<PathBuf> = None;
    let mut client_ca_key: Option<PathBuf> = None;
    let mut cluster_ca: Option<String> = None;
    let mut node_token = std::env::var("AK_NODE_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    let mut ha_id: Option<u64> = None;
    let mut peers: Option<String> = None;
    let mut ha_token = std::env::var("AK_HA_TOKEN").ok().filter(|t| !t.is_empty());
    let mut ha_join = false;
    let mut dns: Option<String> = None;
    let mut ingress: Option<String> = None;
    let mut ingress_https: Option<String> = None;
    let mut node_ports: Option<std::net::IpAddr> = None;
    let mut pod_net: Option<String> = None;
    let mut pod_overlay: Option<String> = None;
    let mut pod_peers: Vec<std::net::SocketAddr> = Vec::new();
    let mut pod_vni = ak_controller::overlay::DEFAULT_VNI;
    let mut pod_key: Option<ak_controller::overlay_crypto::KeySource> = None;
    let mut dns_upstream: Option<std::net::SocketAddr> = None;
    let mut federation: Option<String> = None;
    let mut fed_gateway: Option<String> = None;
    // 拉模式的联邦：联邦这边的隧道监听地址；成员这边的 (地址, 集群, 令牌, CA 文件, 身份)
    let mut fed_tunnel: Option<String> = None;
    let mut fed_pull: Option<String> = None;
    let mut fed_cluster: Option<String> = None;
    let mut fed_pull_token: Option<String> = None;
    let mut fed_ca: Option<String> = None;
    let mut fed_pull_as: Option<String> = None;
    let mut hook_keys = Vec::new();
    let mut hook_keys_file: Option<PathBuf> = None;
    let mut image_cache: Option<PathBuf> = None;
    let mut insecure_registries: Vec<String> = Vec::new();
    let mut require_signed = false;
    let mut oidc = ak_controller::oidc::Config::default();
    let mut audit_policy: Option<String> = None;
    let mut audit_log: Option<String> = None;
    let mut audit_max: u64 = 0;
    let mut audit_backup: usize = 0;
    let mut max_inflight = [400usize, 200];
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
            "--hook-keys" => {
                let f = val("--hook-keys");
                let text =
                    std::fs::read_to_string(&f).unwrap_or_else(|e| die(&format!("{f}: {e}")));
                hook_keys = ak_controller::governance::parse_keys(&text)
                    .unwrap_or_else(|e| die(&format!("{f}: {e}")));
                hook_keys_file = Some(f.into());
            }
            "--require-signed-hooks" => require_signed = true,
            "--https" => https = Some(val("--https")),
            "--tls-cert" => tls_cert = Some(val("--tls-cert").into()),
            "--tls-key" => tls_key = Some(val("--tls-key").into()),
            "--client-ca" => client_ca = Some(val("--client-ca").into()),
            "--client-ca-key" => client_ca_key = Some(val("--client-ca-key").into()),
            "--cluster-ca" => {
                let f = val("--cluster-ca");
                cluster_ca =
                    Some(std::fs::read_to_string(&f).unwrap_or_else(|e| die(&format!("{f}: {e}"))));
            }
            "--id" => {
                ha_id = Some(
                    val("--id")
                        .parse()
                        .unwrap_or_else(|_| die("--id needs a number")),
                )
            }
            "--peers" => peers = Some(val("--peers")),
            "--ha-token" => ha_token = Some(val("--ha-token")),
            "--join" => ha_join = true,
            "--dns" => dns = Some(val("--dns")),
            "--federation" => {
                let n = val("--federation");
                if !ak_controller::k8s::valid_name(&n) {
                    die("--federation needs a DNS label (lowercase letters, digits, -)");
                }
                federation = Some(n)
            }
            "--fed-gateway" => fed_gateway = Some(val("--fed-gateway")),
            "--fed-tunnel" => fed_tunnel = Some(val("--fed-tunnel")),
            "--fed-pull" => fed_pull = Some(val("--fed-pull")),
            "--fed-cluster" => fed_cluster = Some(val("--fed-cluster")),
            "--fed-pull-token" => fed_pull_token = Some(val("--fed-pull-token")),
            "--fed-ca" => fed_ca = Some(val("--fed-ca")),
            "--fed-pull-as" => fed_pull_as = Some(val("--fed-pull-as")),
            "--pod-index-base" => {
                let v: u32 = val("--pod-index-base")
                    .parse()
                    .ok()
                    .filter(|v| (1..=254).contains(v))
                    .unwrap_or_else(|| die("--pod-index-base needs a number from 1 to 254"));
                ak_controller::netsvc::POD_INDEX_BASE
                    .store(v, std::sync::atomic::Ordering::Relaxed);
            }
            "--ingress" => ingress = Some(val("--ingress")),
            "--ingress-https" => ingress_https = Some(val("--ingress-https")),
            "--gateway-address" => {
                *ak_controller::gatewayapi::DEFAULT_ADDRESS.lock().unwrap() =
                    Some(val("--gateway-address"))
            }
            "--lb-pool" => {
                let v = val("--lb-pool");
                ak_controller::lb::set_flag_pool(&v)
                    .unwrap_or_else(|e| die(&format!("--lb-pool: {e}")));
            }
            "--node-ports" => {
                let v = val("--node-ports");
                node_ports = Some(
                    v.parse()
                        .unwrap_or_else(|_| die(&format!("--node-ports {v}: not an IP address"))),
                );
            }
            "--pod-net" => pod_net = Some(val("--pod-net")),
            "--pod-net-overlay" => pod_overlay = Some(val("--pod-net-overlay")),
            "--pod-net-peer" => pod_peers.extend(
                ak_controller::overlay::parse_peers(&val("--pod-net-peer"))
                    .unwrap_or_else(|e| die(&e)),
            ),
            "--pod-net-key" => {
                pod_key = Some(ak_controller::overlay_crypto::KeySource::File(
                    val("--pod-net-key").into(),
                ))
            }
            "--pod-net-vni" => {
                pod_vni = val("--pod-net-vni")
                    .parse()
                    .ok()
                    .filter(|v| *v < 1 << 24)
                    .unwrap_or_else(|| die("--pod-net-vni needs a number below 16777216"))
            }
            "--dns-upstream" => {
                let v = val("--dns-upstream");
                let v = if v.contains(':') {
                    v
                } else {
                    format!("{v}:53")
                };
                dns_upstream = Some(
                    v.parse()
                        .unwrap_or_else(|_| die("--dns-upstream needs IP[:port]")),
                );
            }
            "--csi-driver" => {
                let v = val("--csi-driver");
                ak_controller::csi::add_flag_driver(&v).unwrap_or_else(|e| die(&e));
            }
            "--csi-dir" => csi_dir = Some(PathBuf::from(val("--csi-dir"))),
            "--image-cache" => image_cache = Some(val("--image-cache").into()),
            "--insecure-registry" => insecure_registries.extend(
                val("--insecure-registry")
                    .split(',')
                    .filter(|r| !r.is_empty())
                    .map(String::from),
            ),
            "--egress-ca" => {
                let f = PathBuf::from(val("--egress-ca"));
                let n = netsvc::add_egress_ca(&f).unwrap_or_else(|e| die(&e));
                eprintln!(
                    "[akd] egress trusts {n} extra CA certificate(s) from {}",
                    f.display()
                );
            }
            "--oidc-issuer-url" => oidc.issuer = val("--oidc-issuer-url"),
            "--oidc-client-id" => oidc.client_id = val("--oidc-client-id"),
            "--oidc-ca-file" => {
                let f = val("--oidc-ca-file");
                oidc.ca =
                    Some(std::fs::read(&f).unwrap_or_else(|e| die(&format!("read {f}: {e}"))));
            }
            "--oidc-username-claim" => oidc.username_claim = val("--oidc-username-claim"),
            "--oidc-username-prefix" => oidc.username_prefix = Some(val("--oidc-username-prefix")),
            "--oidc-groups-claim" => oidc.groups_claim = Some(val("--oidc-groups-claim")),
            "--oidc-groups-prefix" => oidc.groups_prefix = val("--oidc-groups-prefix"),
            "--oidc-required-claim" => {
                let v = val("--oidc-required-claim");
                let (k, x) = v
                    .split_once('=')
                    .unwrap_or_else(|| die("--oidc-required-claim needs KEY=VALUE"));
                oidc.required.push((k.into(), x.into()));
            }
            "--oidc-signing-algs" => {
                oidc.algs = val("--oidc-signing-algs")
                    .split(',')
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .collect()
            }
            "--audit-policy-file" => audit_policy = Some(val("--audit-policy-file")),
            "--audit-log-path" => audit_log = Some(val("--audit-log-path")),
            "--audit-log-maxsize" => {
                audit_max = val("--audit-log-maxsize")
                    .parse()
                    .unwrap_or_else(|_| die("--audit-log-maxsize needs a number of megabytes"))
            }
            "--audit-log-maxbackup" => {
                audit_backup = val("--audit-log-maxbackup")
                    .parse()
                    .unwrap_or_else(|_| die("--audit-log-maxbackup needs a number"))
            }
            "--max-requests-inflight" | "--max-mutating-requests-inflight" => {
                let n: usize = val(&a)
                    .parse()
                    .unwrap_or_else(|_| die(&format!("{a} needs a number")));
                max_inflight[usize::from(a == "--max-mutating-requests-inflight")] = n;
                ak_controller::apf::set_limits(max_inflight[0], max_inflight[1]);
            }
            "--hpa-sync-period" => {
                ak_controller::hpa::set_sync_period(std::time::Duration::from_secs(
                    val("--hpa-sync-period")
                        .parse()
                        .ok()
                        .filter(|n| *n > 0)
                        .unwrap_or_else(|| die("--hpa-sync-period needs a number of seconds")),
                ))
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return;
            }
            o => die(&format!("unknown argument {o}")),
        }
    }
    if !oidc.issuer.is_empty() || !oidc.client_id.is_empty() {
        let issuer = oidc.issuer.clone();
        ak_controller::oidc::configure(oidc).unwrap_or_else(|e| die(&e));
        eprintln!("[akd] OIDC authentication on: issuer {issuer}");
    }
    match (&audit_policy, &audit_log) {
        (Some(p), Some(l)) => {
            let text =
                std::fs::read_to_string(p).unwrap_or_else(|e| die(&format!("read {p}: {e}")));
            let policy = ak_controller::audit::Policy::parse(&text).unwrap_or_else(|e| die(&e));
            ak_controller::audit::configure(policy, l, audit_max, audit_backup)
                .unwrap_or_else(|e| die(&e));
            eprintln!("[akd] audit log on: {l}");
        }
        (None, None) => {}
        _ => die("--audit-policy-file and --audit-log-path go together"),
    }
    let st = new_state();
    st.lock().unwrap().cluster_ca = cluster_ca;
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
    // OCI 镜像的缓存：默认放在 --data-dir 下面
    ak_controller::oci::configure(
        image_cache.or_else(|| data_dir.as_ref().map(|d| d.join("images"))),
        insecure_registries,
    );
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
    {
        let mut s = st.lock().unwrap();
        if !hook_keys.is_empty() {
            eprintln!("[akd] {} hook signing key(s) loaded", hook_keys.len());
        }
        if require_signed {
            if hook_keys.is_empty() && s.hook_trust.keys.is_empty() && s.hook_trust.cas.is_empty() {
                // 密钥和 CA 也可以之后用 `akctl hook trust set` 设（复制给每个副本）
                eprintln!("[akd] --require-signed-hooks without --hook-keys: set keys or a CA with akctl hook trust set");
            }
            eprintln!("[akd] only signed hooks are accepted");
        }
        ak_controller::governance::set_keys(&mut s, hook_keys);
        s.require_signed_hooks = require_signed;
    }
    // 密钥文件改了就重新读（轮换、吊销）
    if let Some(f) = hook_keys_file {
        ak_controller::governance::watch_keys(st.clone(), f);
    }
    if let Some(p) = &peers {
        let peers = ha::parse_peers(p).unwrap_or_else(|e| die(&e));
        let id = ha_id.unwrap_or_else(|| die("--peers needs --id"));
        if !peers.iter().any(|p| p.id == id) {
            die(&format!("--id {id} is not in --peers"));
        }
        let token = ha_token
            .clone()
            .unwrap_or_else(|| die("--peers needs --ha-token (or AK_HA_TOKEN)"));
        if ha_join {
            eprintln!(
                "[akd] high availability: replica {id} joins the cluster of {} other replica(s) as a learner",
                peers.len() - 1
            );
        } else {
            eprintln!(
                "[akd] high availability: replica {id} of {} (leader is elected by majority)",
                peers.len()
            );
        }
        let h = ha::HaState::new(ha::HaConfig {
            id,
            peers,
            token,
            dir: data_dir.clone(),
            join: ha_join,
        })
        .unwrap_or_else(|e| die(&e));
        st.lock().unwrap().ha = Some(h);
        // 日志压缩过：先从 Raft 快照恢复已提交的状态（state.json 可能是没提交的）
        ha::boot(&st);
        let st = st.clone();
        thread::spawn(move || ha::run(st));
    }
    // LoadBalancer 的 speaker：在分到的外部地址上监听（只有地址池里分出去的地址）
    if federation.is_none() {
        let st = st.clone();
        thread::spawn(move || ak_controller::lb::serve(st));
    }
    if let Some(ip) = node_ports {
        let st = st.clone();
        thread::spawn(move || ak_controller::nodeport::serve(ip, st));
    }
    // 每个节点自己的地址上的节点端口：把节点端口的表发给节点（nodeports.rs）
    {
        let st = st.clone();
        thread::spawn(move || ak_controller::nodeports::serve(st));
    }
    if let Some(addr) = &ingress {
        let l = std::net::TcpListener::bind(addr)
            .unwrap_or_else(|e| die(&format!("--ingress {addr}: {e}")));
        let bound = l
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or(addr.clone());
        eprintln!("[akd] ingress on http://{bound}");
        *ak_controller::ingress::ADDRESS.lock().unwrap() = Some(bound);
        let st = st.clone();
        thread::spawn(move || ak_controller::ingress::serve(l, st));
    }
    if let Some(addr) = &ingress_https {
        let l = std::net::TcpListener::bind(addr)
            .unwrap_or_else(|e| die(&format!("--ingress-https {addr}: {e}")));
        eprintln!(
            "[akd] ingress on https://{}",
            l.local_addr()
                .map(|a| a.to_string())
                .unwrap_or(addr.clone())
        );
        if ingress.is_none() {
            *ak_controller::ingress::ADDRESS.lock().unwrap() =
                l.local_addr().ok().map(|a| a.to_string());
        }
        ak_controller::ingress::serve_tls(l, st.clone()).unwrap_or_else(|e| die(&e));
    }
    netsvc::set_upstream(dns_upstream);
    if let Some(addr) = &dns {
        let sock =
            std::net::UdpSocket::bind(addr).unwrap_or_else(|e| die(&format!("bind {addr}: {e}")));
        let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
        st.lock().unwrap().dns_port = Some(port);
        eprintln!("[akd] cluster DNS on udp://{addr} (cluster.local)");
        // TCP 用同一个端口（UDP 绑的是 :0 时取实际端口）
        let tcp_addr = sock
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| addr.clone());
        match TcpListener::bind(&tcp_addr) {
            Ok(l) => {
                eprintln!("[akd] cluster DNS on tcp://{tcp_addr}");
                let st = st.clone();
                thread::spawn(move || netsvc::serve_dns_tcp(st, l, dns_upstream));
            }
            Err(e) => eprintln!("[akd] cluster DNS over TCP disabled: bind {tcp_addr}: {e}"),
        }
        let st = st.clone();
        thread::spawn(move || netsvc::serve_dns(st, sock, dns_upstream));
    }
    if pod_net.is_none() && (pod_overlay.is_some() || !pod_peers.is_empty()) {
        die("--pod-net-overlay / --pod-net-peer need --pod-net");
    }
    if pod_overlay.is_none() && !pod_peers.is_empty() {
        die("--pod-net-peer needs --pod-net-overlay (the address peers send to)");
    }
    if pod_key.is_some() && pod_overlay.is_none() {
        die("--pod-net-key needs --pod-net-overlay (it encrypts the traffic between hosts)");
    }
    if pod_key.is_none() && pod_overlay.is_some() {
        pod_key = ak_controller::overlay_crypto::KeySource::from_env();
    }
    // 密钥文件不对时直接报错退出（交换机在后台线程里跑）
    if let Some(k) = &pod_key {
        k.load().unwrap_or_else(|e| die(&e));
    }
    if let Some(addr) = &pod_net {
        let cfg = ak_controller::overlay::Config {
            key: pod_key.clone(),
            local: addr.clone(),
            overlay: pod_overlay.clone(),
            peers: pod_peers.clone(),
            vni: pod_vni,
            name: "akd".into(),
        };
        // 先在这里绑一次，端口被占时直接报错退出
        std::net::UdpSocket::bind(addr).unwrap_or_else(|e| die(&format!("bind {addr}: {e}")));
        thread::spawn(move || {
            if let Err(e) = ak_controller::overlay::serve(cfg) {
                eprintln!("[akd] pod network switch stopped: {e}");
            }
        });
    }
    let http =
        TcpListener::bind(&api_addr).unwrap_or_else(|e| die(&format!("bind {api_addr}: {e}")));
    if let Some(addr) = &fed_gateway {
        if federation.is_some() {
            die("--fed-gateway is for member clusters, not the federation control plane");
        }
        let l =
            TcpListener::bind(addr).unwrap_or_else(|e| die(&format!("--fed-gateway {addr}: {e}")));
        eprintln!("[akd] federation gateway on {addr} (mutual TLS; waiting for a certificate from the federation)");
        let st = st.clone();
        thread::spawn(move || ak_controller::mcs::serve(l, st));
    }
    if let Some(addr) = &fed_tunnel {
        if federation.is_none() {
            die("--fed-tunnel is for the federation control plane (--federation NAME)");
        }
        let l =
            TcpListener::bind(addr).unwrap_or_else(|e| die(&format!("--fed-tunnel {addr}: {e}")));
        eprintln!("[akd] federation tunnel for pull-mode members on {addr}");
        let st = st.clone();
        thread::spawn(move || ak_controller::fed::tunnel::serve(l, st));
    }
    if let Some(addrs) = &fed_pull {
        if federation.is_some() {
            die("--fed-pull is for member clusters, not the federation control plane");
        }
        let need = |v: &Option<String>, f: &str| {
            v.clone()
                .unwrap_or_else(|| die(&format!("--fed-pull needs {f}")))
        };
        let cluster = need(&fed_cluster, "--fed-cluster");
        let token = need(&fed_pull_token, "--fed-pull-token");
        let ca_file = need(&fed_ca, "--fed-ca");
        let ca = std::fs::read_to_string(&ca_file)
            .unwrap_or_else(|e| die(&format!("--fed-ca {ca_file}: {e}")));
        // --fed-pull-as user[:group,group]：联邦的请求在本集群按这个身份执行（RBAC 照常检查）
        let user = match &fed_pull_as {
            None => ak_controller::auth::User::admin(),
            Some(v) => {
                let (name, groups) = v.split_once(':').unwrap_or((v.as_str(), ""));
                let mut groups: Vec<String> = groups
                    .split(',')
                    .filter(|g| !g.is_empty())
                    .map(String::from)
                    .collect();
                groups.push("system:authenticated".into());
                ak_controller::auth::User {
                    name: name.to_string(),
                    groups,
                }
            }
        };
        eprintln!("[akd] pull-mode member {cluster}: connecting to the federation at {addrs}");
        ak_controller::fed::tunnel::start_member(
            st.clone(),
            addrs.split(',').map(|a| a.trim().to_string()).collect(),
            cluster,
            token,
            ca,
            user,
        );
    }
    if let Some(name) = federation {
        // 联邦控制面：没有节点，资源模板不在这里跑，由联邦控制器分发到成员集群
        eprintln!("[akd] federation control plane, API on http://{api_addr}");
        ak_controller::fed::start(st.clone(), name);
    } else {
        // 加入联邦以后：自己生成网关私钥、向联邦请求证书、到期前轮换（fed/member.rs）
        ak_controller::fed::member::start(st.clone());
        let gw = TcpListener::bind(&nodes).unwrap_or_else(|e| die(&format!("bind {nodes}: {e}")));
        eprintln!("[akd] node gateway on {nodes}, API on http://{api_addr}");
        {
            let st = st.clone();
            thread::spawn(move || gateway::serve(gw, st));
        }
        {
            let st = st.clone();
            thread::spawn(move || scheduler::run(st));
        }
        // 模型 harness 的持久状态：过期的会话、执行记录和结束了的请求定期清掉
        ak_controller::hstore::start_gc(st.clone());
        // 外部 CSI 驱动：建卷、attach、替节点 stage / publish、扩容、快照（见 csi/）
        if let Some(d) = csi_dir
            .clone()
            .or_else(|| data_dir.as_ref().map(|d| d.join("csi")))
        {
            ak_controller::csi::set_dir(d);
        }
        {
            let st = st.clone();
            thread::spawn(move || ak_controller::csi::run(st));
        }
        // HorizontalPodAutoscaler 和指标采样（见 hpa.rs、metrics.rs）
        let st = st.clone();
        let st2 = st.clone();
        thread::spawn(move || ak_controller::hpa::run(st2));
        // API Priority and Fairness 的配置（apf.rs）
        let st3 = st.clone();
        thread::spawn(move || ak_controller::apf::run(st3));
        // 聚合的 API 服务器的可用性检查（aggregator.rs）
        thread::spawn(move || ak_controller::aggregator::run(st));
    }
    {
        // Gateway API 的控制器（见 gatewayapi.rs）
        let st = st.clone();
        thread::spawn(move || ak_controller::gatewayapi::run(st));
    }
    if let Some(dir) = data_dir {
        let st = st.clone();
        thread::spawn(move || persist::run(st, dir));
    }
    if let Some(k) = &client_ca_key {
        let Some(ca) = &client_ca else {
            die("--client-ca-key needs --client-ca");
        };
        let read = |p: &PathBuf| {
            std::fs::read_to_string(p)
                .unwrap_or_else(|e| die(&format!("read {}: {e}", p.display())))
        };
        let signer =
            ak_controller::certs::Signer::load(&read(ca), &read(k)).unwrap_or_else(|e| die(&e));
        st.lock().unwrap().csr_signer = Some(std::sync::Arc::new(signer));
        eprintln!(
            "[akd] signing approved CertificateSigningRequests with {}",
            ca.display()
        );
    }
    if let Some(addr) = https {
        let (Some(cert), Some(key)) = (&tls_cert, &tls_key) else {
            die("--https needs --tls-cert and --tls-key");
        };
        let cfg = api::tls_config(cert, key, client_ca.as_deref()).unwrap_or_else(|e| die(&e));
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
