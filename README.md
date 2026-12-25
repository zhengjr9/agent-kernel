# agent-kernel

用 Rust 从零写的 **AI Native Agent 内核** + 精简集群控制面。

- **内核即节点**：x86_64 小内核，PVH 直启（QEMU / KVM），开机即注册到集群；kubelet 的能力内置在内核里。
- **内核为 AI Agent 提供 Hook**：AI Agent 把逻辑挂到 `task.start`、`tool.call`、`task.exit`、`heartbeat`、`boot` 上，在内核里同步执行，可以观察也可以拦截。
- **沙箱任务**：任务是 AgentScript（小型 Forth 方言），编译期检查权限，燃料计量，可调用 `ask`（问模型）、`kv`（节点记忆）、`notify`（发事件）、`call`（调用另一个 Agent）、`api`（以 Pod 的 ServiceAccount 身份在 RBAC 允许的范围内操作集群）、`http`（经节点网卡发 HTTP 请求）。
- **网络**：内核带 virtio-net 网卡驱动和 TCP/IP 协议栈（smoltcp），用 DHCP 拿地址，控制面链路可以走 TCP 代替串口（`AK_NET=1 scripts/run-node.sh …`），节点和 Pod 有 IP；集群 DNS（`akd --dns`）把 Service 名字解析成 ClusterIP，Agent 用 `http` 工具按名字访问别的 Agent，`https://` 经控制面出站；节点可以接一块 virtio-blk 磁盘（`AK_DISK=disk.img`），`hostPath`、`local` PV 和 `local-path` 存储类（WaitForFirstConsumer）的数据落在节点自己的磁盘上，重启节点后还在；内核节点可以再接一块 Pod 网卡到控制面提供的二层交换机（`akd --pod-net`，`AK_PODNET=… scripts/run-node.sh …`），节点之间在 10.244.0.0/16 里直连，写了 `ports` 的服务型 Pod 常驻监听，Endpoints 和 NetworkPolicy（入站、出站）都能用；`akd --ingress` / `--ingress-https` 是自带的 Ingress 控制器，按 Ingress 规则把集群外的 HTTP(S) 请求转给 Service。CustomResourceDefinition 也能用：建了 CRD 之后自定义资源有发现文档、schema 校验和默认值、打印列、status / scale 子资源和 watch。
- **默认集群调度，k8s 核心用 Rust 重写**：`akd` 提供 Kubernetes 同形 API（Node / Namespace / Pod / ConfigMap / Secret / Job / CronJob / Deployment / ReplicaSet / DaemonSet / StatefulSet / Service（带 ClusterIP）/ Endpoints / EndpointSlice / NetworkPolicy / Namespace / ResourceQuota / LimitRange / ServiceAccount / PersistentVolumeClaim / PersistentVolume（含 local）/ StorageClass / Lease / RBAC），支持 YAML 清单、标签选择器、watch、merge PATCH、乐观并发、ConfigMap/Secret 注入、滚动更新和回滚、Service（Agent 之间互相调用）、资源请求和限制（按 CPU/内存调度，内存上限在节点上强制执行）、令牌认证 + RBAC、ServiceAccount 和 JWT 令牌（TokenRequest、受众、绑定 Pod、自动挂进 Pod、TokenReview）、`kubectl --as` 身份伪装、`kubectl exec`（WebSocket）、节点引导令牌、状态持久化、多副本高可用（多数派选主 + 状态复制，主副本挂了自动切换），带 Job、CronJob、Deployment、DaemonSet、StatefulSet 控制器和调度器（过滤 + 打分 + 失败重排），官方 kubectl 可以直接连上来（HTTPS，带 OpenAPI v3 文档，`kubectl apply` / `explain` 直接可用），除 rustls（HTTPS）和 ring（签名）外只用 std。已覆盖和未覆盖的部分见设计文档 6 节。
- **嵌套虚拟化**：内核作为 L1 hypervisor。AMD 用 VMCB + 嵌套页表、Intel 用 VMCS + EPT，跑起一个内存被隔离的 L2 guest 并处理退出（CI 在真实 KVM 上验证）。Pod 写 `runtimeClassName: l2` 时，节点内核把自己 fork 一份放进 L2 里执行这个 Agent，工具调用经 hypercall 回到 L1 的 Hook。节点上报 `virt` / `l2` 标签，`nodeSelector` 可按虚拟化能力调度。

设计细节见 [docs/DESIGN.md](docs/DESIGN.md)。

## 快速开始

依赖：Rust stable、`rustup target add x86_64-unknown-none`、`qemu-system-x86_64`。

```bash
# 构建
cargo build --release
(cd kernel && cargo build --release)

# 内核自检（在 QEMU 里跑一段 AgentScript 后退出）
qemu-system-x86_64 -machine q35 -cpu max -m 256M -display none -serial stdio \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel kernel/target/x86_64-unknown-none/release/ak-kernel -append "node=t selftest=1"

# 启动控制面和两个内核节点
# （生产用法：akd --data-dir /var/lib/akd --token-file tokens.csv --node-token <令牌>，
#   节点用 AK_NODE_TOKEN=<令牌> scripts/run-node.sh，akctl 用 AK_TOKEN=<令牌>）
./target/release/akd &
./scripts/run-node.sh kernel-1 &
./scripts/run-node.sh kernel-2 &

./target/release/akctl nodes
./target/release/akctl run examples/hello.ak --wait
./target/release/akctl run examples/memory.ak --caps kv --wait
AK_LLM_CMD='你的模型命令' ./target/release/akd   # ask 工具的后端：stdin 是问题，stdout 是答案

# AI Agent Hook
./target/release/akctl hook add tool.call examples/hooks/no-ask.ak --owner policy-agent
./target/release/akctl hook add task.exit examples/hooks/audit-exit.ak --owner audit-agent
./target/release/akctl events --follow
```

