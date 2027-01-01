<div align="center">

# agent-kernel

**开机就是集群节点的 AI Native Agent 内核**。

一个内置 kubelet、给 AI Agent 留了 Hook、支持嵌套虚拟化的 x86_64 小内核，<br/>
加上一套 Kubernetes 同形的控制面，全部用 Rust 从零写成。

[![CI](https://github.com/zhengjr9/agent-kernel/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/zhengjr9/agent-kernel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-stable-orange?logo=rust)
![Target](https://img.shields.io/badge/target-x86__64--unknown--none-6e40c9)
![kubectl](https://img.shields.io/badge/kubectl-compatible-326ce5?logo=kubernetes&logoColor=white)

[English](README.md) · **简体中文** · [日本語](README.ja.md)

</div>

---

## 为什么做它

今天一个 AI Agent 要跑起来，下面压着一整摞东西：虚拟机、Linux 内核、容器运行时、kubelet，常常还有 sidecar，最上面才是 Agent。agent-kernel 把这一摞拿掉了：**内核就是节点**。它在 QEMU 或 KVM 里启动，自己向控制面注册，在沙箱虚拟机里跑 Agent。AI Agent 可以把逻辑挂到内核的关键路径上，看见、也能拦下每一次工具调用。控制面讲的是 Kubernetes 的 API，官方 `kubectl` 直接就能连，调度 Agent 和调度其他东西没什么两样。

## 亮点

| | |
|---|---|
| 🧠 **内核即节点** | `no_std` 的 x86_64 内核，PVH 直启。kubelet 的活儿内置在里面：注册、心跳、跑 Pod、开端口、挂卷、上报状态。中断驱动（APIC 定时器、IOAPIC、MSI-X）、多核（SMP），有抢占式的优先级调度器：每个 Pod 跑在自己的内核线程里，一个节点默认每个 CPU 同时跑一个 Pod。用自己的页表管理虚拟机的全部内存，把静态 ELF 程序作为隔离的 ring 3 进程运行、在 Linux 系统调用层上跑 OCI 镜像里的 Linux 程序（静态或动态链接，有线程、信号和 socket），节点磁盘是带日志和权限的文件系统。NMI（包括嵌套的）、调试异常、双重错误和机器检查走偏执入口，每个内核栈下面都有保护页。 |
| 🪝 **给 AI Agent 的 Hook** | Agent 把逻辑挂到内核里的 `boot`、`task.start`、`tool.call`、`tool.result`、`model.before`、`model.after`、`task.exit`、`heartbeat`、`memory.pressure`，和控制面上的 `admission`、`schedule`。Hook 看得到工具的全部参数，能观察、拒绝或者交给人批准，可以限定在一个命名空间里，可以要求带 HMAC 或 Ed25519 签名；每个判定都记进审计记录。 |
| 📜 **AgentScript 沙箱** | 一个小型 Forth 方言，有整数、浮点、字符串、列表和映射、JSON、正则、`try`/`catch`、命名值和标准库。权限在编译期检查，燃料和内存上限强制执行。工具有 `ask`、`chat`、`agent`、`kv`、`call`、`api`、`http`、`tcp`、`udp`、`ping`、`file`、`sleep`。 |
| ♻️ **扛得住故障的 Agent** | 记忆在控制面里，默认每个 Pod 一份，也可以在命名空间里共享，随高可用复制。写了 `checkpoint: true` 的 Pod 丢了节点以后在另一个节点上从最后一次工具调用接着跑，已经做过的调用不会重做。每个 Pod 的工具预算和人工批准把 Agent 管住。 |
| ☸️ **Kubernetes 同形控制面** | `akd` 提供 Pod、Deployment、Job、CronJob、DaemonSet、StatefulSet、Service、Ingress、Gateway API、CRD（带 CEL 规则和 conversion webhook）、RBAC、配额、PDB 等等，自带调度器、控制器、watch、server-side apply、准入 webhook（修改型和校验型，经 HTTPS 调用）和 ValidatingAdmissionPolicy、APIService 后面的聚合 API 服务器、API Priority and Fairness、经 gRPC 对接的外部 CSI 驱动（建卷、attach、扩容、快照和恢复），高可用经内嵌的 akv 复制（一个对象一个键，etcd 风格的 Raft）。 |
| 🧬 **嵌套虚拟化** | 内核本身是 L1 hypervisor：AMD 用 SVM + 嵌套页表，Intel 用 VMX + EPT。Pod 写 `runtimeClassName: l2` 时，内核把自己 fork 一份放进隔离的 L2 guest 里跑这个 Pod。几个 guest 同时在任何 CPU 上跑，`l2vcpus=N` 时一个 guest 有几个 vCPU，guest 自己经模拟的 x2APIC 把它们启动起来（AMD 上先试实模式蹦床，还没在真实硬件上跑过，不行时退回半虚拟化的启动记录）；Pod 的 `limits.cpu` 决定它的 guest 有几个 vCPU，guest 内核用自己的（模拟的）APIC 定时器、也收得到 NMI。 |
| 🌐 **Pod 网络** | 每个节点一个 IPv4 /24 和一个 IPv6 /64，每个 Pod 一个双栈地址；每台宿主机一个交换机，之间用 VXLAN 叠加网络连成一张跨机器的二层网络，用集群密钥加密和认证。内核节点上每个 Pod 有自己的网络命名空间：自己的源地址、端口、回环和 socket。服务型 Pod 能收 HTTP、原始 TCP、按行的 TCP 和 UDP。集群 DNS（A 和 AAAA）、双栈的 ClusterIP、NetworkPolicy、Ingress、NodePort、带内置地址池的 LoadBalancer、port-forward 都是现成的。 |
| 💬 **实时、可交互的 Agent** | 程序跑着时输出就一段段送出来。`kubectl exec -it POD -- sh` 打开一个真正的终端和 POSIX 风格的 shell（函数、循环、通配符、here-doc、`$( )`、同时跑的管道、作业控制）：行编辑、历史、Tab 补全、窗口大小、Ctrl-C 都有。程序用 `stdin@` 读一行、`key@` 读一个按键，用 `tty!` 切原始模式，用 `tty@` 读窗口大小。`attach -i`、`logs -f` 也是实时的。 |
| 🌍 **多集群联邦** | `akd --federation` 用 PropagationPolicy 和 OverridePolicy 把普通资源分发到多个成员集群（副本划分、按 region 分布、故障转移和恢复后搬回），多集群服务 API 让 Agent 按 `clusterset.local` 名字经双向 TLS 网关 `call` 别的集群里的 Service。 |
| 🤖 **模型这一侧的 Agent harness** | `akd` 自己连 Anthropic Messages API 和 OpenAI 兼容的接口（流式、重试、限速、token 和费用记账、预算），按命名空间用 ConfigMap 和 Secret 配置。`chat` 记住对话，`agent` 让模型驱动：它的工具调用（内置工具、Pod 导出的词、MCP 服务器）回到 Pod 所在的节点上执行，照样受 Pod 的 caps、Hook 和 NetworkPolicy 约束。会话、每个 Pod 的执行记录、用量和预算放在复制的控制面状态里，重启和主副本切换后都还在，被打断的 Agent 循环接着做、不重复有副作用的调用。还有 Prometheus 的 `/metrics` 和评测工具。 |
| 🔐 **需要时就有安全** | rustls 的 HTTPS、令牌和客户端证书认证、ServiceAccount JWT、CSR 签发、节点引导令牌、RBAC。 |
| 🗄️ **etcd 风格的存储** | `akv` 说 etcd v3 的 gRPC（官方的 `etcdctl` 和 Go 的 clientv3 能直接用）和 JSON 网关，回答和 etcd 一样；底下的 Raft 照 etcd 的做法：流水线、攒批、PreVote、ReadIndex、成员变更。同一台机器上用 etcd 自己的压测工具测，是 etcd 3.6.4 的 1.3 到 2.5 倍。 |
| 🧪 **拿真家伙测** | CI 里官方 `kubectl` 跑 364 项检查，冒烟测试在 QEMU 内核节点上跑 149 项，嵌套虚拟化在真实 KVM 的 AMD 和 Intel 上都验证过。 |

## 架构

<p align="center">
  <img src="docs/assets/architecture.svg" alt="agent-kernel 架构：客户端、akd 控制面、内核节点、模拟节点和 Pod 网络" width="100%"/>
</p>

一个 Pod 从 `kubectl apply` 到 Agent 跑起来：

```mermaid
sequenceDiagram
    autonumber
    participant U as kubectl / akctl
    participant A as akd API 服务器
    participant S as 调度器
    participant G as 节点网关
    participant K as ak-kernel（内置 agent）
    participant V as AgentScript 虚拟机
    participant H as AI Agent 的 Hook
    U->>A: apply Pod / Deployment（YAML）
    A->>S: 待调度的 Pod
    S->>G: 绑定到节点（过滤 + 打分）
    G->>K: RUN 任务、程序、权限、Pod IP
    K->>H: task.start
    K->>V: 编译（检查权限），按燃料运行
    V->>K: 工具调用（kv、ask、http、tcp、api……）
    K->>H: tool.call（可以拒绝）
    K->>G: 结果、输出、服务状态
    G->>A: Pod 阶段、日志、事件
    A-->>U: watch 事件、kubectl logs
```

## 整体思路

1. **内核就是节点**。下面没有 Linux，也没有容器运行时。`kernel/` 是裸机 Rust 内核，节点 agent（`crates/ak-agent`）是编进内核的 `no_std` 库。这个 agent 就是 kubelet：注册、心跳、跑 Pod、开端口、处理卷、上报状态，走的是一套很小的行协议（`crates/ak-proto`），串口或 TCP 都行。内核把所有 CPU 都启动起来，收时钟和设备中断，可以抢占：每个 Pod 一个内核线程，节点默认每个 CPU 一个任务槽，调度器把 PriorityClass 和 QoS 换算成 CPU 优先级。
2. **工作负载首先是程序**。Pod 里跑的一般是 AgentScript（`crates/ak-vm`），在沙箱解释器里编译和执行；Pod 也可以跑静态 ELF 程序，或者 OCI 镜像，镜像里的 Linux 程序跑在内核的 Linux 系统调用层上（见下面“OCI 容器镜像”）。每个工具都要 Pod 规格授予相应的权限，程序用了没授权的工具直接编译失败。燃料限制 CPU，`limits.memory` 限制内存，由虚拟机强制执行（OOMKilled，退出码 137）。
3. **AI Agent 掌舵内核**。Hook 也是 AgentScript。策略 Agent 可以禁掉 `ask`，审计 Agent 可以记下每一次 `task.exit`，编排 Agent 可以提交后续任务。Hook 在内核里、在关键路径上执行，不是 sidecar。
4. **用 Rust 重写的 Kubernetes**。`akd`（`crates/ak-controller`）一个二进制里有 API 服务器、调度器、控制器、节点网关、集群 DNS、Ingress 和 Pod 网络交换机，除了 rustls 和 ring 只用 std。它讲的 Kubernetes API（发现文档、OpenAPI v3、所有内置类型的 protobuf、和 kube-apiserver 一样列的服务端表格、重启和换主副本以后 resourceVersion 仍然有效的 watch、server-side apply、strategic merge patch）够官方 `kubectl` 原样使用。
5. **靠嵌套做隔离**。内核本身就是 hypervisor，所以 `runtimeClassName: l2` 的 Pod 跑在 L2 guest 里：内核写时复制 fork 出来的一份，内存独立。工具调用经 hypercall 回到 L1，Hook 和策略照样生效。
6. **真正的 Pod 网络**。内核节点多接一块网卡，连到 `akd` 里的二层交换机。每个节点分一个 /24，每个 Pod 有自己的 IP，同一个节点上的 Pod 可以用同一个端口。内核节点之间的流量节点直连，只有两个 Pod 不在同一个网络上时才经控制面转发。跨宿主机时，每台宿主机的交换机经 VXLAN 叠加网络连成一张二层网络；给了共用的密钥文件时叠加网络是加密并认证的（ChaCha20-Poly1305），没给时是明文。

## 快速开始

### 1. 准备

- Rust stable。`rust-toolchain.toml` 已经固定了版本，也会装上 `x86_64-unknown-none` 目标。
- `qemu-system-x86_64`。有 `/dev/kvm` 时节点用 KVM，没有就用 TCG。
- 用 kubectl 那部分需要 `openssl` 和 `kubectl`，有一个例子用到 `nc`，akv 那部分用到 `etcdctl`（每个 [etcd 发行包](https://github.com/etcd-io/etcd/releases)里都有）。

### 2. 构建

```bash
git clone https://github.com/zhengjr9/agent-kernel && cd agent-kernel
cargo build --release                    # akd、akctl、ak-node-sim
(cd kernel && cargo build --release)     # kernel/target/x86_64-unknown-none/release/ak-kernel
```

### 3. 先启动一次内核

内核跑一段内置的自检程序（一小段 AgentScript），打印 `[selftest] PASS` 后退出。这时 QEMU 的退出码是 33：内核经 `isa-debug-exit` 设备报告成功，QEMU 把它变成 `(0x10 << 1) | 1` = 33。自检失败时打印 `[selftest] FAIL`，退出码是 35。

```bash
qemu-system-x86_64 -machine q35 -cpu max -m 256M -display none -serial stdio \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel kernel/target/x86_64-unknown-none/release/ak-kernel -append "node=t selftest=1"
```

### 4. 起一个集群

```bash
# 控制面：API 在 127.0.0.1:8080，节点网关在 127.0.0.1:7000
./target/release/akd --dns 127.0.0.1:5353 --pod-net 127.0.0.1:47100 --node-ports 127.0.0.1 & AKD=$!

# 两个接在 Pod 网络上的内核节点（经串口连网关）
AK_PODNET=127.0.0.1:47100 ./scripts/run-node.sh kernel-1 &
AK_PODNET=127.0.0.1:47100 ./scripts/run-node.sh kernel-2 &

# 没有 QEMU？模拟节点在宿主进程里跑同一份 agent 代码
./target/release/ak-node-sim --name sim-a &

./target/release/akctl nodes
```

内核日志在 `target/nodes/<节点名>.log`。`scripts/run-node.sh` 还认 `AK_NET=1`（virtio-net 网卡，经 TCP 连控制面）、`AK_DISK=disk.img`（给 `hostPath` 和本地卷用的节点磁盘）和 `AK_NODE_TOKEN`（引导令牌）。

### 5. 跑第一个 Agent

```bash
./target/release/akctl run examples/hello.ak --wait
./target/release/akctl run examples/memory.ak --caps kv --wait     # 记忆存在控制面，只属于这个 Pod

# 让 AI Agent 管住内核：禁用 ask 工具，审计每一次退出
./target/release/akctl hook add tool.call examples/hooks/no-ask.ak --owner policy-agent
./target/release/akctl hook add task.exit examples/hooks/audit-exit.ak --owner audit-agent
./target/release/akctl events --follow
```

什么都不配置时 `ask` 回一个确定性的模拟答案。要接真的模型，在命名空间里放一个 `ak-model` ConfigMap（见[模型和 Agent 循环](#模型和-agent-循环)），或者启动 `akd` 时设 `AK_LLM_CMD='你的模型命令'`：问题从 stdin 进去，答案从 stdout 读出来。

### 6. Kubernetes 风格的工作负载

```bash
A=./target/release/akctl
$A apply -f examples/manifests/rolling.yaml        # 带滚动更新的 Deployment
$A apply -f examples/manifests/workloads.yaml      # DaemonSet + StatefulSet + CronJob
$A apply -f examples/manifests/l2-pod.yaml         # 跑在 L2 嵌套 guest 里的 Agent
$A apply -f examples/manifests/pod-net.yaml        # 服务型 Pod、Service、NetworkPolicy
$A apply -f examples/manifests/pod-net-clients.yaml
$A get pods
$A get endpoints
$A logs allowed-client
```

## 用官方 kubectl

kubectl 只在 HTTPS 上发令牌，所以带上证书和令牌文件重启 `akd`。新的 `akd` 用第 4 步那个的同样端口，所以先停掉旧的（第 4 步把它的 pid 记在 `$AKD` 里，要在同一个 shell 里做）。它的存储是空的（没有 `--data-dir`），第 5、6 步的工作负载就没了；节点会自己重连、重新注册。

```bash
mkdir -p target
TOKEN=admin-$(openssl rand -hex 8)
printf '%s,alice,system:masters\n' "$TOKEN" > target/tokens.csv
scripts/gen-cert.sh target/tls 127.0.0.1 localhost

kill $AKD && wait $AKD                   # 停掉第 4 步的 akd：新的要用同样的端口

./target/release/akd --token-file target/tokens.csv \
  --https 127.0.0.1:6443 --tls-cert target/tls/server.crt --tls-key target/tls/server.key \
  --dns 127.0.0.1:5353 --pod-net 127.0.0.1:47100 --node-ports 127.0.0.1 &

export KUBECONFIG=$PWD/target/kubeconfig
kubectl config set-cluster ak --server=https://127.0.0.1:6443 --certificate-authority=$PWD/target/tls/ca.crt
kubectl config set-credentials alice --token="$TOKEN"
kubectl config set-context ak --cluster=ak --user=alice && kubectl config use-context ak

kubectl get nodes
kubectl apply -f examples/kubectl/deployment.yaml
kubectl get pods -w
kubectl explain deployment.spec.strategy
```

开了 `--token-file` 之后 akctl 也要带令牌：`export AK_TOKEN=$TOKEN`。

尝一口网络。端口名 `tcp-*` 收原始字节，`line-*` 按行一问一答，`protocol: UDP` 回数据报：

```yaml
# echo.yaml
apiVersion: v1
kind: Pod
metadata: {name: echo, labels: {app: echo}}
spec:
  containers: [{name: agent, ports: [{name: tcp-echo, containerPort: 7000}]}]
  program: |
    "echo:" "REQUEST" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: echo}
spec:
  type: NodePort
  selector: {app: echo}
  ports: [{port: 7, targetPort: 7000, nodePort: 30007}]
```

```bash
kubectl apply -f echo.yaml
kubectl wait --for=condition=Ready pod/echo
printf 'hello' | nc -N 127.0.0.1 30007        # echo:hello
kubectl port-forward pod/echo 17000:7000 &     # 原始 TCP 也能走 port-forward
```

进任何一个跑着的 Pod 开终端。方向键、历史、Tab 都能用，不是内置命令的一行当作 AgentScript 在 Pod 的节点上跑：

```console
$ kubectl exec -it echo -- sh
agent-kernel shell on pod default/echo (node sim-a). Type help for commands.
echo:/$ node emit
sim-a
echo:/$ tty@ emit
120x40
echo:/$ export WHO=agents; "WHO" env@ emit | grep -c agents && echo found
1
found
echo:/$ sleep 5 &
[1] 1005
echo:/$ jobs
[1]+  Running                 sleep 5 &
echo:/$ exit
There are running jobs.
echo:/$ exit
```

## akv：etcd 风格的存储

`crates/ak-kv` 是照 etcd 的做法写的复制键值存储，只用 std。Raft 照 go.etcd.io/raft 的结构：流水线复制（最多 256 条 AppendEntries 在路上）、提案攒批（一批一次 fsync）、主副本和跟随者并行写盘、PreVote、CheckQuorum、ReadIndex 读、一次一个的成员变更（带 learner）、换主、快照。日志里记的是操作（put、delete、txn、compact、lease），应用到 MVCC 状态机上：修订号、历史版本、压缩、事务、租约、watch。

客户端用 etcd v3 的 gRPC 或 JSON 网关，两个都在客户端端口上。gRPC 这边从头写、只用 std：明文的 HTTP/2（h2c，`etcdctl` 用 `http://` 地址时就是这样）、HPACK、流量控制、手写的 protobuf（KV、Watch、Lease、Cluster、Maintenance 这几个服务），错误码和文字和 etcd 一样。官方的 `etcdctl` 能用：put、get（前缀、修订号、排序、limit）、del、`txn -i`、watch（历史、prev-kv、被压缩的修订号）、租约和 keep-alive、member add/remove/promote、endpoint status/health/hashkv、move-leader、compaction、defrag、snapshot save。对全新的 etcd 3.6.4 集群和全新的 akv 集群跑同样的 52 条 etcdctl 命令，遮掉编号和耗时以后输出一样（`scripts/akv-etcdctl.py`）；同样的 46 个 JSON 网关请求回答逐字节一样（`scripts/akv-compat.py`）；两个都在 CI 里跑。

还有：客户端和副本之间的 TLS 和客户端证书（rustls）、etcd 的认证和 RBAC（`etcdctl user`、`role`、`auth`，simple token，客户端证书的 CN 当用户名）、gRPC 的 gzip、watch 的分片、`member update`、learner 追上了才能提升（还有 `--auto-promote-learners`）、按时间的自动压缩、etcd 的 HashKV 算法、租约检查点，`snapshot save` 存成 etcd 的 bbolt 格式：`etcdutl snapshot restore` 能用 akv 的快照建 etcd 的数据目录，`akv --restore-snapshot` 能从 etcd 的快照恢复。大的快照分块、单独一条连接发给落后的副本。`scripts/akv-ext-test.sh` 对照 etcd 3.6.4 检查这些。

```bash
cargo build --release -p ak-kv
CL=1=http://127.0.0.1:12380,2=http://127.0.0.1:22380,3=http://127.0.0.1:32380
for i in 1 2 3; do
  target/release/akv --name $i --data-dir /tmp/akv$i --initial-cluster $CL \
    --listen-client-urls http://127.0.0.1:${i}2379 --listen-peer-urls http://127.0.0.1:${i}2380 &
done
etcdctl --endpoints=127.0.0.1:12379,127.0.0.1:22379,127.0.0.1:32379 put foo bar
etcdctl --endpoints=127.0.0.1:32379 get foo
curl -s 127.0.0.1:22379/v3/kv/range -XPOST -d '{"key":"Zm9v"}'
```

在一台 4 个 vCPU 的虚拟机上测的：两边都是 3 个副本、开着 fsync，同一时间只跑一个集群（`scripts/akv-bench.sh`）。两边都用 etcd 自己的 `benchmark` 工具走 gRPC；最后一列是 akv 的 JSON 网关，用轻得多的 `akv-bench` 客户端打的：

| 场景 | akv 每秒（gRPC） | etcd 每秒（gRPC） | akv / etcd | akv 每秒（JSON，akv-bench） |
|---|---:|---:|---:|---:|
| 写，1 个客户端 | 1,472 | 1,052 | 1.4× | 1,923 |
| 写，100 个客户端 | 20,525 | 10,069 | 2.0× | 32,727 |
| 写，1000 个客户端 | 43,260 | 17,424 | 2.5× | 38,003 |
| 比较后写的事务，100 个客户端 | 18,259 | 9,594 | 1.9× | 26,872 |
| 线性一致读，1 个客户端 | 2,755 | 1,664 | 1.7× | 3,679 |
| 线性一致读，100 个客户端 | 28,491 | 21,712 | 1.3× | 78,772 |
| 线性一致读，1000 个客户端 | 76,329 | 40,169 | 1.9× | 58,417 |
| 本地读，100 个客户端 | 44,179 | 30,964 | 1.4× | 145,565 |

两边用同一个客户端时是 etcd 的 1.3 到 2.5 倍，不是 100 倍：每个副本照样要 fsync、要等一次网络往返，这一点和 etcd 一样。100 个客户端以内 akv 的 gRPC 比它的 JSON 网关慢：Go 写的 benchmark 客户端自己每个请求就要几十微秒的 CPU，在 4 核的机器上和三个副本抢；gRPC 每个请求在 akv 这边也比 HTTP/1.1 多做一些事（HTTP/2 的帧、HPACK，客户端几乎每收到一个回答就发一个 PING，要多写一次确认）。还没有 TLS 和认证；`etcdctl snapshot save` 存下来的是 akv 自己的格式，不是 boltdb 文件。细节在 docs/DESIGN.md 第 6.5 节。

## AgentScript 速览

```forth
: sq dup * ;                         \ 定义一个词
10 0 do i sq . loop                  \ 0 1 4 9 ... 81
"hello from " node cat emit          \ node 是当前节点名
1.5 2 * .                            \ 浮点：3.0
[ 3 1 2 ] sort >json emit            \ 列表和 JSON：[1,2,3]
{ "name" "ada" } "age" 36 put        \ 映射是值，put 返回新的映射
[ 1 2 3 ] for dup * . next           \ 遍历列表（或映射的键和值）
"a,b,c" "," split "-" join emit      \ 字符串：split join find replace slice upper trim ...
"id=42" "id=(\\d+)" match 1 get     \ 正则的分组："42"
10 -> n  n n * .                     \ 命名值（在词里是局部的）
try "q" ask emit catch error-msg emit end   \ 工具调用失败是一个能接住的错误值
"runs" kv@                           \ 这个 Pod 的记忆，存在控制面   （caps: kv）
"@team/plan" kv@                     \ 命名空间里共享的作用域（spec.agent.memory）
"chat" "user" "hi" hist+  "chat" 10 hist@   \ 对话历史
"what next?" ask emit                \ 问控制面的模型                 （caps: ask）
"c" "hi, I am Ada" chat drop "c" "who am I?" chat emit   \ akd 记着的多轮对话（caps: ask）
"tidy up the kv store" agent emit    \ 模型驱动，调用 Pod 提供的工具（caps: ask）
"TOKEN" env@                         \ 环境变量、ConfigMap、Secret
"GET" "/api/v1/namespaces/default/pods" "" api   \ 以 Pod 的 ServiceAccount 身份调集群 API（caps: api）
"GET" "http://greeter/hello" "" http emit        \ 经集群 DNS 按 Service 名字发 HTTP（caps: http）
"redis:6379" "PING" tcp emit                     \ 原始 TCP：发出、关掉写方向、读到结尾（caps: tcp）
"dns-svc:53" "query" udp emit                    \ 发一个 UDP 数据报，收回第一个回答（caps: udp）
"/data/a.txt" "hi" file!                         \ 写挂载的卷
```

每个程序前面都载入一小段标准库（`nip tuck -rot 2dup neg abs min max sum first last assert error-msg ...`）。字符串默认最长 64 KiB（`spec.agent.maxString` 能调到 1 MiB）。Hook 用 `event` 读到整个事件，留下 `0` 拒绝，留下 `"approval: 理由"` 交给人批准：

```yaml
spec:
  agent:
    checkpoint: true                 # 换了节点从最后一次工具调用接着跑
    budgets: {ask: 3, "*": 100}      # ask 最多 3 次，工具调用一共最多 100 次
    approval: [http]                 # 每次 http 调用都等：akctl approval approve ID
    memory: {scope: team}            # 和这个命名空间里 team 的 Pod 共享记忆
```

```bash
akctl approval ls                    # 等批准的工具调用（kubectl get --raw /approvals 也行）
akctl approval approve 3 --note ok   # 或者 deny；决定和决定的人记进审计记录
akctl audit                          # Hook 的拒绝、批准、预算、Hook 的注册
akctl memory ls                      # 记忆的作用域；memory get / history / rm
akctl -n team-a hook add tool.call policy.ak --sign ci:SECRET   # 带命名空间、签了名的 Hook
```

## 模型和 Agent 循环

模型由 `akd` 去连，内核从不直接连：Pod 的 `ask`、`chat`、`agent` 经节点链路到控制面，密钥留在控制面。在命名空间里放一个 `ak-model` ConfigMap（`ak-system/ak-model` 是集群默认），密钥放在 Secret 里：

```yaml
apiVersion: v1
kind: ConfigMap
metadata: {name: ak-model}
data:
  provider: anthropic                 # anthropic | openai（任何兼容的服务）| cmd | mock
  model: claude-sonnet-4-5
  apiKeySecret: model-key/apiKey      # 同一个命名空间里的 Secret 名/键
  maxTokens: "1024"
  stream: "true"                      # SSE；文本实时写进 Pod 的输出
  retries: "3"                        # 429、5xx 和超时，指数退避，认 Retry-After
  rateLimitPerMinute: "30"
  priceInputPerMTok: "3"              # 每百万 token 的美元价，用来算费用
  priceOutputPerMTok: "15"
  budgetUSD: "5"                      # 每个命名空间；podBudgetUSD / podBudgetTokens 是每个 Pod
  budgets: "namespace/daily/usd=2, model/monthly/tokens=5000000, pod/rolling-24h/calls=200"   # 范围/窗口/单位=上限：total、daily、monthly、rolling-Nh/Nd、billing
  billingCycleDay: "15"               # billing 窗口从每月这一天（UTC）开始
  tokensPerMinute: "40000"            # 每个命名空间每分钟估算的 token 数，和 rateLimitPerMinute 一起管
  contextTokens: "16000"
  contextStrategy: summarize          # 丢掉最早的几轮，或者总结它们
  tools: kv,file,notify               # 模型可以调用的内置工具
```

Pod 用注解决定模型能用什么（注解只能把上限往小改，不能改地址和密钥）：

```yaml
metadata:
  annotations:
    model.ak.dev/words: "triple(n:int): multiplies n by three"   # 导出给模型的 AgentScript 词
    model.ak.dev/mcp: "docs=http://mcp.internal:8080/mcp"    # MCP 服务器（Streamable HTTP）
spec:
  caps: [ask, kv, http]
  program: |
    : triple ( n -- 3n ) num 3 * ;
    "Store 14 under key n, triple it and report the result." agent emit
```

`agent` 把工具作为 function 定义发给模型，一直循环到模型给出答案、到了 `maxSteps` 或者预算用完。每个工具调用都回到 Pod 所在的节点（`TOOLCALL`），节点上的 agent 再按 Pod 的 caps 检查一遍，走和程序自己调用一样的路径，所以 `tool.call` Hook、NetworkPolicy 和卷的挂载照常生效；MCP 服务器上的工具在节点上授权、由 `akd` 去调。模型一轮要几个调用时，互相独立的同时做（节点上每个调用一个线程），碰同一个键、路径或 URL 的按模型给的顺序；结果总是按模型给的顺序送回去。AgentScript 新加的 `par` 也这样并发地跑一串匿名词，每次调用照样过预算、Hook、人工批准和幂等键。每一步都记进 Pod 的执行记录：

```bash
akctl transcript agent-loop          # 模型调用、工具调用、token、费用、耗时，每次运行一个追踪编号
akctl usage                          # 每个命名空间、Pod 和模型的调用次数、token 和费用：累计、当天、当月
akctl budgets                        # 每条预算：用了多少、还剩多少、什么时候重置、EXHAUSTED
akctl sessions                       # chat 会话；session <pod> [会话] 看一段，session rm 删掉
akctl agentruns                      # 进行中的 ask / chat / agent 请求，循环到了第几步
curl -s 127.0.0.1:8080/metrics       # Prometheus：请求、错误、重试、token、费用、耗时、工具调用
akctl eval examples/evals/agent.eval # 跑一组 Agent 任务并打分（模拟模型也能跑）
```

会话、执行记录（有 `transcriptMaxSteps` / `transcriptRetentionSeconds` 的上限）、用量账本、预算和限速窗口都是控制面状态的一部分：`--data-dir` 时落盘、高可用时复制，用完的预算在重启和切换主副本以后还是用完的。`akd` 重启或切换主副本时正在跑的 Agent 循环，在节点重发请求以后从最后做完的一步接着做；有副作用的工具调用先提交再发出，绝不做两遍，结果丢了的那次让循环以 `outcome unknown` 的错误结束，程序可以用 `try` 接住。token 数按模型家族估算（cl100k、o200k、Claude、Llama、Qwen、Gemma、DeepSeek……），上下文窗口按模型的上下文长度表定；MCP 服务器还可以用老的 HTTP+SSE 传输，或者是在 `ak-system` 里登记的 stdio 命令，服务器的通知、资源、提示词和 sampling 请求都有处理；`tools: model, terminal, agents` 时模型能另问模型、跑嵌套的 Agent、用终端、找别的 Agent；`akctl eval` 可以让模型打分（LLM-as-judge）、跑几次做统计。Pod 用 `agent.ak.dev/skills` 声明会什么，用 `agents` 互相发现，经每个命名空间一条的消息总线说话（`pub`、`sub`、`recv`、`request`、`reply`、工作队列），用 `handoff` 交出任务，`delegate` 起一个从父 Pod 的预算里分出预算的子 Agent。每一步模型调用都记成一条决策，`akctl replay` 用同样的历史再问一次模型，看换一个模型或提示词会在哪一步做出不同的决定。人工批准可以有几级、几个人，带签名的 webhook 通知和 `kubectl get approvals` 资源；`ak-tools` ConfigMap 设跨 Pod、按时间窗的工具配额。限制：预算不和提供方的账单对账；每次模型调用和有副作用的工具调用都要等一次写盘或提交；token 数是估算的；节点上的工具调用一个一个地跑；回放用的是记录下来的工具结果。
```bash
akctl agents --skill summarize                 # 声明了这个技能（agent.ak.dev/skills）、在跑的 Agent
akctl bus publish news "hello"                 # 命名空间的消息总线；akctl bus [主题] 读
akctl replay agent-loop --config other-model   # 用另一份模型配置回放记录下来的决策，不执行工具
akctl toolquotas                               # 跨 Pod、按时间窗的工具配额（ak-tools ConfigMap）
kubectl get approvals                          # 几级的人工批准；kubectl patch approval approval-5 做决定
```完整的清单见 docs/DESIGN.md 的“模型与 Agent harness”。`examples/manifests/model-config.yaml` 和 `examples/manifests/agent-loop.yaml` 可以直接 apply。

## 跨宿主机的 Pod

要跨宿主机，在每台宿主机上跑一个交换机（控制面所在的机器用 `akd --pod-net`，别的机器用 `ak-podnet`），把别的宿主机写成对等宿主机。给它们同一个密钥文件，宿主机之间的流量就是加密并认证的；不写 `--pod-net-key` / `--key` 时叠加网络是明文 VXLAN，只按对等宿主机的地址过滤：

```bash
head -c 32 /dev/urandom | base64 > podnet.key     # 同一个文件拷到每台宿主机
# 宿主机 A（10.0.0.1，控制面）
./target/release/akd --pod-net 127.0.0.1:47100 --pod-net-overlay 0.0.0.0:4789 --pod-net-peer 10.0.0.2:4789 --pod-net-key podnet.key &
# 宿主机 B（10.0.0.2）
./target/release/ak-podnet --listen 127.0.0.1:47100 --overlay 0.0.0.0:4789 --peer 10.0.0.1:4789 --key podnet.key &
```

密钥文件每 2 秒重新读一次，可以一行一个写两把：用第一把发，两把都收，所以换密钥分三步做、不用重启（见 docs/DESIGN.md 的“覆盖网络的加密和认证”）。密钥是全集群共用的：没有每台宿主机自己的身份，也没有前向保密。`scripts/podnet-crypto-test.sh` 和 `scripts/smoke.sh` 在一台机器上跑这种部署。

## Pod 的网络命名空间、IPv6 和 LoadBalancer

内核节点上每个 Pod 跑的时候有自己的网络命名空间：自己的接口（MAC、IPv4 和 IPv6 地址、邻居表）、端口空间和 socket 表，经网桥接到节点的 Pod 网卡上。Pod 在 Pod 网络上发起的连接用 Pod 自己的地址作源地址，所以对方的 `REQUEST_PEER` 和 NetworkPolicy 的 `ipBlock` 看到的是这个 Pod，不是节点。同一个节点上两个 Pod 都能监听 8080，`127.0.0.1` / `::1` 只到 Pod 自己。发往 Pod 网络以外的流量还是用节点的地址发出。模拟节点是简化的模型：发起连接时 bind Pod 自己的地址，但端口和回环和宿主机共用。

Pod 网络是双栈的：节点 *k* 还有 `fd00:10:244:k::/64`，Pod `10.244.k.h` 还有 `fd00:10:244:k::h`。Service 支持 `ipFamilyPolicy`、`ipFamilies` 和 `clusterIPs`（IPv6 的 ClusterIP 从 `fd00:10:96::/112` 里分），集群 DNS 回答 AAAA 和 `ip6.arpa`，每个地址族一个 EndpointSlice，`http`、`tcp`、`udp` 和 `ping` 工具（caps `ping`）经覆盖网络走 IPv6。

`type: LoadBalancer` 由 akd 自带的、类似 MetalLB 的控制器处理：从 `--lb-pool` 和 ConfigMap `kube-system/akd-loadbalancer` 里分地址，认 `loadBalancerIP` 和 `loadBalancerClass`，写 `status.loadBalancer.ingress`，池用完时 Service 是 `<pending>`，Service 删掉时释放地址。akd 在分到的每个地址上监听，把 TCP 和 UDP 转给端点。`externalTrafficPolicy: Local` 时 Pod 能看到客户端的地址，只用从 akd 这台机器接上来的节点上的端点。`Cluster`（默认）时客户端地址看不到：

```bash
./target/release/akd --lb-pool 127.13.0.10-127.13.0.20 &   # 127/8 都在回环上：不要 root
cat <<'YAML' | akctl apply -f -
apiVersion: v1
kind: Service
metadata: {name: web}
spec:
  type: LoadBalancer
  ipFamilyPolicy: PreferDualStack
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080}]
YAML
akctl get svc web                    # EXTERNAL-IP 127.13.0.10；clusterIPs 里有一个 IPv4 和一个 IPv6 地址
curl http://127.13.0.10/
```

akd 从不改宿主机的网络配置。真实部署时把池里的地址加到 akd 所在机器的网卡上，或者开 `ip_nonlocal_bind` 再把这些地址路由到这台机器。没有 ARP 或 BGP 宣告。`scripts/netns-test.sh` 在两个 QEMU 内核节点上跑全部这些；局限见 docs/DESIGN.md 的“每个 Pod 一个网络命名空间”“IPv6（双栈）”和“LoadBalancer”。

## 多集群联邦

`akd --federation NAME` 把 akd 变成联邦控制面，照 Karmada 和 Kubernetes 的多集群服务 API（KEP-1645）来做。它保留 akd 的 API、RBAC、watch 和持久化，但不接节点、不跑工作负载控制器：普通的资源连同一条 `PropagationPolicy` 提交到这里，联邦在成员集群里建、改、删这些对象，把状态汇总回来，某个集群坏了就把它的副本挪走。

```bash
# 三个普通的 akd 集群（各带一个联邦网关）和一个联邦控制面
for i in 1 2 3; do
  ./target/release/akd --api 127.0.0.1:19${i}80 --nodes 127.0.0.1:19${i}70 --dns 127.0.0.1:19${i}53 \
    --fed-gateway 127.0.0.1:19${i}43 --pod-index-base ${i}0 --data-dir /tmp/member$i &
  ./target/release/ak-node-sim --name m$i-a --server 127.0.0.1:19${i}70 &
done
./target/release/akd --federation fed --api 127.0.0.1:19080 --data-dir /tmp/fed &
sleep 1
export AK_SERVER=127.0.0.1:19080
./target/release/akctl fed join m1 --cluster-server http://127.0.0.1:19180 --gateway 127.0.0.1:19143 --labels region=ap
./target/release/akctl fed join m2 --cluster-server http://127.0.0.1:19280 --gateway 127.0.0.1:19243 --labels region=ap
./target/release/akctl fed join m3 --cluster-server http://127.0.0.1:19380 --gateway 127.0.0.1:19343 --labels region=eu
./target/release/akctl fed clusters
```

```yaml
# web-fed.yaml：8 个副本按 4/2/2 分，eu 集群里换一句问候，集群坏了 30 秒后副本挪走
apiVersion: apps/v1
kind: Deployment
metadata: {name: web}
spec:
  replicas: 8
  template:
    metadata: {labels: {app: web}}
    spec:
      env: [{name: GREETING, value: hello}]
      containers: [{name: agent, ports: [{containerPort: 8080}]}]
      program: '"GREETING" env@ emit " from " emit node emit'
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: web}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, name: web}]
  placement:
    replicaScheduling:
      replicaSchedulingType: Divided
      weightPreference:
        staticWeightList:
        - {targetCluster: {clusterNames: [m1]}, weight: 2}
        - {targetCluster: {clusterNames: [m2, m3]}, weight: 1}
  failover: {tolerationSeconds: 30, purgeMode: Graciously, recovery: Return}
---
apiVersion: fed.ak.agent/v1alpha1
kind: OverridePolicy
metadata: {name: web-eu}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, name: web}]
  overrideRules:
  - targetCluster: {labelSelector: {matchLabels: {region: eu}}}
    overriders:
      envOverrider: [{operator: replace, value: [{name: GREETING, value: hallo}]}]
```

```bash
./target/release/akctl apply -f web-fed.yaml && sleep 3
./target/release/akctl fed bindings          # web-deployment  m1:4,m2:2,m3:2  8/8
./target/release/akctl get deployments       # 联邦里的 Deployment 显示全局的 READY 数
```

从一个成员导出的 Service，在别的成员里可以按 `clusterset.local` 名字访问。Pod 网络还是每个集群自己的：调用方的 akd 把请求经双向 TLS 送到导出集群的联邦网关，网关证书是每个成员加入时联邦 CA 签发的。

```bash
printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: greeter}\n' \
  | ./target/release/akctl --server 127.0.0.1:19180 apply -f -     # 从 m1 导出 greeter
# m3 里：“greeter.default.svc.clusterset.local” "hi" call emit   解析成 ServiceImport 的 IP，在 m1 里执行
```

覆盖了：带健康和容量的集群注册、内置资源、自定义资源、RBAC、NetworkPolicy 和 AI Agent Hook 的分发，按名字、标签和 region/zone 分布选集群，副本复制或划分（静态权重、可用容量、聚合），按集群覆盖（程序、镜像、env、标签、JSON Pointer），状态汇总，冲突处理，带优雅驱逐的故障转移（恢复后搬回来或者不搬），ServiceExport/ServiceImport 和集群 DNS，跨集群的 `call` 和 `http`，对其他集群来的调用方做 NetworkPolicy 检查，干净的退出；后来又补上了：联邦控制面的高可用（控制器只在主副本上跑），所有字段的漂移纠正，Job 和 CronJob 按 parallelism 和 completions 划分，ClusterOverridePolicy 和 ClusterResourceBinding，按选择器的精确程度选策略，`propagateDeps`，按权重、拓扑或延迟选端点集群，指定集群的名字，每个集群一个地址的无头服务导入、`<pod>.<cluster>.<svc>.<ns>.svc.clusterset.local` 名字和 SRV 记录，调用方的出站 NetworkPolicy 管跨集群调用，网关私钥在每个成员里生成、联邦只签 CSR，有效期过了 2/3 自动轮换，可以吊销（`akctl fed revoke`，退出时也吊销），跨集群的一问一答的 TCP 和 UDP，拉模式的成员（成员从里面往外经隧道连联邦，联邦不需要它的地址和令牌）。信任粒度是集群：一个成员的网关为它自己 Pod 的身份担保。集群之间没有 Pod 直连的网络，流量都经网关。API、数据路径、故障转移规则和完整的缺失清单见 docs/DESIGN.md 6.6 节。`scripts/multicluster-test.sh` 在一台机器上跑一个联邦和三个成员集群。
## 内核：内存、用户程序、磁盘、设备

内核管理虚拟机的全部内存：PVH 内存表上的帧分配器、自己的四级页表（内核各段 W^X、每个栈下面有保护页、第 0 页不映射）、从帧分配器扩展的堆。地址布局和内存大小无关：物理内存用 1 GiB 页直接映射，最多到四级页表的上限 128 TiB，内核栈在高半区自己的区间里，多大的内存都有保护页（`scripts/bigmem-test.sh` 起 600 GiB 和 2 TiB 的虚拟机，内存由 QEMU 按需分配）。它把静态 ELF 程序作为 ring 3 进程运行（每个进程有自己的地址空间），整个低半区归用户程序（从 64 KiB 起，链接在 0x400000 的程序也装得下）：内核经高半区的别名访问，每次进出内核都和 Linux 的 KPTI 一样换 CR3（KASLR 每次开机把这份别名和内核栈区放到高半区随机的位置，`nokaslr` 关掉），节点磁盘用带日志、目录和权限的文件系统，开机时找出 virtio-rng、virtio-vsock 和 ACPI。进出内核的边界按 Linux 的做法加固：NMI、机器检查、调试陷阱和双重错误在各自的 IST 栈上跑，读 `MSR_GS_BASE` 决定要不要 `swapgs`（打在 SYSCALL 和它的 `swapgs` 之间、或 `swapgs` 和 `iretq` 之间的也能拿到对的每 CPU 数据），嵌套的 NMI 合并成外层再跑一遍，回用户态的 `iretq` 出错时按用户态的异常处理，内核栈溢出变成带崩溃记录的双重错误，而不是三重错误。

Pod 可以不写 AgentScript，而是跑一个 ELF 程序：

```yaml
apiVersion: v1
kind: Pod
metadata: {name: hello-elf}
spec:
  binary: /bin/hello                # Pod 某个卷里的路径
  args: ["exit=7"]
  securityContext: {runAsUser: 1000}
  volumes: [{name: bin, hostPath: {path: /opt/bin}}]
  volumeMounts: [{name: bin, mountPath: /bin, readOnly: true}]
```

- 程序用 `kernel/user` 里的 `no_std` 运行库编（`cd kernel/user && cargo build --release`，产出静态 PIE）。节点开机前用 `./target/release/akfs put node.img /opt/bin/hello kernel/user/target/x86_64-unknown-none/release/hello --mode 755` 放进节点磁盘镜像，或者 base64 编码后放进 ConfigMap。
- 程序的输出就是 Pod 的日志，退出码就是容器的 `exitCode`。碰内核内存、解引用空指针、执行特权指令的进程被杀（退出码 139），节点照常运行。CPU 时间（fuel：1 = 10 微秒）和 `limits.memory` 都会强制执行；和内核线程一样被 100 Hz 的 APIC 时钟中断抢占，死循环也停得下来。
- 系统调用：write（日志）、read（`attach -i` 送来的标准输入）、sleep、yield、扩大内存、时间、随机数、hostPath 和 local 卷上的文件操作（按 `runAsUser` 检查权限），以及 `tool`：调 agent 的工具，权限检查和 AgentScript 一样。
- 一个 Pod 里可以有几个进程和线程：写时复制的 `fork`、`exec`、`wait`，线程各有自己的 `PT_TLS` 块和 FS 基址，`futex_wait` / `futex_wake`，信号（处理函数、掩码、`kill`、和 Linux 一样的默认动作，SIGSEGV 的处理函数拿得到出错地址），管道，带偏移的文件描述符（`open`、`lseek`、`dup2`、`fstat`、`fsync`、`O_APPEND`、`O_CLOEXEC`）。`clock_gettime` 在 vDSO 里算，线程之间按 nice 值分 Pod 的 CPU 时间。Pod 的第一个进程相当于 1 号进程：孤儿过继给它，它结束时 Pod 结束。
- 节点磁盘用 akfs v2：目录、属主/组/权限位、硬链接、符号链接、原子的改名、socket 文件、元数据日志、数据写时复制、带预读的回写页缓存（fsync、sync、卸载、关机时和脏了 5 秒后写回，每个文件一个带日志的事务）和 relatime 的访问时间，所以写到一半杀掉 QEMU，磁盘也是一致的，fsync 过的都在。Linux 程序在上面有 POSIX 记录锁、OFD 锁和 `flock`，共用同一个 hostPath 的几个 Pod 互相看得到。老的 akfs v1 磁盘第一次挂载时自动迁移。宿主机上用 `akfs mkfs|put|get|ls|fsck|crash` 操作镜像。
- 开机找到的设备是节点标签（`ak.agent/dev.virtio-rng`、`ak.agent/dev.acpi` ……），还有 `ak.agent/feat.usermode`。`akctl node poweroff 节点`（或 `reboot`）经 ACPI 关掉虚拟机。`run-node.sh` 设 `AK_LINK=vsock` 时控制面链路走 virtio-vsock（宿主机上跑 `scripts/vsock-bridge.py`），`AK_MEM` 设虚拟机内存。
- 内核 panic 或出异常时打印寄存器和调用栈（带函数名：`run-node.sh` 把内核的符号表当作 initrd 交给内核），把崩溃记录写进节点磁盘，下次开机作为节点事件报告（`akctl node crash 节点` 查看）。

局限：一个 Pod 的所有进程和线程在这个 Pod 的一个内核线程里轮流跑（M:1），不会同时在两个 CPU 上跑；没有作业控制、`mmap`、`poll` 和 socket，系统调用编号是内核自己的（不兼容 Linux；OCI 镜像的容器用的是 Linux 的系统调用编号，见下一节）；Pod 的线程在节点 agent 的大锁外执行，和别的线程一样被抢占；KASLR 只挪高半区的别名和内核栈，内核映像本身不重定位；没有 `/dev/vhost-vsock` 的机器上 vsock 链路没跑过；机器检查按 CPU 各自处理（没有跨 CPU 的会合，没有坏页隔离），x2APIC 的路径和 Intel 上 `iretq` 在 ring 0 出错只在 CI 的 KVM 机器上测得到（QEMU TCG 两样都没有）。详见 docs/DESIGN.md 的“内存管理”“用户态进程和系统调用”“进出内核的边界”“设备”“文件系统”“崩溃处理”。

## OCI 容器镜像

Pod 写普通的 `containers: [{image, command, args, env, workingDir}]`（不写 `program`、`binary`）时，内核节点运行这个镜像里的程序：

```yaml
apiVersion: v1
kind: Pod
metadata: {name: hello-image}
spec:
  restartPolicy: Never
  imagePullSecrets: [{name: regcred}]       # kubectl create secret docker-registry regcred …
  containers:
  - name: app
    image: 127.0.0.1:5000/tools/hello:1.0
    args: ["from-a-pod"]
    env: [{name: GREETING, value: hi}]
```

- 镜像由 `akd` 拉（它有 HTTPS 出站，内核里没有 TLS）：Docker Registry v2 / OCI distribution，镜像索引或 manifest list 里挑 linux/amd64，再取清单、配置和各层（gzip 或者不压缩的 tar）。Bearer 令牌和 Basic 认证用 `imagePullSecrets`（`kubernetes.io/dockerconfigjson`）里的凭据。每个 blob 都校验 sha256，按摘要缓存在 `--image-cache`（默认 `--data-dir`/images）。各层按顺序叠好（处理 whiteout 和 opaque 目录），写成一个根文件系统归档。`localhost`、`127.*` 和 `--insecure-registry` 列出的仓库走明文 HTTP。
- `imagePullPolicy`（Always、IfNotPresent、Never）的默认值和 Kubernetes 一样。拉取失败时是 `ErrImagePull`，然后 `ImagePullBackOff`（5 秒起翻倍，最多 2 分钟），有 `Pulling`、`Pulled`、`Failed`、`BackOff` 事件。`containerStatuses[].imageID` 是解析出来的 `名字@sha256:…`。
- 节点经控制面链路分块取归档，校验 sha256，缓存在内存里（96 MiB），每个 Pod 解成一份内存里的根文件系统；Pod 的卷挂在上面：hostPath、local 在节点磁盘上，ConfigMap、Secret、PVC、emptyDir 经控制面。
- 程序在一个大约 170 个调用的 Linux x86_64 系统调用层上跑。静态和动态链接的程序都能装，PIE 或者链接在传统的 0x400000 上都行：有 `PT_INTERP` 时装上镜像自己的 `ld.so`，由它用 `mmap`（`MAP_PRIVATE`、`MAP_FIXED`）和 `mprotect` 把 `libc.so.6` 这些库装进来。有文件和目录、管道、`poll`/`select`/`epoll`、`/proc`（`self/exe`、`self/maps`、`cpuinfo`、`meminfo` 等）、`/dev/null`、`/dev/zero`、`/dev/urandom`，以及和 kubelet 一样管的 `/etc/hostname`、`/etc/hosts`。Entrypoint、Cmd、Env、WorkingDir 按 Kubernetes 的规则被 Pod 盖过。标准输出和标准错误是 Pod 日志（跑着的时候就看得到），退出码是 `exitCode`，`restartPolicy`（默认 Always、OnFailure、Never）按 CrashLoopBackOff 重启容器，有 `restartCount` 和 `lastState`。
- 线程和进程在节点的几个 CPU 上并行：每个 Linux 线程是一个内核线程。`clone` 带 `CLONE_THREAD`/`CLONE_VM`/`CLONE_SETTLS`/`CLONE_CHILD_CLEARTID` 就是 pthread 和 Rust 的 `std::thread`（每个线程有自己的 FS 基址和浮点状态），`futex` 的等待和唤醒带超时，`fork`、`vfork`、`execve`、`wait4` 和管道的各段同时跑。`exit` 结束一个线程，`exit_group` 结束整个进程。
- 信号和 Linux 一样：`rt_sigaction` 带 `sa_restorer`、Linux 的信号帧、`rt_sigreturn`、屏蔽字、`kill`/`tgkill`、`sigaltstack`、`SA_RESTART`、SIGCHLD、SIGPIPE、定时器，CPU 异常是 SIGSEGV/SIGILL/SIGFPE。被信号结束的进程退出码是 128+n。删掉 Pod 时给 1 号进程发 SIGTERM，过了 `terminationGracePeriodSeconds`（默认 30 秒）再 SIGKILL；1 号进程和容器的 init 一样，没装处理函数的信号对它不起作用。
- socket：在 Pod 自己的网络命名空间里的 AF_INET、AF_INET6 的 TCP 和 UDP，有 `bind`、`listen`、`accept4`、非阻塞的 `connect`、`send`/`recv`、`sendmsg`/`recvmsg`、`sendmmsg` 和 socket 选项。`127.0.0.1`、`::1` 和 Pod 自己的地址在 Pod 里连得通（bind 到 `127.0.0.1` 的监听只有这个 Pod 自己连得到）。连 ClusterIP 时问控制面要端点，按 NetworkPolicy 检查。带 `containerPort` 的镜像 Pod 自己监听：它是 Service 的端点，Pod 网络上的 Pod 直连它，不在 Pod 网络上的 AgentScript Pod、`services/proxy` 和 `kubectl port-forward` 经控制面转过去。
- 名字解析：运行时和 kubelet 一样写 `/etc/resolv.conf`（`dnsPolicy` 是 ClusterFirst、Default 或 None，再合上 `dnsConfig`：节点本地的名字服务器 `169.254.20.10`、`<ns>.svc.cluster.local svc.cluster.local cluster.local`、`ndots:5`），`/etc/hosts` 里加上 `hostAliases`，镜像里没有 `nsswitch.conf` 时补一个。发往 `169.254.20.10:53` 的 UDP 和 TCP 查询在 socket 层接住，经控制面链路由集群 DNS 回答（A、AAAA、SRV、PTR、无头服务、ExternalName、转发上游），所以 glibc 的 `getaddrinfo`、`getent` 和 Rust 的 `TcpStream::connect("web:80")` 按名字找到 Service。
- AF_UNIX 的流、数据报和 seqpacket socket，用容器文件系统里的路径或者抽象名字空间，`socketpair`、`SCM_RIGHTS` 传描述符、`SCM_CREDENTIALS`、`SO_PEERCRED` 和 `shutdown`，在一个 Pod 的线程和进程之间、Pod 的几个容器之间；`eventfd`、`timerfd` 和 `signalfd`；这些都能用 `poll` 和 `epoll`。
- 多容器 Pod：`initContainers` 按顺序跑，sidecar（`restartPolicy: Always` 的 init 容器）一直跑到主容器都结束再收到 SIGTERM，`containers[]` 里的几个一起跑。每个容器有自己的镜像、根文件系统、pid 名字空间、环境变量、挂载点和内存上限；几个容器共用 Pod 的网络命名空间（`127.0.0.1` 连得到 sidecar）、卷（一个 emptyDir 可以挂在不同的路径上）和 AF_UNIX 的名字。节点按 `restartPolicy` 用 kubelet 那样的退避重启容器，`akd` 给出 `initContainerStatuses`、带 `restartCount` 和 `lastState` 的 `containerStatuses`，按容器提供 `kubectl logs -c`、`--previous` 和 `-f`。每个容器（sidecar 也一样）有自己的 readiness / liveness / startup 探针和 `postStart` / `preStop` 钩子：容器的 readiness 决定它的 `ready` 和 Pod 的 `Ready`，liveness 失败时节点只重启这个容器，删 Pod 时每个在跑的容器先跑完 `preStop`，节点再发 SIGTERM。
- `kubectl run --image`、`kubectl create deployment|job|cronjob --image` 能用。内核节点带 `ak.agent/feat.oci` 标签，调度器只把镜像 Pod 放到这样的节点上（模拟节点没有）。

`fork` 是写时复制的，`MAP_SHARED` 的映射在进程之间共享，`clock_gettime` 这些在 vDSO 里算，SIGSTOP / SIGTSTP / SIGCONT 停下和继续进程，`inotify` 报 Pod 自己的文件改动，线程按 `requests.cpu` 分 CPU 时间、受 `limits.cpu` 封顶，容器经节点上联网卡的源地址转换连集群外的 IPv4 地址（没有上联网卡的节点上 TCP 由 `akd` 转出去），NetworkPolicy 的出站规则照样起作用，进程间共享的互斥锁、条件变量和信号量在共享映射上能用，映射超出文件末尾的地方报 SIGBUS，有 FSGSBASE 的 CPU 上程序能用 `rdfsbase` / `wrgsbase`。局限：交换区只给有交换盘的节点上 Burstable 的 Pod 用（LimitedSwap），同步写盘，没有 zswap；没有上联网卡的节点上只有 TCP 能连集群外，每次收发是控制链路上的一来一回；多容器 Pod 按第一个容器的 requests 调度，删掉时几个容器同时收到 SIGTERM。DNS 查询在 socket 层交给控制面，不是发给 Pod 网络上的一个名字服务器，`dnsPolicy: Default` 用的是集群 DNS 的上游。AF_UNIX 的 socket 文件能建在容器自己的文件系统和节点磁盘上的卷里，不能建在控制面那一侧的卷上。没试过 musl、busybox 的 `nslookup` 和 Go 的解析器。转给自己监听端口的容器的请求一个连接一个请求、正文是文本。Go 程序没试过。镜像经控制面链路送到节点（TCG 下串口链路大约 100 KB/s，大镜像要用 virtio-net 链路），整个放在内存里，最大 512 MiB。容器的环境变量 `AK_STRACE=1` 把它的系统调用记进节点日志。详见 docs/DESIGN.md 的“OCI 容器镜像”。

## 目录

```
kernel/                    裸机内核（no_std）：启动、内存和页表、进程和系统调用、VFS、驱动、smoltcp、L1 hypervisor
kernel/user/               用户态 ELF Pod 的 no_std 运行库和测试程序
crates/ak-agent            内置节点 agent，也就是 kubelet，外加 AI Hook 总线（no_std）
crates/ak-linux            OCI 镜像的根文件系统归档、内存文件系统和 Linux 系统调用的文件部分（no_std，内核和 akd 共用）
crates/ak-vm               AgentScript 编译器和沙箱解释器（no_std）
crates/ak-proto            节点和控制面之间的行协议、DNS 编解码、akfs v2 文件系统（no_std），以及宿主机工具 akfs
crates/ak-controller       akd 和 akctl：API 服务器、调度器、控制器、网关、DNS、Ingress、
                           多集群联邦（src/fed/）和多集群服务（src/mcs.rs）
crates/ak-node-sim         模拟节点：宿主进程里的同一份 agent 代码
crates/ak-kv               akv：etcd 风格的复制存储（Raft、MVCC、WAL）和 akv-bench
examples/                  任务、Hook，以及给 akctl 和 kubectl 的清单
scripts/                   run-node.sh、gen-cert.sh 和各套测试
deploy/docker-compose.yml  用发布的镜像在本地起一个集群
docs/DESIGN.md             完整设计文档，含已覆盖和未覆盖的清单
```

## 测试和 CI

| 脚本 | 验证什么 |
|---|---|
| `cargo test --workspace` | VM、agent、协议和控制器的单元测试，包括模型客户端、SSE 解析、重试、MCP 和 harness |
| `scripts/kernel-test.sh` | 55 项，测内核本身：内存大小、帧分配器和页表、每次开机都变的 KASLR 布局（`nokaslr` 时固定）、用户态 ELF Pod 的输出和退出码、26 项的进程模型自检（fork、exec、wait、管道、描述符、带 TLS 的线程、futex、信号、vDSO）、按 nice 的 CPU 份额和删 Pod 时先收到的 SIGTERM、只碰进程自己的系统调用不拿节点 agent 的大锁、写内核内存的进程被杀而节点照常运行、系统调用、virtio-rng、ACPI 关机和重启、崩溃转储和崩溃记录、写到一半杀掉 QEMU 再挂载（也经回写缓存追加、fsync、改名）、v1 磁盘迁移、经 hostPath 的目录和权限，有 `/dev/vhost-vsock` 时还测 vsock 链路 |
| `scripts/smoke.sh` | 149 项：QEMU 内核节点上的 Kubernetes API 全链路，含认证、RBAC、持久化、重启、落盘的卷、L2 Pod、加密的跨宿主机 Pod 网络、原始 TCP、UDP、NodePort 和终端 |
| `scripts/podnet-crypto-test.sh` | 23 项，不用 QEMU 检查叠加网络的加密：线上没有明文、重放和篡改的包被丢掉、密钥不对的进不来、换密钥一帧不丢 |
| `scripts/netns-test.sh` | 49 项，两台“宿主机”上的两个 QEMU 内核节点：Pod 自己的网络命名空间（服务方和 NetworkPolicy 看到的是 Pod 自己的源地址、同一节点上用同一个端口、自己的回环）、经覆盖网络的 IPv6 Pod 间 http、TCP、UDP 和 ping、双栈和只要 IPv6 的 Service、AAAA 和 `ip6.arpa`、IPv6 的 EndpointSlice、IPv6 的 `ipBlock`，以及 LoadBalancer 的分配、转发（TCP 和 UDP）、`Local` 和 `Cluster`、释放和 `<pending>` |
| `scripts/nodeport-test.sh` | 36 项，每个节点自己的地址上的 NodePort：两个模拟节点在各自的回环地址上（`--node-ip`），一个 QEMU 内核节点经 QEMU 的 hostfwd 和它的 Pod 网络地址访问；Cluster 分到所有节点上的 Pod、Pod 看不到客户端地址，Local 只用收到请求的节点上的 Pod、保留客户端地址、没有时回 503，跨节点的 `sessionAffinity: ClientIP`，NetworkPolicy 的 ipBlock，按行的 TCP 和 UDP，`akd` 自己的节点端口照旧，Service 删掉后端口关掉，停掉 `akd` 以后节点按手上的端点表接着转发（Local、跨模拟节点的 Cluster、亲和、ipBlock、按行的 TCP、UDP、内核节点的上联地址） |
| `scripts/svcpar-test.sh` | 25 项，一个模拟节点和一个 2 CPU 的 QEMU 内核节点：同一个服务型 Pod 的请求、两个节点上的 Pod 的请求并发处理（8 个各 500 ms 的请求一共 0.5 秒左右，经 `services/proxy` 和直接连 Pod 地址都是），注解给的每个 Pod 的并发上限，排队满了马上 503，超过每个请求的超时回 504 并叫停程序，同一条连接上的行按顺序回答，删 Pod 时在跑的请求做完 |
| `scripts/kubectl-test.sh` | 364 项：官方 `kubectl` 经 HTTPS 操作 `akd`，包括什么都不改的服务端 dry run（`--dry-run=server`、`kubectl diff`）和对象的 uid（随机 UUID，重建换新的，重启后不变） |
| `scripts/webhook-test.sh` | 45 项：官方 `kubectl` 对着一个假的 HTTPS AdmissionReview 服务器：JSONPatch 修改、拒绝的消息和警告、带子资源的规则、命名空间和对象选择器、`matchConditions`、重新调用、服务器停掉时 `failurePolicy` 的 Ignore 和 Fail、超时、`caBundle`、Service 引用、dry run 和 `sideEffects`、Pod、`deployments/scale` 和自定义资源 |
| `scripts/k8s-work-test.sh` | 用官方 `kubectl` 做 82 项检查，工作负载、调度、网络和 kubectl：老的 SPDY/3.1 升级方式下的 exec、attach、cp 和 port-forward；Gateway API（类、Gateway 和监听器的状态、3:1 加权的后端、header / 正则 / method / 查询参数匹配、重定向和改写、按 SNI 用 Secret 终止 TLS 的 HTTPS 监听器、跨命名空间的 `allowedRoutes`）；调度门；RuntimeClass 和算进调度与配额的 Pod 开销；StatefulSet 的 `ordinals.start`；NetworkPolicy 按 UDP、TCP、SCTP 的端口和 `endPort`；EndpointSlice 的区域提示和 `PreferSameNode`；`kubectl cp` 双向拷二进制文件和 hostPath 卷；`kubectl debug -it` 的临时容器；为 Pod 反亲和抢占 |
| `scripts/k8s-api-test.sh` | 用官方 `kubectl` 和一个假的 HTTPS 扩展服务器做 65 项检查，API 机制：ValidatingAdmissionPolicy（绑定、参数、`messageExpression`、Deny、Warn 和带 `auditAnnotations` 的 Audit、`namespaceSelector`、`parameterNotFoundAction`）；CRD 的 conversion webhook（两个版本的读写、存储版本和 `storedVersions`、打印列、跨版本的 merge patch、scale、replace 和 watch、managedFields 记各自版本的 apiVersion 和字段名的 server-side apply、转换失败和不对的 `caBundle`）；APIService 后面的聚合 API 服务器（可用性、合并的发现文档、经代理的 `kubectl apply` 和 `get`、`X-Remote-User` 和 `X-Remote-Group`、代理之前先查 RBAC、不可用时 503）；API Priority and Fairness（必需的对象、`Dangling`、`X-Kubernetes-PF-*` 头、`system:masters` 不受限、洗牌分片的队列里排队、队列满了或者 Reject 时 429）；嵌套字段上的 `fieldValidation` Strict、Warn 和 Ignore；CBOR 的请求体和回答，包括 server-side apply |
| `scripts/k8s-machinery-test.sh` | 用官方 `kubectl` 和 curl 做 28 项检查，另外 24 项用 client-go v0.35.0（`scripts/k8s-pb-probe`）：`kubectl describe` 和 `kubectl events -w` 读到的 protobuf 回答、列表、错误和 watch 事件流，没有手写解码的类型的 protobuf 请求体，自定义资源和 kube-apiserver 一样回答（protobuf 在前时 406 和 protobuf 的 Status，protobuf 的请求体 400），CRD 和 APIService 用 protobuf 建、读、列、watch，没有 protobuf 的 Table，metadata 客户端的 PartialObjectMetadata；和 kube-apiserver 一样的表格列，akd 自己的列在 `-o wide` 里；每种资源的字段选择器和默认值、CRD 的 `selectableFields`；从 `akd` 重启以前、高可用换主副本以前拿到的 resourceVersion 接着 watch（DELETED、MODIFIED、ADDED，只有太老时回 410） |
| `scripts/k8s-ext-test.sh` | 用官方 `kubectl` 做 83 项检查：HorizontalPodAutoscaler 和 `kubectl top`、假的签发者发的 OIDC 令牌、审计日志、Job（Indexed、`backoffLimitPerIndex`、`podFailurePolicy`、`successPolicy`、`suspend`、`activeDeadlineSeconds`、TTL、`kubectl wait`）、readiness / liveness / startup 探针、`preStop` 和优雅终止、节点端口上的 `sessionAffinity: ClientIP` 和 `externalTrafficPolicy`、`/openapi/v2`，以及 shell 的参数展开、算术展开、`test` 和 `printf` |
| `scripts/csi-test.sh` | 57 项：对着经 TCP 和 unix 套接字说 gRPC 的假 CSI 驱动：建卷、Pod 读写卷、经 VolumeAttachment 的 attach 和 detach、替节点做 NodeStage 和 NodePublish、在线扩容、快照、恢复和克隆、回收策略、驱动出错时的事件，以及 `akd` 重启 |
| `scripts/linux-kernel-test.sh` | 内核的 Linux 层，79 项，官方 `kubectl` 加一个 2 CPU 的 QEMU 内核节点（最后再起一个串口链路的节点）：写时复制的 `fork`，匿名和文件的共享映射，进程间共享的互斥锁、条件变量和信号量，映射超出文件末尾时的 SIGBUS，FSGSBASE，vDSO，作业控制，`inotify`，akfs v2 的链接和改名，CPU 份额和 `limits.cpu`，经 NAT 连集群外和 NetworkPolicy 的出站规则，多容器 Pod（init 容器、经 `127.0.0.1` 和抽象 AF_UNIX 名字服务的 sidecar、按容器的日志、状态、重启和 `--previous`、按容器的 readiness / liveness 探针和 `preStop`、删除），没有上联网卡的节点经 `akd` 转出去的 TCP |
| `scripts/linux-par-test.sh` | Linux 程序的 Pod 不排队等节点 agent 的大锁、一个 Pod 的几个线程和进程不互相排队，34 项，一个 2 CPU 的 QEMU 内核节点：两个跑 CPU 和系统调用都很密的循环的 Pod 同时跑，运行区间重叠、重叠的那段里两边都在前进、系统调用和缺页同时处理（退出行里数着，还有拿大锁的次数；KVM 上至少是一个 Pod 的 1.4 倍吞吐），3 个线程的 futex Pod 和 fork 写时复制的 Pod 同时跑，一个 Pod 的两个线程、另一个 Pod 的两个进程在 Pod 的共享锁下同时做只碰自己的系统调用和按需分页（退出行里数着；KVM 上至少是一个 worker 的 1.4 倍），一个 Pod 的两个线程和两个进程在共享锁下同时做文件、管道和 AF_UNIX socket 的系统调用、mprotect 和 brk（描述符表、打开的文件、管道、socket 各有自己的锁；两边之间阻塞地读管道；KVM 上至少是一个 worker 的 1.4 倍），两个 Pod 写盘（每个文件 fsync）时第三个 Pod 的循环照常跑 |
| `scripts/akfs-test.sh` | 节点磁盘的文件系统和 Linux 程序的文件语义，6 项（测试程序里查 900 多项），一个 2 CPU、带磁盘的 QEMU 内核节点：hostPath 和容器里的 POSIX 锁、OFD 锁和 `flock`（冲突、`F_GETLK`、拆分、`F_SETLKW`、关描述符放锁、`EDEADLK`、硬链接、`/proc/locks`），共用一个 hostPath 的两个 Pod 之间的锁（每种锁 2 个 Pod 的 6 个进程拿锁加 240 次），relatime 和 `utimensat`，回写的页缓存（`/proc/meminfo` 的 `Dirty`、fsync、`O_APPEND`、截到任意长度的 `ftruncate`） |
| `scripts/swap-test.sh` | 节点内存，26 项，官方 `kubectl` 加两个 QEMU 内核节点：256 MiB 的交换盘，超出内存上限的 Burstable Pod 换出又换回、每页都对（fork 以后也对），`/proc/meminfo` 里的 LimitedSwap 份额、`VmSwap` 和 `pswpin` / `pswpout`，Guaranteed 的 Pod 不换出而是 OOMKilled，按需分页的私有文件映射，`oom_score_adj`，节点的 OOM killer 不杀 Guaranteed 的 Pod，overcommit 的 0 和 2 两种模式，两个 Pod 同时把节点内存用完时全节点的回收替它们换出、每页都对，按 Pod 的 `memory.pressure` Hook 事件带着 Linux 层记的这个 Pod 的上限、交换和回收的字节数 |
| `scripts/oci-test.sh` | 120 项，测 OCI 镜像（官方 `kubectl` + QEMU 里的内核节点）：只用 Python 标准库的仓库，带多架构索引、Docker manifest list、有 whiteout 的多层和 Bearer 认证，镜像由测试里现场编译的 C 和 Rust 程序，以及本机的 busybox、工具、`ld.so` 和库做成；拉取、imageID、事件、command/args/env/workingDir 覆盖、日志、退出码、带管道和 fork/execve/wait4 的小 shell、ConfigMap/Secret/emptyDir/hostPath 卷、imagePullSecrets、凭据不对、摘要不对、tag 不存在、拉取策略和缓存、OnFailure/Always 重启、`kubectl run/create job/create deployment --image`、调度器的 `feat.oci` 约束、busybox 的 `sh -c` 加十几个工具、两个 CPU 上的 Rust std 线程和 pthread、信号处理函数、删 Pod 时 SIGTERM 正常退出和过了宽限期 SIGKILL、动态链接的 C 和 Rust 程序，在 Service 后面的 TCP/UDP 服务端镜像，经 ClusterIP、Pod IP（IPv4 和 IPv6）、nc、AgentScript 调用方、`services/proxy` 和 `port-forward` 连它，以及 NetworkPolicy；名字解析（生成的 `resolv.conf` 和 `hosts`，带 `dnsConfig`、`hostAliases`、`dnsPolicy` None 和 Default；静态和动态链接的 glibc 用 `getaddrinfo` 解析 Service、无头服务、双栈 Service 和 ExternalName，SRV 和 PTR，TCP 上的 DNS，`getent`，Rust 的 `TcpStream::connect` 按名字连，按名字连镜像服务端和 AgentScript 服务型 Pod，AgentScript Pod 按名字调 Service）；AF_UNIX（socketpair、进程之间的 SCM_RIGHTS、路径和抽象名字的 socket、数据报、seqpacket、SCM_CREDENTIALS）、eventfd、timerfd、signalfd 和 Pod 里的回环 |
| `scripts/quickstart-test.sh` | 36 项：本 README 快速开始、kubectl 和 akv 三节里的每条命令，像读者那样原样按顺序跑一遍（终端会话也是），检查每一步的结果，最后停掉它们起的每个进程；还检查中文、日文 README 的命令和英文的一样 |
| `scripts/agent-runtime-test.sh` | 146 项，两个模拟节点：AgentScript 的新值类型和 `try`/`catch`，按 Pod 隔离和共享的记忆（控制面重启后还在），签了名、带命名空间、看得到全部参数的 Hook，Hook 的密钥不重启就能重新读、轮换和吊销，签名绑定注册者，admission Hook，预算，用 akctl 和 `kubectl create --raw` 做人工批准、超时，`par` 的几条线同时跑、各要各的批准、共用一份预算，几个人的两级批准、带签名的 webhook 和 `kubectl get`/`patch approvals`，几个 Pod 共用的工具配额，审计记录，以及跑到一半节点被杀掉的 Pod 在另一个节点上从检查点接着跑、POST 一次都没重做另外：集群 CA 签的签名证书签的 Hook（证书链、到期、CRL 吊销、CA 轮换、和 OpenSSL 互通）、复制的 Hook 信任配置，以及发到 Slack 和经本地假 SMTP 服务器发邮件的批准通知（带重试），经 STARTTLS 和 SMTPS、证书由测试时生成的 CA 签（别的 CA 签的不认），投递记录重启后还在；按 Pod 的 `memory.pressure` 和 PodMetrics 里 Pod 的内存；共享作用域自己的记忆配额；工具配额的预支；Hook 的 kv 在节点和控制面重启以后还在、`cluster/` 的键共享；180 KiB 的 POST 结果在重新调度后从分块的缓存里拿。 |
| `scripts/agent-harness-test.sh` | 模型这一侧的 67 项检查，对着本地假的 Anthropic、OpenAI 兼容和 MCP 服务器（不连真的 API）：密钥从 Secret 来、不进日志，SSE 流式进 `logs -f`，429 / 超时重试，5xx，预算，限速，上下文总结，Agent 循环里的内置工具、导出的词和 MCP 工具（MCP 和节点上的工具并行调用，同一个 URL 的按顺序），模型驱动的调用照样受 caps、Hook 和 NetworkPolicy 约束，HTTPS，执行记录，`/metrics`，`akctl eval` |
| `scripts/agent-multi-test.sh` | 96 项，两个模拟节点：节点上的高阶词、布尔、libm 和正则的反向引用，导出的词的带类型参数，模型调的 ask / 嵌套 Agent / 终端工具，stdio 和老的 SSE 的 MCP 服务器（资源、提示词、sampling、通知），`AK_LLM_CMD` 的工具调用，按 token 限速，滚动窗口和账单周期的预算，模型打分的评测，按技能发现、消息总线、交出任务和带预算的委派，换一份模型配置的决策回放，重新调度后接着做的 Agent 循环，打分的 schedule Hook，增量检查点，Pod 模板的注解控制面把检查点存成一份底加上增量。 |
| `scripts/harness-persist-test.sh` | 模型 harness 状态的 48 项检查，中途 `kill -9` 杀掉 `akd`，三副本时杀掉主副本：chat 历史接着用，用量和用完的按天预算还在，Agent 循环接着做完、每个有副作用的工具（一个数调用次数的假接口）只执行一次，做到一半被打断的调用以 `outcome unknown` 结束、不再做，执行记录的上限和保留时间删掉旧的步，删 Pod 和命名空间时清干净，状态从 `state.json` 加追加写的 `state.log` 恢复（每追加一条都交叉检查），增量复制和整个状态对得上换主副本以后新的主副本用旧主副本上设的信任配置校验证书和密钥签的 Hook。 |
| `scripts/e2e.sh` | Hook、ask、内核节点上的 Agent 循环、权限、燃料、按 Pod 隔离和共享的记忆、VMX 放置、节点挂掉后重排 |
| `scripts/ha-test.sh` | 三个跑在 akv 上的 akd 副本：写入刚确认就杀主副本、少数派分区、快照追赶、全部重启后从日志恢复，对象的 uid 一直不变；每个副本的 `state.json` 加 `state.log` 每追加一条都交叉检查；批准通知的投递记录在新主副本上也有 |
| `scripts/nested-test.sh` | 内核下面跑一个 L2 guest（有 KVM 用 KVM，没有用 TCG），虚拟机有 2 个 CPU，旁边同时跑调度器自检，往跑着 guest 的 CPU 发的 NMI 退出到 L1；两个 guest 同时在两个 CPU 上跑，时钟中断退出到 L1（Intel 上每个 CPU 都开了 VMX 时也一样）；一个 2 vCPU 的 guest 经模拟的 x2APIC 用 INIT/SIPI 启动 AP，第二个任务加入它、在 AP 上跑；guest 内核自己的 APIC 定时器（单次、周期、TSC-deadline、屏蔽）、NMI（ICR、LINT1）和 LVT 错误中断，`sleep` 用 guest 自己的定时器，guest 的 vCPU 数按 Pod 的 CPU 定，AP 是从实模式蹦床还是从退回的半虚拟化启动记录上线的（AMD；TCG 下总是退回，KVM 上退回时加一条警告），`l2tramp=spin` 时卡在蹦床里的 AP 由看门狗退回启动记录；两个 Pod 的任务共用 1 vCPU 的 guest 的同一个 vCPU，guest 内核按自己的 APIC 定时器抢占着轮流跑，各自的工具调用回到各自的宿主；guest 把本地 APIC 切到 xAPIC 模式、经模拟的 MMIO 再做一遍定时器自检；guest 忙着时它的 TSC-deadline 定时器 3 ms 以内到（AMD 上 L1 在到期时把 guest 踢出来）；`par` 的线在 guest 的另一个 vCPU 上 |
| `scripts/l2-share-test.sh` | 8 项，`akd` 加两个 1 CPU 的内核节点，各有一个 1 vCPU 的 guest 槽：同一个命名空间的第二个 L2 Pod 加入在跑的 guest、在 vCPU 0 上当第二个 guest 线程，两个 Pod 同时在前进，每个 Pod 的工具调用回到自己的任务宿主，别的命名空间的 Pod 等自己的 guest，`l2threads=1` 时第二个 Pod 也只能等 |
| `scripts/l2-ckpt-test.sh` | 11 项，`akd` 加两个有 L2 沙箱的内核节点：开了 `spec.agent.checkpoint` 的 L2 Pod 在 guest 里做检查点，杀掉它所在的节点，它在另一个节点的 guest 里从检查点接着跑；每一步只出现一次，做过的 `notify` 不再发 |
| `scripts/kernel-edge-test.sh` | 进出内核的边界，QEMU TCG 下 18 项（2 项 SKIP，KVM 下 18–20 项）：1、2、4 个 CPU 上本地 APIC 发的 NMI 风暴里用户程序做系统调用、出异常、换 CPU（检查寄存器、XMM、GS 和每 CPU 数据），NMI 嵌套，`swapgs` 窗口里的 NMI，用户态 `int3` / `ud2` / 单步，非规范的返回地址，`iretq` 出错，经 QEMU 监视器在用户态和内核态注入的机器检查（坏页被隔离、可纠正的错误被轮询读到），开着 FSGSBASE 和 `fsgsbase=off` 的偏执入口，栈溢出经双重错误报告；x2APIC 只在 KVM 下测，NMI 前后 CR2 不变，装 IDT 之前的 NMI 被启动时的临时 IDT 接住，两个 CPU 的机器检查会合 |
| `scripts/bigmem-test.sh` | 大内存，7 项，QEMU TCG，不用控制面：600 GiB 和 2 TiB 的虚拟机（`memory-backend-ram,reserve=off`，宿主机只给虚拟机碰过的页分配内存）开机后每块内核栈都在高半区自己的区间里、有保护区，进程的页表里是同一个映射，全部内存用 1 GiB 页直接映射（`gbpages=off` 时是 2 MiB 页），512 GiB 以上的页帧分得出来、写得进去，帧分配器的位图不在堆上，然后跑 28 项自检；600 GiB 上内核线程栈溢出踩到保护区，变成带崩溃记录的双重错误 |
| `scripts/smp-test.sh` | 40 项多核内核节点的检查：1、2、4 个 CPU 和关掉中断时的自检，2 个 CPU 的节点上两个 CPU 密集的 Pod 同时跑，L2 Pod 和忙着的 Pod 一起跑（AMD 上两个同时跑），`limits.cpu` 是 2 和 1 的 L2 Pod 分别拿到 2 个和 1 个 vCPU 的 guest，同一个命名空间的两个 L2 Pod 共用一个 2 vCPU 的 guest、别的命名空间的 Pod 等自己的 guest，一个 CPU 上有死循环时服务型 Pod 和第二个 Pod 照样及时响应，高优先级的 Pod 先跑完，`sleep` / `time` / `ms`，APIC 定时器、MSI-X 和 IPI 的计数，统计行里每个 CPU 的运行队列，设备中断分到两个 CPU 上（`irqaff=spread`），无时钟空闲 |
| `scripts/akv-test.sh` | 3 副本 akv 的 61 项检查：杀主副本、全部重启、WAL 写坏、快照追赶、租约、watch、learner 加入和提升、删主副本、换主、官方 `etcdctl` 走 gRPC，以及回答和 etcdctl 的输出都和 etcd 3.6.4 对照 |
| `scripts/akv-ext-test.sh` | 对照 etcd 3.6.4 的 58 项 akv 检查：gRPC 的 gzip 和 watch 分片、member update、learner 的提升和自动提升、按时间的压缩、换主副本前后的租约检查点、大快照分块发给新成员、TLS 和客户端证书、认证和 RBAC、akv 的快照恢复成 etcd、etcd 的快照恢复成 akv |
| `scripts/akv-bench.sh` | 同一台机器上 akv 和 etcd 的对照压测（gRPC 和 JSON 网关） |
| `scripts/multicluster-test.sh` | 96 项，不用 QEMU，一个联邦加三个成员集群：加入、副本划分和覆盖、ClusterOverridePolicy、任意字段的漂移、依赖分发、Job 和 DaemonSet、状态汇总、冲突、成员挂掉后的故障转移和恢复、ServiceExport/ServiceImport 和 clusterset DNS、Agent 跨集群的 `call` 和 `http`、网关的双向 TLS（错误的证书被拒绝）、跨集群的 NetworkPolicy、RBAC 和 Hook 的分发、退出 |
| `scripts/fed-ha-test.sh` | 三个联邦副本的 14 项检查：控制器只在主副本上跑，杀掉主副本以后改的东西照样分到成员里，旧的主副本回来是跟随者 |
| `scripts/fed-pull-test.sh` | 拉模式成员的 23 项检查：加入令牌和 CA、连上之前不 Ready、经隧道的分发、状态、网关证书和多集群服务、令牌不对被拒绝、重启后重连、退出 |
| `scripts/mcs-ext-test.sh` | 多集群服务的 50 项检查：按权重、拓扑和延迟选端点集群，指定集群的名字，跨集群的无头服务、Pod 名字和 SRV，跨集群的原始 TCP 和 UDP，调用方的出站 NetworkPolicy，成员自己生成的网关私钥，证书轮换和吊销 |

每次推到 `main`，GitHub Actions 都把它们全跑一遍。它还在 AMD 和 Intel 的 runner 上用真实 KVM 启动内核、用嵌套页表跑 L2 guest。镜像发布到 GHCR：`ghcr.io/zhengjr9/agent-kernel/controller`、`ghcr.io/zhengjr9/agent-kernel/node` 和 `ghcr.io/zhengjr9/agent-kernel/akv`，每次运行还把内核镜像作为 `ak-kernel` 产物上传。`deploy/docker-compose.yml` 用这些镜像在本地起一个集群。

## 范围

agent-kernel 实现了 Kubernetes 里很大、并且测过的一部分，但不是它的替代品。工作负载是 AgentScript、由节点内核运行的静态 ELF 程序，或者 OCI 镜像（里面的 Linux 程序在内核的 Linux 系统调用层上跑，有线程、信号、TCP、UDP 和 AF_UNIX socket、回环、按 `/etc/resolv.conf` 的名字解析、eventfd / timerfd / signalfd、动态链接、写时复制的 fork、共享映射、vDSO、作业控制、inotify，经地址转换连集群外的 IPv4 地址，以及按 Kubernetes 的 LimitedSwap 规则换出到节点磁盘）；控制面高可用只有一个 Raft 组，副本可以在线增减（一次一个），但新副本的地址不会自动告诉节点和客户端；控制器做的改动每 200 ms 提交一次，在主副本上提交前就能看到；`exec -it`（和 `exec POD -- sh -c`）里的 shell 是控制面内置的 POSIX 风格的 sh，不是 bash：有 Pod 卷上的通配符、子 shell、命令替换、here-doc、函数、`if` / `for` / `while` / `case`、`read`、按文件描述符的重定向和单独的 stderr、trap、作业控制，管道的各段同时跑，但没有数组、花括号展开和进程替换，除了内置命令和 AgentScript 也没有外部程序。准入 webhook 只看 API 请求，`akd` 里的控制器建的对象不经过它；内核节点跑不了外部 CSI 驱动的节点插件，所以节点插件要跑在 `akd` 能看到它挂载目录的地方：`akd` 替节点调 NodeStage 和 NodePublish，Pod 对卷的读写也由 `akd` 在那里完成。多集群联邦里成员的 API 请求都是联邦自己发的（推模式，或者经拉模式的隧道），跨集群的流量经网关，是一问一答的 `call`、`http`、`tcp` 和 `udp`。模型这一侧的 harness 的状态会持久化，换主副本或者 Pod 重新调度以后节点重发请求时 Agent 循环接着做，但 token 数是按模型家族估算的，预算也不和提供方的账单对账。检查点不覆盖 L2 沙箱里的 Pod 和服务型 Pod。一个节点上几个 Pod 的程序是并行跑的，Linux 程序的系统调用和缺页只拿它自己那个 Pod 的读写锁（只碰线程自己的系统调用、futex、匿名 mmap / munmap、按需分页和写时复制的缺页拿共享锁，同一个 Pod 的几个线程、几个进程同时处理；文件、管道、socket、进程管理的系统调用和慢一些的缺页照样拿独占锁、互相排队），但工具调用、网络栈和 agent 的状态共用一把大锁，服务型 Pod 的请求各在自己的线程里并发地跑，碰共享状态时照样在这把锁上排队，到节点自己的地址上的节点端口由节点自己按请求或连接转发，不是按包转发（别的 Pod 网络上的端点，即模拟节点和内核节点之间，还要经 `akd`），L2 Pod 几个同时在任何 CPU 上跑（内存允许时每个 CPU 一个槽；Intel 上要每个 CPU 都开了 VMX，否则一次一个、只在启动处理器上跑）。多 vCPU 的 guest 按半虚拟化的 SIPI 约定和模拟的 x2APIC 启动 AP，没有 APICv / AVIC；共用一个 guest 的两个 Pod 之间只靠 AgentScript 虚拟机隔开，所以只有同一个命名空间的 Pod 才共用。哪些覆盖了、哪些还没有，docs/DESIGN.md 第 3 到 6 节如实列着。

**最新进展**：`binary` 的 Pod 有了进程模型（写时复制的 fork、exec、wait、带 TLS 的线程、信号、管道、带偏移的文件描述符、vDSO 的时钟和按 nice 的 CPU 份额），KASLR 每次开机挪动内核的高半区别名和栈区；Linux 程序的 Pod 的文件、管道和 AF_UNIX socket 的系统调用（还有匿名内存的 mprotect / brk）在 Pod 的共享锁下处理，每个进程的描述符表、每个打开的文件、管道和 socket 各有自己的锁；节点磁盘的 akfs 有了 POSIX / OFD / flock 文件锁（共用 hostPath 的 Pod 之间互相看得到）、relatime 和带日志、带预读的回写页缓存；Agent 运行时的 `memory.pressure` Hook 能看到每个 Pod 离自己的 `limits.memory` 多远（虚拟机和内核 Linux 层的按 Pod 记账、交换和回收，PodMetrics 里也有内存），批准通知的邮件经 STARTTLS 或 SMTPS 发、校验服务器证书，投递记录持久化、随高可用复制，Hook 的 kv 在节点和控制面重启以后还在、`cluster/` 的键在节点之间共享，共享的记忆作用域有自己的配额（`ak-memory`），工具配额一次批几次、不再每次调用来回一次，超过 256 KiB 的有副作用的调用结果分块缓存；内核调度器每个 CPU 一个运行队列、各有自己的锁（唤醒时优先放回线程上次跑的 CPU，空闲时偷、定时拉，空闲的 CPU 停掉时钟，设备中断按 `irqaff=` 分到各个 CPU），Linux 程序的 Pod 锁换成了读写锁，同一个 Pod 的线程和进程在各自地址空间的锁下同时处理只碰自己的系统调用、futex、匿名 mmap / munmap、按需分页和写时复制的缺页，信号经 IPI 马上送到别的 CPU 上的线程L2 沙箱里的 Pod 现在在 guest 里按 L1 的格式做检查点，节点掉了以后在另一个节点的 guest 里接着跑，控制面把检查点按一份底加上增量来存、持久化和复制，Hook 能用集群 CA 签的证书签名（到期、按序列号的 CRL 吊销、CA 轮换），信任配置复制给高可用的每个副本，批准的通知还能发到 Slack 和经 SMTP 发邮件（按策略重试），schedule Hook 的分数在候选节点之间归一化；服务型 Pod 的请求在节点上并发处理（每个 Pod 的并发上限、背压、每个请求的超时和取消），高可用时 Pod 的状态变了只序列化、只复制改了的字段，`--data-dir` 把改动追加到 `state.log`，不再每秒重写整个 `state.json`；Linux 程序的 Pod 有了自己的锁（系统调用、缺页和等盘不再排队等节点 agent 的大锁，2 个 CPU 的节点上两个 Pod 是一个的 2 倍吞吐）；两个 Pod 的任务现在能共用 L2 guest 的同一个 vCPU（guest 内核把它们当线程调度、按自己的 APIC 定时器抢占，每个任务的 hypercall 交给它自己的宿主），一个任务的 `par` 的线在 guest 的别的 vCPU 上跑，guest 的本地 APIC 也能经模拟的 MMIO 用 xAPIC 模式，AMD 上 L1 按 guest 的定时器到期时间把忙着的 guest 踢出来，不再等自己 10 ms 的时钟中断；自定义资源的 protobuf 和 kube-apiserver 一样回答（406 和 protobuf 的 Status），CRD 和 APIService 能和 client-go 讲 protobuf，metadata 客户端拿得到 PartialObjectMetadata，节点端口由节点按手上的端点表自己转发、`akd` 停了也照样通，高可用改一个自定义对象时不再序列化它那个 CRD 的别的对象；内核的内存布局不再取决于内存大小（栈在高半区自己的区间里、有保护页，1 GiB 页的直接映射最多 128 TiB，在 600 GiB 和 2 TiB 的虚拟机上验证），用户程序只碰自己的系统调用不拿节点的大锁；L2 guest 有了模拟的本地 APIC 定时器（单次、周期、TSC-deadline）、LVT 和 NMI 投递（SVM 和 VMX 都有，guest 内核的 sleep 用自己的定时器），vCPU 数按 Pod 的 `limits.cpu` / `requests.cpu` 定，AMD 上 AP 先试实模式蹦床（还没在真实硬件上跑过，不行时看门狗退回半虚拟化的启动记录）；API 机制现在所有内置类型都讲 protobuf（回答、列表、错误、watch 事件流和请求体，消息表由 k8s.io/api 生成），表格的列和字段选择器和 kube-apiserver 一样，watch 缓存在重启和高可用换主副本以后接着有效，经 conversion webhook 的 managedFields 按 apiVersion 记，大对象只复制变了的部分。NodePort Service 现在像 kube-proxy 那样开在每个节点自己的地址上（内核节点的上联地址和 Pod 网络地址、模拟节点的 `--node-ip`，支持 `externalTrafficPolicy` 的 Local 和 Cluster、`sessionAffinity`、NetworkPolicy、TCP 和 UDP），一个任务里的工具调用也能并发了：模型一轮里互相独立的调用和 AgentScript 新加的 `par`。L2 沙箱长大了：Intel VMX 上几个 guest 同时在任何 CPU 上跑（每个 vCPU 一个 VMCS 和 VPID，线程换 CPU 时 VMCLEAR / VMPTRLD，VMX 抢占定时器），`l2vcpus=N` 时 guest 自己经模拟的 x2APIC 用 INIT 和 SIPI 启动 AP，IPI 注入进 guest，同一个命名空间的第二个 L2 Pod 在这个 guest 的 AP 上和第一个同时跑。这一轮也是四个方向一起往前走。`exec -it` 的 shell 成了 POSIX 风格的 sh：Pod 卷上的通配符、子 shell、`$( )` 和反引号、here-doc 和 here-string、带 `local` 和 `return` 的函数、`if` / `for` / `while` / `until` / `case`、`[[ ]]`、`read`、`2>` 和 `2>&1` 和真正的 stderr、完整的参数展开和会赋值的算术、`set -e/-u/-x`、`trap`、`source`、没写完的输入出 `> ` 接着读、管道的各段同时跑（`yes | head` 能结束）、`nohup` 和 `disown`，还有 `kubectl exec POD -- sh -c` / `sh 文件`。`akd` 的工作负载和网络这一侧补进了 Gateway API（GatewayClass、Gateway、带匹配、过滤器、加权后端和 TLS 监听器的 HTTPRoute）、带临时容器的 `kubectl debug`、拷二进制文件和节点本地卷的 `kubectl cp`、exec / attach / cp / port-forward 的老 SPDY/3.1 升级方式、调度门、带 Pod 开销的 RuntimeClass、StatefulSet 的 `ordinals.start`、按协议的 NetworkPolicy 端口、带 `trafficDistribution` 的 EndpointSlice 拓扑提示，以及能为 Pod 间反亲和和拓扑分布抢占的调度器。API 机制赶上了 kube-apiserver：更完整的 CEL（可选值、timestamp 和 duration、quantity、URL、IP 和 CIDR、strings / lists / sets / math 库、代价上限），CRD 规则里有了按 schema 的类型、`messageExpression`、`reason`、`optionalOldSelf` 和 list-map 上的转换规则；带绑定、参数和 Deny / Warn / Audit 的 ValidatingAdmissionPolicy；带存储版本的 CRD conversion webhook；APIService 后面的聚合 API 服务器；按洗牌分片公平排队的 API Priority and Fairness；所有内置类型嵌套字段上的 `fieldValidation`（Strict / Warn / Ignore）；还有 CBOR。还有，内核节点能换出了：第二块 virtio-blk 盘是交换区，按访问位老化的 LRU，`limits.memory` 按常驻内存算、交换区按 Kubernetes 的 LimitedSwap 分份额，节点内存耗尽时 OOM killer 按 `oom_score_adj` 挑进程，私有的文件映射和原生 ELF 程序的堆和栈按需分页，`overcommit` 有 Linux 的三种模式；AMD 上几个 L2 guest 同时在任何 CPU 上跑、时钟中断让 guest 退出，Intel 上机器检查先做 Monarch 会合，装 IDT 之前的 NMI 和 NMI 里的 CR2 也处理好了。在这之前：四个方向一起往前走了一轮。Agent 能一起干活了：Pod 声明技能、互相发现，经每个命名空间一条的消息总线说话，把任务交出去、委派给从自己的预算里分出预算的子 Agent，`akctl replay` 用记录下来的历史再问一次模型，看换一个模型或提示词会在哪里做出不同的决定；一起来的还有几级的人工批准（带签名的 webhook 和 `kubectl get approvals`）、跨 Pod 按时间窗的工具配额、滚动窗口和账单周期的预算和按 token 的限速、按模型的 token 估算、stdio 和老的 SSE 的 MCP 和 sampling、模型打分的评测、AgentScript 的高阶词和更完整的正则、增量检查点、能打分的 schedule Hook、能轮换的 Hook 密钥，以及从 Pod 模板继承的模型配置。内核这边，Pod 的容器都能跑了（init 容器、sidecar、几个容器共用网络命名空间和卷，每个容器有自己的状态、日志、重启、`--previous`、探针和 `preStop`）；Linux 程序有了写时复制的 `fork`、共享映射、进程间共享的 futex、映射超出文件末尾时的 SIGBUS、vDSO、FSGSBASE、作业控制的信号和 `inotify`；Pod 经节点上联网卡的地址转换连到集群外的网络（没有上联网卡的节点经 `akd` 转出去），NetworkPolicy 的出站规则照样生效；线程按 `requests.cpu` 和 `limits.cpu` 分 CPU 时间；akfs v2 有了硬链接、符号链接、改名、socket 文件和块缓存；PCID、机器检查时隔离坏页、打在 L2 guest 里的 NMI 退出到 L1、带函数名的崩溃回溯让内核本身更结实。`akd` 的 Kubernetes 部分补上了：HorizontalPodAutoscaler 和 `kubectl top`、OIDC 登录和审计日志；Job 的 Indexed、按下标重试、`podFailurePolicy`、`successPolicy`、`suspend`、超时和 TTL；readiness / liveness / startup 探针、`preStop` 和优雅终止；节点端口上的 `sessionAffinity: ClientIP` 和 `externalTrafficPolicy`；`/openapi/v2`；`exec -it` 的 shell 里的参数展开、算术展开、`test` 和 `printf`。akv 有了 TLS、etcd 的认证和 RBAC、etcd 能恢复的 bbolt 快照和分块的快照传输；联邦有了高可用，能按权重、拓扑和延迟选端点集群，有跨集群的无头服务和 SRV、跨集群的 TCP 和 UDP、管跨集群调用的出站策略、成员自己生成并能轮换和吊销的网关私钥，以及拉模式的成员。在这之前：容器镜像里的程序能按名字找到 Service、能用 Unix socket 通信了。每个镜像容器都有 kubelet 那样的 `/etc/resolv.conf`（`dnsPolicy`、`dnsConfig`）、带 `hostAliases` 的 `/etc/hosts`，缺的时候还有 `nsswitch.conf`；发往节点本地名字服务器 `169.254.20.10` 的 UDP 或 TCP 查询由集群 DNS 回答，所以静态和动态链接的 glibc、`getent` 和 Rust 的 `TcpStream::connect("web:80")` 都能解析 Service、无头服务、ExternalName，以及 SRV 和 PTR 记录。`akd` 没开 `--dns` 时，内核节点上的 AgentScript Pod 现在也能按名字找到 Service。AF_UNIX 的流、数据报和 seqpacket socket 能用路径和抽象名字空间，有 `socketpair`、`SCM_RIGHTS`、`SCM_CREDENTIALS` 和 `SO_PEERCRED`；`eventfd`、`timerfd` 和 `signalfd` 能放进 `epoll`；`127.0.0.1`、`::1` 和 Pod 自己的地址在 Pod 的网络命名空间里也连得通了。在这之前：内核的 Linux 层能跑常见的容器镜像了。每个地址空间的低半区整个归用户程序，内核在高半区的别名上，每次进出内核都和 Linux 的 KPTI 一样换 CR3，所以链接在 0x400000 的非 PIE 程序（比如 busybox）能装了。Linux 线程是内核线程，在节点的所有 CPU 上跑（pthread、Rust 的 `std::thread`、带超时的 futex），管道里的几个进程同时跑。信号经 Linux 的信号帧和 `rt_sigreturn` 交给处理函数，删掉 Pod 时先给 1 号进程发 SIGTERM，过了宽限期再 SIGKILL。TCP 和 UDP 的 socket 在 Pod 自己的网络命名空间里，所以带 `containerPort` 的镜像 Pod 能在 Service、NetworkPolicy、`services/proxy` 和 `kubectl port-forward` 后面提供服务。动态链接的程序用镜像自己的 `ld.so` 装载，`/proc`、`/dev` 和 `/etc/hosts` 也是程序期望的样子。在这之前：OCI 镜像、每个 Pod 的网络命名空间和双栈集群、状态经得起主副本切换的模型 harness、内核的偏执入口、准入 webhook 和外部 CSI 驱动一起合入。再之前：Agent harness、Agent 运行时、多核内核、内核的内存管理和用户态、多集群联邦一起合入。再之前：akv 的 etcd v3 gRPC 接口、只记改动对象并能在线增减副本的高可用、加密的跨宿主机 Pod 网络、`exec -it` shell 的管道和作业控制、快速开始的每条命令在 CI 里跑。再之前：控制面高可用搬到了 akv 上，`kubectl exec -it` 有了真正的终端，跨宿主机的 Pod 网络（VXLAN 叠加网络）、实时交互的 `exec`/`attach`、基于 Raft 的强一致存储都已合入。

## 许可证

[Apache-2.0](LICENSE)