Kubernetes 风格用法：

```bash
akctl apply -f examples/manifests/agent-config.yaml # ConfigMap + Secret 注入到 Pod（env@）
akctl apply -f examples/manifests/rolling.yaml      # Deployment，改模板后滚动更新
akctl apply -f examples/manifests/workloads.yaml    # DaemonSet + StatefulSet + CronJob
akctl apply -f examples/manifests/l2-pod.yaml       # 在节点内核的 L2 沙箱里运行的 Agent
akctl apply -f examples/manifests/volumes.yaml      # PVC + 写文件的 Pod + 每个副本有自己卷的 StatefulSet
akctl apply -f examples/manifests/http-pod.yaml     # Agent 用 http 工具经节点网卡访问 Web 服务（节点用 AK_NET=1 启动）
akctl patch deployment greeter -p '{"spec":{"template":{"spec":{"env":[{"name":"VERSION","value":"v2"}]}}}}'
akctl rollout status deployment greeter
akctl get pods -l app=greeter -w                    # watch
akctl apply -f examples/manifests/service.yaml      # Service：一个 Agent 用 call 调用另一个
akctl apply -f examples/manifests/rbac.yaml         # RBAC：只读用户、AI Agent 角色、命名空间 Role
akctl apply -f examples/manifests/serviceaccount.yaml  # Agent 用 api 工具以 ServiceAccount 身份读写集群
akctl create token inspector                        # 给 ServiceAccount 签发令牌（kubectl create token 也行）
kubectl exec <服务型 Pod> -- '"GREETING" env@ emit'   # 在 Pod 的节点上、用 Pod 的身份和环境跑一段 AgentScript
akctl auth can-i delete pods --token <bob 的令牌>
akctl apply -f examples/manifests/job.json         # Job：6 次完成，并行 2
akctl apply -f examples/manifests/deployment.json  # Deployment：2 个持续运行的 Agent 循环
akctl get pods
akctl get jobs
akctl logs hello
akctl scale deployment memory-agent --replicas 4
akctl delete deployment memory-agent
curl localhost:8080/api/v1/nodes                    # 原始 k8s 风格 JSON
```

测试：

```bash
./scripts/smoke.sh   # 冒烟：k8s API 全链路跑在 QEMU 内核节点上
./scripts/e2e.sh     # 端到端：Hook、ask、权限、燃料、VMX 放置、节点掉线重排
./scripts/nested-test.sh  # 嵌套虚拟化：内核里跑 L2 guest（有 KVM 用 KVM，没有用 TCG 模拟）
./scripts/kubectl-test.sh # 官方 kubectl 直接操作 akd（需要本机装了 kubectl）
./scripts/ha-test.sh      # 控制面高可用：3 个副本，杀掉主副本后自动切换
```

容器镜像（GitHub Actions 推送到 GHCR）：`ghcr.io/zhengjr9/agent-kernel/controller`、`ghcr.io/zhengjr9/agent-kernel/node`，本地起集群见 `deploy/docker-compose.yml`。内核镜像在每次 CI 运行的构建产物 `ak-kernel` 里。

## AgentScript 速览

```forth
\ 注释
: sq dup * ;                 \ 定义词
10 0 do i sq . loop          \ 0 1 4 9 ... 81
"hello " node cat emit       \ 字符串拼接，node 是当前节点名
"runs" kv@                   \ 读节点记忆（--caps kv）
"what next?" ask emit        \ 问控制面的模型（--caps ask）
"step done" notify           \ 发到集群事件流（--caps notify）
"TOKEN" env@                 \ 读 Pod 环境变量（来自 env / ConfigMap / Secret）
"echo" "ping" call           \ 调用 Service echo 背后的 Agent（--caps call）
"GET" "/api/v1/namespaces/default/pods" "" api   \ 以 Pod 的 ServiceAccount 身份调用集群 API（--caps api）
"/data/a.txt" "hi" file!                         \ 写 Pod 挂载的卷（volumes + volumeMounts）
"/data/a.txt" file@ emit                         \ 读
"GET" "http://10.0.2.2:8000/" "" http             \ 经节点网卡发 HTTP 请求（--caps http，节点要有网卡）
```

## 目录

```
kernel/                 裸机内核（no_std）
crates/ak-agent         内置节点 agent + AI Agent Hook 总线（no_std）
crates/ak-vm            AgentScript 编译器 / 沙箱解释器（no_std）
crates/ak-proto         节点 ↔ 控制面行协议（no_std）
crates/ak-controller    akd / akctl（k8s 风格 API、控制器、调度器、网关）
crates/ak-node-sim      宿主进程里的模拟节点（同一份 agent 代码）
examples/               任务和 Hook 示例
examples/manifests/     Pod / Job / Deployment / DaemonSet / StatefulSet / CronJob / Service / RBAC 清单
scripts/                run-node.sh、smoke.sh、e2e.sh
.github/workflows/      CI：测试 + 冒烟 + 镜像打包
Dockerfile              controller / node 两个镜像目标
docs/DESIGN.md          设计文档
```

## 现状

v0.1：单核轮询内核，串口或 virtio-net + TCP 链路；控制面状态在内存里（`--data-dir` 时持久化到本地文件，`--peers` 时在多个副本之间复制）。在 QEMU TCG 和 GitHub Actions 的 KVM（AMD 和 Intel，嵌套）上验证通过。路线图见设计文档第 9 节。
