<div align="center">

# agent-kernel

**An AI-native agent kernel that boots straight into your cluster.**

A tiny x86_64 kernel with a built-in kubelet, hooks for AI agents and nested virtualization,<br/>
plus a Kubernetes-shaped control plane, all written from scratch in Rust.

[![CI](https://github.com/zhengjr9/agent-kernel/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/zhengjr9/agent-kernel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-stable-orange?logo=rust)
![Target](https://img.shields.io/badge/target-x86__64--unknown--none-6e40c9)
![kubectl](https://img.shields.io/badge/kubectl-compatible-326ce5?logo=kubernetes&logoColor=white)

**English** · [简体中文](README.zh-CN.md) · [日本語](README.ja.md)

</div>

---

## Why

Today an AI agent sits on top of a tall stack: a VM, a Linux kernel, a container runtime, a kubelet, often a sidecar, and only then the agent. agent-kernel removes the stack. **The kernel is the node.** It boots in QEMU or KVM, registers with the control plane by itself, and runs agent workloads in a sandboxed VM. AI agents hook into the kernel's hot paths to watch or block every tool call. The control plane speaks enough of the Kubernetes API that the official `kubectl` works against it, so you schedule agents the way you already schedule everything else.

## Highlights

| | |
|---|---|
| 🧠 **Kernel = node** | A `no_std` x86_64 kernel with PVH boot. The kubelet role is built in: it registers, sends heartbeats, runs pods, serves ports, mounts volumes and reports status. It is interrupt-driven (APIC timer, IOAPIC, MSI-X) and multi-core (SMP), with a preemptive priority scheduler: every pod runs in its own kernel thread, and a node runs one pod per CPU at the same time. It manages all of the VM's memory with its own page tables, runs static ELF programs as isolated ring-3 processes and OCI images' Linux programs (static or dynamically linked, with threads, signals and sockets) under a Linux system call layer, and keeps node disks in a journaled filesystem with permissions. NMIs (nested ones too), debug traps, double faults and machine checks come in through a paranoid entry path, and every kernel stack has a guard page. |
| 🪝 **Hooks for AI agents** | Agents attach logic to `boot`, `task.start`, `tool.call`, `tool.result`, `model.before`, `model.after`, `task.exit`, `heartbeat` and `memory.pressure` in the kernel, and to `admission` and `schedule` on the control plane. Hooks see every tool argument, can observe, deny or ask a human to approve, and can be scoped to a namespace and required to carry an HMAC or Ed25519 signature. Every decision is kept in an audit log. |
| 📜 **AgentScript sandbox** | A small Forth dialect with integers, floats, strings, lists and maps, JSON, regex, `try`/`catch`, named values and a standard library. Capabilities are checked at compile time, and fuel and memory limits are enforced. Tools include `ask`, `chat`, `agent`, `kv`, `call`, `api`, `http`, `tcp`, `udp`, `ping`, `file` and `sleep`. |
| ♻️ **Agents that survive failures** | Memory lives in the control plane, private to each pod or shared within a namespace, and is replicated with HA. With `checkpoint: true` a pod that loses its node resumes on another node from its last tool call, and calls that already happened are not repeated. Per-pod tool budgets and a human-approval step keep agents in check. |
| ☸️ **Kubernetes-shaped control plane** | `akd` serves Pods, Deployments, Jobs, CronJobs, DaemonSets, StatefulSets, Services, Ingress, the Gateway API, CRDs (with CEL rules and conversion webhooks), RBAC, quotas, PDBs and more, with its own scheduler, controllers, watch, server-side apply, admission webhooks (Mutating and Validating, called over HTTPS) and ValidatingAdmissionPolicy, aggregated API servers behind APIService, API Priority and Fairness, external CSI drivers spoken to over gRPC (provisioning, attach, expansion, snapshots and restore), and HA replicated through an embedded akv (one key per object, etcd-style Raft). |
| 🧬 **Nested virtualization** | The kernel is an L1 hypervisor: AMD SVM with nested paging, or Intel VMX with EPT. `runtimeClassName: l2` forks the kernel into an isolated L2 guest for that pod. Guests run several at once on any CPU, and with `l2vcpus=N` a guest has several vCPUs that it starts itself through an emulated x2APIC (on AMD it first tries a real-mode trampoline, not yet run on real hardware, with a paravirtual boot record as fallback); a pod's `limits.cpu` sets its guest's vCPU count, and the guest kernel runs its own emulated APIC timer and receives NMIs. |
| 🌐 **Pod network** | One IPv4 /24 and one IPv6 /64 per node and dual-stack addresses per pod on an L2 network that spans hosts through a VXLAN overlay between per-host switches, encrypted and authenticated with a cluster key. On kernel nodes every pod has its own network namespace: its own source address, ports, loopback and sockets. Serving pods take HTTP, raw TCP, line-by-line TCP and UDP. Cluster DNS (A and AAAA), dual-stack ClusterIP, NetworkPolicy, Ingress, NodePort, LoadBalancer with a built-in address pool, and port-forward are built in. |
| 💬 **Live, interactive agents** | Output streams while a program runs. `kubectl exec -it POD -- sh` opens a real terminal with a POSIX-style shell (functions, loops, globs, here-docs, `$( )`, concurrent pipes, job control): line editing, history, Tab completion, window resize and Ctrl-C. Programs read lines with `stdin@` and single keys with `key@`, switch to raw mode with `tty!` and read the window size with `tty@`. `attach -i` and `logs -f` work live too. |
| 🌍 **Multi-cluster federation** | `akd --federation` spreads ordinary resources over member clusters with PropagationPolicy and OverridePolicy (divided replicas, region spread, failover and failback), and the Multi-Cluster Services API lets an agent `call` a Service in another cluster by its `clusterset.local` name through mutual-TLS gateways. |
| 🤖 **A model-side agent harness** | `akd` talks to the Anthropic Messages API and OpenAI-compatible endpoints itself (streaming, retries, rate limits, token and cost accounting, budgets), configured per namespace from a ConfigMap and a Secret. `chat` keeps conversations, and `agent` lets the model drive: its tool calls (builtin tools, words the pod exports, MCP servers) run back on the pod's node under the pod's caps, hooks and NetworkPolicy. Sessions, transcripts, usage and budgets live in the replicated control-plane state, so they survive restarts and failover, and an interrupted agent loop resumes without repeating side effects. Prometheus `/metrics` and an eval runner come with it. |
| 🔐 **Security when you need it** | HTTPS with rustls, token and client-certificate auth, ServiceAccount JWTs, CSR signing, bootstrap tokens for nodes, and RBAC. |
| 🗄️ **An etcd-style store** | `akv` speaks etcd v3 gRPC (the official `etcdctl` and Go clientv3 work) and the JSON gateway, and answers the way etcd does, on a Raft built like etcd's: pipelining, batching, PreVote, ReadIndex, membership changes. Driven by etcd's own benchmark tool on the same machine it is 1.3x to 2.5x etcd 3.6.4. |
| 🧪 **Tested against the real thing** | The official `kubectl` runs 364 checks in CI. A smoke test runs 149 checks on QEMU kernel nodes, and nested virtualization is verified under real KVM on both AMD and Intel. |

## Architecture

<p align="center">
  <img src="docs/assets/architecture.svg" alt="agent-kernel architecture: clients, the akd control plane, kernel nodes, simulated nodes and the pod network" width="100%"/>
</p>

How a pod goes from `kubectl apply` to a running agent:

```mermaid
sequenceDiagram
    autonumber
    participant U as kubectl / akctl
    participant A as akd API server
    participant S as scheduler
    participant G as node gateway
    participant K as ak-kernel (built-in agent)
    participant V as AgentScript VM
    participant H as AI agent hooks
    U->>A: apply Pod / Deployment (YAML)
    A->>S: pending pod
    S->>G: bind to a node (filter + score)
    G->>K: RUN task, program, caps, pod IP
    K->>H: task.start
    K->>V: compile (capability check), run with fuel
    V->>K: tool call (kv, ask, http, tcp, api, ...)
    K->>H: tool.call (can deny)
    K->>G: result, output, serving status
    G->>A: pod phase, logs, events
    A-->>U: watch events, kubectl logs
```

## The design in one page

1. **The kernel is the node.** There is no Linux underneath and no container runtime. `kernel/` is a bare-metal Rust kernel, and the node agent (`crates/ak-agent`) is a `no_std` library compiled into it. That agent is the kubelet. It registers, sends heartbeats, runs pods, serves ports, handles volumes and reports status over a small line protocol (`crates/ak-proto`) on a serial port or TCP. The kernel brings up every CPU, takes timer and device interrupts, and preempts: each pod gets a kernel thread, a node has one task slot per CPU by default, and the scheduler maps PriorityClass and QoS to CPU priorities.
2. **Agents are programs first.** A workload is usually AgentScript (`crates/ak-vm`), compiled and run in a sandboxed interpreter; a pod can also run a static ELF program, or an OCI image whose Linux programs run under the kernel's Linux system call layer (see [OCI container images](#oci-container-images)). Every tool needs a capability that the pod spec grants, and a program that uses an ungranted tool fails to compile. Fuel caps CPU. `limits.memory` caps memory, and the VM enforces it (OOMKilled, exit code 137).
3. **AI agents steer the kernel.** Hooks are AgentScript too. A policy agent can block `ask`, an audit agent can record every `task.exit`, and an orchestrator can submit follow-up work. Hooks run in the kernel on the hot path, not in a sidecar.
4. **Kubernetes, rewritten in Rust.** `akd` (`crates/ak-controller`) is the API server, scheduler, controllers, node gateway, cluster DNS, ingress and pod-network switch in one binary. Apart from rustls and ring it uses only std. It speaks enough of the Kubernetes API (discovery, OpenAPI v3, protobuf for every built-in kind, server-side tables with kube-apiserver's columns, watch with a resourceVersion that survives restarts and leader changes, server-side apply, strategic merge patch) for the official `kubectl` to work unmodified.
5. **Isolation by nesting.** Because the kernel is its own hypervisor, a pod with `runtimeClassName: l2` runs in an L2 guest: a copy-on-write fork of the kernel with its own memory. Tool calls cross back to L1 through hypercalls, so hooks and policy still apply.
6. **A real pod network.** Kernel nodes get a second NIC that talks to an L2 switch in `akd`. Each node owns a /24 and each pod gets its own IP, so pods on one node can share a port. Traffic between kernel nodes goes node to node. The control plane relays only between pods on different networks. Across hosts, per-host switches join into one L2 network over a VXLAN overlay; with a shared key file the overlay is encrypted and authenticated (ChaCha20-Poly1305), without one it is plaintext.

## Quick start

### 1. Prerequisites

- Rust stable. `rust-toolchain.toml` pins it and adds the `x86_64-unknown-none` target.
- `qemu-system-x86_64`. With `/dev/kvm` the nodes use KVM; without it they use TCG.
- `openssl` and `kubectl` for the kubectl part, `nc` for one example, and `etcdctl` (it comes with every [etcd release](https://github.com/etcd-io/etcd/releases)) for the akv part.

### 2. Build

```bash
git clone https://github.com/zhengjr9/agent-kernel && cd agent-kernel
cargo build --release                    # akd, akctl, ak-node-sim
(cd kernel && cargo build --release)     # kernel/target/x86_64-unknown-none/release/ak-kernel
```

### 3. Boot the kernel once

The kernel runs a built-in self-test (a small AgentScript program), prints `[selftest] PASS` and exits. QEMU then exits with status 33: the kernel reports success through the `isa-debug-exit` device, which QEMU turns into `(0x10 << 1) | 1` = 33. A failed self-test prints `[selftest] FAIL` and exits with 35.

```bash
qemu-system-x86_64 -machine q35 -cpu max -m 256M -display none -serial stdio \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel kernel/target/x86_64-unknown-none/release/ak-kernel -append "node=t selftest=1"
```

### 4. Start a cluster

```bash
# control plane: API on 127.0.0.1:8080, node gateway on 127.0.0.1:7000
./target/release/akd --dns 127.0.0.1:5353 --pod-net 127.0.0.1:47100 --node-ports 127.0.0.1 & AKD=$!

# two kernel nodes on the pod network (serial link to the gateway)
AK_PODNET=127.0.0.1:47100 ./scripts/run-node.sh kernel-1 &
AK_PODNET=127.0.0.1:47100 ./scripts/run-node.sh kernel-2 &

# no QEMU? a simulated node runs the same agent code as a host process
./target/release/ak-node-sim --name sim-a &

./target/release/akctl nodes
```

Kernel logs go to `target/nodes/<name>.log`. `scripts/run-node.sh` also reads `AK_NET=1` (virtio-net and TCP to the control plane), `AK_DISK=disk.img` (a node disk for `hostPath` and local volumes) and `AK_NODE_TOKEN` (a bootstrap token).

### 5. Run your first agent

```bash
./target/release/akctl run examples/hello.ak --wait
./target/release/akctl run examples/memory.ak --caps kv --wait     # memory kept by the control plane, private to this pod

# let AI agents police the kernel: deny the ask tool, audit every exit
./target/release/akctl hook add tool.call examples/hooks/no-ask.ak --owner policy-agent
./target/release/akctl hook add task.exit examples/hooks/audit-exit.ak --owner audit-agent
./target/release/akctl events --follow
```

Without any configuration `ask` answers with a deterministic mock. To use a real model, put an `ak-model` ConfigMap in the namespace (see [Models and the agent loop](#models-and-the-agent-loop)), or start `akd` with `AK_LLM_CMD='your-model-command'`: the question arrives on stdin and the answer is read from stdout.

### 6. Kubernetes-style workloads

```bash
A=./target/release/akctl
$A apply -f examples/manifests/rolling.yaml        # Deployment with rolling updates
$A apply -f examples/manifests/workloads.yaml      # DaemonSet + StatefulSet + CronJob
$A apply -f examples/manifests/l2-pod.yaml         # an agent inside an L2 nested guest
$A apply -f examples/manifests/pod-net.yaml        # serving pods, a Service, a NetworkPolicy
$A apply -f examples/manifests/pod-net-clients.yaml
$A get pods
$A get endpoints
$A logs allowed-client
```

## Use the official kubectl

kubectl only sends tokens over HTTPS, so restart `akd` with a certificate and a token file. The new `akd` uses the same ports as the one from step 4, so stop that one first (step 4 kept its pid in `$AKD`; use the same shell). Its store starts empty (no `--data-dir`), so the workloads from steps 5 and 6 are gone; the nodes reconnect and register again by themselves.

```bash
mkdir -p target
TOKEN=admin-$(openssl rand -hex 8)
printf '%s,alice,system:masters\n' "$TOKEN" > target/tokens.csv
scripts/gen-cert.sh target/tls 127.0.0.1 localhost

kill $AKD && wait $AKD                   # stop the step-4 akd: the new one takes its ports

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

With `--token-file` set, akctl needs the token too: `export AK_TOKEN=$TOKEN`.

A taste of the networking. Ports named `tcp-*` take raw bytes, `line-*` answer line by line, and `protocol: UDP` answers datagrams:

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
kubectl port-forward pod/echo 17000:7000 &     # raw TCP over port-forward works too
```

Open a terminal in any running pod. Arrows, history and Tab work, and anything that is not a built-in runs as AgentScript on the pod's node:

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

## akv: an etcd-style store

`crates/ak-kv` is a replicated key-value store written the way etcd is, with std only. Raft follows go.etcd.io/raft: pipelined replication with up to 256 appends in flight, batched proposals with one fsync per batch, the leader writing to disk in parallel with its followers, PreVote, CheckQuorum, ReadIndex reads, single-step membership changes with learners, leadership transfer and snapshots. The log records operations (put, delete, txn, compact, lease), applied to an MVCC state machine with revisions, history, compaction, transactions, leases and watch.

Clients speak etcd v3 gRPC or the JSON gateway, both on the client port. The gRPC side is written from scratch with std only: HTTP/2 over cleartext (h2c, what `etcdctl` uses with `http://` endpoints), HPACK, flow control, hand-written protobuf for the KV, Watch, Lease, Cluster and Maintenance services, and etcd's error codes and messages. The official `etcdctl` works: put, get (prefix, revisions, sorting, limits), del, `txn -i`, watch (history, prev-kv, compacted revisions), leases with keep-alive, member add/remove/promote, endpoint status/health/hashkv, move-leader, compaction, defrag, snapshot save. Run against a fresh etcd 3.6.4 cluster and a fresh akv cluster, 52 etcdctl commands print the same output once IDs and timings are masked (`scripts/akv-etcdctl.py`), and 46 JSON gateway requests get the same answers byte for byte (`scripts/akv-compat.py`); both run in CI.

It also has TLS for clients and peers with client certificates (rustls), etcd's auth and RBAC (`etcdctl user`, `role`, `auth`, simple tokens, client certificate CNs as users), gRPC gzip, watch fragments, `member update`, learner promotion only once a learner has caught up (and `--auto-promote-learners`), periodic compaction, etcd's HashKV algorithm, lease checkpoints, and `snapshot save` in etcd's bbolt format: `etcdutl snapshot restore` builds an etcd data directory from an akv snapshot and `akv --restore-snapshot` restores from etcd's. Big snapshots go to a lagging member in chunks over their own connection. `scripts/akv-ext-test.sh` checks these against etcd 3.6.4.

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

Measured on one 4-vCPU VM, 3 replicas each, fsync on, one cluster running at a time (`scripts/akv-bench.sh`). Both are driven by etcd's own `benchmark` tool over gRPC; the last column is akv's JSON gateway driven by the much lighter `akv-bench` client:

| Scenario | akv req/s (gRPC) | etcd req/s (gRPC) | akv / etcd | akv req/s (JSON, akv-bench) |
|---|---:|---:|---:|---:|
| Writes, 1 client | 1,472 | 1,052 | 1.4× | 1,923 |
| Writes, 100 clients | 20,525 | 10,069 | 2.0× | 32,727 |
| Writes, 1000 clients | 43,260 | 17,424 | 2.5× | 38,003 |
| Compare-and-put txn, 100 clients | 18,259 | 9,594 | 1.9× | 26,872 |
| Linearizable reads, 1 client | 2,755 | 1,664 | 1.7× | 3,679 |
| Linearizable reads, 100 clients | 28,491 | 21,712 | 1.3× | 78,772 |
| Linearizable reads, 1000 clients | 76,329 | 40,169 | 1.9× | 58,417 |
| Serializable reads, 100 clients | 44,179 | 30,964 | 1.4× | 145,565 |

With the same client on both sides, that is 1.3x to 2.5x etcd, not 100x: every replica still has to fsync and wait for a network round trip, as etcd does. Up to 100 clients akv's gRPC numbers are below its JSON ones: the Go benchmark client itself needs tens of microseconds of CPU per request on a 4-core box shared with three replicas, and gRPC costs akv more per request than HTTP/1.1 (HTTP/2 frames, HPACK, and an extra write to acknowledge the PING the client sends with almost every response). There is no TLS or auth yet, and the snapshot that `etcdctl snapshot save` stores is akv's own format, not a bolt file. Full details are in docs/DESIGN.md section 6.5.

## AgentScript at a glance

```forth
: sq dup * ;                         \ define a word
10 0 do i sq . loop                  \ 0 1 4 9 ... 81
"hello from " node cat emit          \ node is the current node's name
1.5 2 * .                            \ floats: 3.0
[ 3 1 2 ] sort >json emit            \ lists and JSON: [1,2,3]
{ "name" "ada" } "age" 36 put        \ maps are values; put returns a new map
[ 1 2 3 ] for dup * . next           \ iterate over a list (or a map's keys and values)
"a,b,c" "," split "-" join emit      \ strings: split join find replace slice upper trim ...
"id=42" "id=(\\d+)" match 1 get     \ regex captures: "42"
10 -> n  n n * .                     \ named values (local inside a word)
try "q" ask emit catch error-msg emit end   \ a failing tool call is an error value you can catch
"runs" kv@                           \ this pod's memory, kept by the control plane  (caps: kv)
"@team/plan" kv@                     \ a scope shared in the namespace (spec.agent.memory)
"chat" "user" "hi" hist+  "chat" 10 hist@   \ conversation history
"what next?" ask emit                \ ask the control plane's model  (caps: ask)
"c" "hi, I am Ada" chat drop "c" "who am I?" chat emit   \ a conversation kept by akd (caps: ask)
"tidy up the kv store" agent emit    \ the model drives, calling the tools the pod offers (caps: ask)
"TOKEN" env@                         \ env, ConfigMaps, Secrets
"GET" "/api/v1/namespaces/default/pods" "" api   \ the cluster API as the pod's ServiceAccount (caps: api)
"GET" "http://greeter/hello" "" http emit        \ HTTP by Service name via cluster DNS (caps: http)
"redis:6379" "PING" tcp emit                     \ raw TCP: send, half-close, read to the end (caps: tcp)
"dns-svc:53" "query" udp emit                    \ one UDP datagram out, the first reply back (caps: udp)
"/data/a.txt" "hi" file!                         \ write to a mounted volume
```

Every program starts with a small standard library (`nip tuck -rot 2dup neg abs min max sum first last assert error-msg ...`). Strings are up to 64 KiB by default (`spec.agent.maxString` raises it to 1 MiB). Hooks read the whole event with `event`, and leave `0` to deny or `"approval: why"` to ask a human:

```yaml
spec:
  agent:
    checkpoint: true                 # resume on another node from the last tool call
    budgets: {ask: 3, "*": 100}      # at most 3 ask calls, 100 tool calls in all
    approval: [http]                 # every http call waits for: akctl approval approve ID
    memory: {scope: team}            # share memory with the team's pods in this namespace
```

```bash
akctl approval ls                    # pending tool calls (kubectl get --raw /approvals works too)
akctl approval approve 3 --note ok   # or deny; the decision and who made it go to the audit log
akctl audit                          # hook denials, approvals, budgets, hook registrations
akctl memory ls                      # memory scopes; memory get / history / rm
akctl -n team-a hook add tool.call policy.ak --sign ci:SECRET   # namespaced, signed hook
```

## Models and the agent loop

The model is reached from `akd`, never from the kernel: a pod's `ask`, `chat` and `agent` go over the node link, and keys stay in the control plane. Configure a namespace with an `ak-model` ConfigMap (`ak-system/ak-model` is the cluster default) and keep the key in a Secret:

```yaml
apiVersion: v1
kind: ConfigMap
metadata: {name: ak-model}
data:
  provider: anthropic                 # anthropic | openai (any compatible server) | cmd | mock
  model: claude-sonnet-4-5
  apiKeySecret: model-key/apiKey      # Secret name/key in the same namespace
  maxTokens: "1024"
  stream: "true"                      # SSE; text streams into the pod's live output
  retries: "3"                        # 429, 5xx and timeouts, with backoff and Retry-After
  rateLimitPerMinute: "30"
  priceInputPerMTok: "3"              # USD per million tokens, for cost accounting
  priceOutputPerMTok: "15"
  budgetUSD: "5"                      # per namespace; podBudgetUSD / podBudgetTokens per pod
  budgets: "namespace/daily/usd=2, model/monthly/tokens=5000000, pod/rolling-24h/calls=200"   # scope/period/unit=limit: total, daily, monthly, rolling-Nh/Nd, billing
  billingCycleDay: "15"               # the "billing" period starts on this day of the month (UTC)
  tokensPerMinute: "40000"            # estimated tokens per minute per namespace, on top of rateLimitPerMinute
  contextTokens: "16000"
  contextStrategy: summarize          # trim the oldest turns, or summarize them
  tools: kv,file,notify               # builtin tools the model may call
```

A pod picks what the model may use with annotations (they can narrow limits, not raise them or change the endpoint):

```yaml
metadata:
  annotations:
    model.ak.dev/words: "triple(n:int): multiplies n by three"   # AgentScript words exported as tools (typed arguments)
    model.ak.dev/mcp: "docs=http://mcp.internal:8080/mcp"    # MCP servers (streamable HTTP)
spec:
  caps: [ask, kv, http]
  program: |
    : triple ( n -- 3n ) num 3 * ;
    "Store 14 under key n, triple it and report the result." agent emit
```

`agent` sends the tools to the model as function definitions and loops until the model answers, `maxSteps` is reached or the budget runs out. Each tool call goes back to the pod's node (`TOOLCALL`), where the agent checks the pod's caps again and runs it through the usual path, so `tool.call` hooks, NetworkPolicy and volume mounts apply; calls to MCP servers are authorized on the node and sent by `akd`. When the model asks for several calls in one turn, the independent ones run at the same time (on the node, one thread per call) and calls that touch the same key, path or URL keep the model's order; results always go back in the model's order. AgentScript's `par` runs a list of quotations concurrently in the same way, with budgets, hooks, approvals and idempotency keys applied to every call. Every step lands in the pod's transcript:

```bash
akctl transcript agent-loop          # model calls, tool calls, tokens, cost, latency, one trace id per run
akctl usage                          # calls, tokens and cost per namespace, pod and model: total, today, this month
akctl budgets                        # each budget: used, remaining, when it resets, EXHAUSTED
akctl sessions                       # chat conversations; session <pod> [conv] shows one, session rm deletes
akctl agentruns                      # ask/chat/agent requests in flight and the step each loop is at
curl -s 127.0.0.1:8080/metrics       # Prometheus: requests, errors, retries, tokens, cost, latency, tool calls
akctl eval examples/evals/agent.eval # run a set of agent tasks and score them (works with the mock)
```

Conversations, transcripts (with `transcriptMaxSteps` / `transcriptRetentionSeconds` limits), usage ledgers, budgets and rate-limit windows are part of the control-plane state: they are saved with `--data-dir` and replicated with HA, so an exhausted budget stays exhausted across a restart or failover. An agent loop that is running when `akd` restarts or fails over picks up from its last completed step once the node resends the request; a side-effecting tool call is committed before it is sent and is never run twice, and one whose result was lost ends the loop with an `outcome unknown` error the program can `try`. Token counts are estimated per model family (cl100k, o200k, Claude, Llama, Qwen, Gemma, DeepSeek...) and the context window comes from a per-model table; MCP servers can also speak the legacy HTTP+SSE transport or run as stdio commands registered in `ak-system`, and their notifications, resources, prompts and sampling requests are handled; with `tools: model, terminal, agents` the model can ask the model, run a nested agent, use the terminal and reach other agents; `akctl eval` can have the model grade answers (LLM-as-judge) over several samples. Pods declare skills with `agent.ak.dev/skills`; they find each other with `agents`, talk over a per-namespace message bus (`pub`, `sub`, `recv`, `request`, `reply`, work queues), hand work over with `handoff`, and `delegate` starts a child agent whose budget is carved from the parent's. Every model step is recorded as a decision, and `akctl replay` asks the model again with the same history to show where another model or prompt would decide differently. Approvals can have several levels and approvers, with signed webhook notifications and a `kubectl get approvals` resource, and an `ak-tools` ConfigMap sets tool quotas across pods and time windows. Limits: budgets are not reconciled with the provider's bill; every model call and side-effecting tool call waits for a write or a commit; token counts are estimates; tool calls on a node run one at a time; replays reuse the recorded tool results.
```bash
akctl agents --skill summarize                 # running agents that advertise a skill (agent.ak.dev/skills)
akctl bus publish news "hello"                 # the namespace's message bus; akctl bus [topic] reads it
akctl replay agent-loop --config other-model   # replay the recorded decisions with another model config; no tool runs
akctl toolquotas                               # tool quotas across pods and time windows (ak-tools ConfigMap)
kubectl get approvals                          # multi-level approvals; kubectl patch approval approval-5 decides
``` See "模型与 Agent harness" in docs/DESIGN.md for the full list. `examples/manifests/model-config.yaml` and `examples/manifests/agent-loop.yaml` are ready to apply.

## Pods across hosts

To span hosts, run a switch on every host (`akd --pod-net` where the control plane runs, `ak-podnet` elsewhere) and list the other hosts as peers. Give all of them the same key file and the traffic between hosts is encrypted and authenticated; without `--pod-net-key` / `--key` the overlay is plaintext VXLAN and only filtered by peer address:

```bash
head -c 32 /dev/urandom | base64 > podnet.key     # copy the same file to every host
# host A (10.0.0.1, control plane)
./target/release/akd --pod-net 127.0.0.1:47100 --pod-net-overlay 0.0.0.0:4789 --pod-net-peer 10.0.0.2:4789 --pod-net-key podnet.key &
# host B (10.0.0.2)
./target/release/ak-podnet --listen 127.0.0.1:47100 --overlay 0.0.0.0:4789 --peer 10.0.0.1:4789 --key podnet.key &
```

The key file is re-read every 2 seconds. It may hold two keys, one per line: hosts send with the first and accept both, which lets you rotate keys in three steps without a restart (see "覆盖网络的加密和认证" in docs/DESIGN.md). The key is shared by the whole cluster: there is no per-host identity and no forward secrecy. `scripts/podnet-crypto-test.sh` and `scripts/smoke.sh` run this setup on one machine.

## Pod network namespaces, IPv6 and LoadBalancer

On kernel nodes every pod gets its own network namespace while it runs: its own interface (MAC, IPv4 and IPv6 address, neighbour tables), port space and socket table, bridged to the node's pod NIC. Connections a pod opens on the pod network leave from the pod's own address, so the other side's `REQUEST_PEER` and NetworkPolicy `ipBlock` rules see the pod, not the node. Two pods on one node can both listen on 8080, and `127.0.0.1` / `::1` reach only the pod itself. Traffic to addresses outside the pod network still leaves with the node's address. Simulated nodes keep a simpler model: they bind the pod's address for outgoing connections but share ports and loopback with the host.

The pod network is dual-stack: node *k* also gets `fd00:10:244:k::/64`, and pod `10.244.k.h` also gets `fd00:10:244:k::h`. Services take `ipFamilyPolicy`, `ipFamilies` and `clusterIPs` (IPv6 ClusterIPs come from `fd00:10:96::/112`), cluster DNS answers AAAA and `ip6.arpa`, each address family has its own EndpointSlice, and `http`, `tcp`, `udp` and the `ping` tool (caps `ping`) work over IPv6 across the overlay.

`type: LoadBalancer` is handled by a built-in, MetalLB-like controller. It hands out addresses from `--lb-pool` and the ConfigMap `kube-system/akd-loadbalancer`, honours `loadBalancerIP` and `loadBalancerClass`, writes `status.loadBalancer.ingress`, leaves a Service `<pending>` when the pool is empty and frees the address when the Service goes away. `akd` then listens on each assigned address and forwards TCP and UDP to the endpoints. With `externalTrafficPolicy: Local` the pod sees the client's address and only endpoints on nodes attached from the `akd` host are used. With `Cluster` (the default) the client's address is hidden:

```bash
./target/release/akd --lb-pool 127.13.0.10-127.13.0.20 &   # 127/8 is on loopback: no root needed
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
akctl get svc web                    # EXTERNAL-IP 127.13.0.10; clusterIPs has an IPv4 and an IPv6 address
curl http://127.13.0.10/
```

`akd` never changes the host's network configuration. In a real deployment, add the pool's addresses to an interface on the `akd` host, or enable `ip_nonlocal_bind` and route them to it. There is no ARP or BGP announcement. `scripts/netns-test.sh` runs all of this on two QEMU kernel nodes; see "每个 Pod 一个网络命名空间", "IPv6（双栈）" and "LoadBalancer" in docs/DESIGN.md for the limits.

## Multi-cluster federation

`akd --federation NAME` turns akd into a federation control plane, modelled on Karmada and the Kubernetes Multi-Cluster Services API (KEP-1645). It keeps akd's API, RBAC, watch and persistence but runs no nodes and no workload controllers: you submit ordinary resources there together with a `PropagationPolicy`, and the federation creates, updates and deletes them in the member clusters, reports their status back and moves replicas away from a cluster that fails.

```bash
# three ordinary akd clusters, each with a federation gateway, and a federation control plane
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
# web-fed.yaml: 8 replicas divided 4/2/2, a different greeting in the eu cluster, moved away after 30s of failure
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
./target/release/akctl get deployments       # the federation's Deployment shows the global READY count
```

A Service exported from one member is reachable from the others by its `clusterset.local` name. Pod networks stay per cluster: the caller's akd sends the request to the exporting cluster's federation gateway over mutual TLS, with a gateway certificate that the federation CA issued to each member when it joined.

```bash
printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: greeter}\n' \
  | ./target/release/akctl --server 127.0.0.1:19180 apply -f -     # export greeter from m1
# in m3: "greeter.default.svc.clusterset.local" "hi" call emit   resolves to the ServiceImport's IP and runs in m1
```

What is covered: a cluster registry with health and capacity, propagation of built-in resources, custom resources, RBAC, NetworkPolicies and AI agent Hooks, placement by names, labels and region/zone spread, duplicated or divided replicas (static weights, available capacity, aggregated), per-cluster overrides (program, image, env, labels, JSON pointer), aggregated status, conflict handling, failover with graceful eviction and a choice to move back or stay, ServiceExport/ServiceImport with cluster DNS, cross-cluster `call` and `http`, NetworkPolicy checks on callers from other clusters, clean unjoin, and since then: a highly available federation control plane (controllers run on the leader only), drift correction on every field, Jobs and CronJobs divided by parallelism and completions, ClusterOverridePolicy and ClusterResourceBinding, policy choice by selector specificity, `propagateDeps`, endpoint clusters chosen by weight, topology or latency, cluster-directed names, headless imports with one address per cluster, `<pod>.<cluster>.<svc>.<ns>.svc.clusterset.local` names and SRV records, the caller's egress NetworkPolicy on cross-cluster calls, and gateway keys generated in each member with the federation only signing CSRs, rotation at two thirds of the lifetime, and revocation (`akctl fed revoke`, and on unjoin), request/response TCP and UDP across clusters, and pull-mode members that connect out to the federation over a tunnel, so the federation needs neither their address nor a token. Trust is per cluster: a member's gateway vouches for the identity of its own pods. There is no pod-to-pod network across clusters: traffic goes through the gateways. docs/DESIGN.md section 6.6 has the APIs, the data path, the failover rules and the full list of what is missing. `scripts/multicluster-test.sh` runs a federation and three member clusters on one machine.
## The kernel: memory, user programs, disks, devices

The kernel manages all of the VM's memory: a frame allocator over the PVH memory map, its own 4-level page tables (W^X kernel sections, guard pages under every stack, no null page), and a heap that grows from frames. The layout does not depend on the amount of RAM: physical memory is direct-mapped with 1 GiB pages up to the 4-level limit of 128 TiB, and kernel stacks live in their own higher-half region, so they keep guard pages on any size (`scripts/bigmem-test.sh` boots 600 GiB and 2 TiB guests whose memory QEMU allocates on demand). It runs static ELF programs as ring-3 processes with their own address spaces, and user programs own the whole low half of the address space (from 64 KiB, so programs linked at 0x400000 load): the kernel is reached through a higher-half alias, and every entry and exit switches CR3 as Linux's KPTI does (KASLR puts that alias and the kernel stack region in random higher-half slots on every boot; `nokaslr` turns it off), keeps node disks in a journaled filesystem with directories and permissions, and finds virtio-rng, virtio-vsock and ACPI at boot. Entry into and out of the kernel is hardened the way Linux does it: NMIs, machine checks, debug traps and double faults run on their own IST stacks and decide whether to `swapgs` by reading `MSR_GS_BASE` (so one that lands between SYSCALL and its `swapgs`, or between `swapgs` and `iretq`, still sees the right per-CPU data), nested NMIs are folded into a re-run of the outer one, a faulting `iretq` back to user mode is turned into a user fault, and a kernel stack overflow becomes a double fault with a crash record instead of a triple fault.

A pod can run an ELF program instead of AgentScript:

```yaml
apiVersion: v1
kind: Pod
metadata: {name: hello-elf}
spec:
  binary: /bin/hello                # a path inside one of the pod's volumes
  args: ["exit=7"]
  securityContext: {runAsUser: 1000}
  volumes: [{name: bin, hostPath: {path: /opt/bin}}]
  volumeMounts: [{name: bin, mountPath: /bin, readOnly: true}]
```

- Build programs with the `no_std` runtime in `kernel/user` (`cd kernel/user && cargo build --release`; they are static PIEs). Put one on a node disk image with `./target/release/akfs put node.img /opt/bin/hello kernel/user/target/x86_64-unknown-none/release/hello --mode 755` before the node boots, or store it base64-encoded in a ConfigMap.
- The program's output is the pod log and its exit code is the container's `exitCode`. A process that touches kernel memory, dereferences null or runs a privileged instruction is killed (exit 139) and the node keeps running. CPU time (fuel: 1 = 10 µs) and `limits.memory` are enforced; the same 100 Hz APIC timer that preempts kernel threads stops busy loops.
- System calls: write (the log), read (stdin from `attach -i`), sleep, yield, grow memory, time, random, file operations on hostPath and local volumes (checked against `runAsUser`), and `tool`, which calls the agent's tools with the same capability checks as AgentScript.
- A pod can hold several processes and threads: copy-on-write `fork`, `exec`, `wait`, threads with their own `PT_TLS` block and FS base, `futex_wait`/`futex_wake`, signals (handlers, masks, `kill`, Linux default actions, a SIGSEGV handler gets the fault address), pipes, and file descriptors with offsets (`open`, `lseek`, `dup2`, `fstat`, `fsync`, `O_APPEND`, `O_CLOEXEC`). `clock_gettime` runs in the vDSO, and threads share the pod's CPU time by nice value. The pod's first process acts as PID 1: orphans are re-parented to it, and the pod ends when it exits.
- Node disks use akfs v2: directories, owner/group/mode, hard links, symbolic links, atomic rename, socket files, a metadata journal, copy-on-write data, a write-back page cache with readahead (flushed on fsync, sync, unmount, power-off and after 5 s, each file in one journaled transaction) and relatime access times, so killing QEMU in the middle of a write leaves a consistent disk and everything fsync'ed. Linux programs get POSIX record locks, OFD locks and `flock` on it, seen across pods that share a hostPath. Old akfs v1 disks are migrated on first mount. `akfs mkfs|put|get|ls|fsck|crash` works on images from the host.
- Devices found at boot are node labels (`ak.agent/dev.virtio-rng`, `ak.agent/dev.acpi`, …) and `ak.agent/feat.usermode`. `akctl node poweroff NODE` (or `reboot`) shuts the VM down through ACPI. `AK_LINK=vsock` makes `run-node.sh` use virtio-vsock for the control-plane link (with `scripts/vsock-bridge.py` on the host); `AK_MEM` sets the VM's memory.
- A kernel panic or fault prints the registers and a backtrace (with function names: `run-node.sh` passes the kernel's symbol table as an initrd), writes a crash record to the node disk, and is reported on the next boot as a node event (`akctl node crash NODE` shows it).

Limits: all processes and threads of a pod take turns in the pod's one kernel thread (M:1), so they never run on two CPUs at once; there is no job control, `mmap`, `poll` or socket, and the system call numbers are the kernel's own (not Linux-compatible); OCI image containers (next section) use the Linux system call numbers instead. The pod's thread runs outside the node agent's big lock and is preempted like any other thread. KASLR moves only the higher-half alias and the kernel stacks; the kernel image itself is not relocated. The vsock link has not been exercised where no `/dev/vhost-vsock` exists. Machine checks are handled per CPU (no cross-CPU rendezvous, no poisoned-page recovery), and the x2APIC path and Intel's ring-0 `iretq` fault are only exercised on CI's KVM runners (QEMU TCG has neither). See "内存管理", "用户态进程和系统调用", "进出内核的边界", "设备", "文件系统" and "崩溃处理" in docs/DESIGN.md.

## OCI container images

A Pod with ordinary `containers: [{image, command, args, env, workingDir}]` (no `program`, no `binary`) runs that image's program on a kernel node:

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

- `akd` pulls the image (it has HTTPS egress; the kernel has no TLS): Docker Registry v2 / OCI distribution, an image index or manifest list resolved to linux/amd64, then the manifest, the config and the layers (gzip or plain tar). Bearer tokens and Basic auth use credentials from `imagePullSecrets` (`kubernetes.io/dockerconfigjson`). Every blob's sha256 is checked, and blobs are cached by digest in `--image-cache` (default `--data-dir`/images). The layers are stacked, with whiteouts and opaque directories, into one root-filesystem archive. `localhost`, `127.*` and `--insecure-registry` hosts use plain HTTP.
- `imagePullPolicy` (Always, IfNotPresent, Never) has Kubernetes's defaults. A failed pull shows as `ErrImagePull`, then `ImagePullBackOff` (5 s, doubling up to 2 min), with `Pulling`, `Pulled`, `Failed` and `BackOff` events. `containerStatuses[].imageID` is `name@sha256:…` of what was resolved.
- The node fetches the archive from `akd` over its control link in chunks, checks its sha256, keeps it in memory (96 MiB cache) and unpacks it into an in-memory root filesystem for each pod. The pod's volumes are mounted on top: hostPath and local on the node disk, ConfigMap, Secret, PVC and emptyDir through the control plane.
- The program runs under a Linux x86_64 system call layer of about 170 calls. Static and dynamically linked programs load, PIE or linked at the traditional 0x400000: for `PT_INTERP` the image's own `ld.so` is loaded and maps `libc.so.6` and the other libraries itself with `mmap` (`MAP_PRIVATE`, `MAP_FIXED`) and `mprotect`. Files and directories, pipes, `poll`/`select`/`epoll`, `/proc` (`self/exe`, `self/maps`, `cpuinfo`, `meminfo` and more), `/dev/null`, `/dev/zero`, `/dev/urandom`, and the kubelet-managed `/etc/hostname` and `/etc/hosts` are there. Entrypoint, Cmd, Env and WorkingDir follow Kubernetes's override rules. stdout and stderr are the pod log (live while it runs), the exit code is `exitCode`, and `restartPolicy` (Always by default, OnFailure, Never) restarts the container with CrashLoopBackOff, `restartCount` and `lastState`.
- Threads and processes run in parallel on the node's CPUs: each Linux thread is a kernel thread. `clone` with `CLONE_THREAD`/`CLONE_VM`/`CLONE_SETTLS`/`CLONE_CHILD_CLEARTID` gives pthreads and Rust's `std::thread` (each thread has its own FS base and FPU state), `futex` waits and wakes with timeouts, and `fork`, `vfork`, `execve`, `wait4` and pipelines run concurrently. `exit` ends one thread and `exit_group` the process.
- Signals work as on Linux: `rt_sigaction` with `sa_restorer` and Linux's signal frame, `rt_sigreturn`, masks, `kill`/`tgkill`, `sigaltstack`, `SA_RESTART`, SIGCHLD, SIGPIPE, alarms, and CPU faults as SIGSEGV/SIGILL/SIGFPE. A process killed by a signal exits with 128+n. Deleting the pod sends SIGTERM to pid 1, then SIGKILL after `terminationGracePeriodSeconds` (30 s by default); like a container's init, pid 1 ignores signals it has no handler for.
- Sockets: AF_INET and AF_INET6 TCP and UDP in the pod's own network namespace, with `bind`, `listen`, `accept4`, non-blocking `connect`, `send`/`recv`, `sendmsg`/`recvmsg`, `sendmmsg` and socket options. `127.0.0.1`, `::1` and the pod's own IP connect inside the pod (a listener bound to `127.0.0.1` stays private to it). Connecting to a ClusterIP asks the control plane for an endpoint, checked against NetworkPolicy. An image pod with `containerPort` listens itself: it is a Service endpoint, reached directly by pods on the pod network, and through the control plane by AgentScript pods off it, `services/proxy` and `kubectl port-forward`.
- Names: the runtime writes `/etc/resolv.conf` as the kubelet does (`dnsPolicy` ClusterFirst, Default or None, merged with `dnsConfig`: the node-local name server `169.254.20.10`, `<ns>.svc.cluster.local svc.cluster.local cluster.local`, `ndots:5`), adds `hostAliases` to `/etc/hosts` and an `nsswitch.conf` if the image has none. UDP and TCP queries to `169.254.20.10:53` are taken at the socket layer and answered by the cluster DNS through the control link (A, AAAA, SRV, PTR, headless Services, ExternalName, upstream forwarding), so glibc's `getaddrinfo`, `getent` and Rust's `TcpStream::connect("web:80")` find Services by name.
- AF_UNIX stream, datagram and seqpacket sockets on paths in the container's filesystem or in the abstract namespace, `socketpair`, `SCM_RIGHTS` fd passing, `SCM_CREDENTIALS`, `SO_PEERCRED` and `shutdown`, between the threads and processes of a pod and between its containers; `eventfd`, `timerfd` and `signalfd`; all of them work with `poll` and `epoll`.
- Multi-container pods: `initContainers` run in order, sidecars (init containers with `restartPolicy: Always`) keep running until the main containers finish and then get SIGTERM, and all of `containers[]` run together. Each container has its own image, root filesystem, pid namespace, environment, mounts and memory limit; the containers share the pod's network namespace (`127.0.0.1` reaches a sidecar), its volumes (one emptyDir can be mounted at different paths) and AF_UNIX names. The node restarts containers per `restartPolicy` with the kubelet's back-off, and `akd` reports `initContainerStatuses`, `containerStatuses` with `restartCount` and `lastState`, and serves `kubectl logs -c`, `--previous` and `-f` per container. Every container, sidecars included, has its own readiness, liveness and startup probes and `postStart`/`preStop` hooks: a container's readiness sets its `ready` and the pod's `Ready`, a failing liveness probe makes the node restart just that container, and on deletion each running container's `preStop` runs before the node sends SIGTERM.
- `kubectl run --image` and `kubectl create deployment|job|cronjob --image` work. Kernel nodes carry the label `ak.agent/feat.oci`, and the scheduler places image pods only there (simulated nodes don't have it).

`fork` is copy-on-write, `MAP_SHARED` mappings are shared between processes, `clock_gettime` and friends run in a vDSO, SIGSTOP/SIGTSTP/SIGCONT stop and continue processes, `inotify` reports the pod's own file changes, threads share CPU time by `requests.cpu` and are capped by `limits.cpu`, containers reach IPv4 addresses outside the cluster through source NAT on the node's uplink (on a node without one, TCP connections are relayed by `akd`), with NetworkPolicy egress rules applied, process-shared mutexes, condition variables and semaphores work on shared mappings, a mapping past the end of its file raises SIGBUS, and CPUs with FSGSBASE let programs use `rdfsbase`/`wrgsbase`. Limits: swap is LimitedSwap for Burstable pods on nodes with a swap disk, with synchronous writes and no zswap; on a node without an uplink only TCP leaves the cluster, one control-link round trip per send and receive; a multi-container pod is scheduled by its first container's requests, and its containers get SIGTERM at the same time when it is deleted. DNS queries are handed to the control plane at the socket layer rather than sent to a name server on the pod network, and `dnsPolicy: Default` means the cluster DNS's upstream. AF_UNIX socket files can be created in the container's own filesystem and on node-disk volumes, not on control-plane volumes. musl, busybox `nslookup` and Go's resolver have not been tried. Requests forwarded to a container listening itself are one request per connection, with text bodies. Go programs have not been tried. The image goes to the node over the control link (a serial link moves about 100 KB/s under TCG, so use the virtio-net link for big images) and is kept whole in memory, at most 512 MiB. A container's environment variable `AK_STRACE=1` logs its system calls to the node log. docs/DESIGN.md "OCI 容器镜像" has the details.

## Repository layout

```
kernel/                    bare-metal kernel (no_std): boot, memory and paging, processes and syscalls, VFS, drivers, smoltcp, L1 hypervisor
kernel/user/               no_std runtime and test programs for user-mode ELF pods
crates/ak-agent            built-in node agent = kubelet, plus the AI hook bus (no_std)
crates/ak-linux            root-filesystem archive, in-memory filesystem and the file side of the Linux syscall layer for OCI images (no_std, shared by the kernel and akd)
crates/ak-vm               AgentScript compiler and sandboxed interpreter (no_std)
crates/ak-proto            node <-> control-plane line protocol, DNS codec and the akfs v2 filesystem (no_std), plus the akfs host tool
crates/ak-controller       akd and akctl: API server, scheduler, controllers, gateway, DNS, ingress,
                           multi-cluster federation (src/fed/) and multi-cluster services (src/mcs.rs)
crates/ak-node-sim         simulated node: the same agent code in a host process
crates/ak-kv               akv: etcd-style replicated store (Raft, MVCC, WAL) and akv-bench
examples/                  tasks, hooks, and manifests for akctl and kubectl
scripts/                   run-node.sh, gen-cert.sh and the test suites
deploy/docker-compose.yml  a local cluster from the published images
docs/DESIGN.md             the full design (in Chinese), with covered and not-covered lists
```

## Testing and CI

| Script | What it checks |
|---|---|
| `cargo test --workspace` | Unit tests for the VM, agent, protocol and controller, including the model clients, SSE parsing, retries, MCP and the harness |
| `scripts/kernel-test.sh` | 55 checks on the kernel itself: memory sizes, frame allocator and paging, KASLR layouts that change between boots (fixed with `nokaslr`), user-mode ELF pods with output and exit codes, a 26-check process-model program (fork, exec, wait, pipes, descriptors, threads with TLS, futexes, signals, vDSO) nice-weighted CPU shares and SIGTERM on pod deletion, process-local syscalls that skip the node agent's big lock, a process writing kernel memory killed while the node keeps running, syscalls, virtio-rng, ACPI power-off and reboot, crash dumps and crash records, killing QEMU mid-write then remounting (also with buffered appends, fsync and rename through the write-back cache), v1 disk migration, directories and permissions through hostPath, and the vsock link where `/dev/vhost-vsock` exists |
| `scripts/smoke.sh` | 149 checks: the full Kubernetes API path on QEMU kernel nodes, with auth, RBAC, persistence, restarts, on-disk volumes, L2 pods, the encrypted cross-host pod network, raw TCP, UDP, NodePort and the terminal |
| `scripts/podnet-crypto-test.sh` | 23 checks on the overlay encryption without QEMU: no plaintext on the wire, replayed and tampered packets dropped, wrong keys shut out, key rotation without losing a frame |
| `scripts/netns-test.sh` | 49 checks on two QEMU kernel nodes on two "hosts": pods' own network namespaces (their own source address seen by the server and by NetworkPolicy, the same port on one node, private loopback), IPv6 pod-to-pod http, TCP, UDP and ping across the overlay, dual-stack and IPv6-only Services, AAAA and `ip6.arpa`, IPv6 EndpointSlices, IPv6 `ipBlock`, and LoadBalancer allocation, forwarding (TCP and UDP), `Local` and `Cluster`, release and `<pending>` |
| `scripts/nodeport-test.sh` | 36 checks on NodePort served on every node's own address: two simulated nodes on their own loopback addresses (`--node-ip`) and a QEMU kernel node reached through QEMU's hostfwd and on its pod network address; Cluster spreads over all nodes' pods and hides the client address, Local uses only the receiving node's pods, keeps the client address and answers 503 without one, `sessionAffinity: ClientIP` across nodes, NetworkPolicy ipBlock, line-based TCP and UDP, `akd`'s own node ports unchanged, ports closed when the Service goes, and with `akd` stopped the nodes keep forwarding from their endpoint tables (Local, Cluster across simulated nodes, affinity, ipBlock, line-based TCP, UDP, the kernel node's uplink) |
| `scripts/svcpar-test.sh` | 25 checks on a simulated node and a 2-CPU QEMU kernel node: requests to one serving pod and to pods on two nodes run concurrently (8 requests of 500 ms each in about 0.5 s, through `services/proxy` and to the pod address), a per-pod concurrency limit from an annotation, 503 backpressure past the queue, 504 after a per-request timeout with the handler stopped, ordered lines on one connection, running requests finishing when the pod is deleted |
| `scripts/kubectl-test.sh` | 364 checks with the official `kubectl` against `akd` over HTTPS, including server-side dry runs (`--dry-run=server`, `kubectl diff`) that change nothing and object uids (random UUIDs, new on recreate, kept across restarts) |
| `scripts/webhook-test.sh` | 45 checks with the official `kubectl` against a fake HTTPS AdmissionReview server: JSONPatch mutations, denial messages and warnings, rules with subresources, namespace and object selectors, `matchConditions`, reinvocation, `failurePolicy` Ignore and Fail when the server is down, timeouts, `caBundle`, Service references, dry run and `sideEffects`, pods, `deployments/scale` and custom resources |
| `scripts/k8s-work-test.sh` | 82 checks with the official `kubectl` on workloads, scheduling, networking and kubectl: exec, attach, cp and port-forward over the legacy SPDY/3.1 upgrade; Gateway API (class, gateway and listener status, 3:1 weighted backends, header, regex, method and query matches, redirects and rewrites, an HTTPS listener terminating TLS with a Secret by SNI, cross-namespace `allowedRoutes`); scheduling gates; RuntimeClass with pod overhead in scheduling and quota; StatefulSet `ordinals.start`; NetworkPolicy UDP, TCP and SCTP ports with `endPort`; EndpointSlice zone hints and `PreferSameNode`; `kubectl cp` of binary files and hostPath volumes both ways; `kubectl debug -it` ephemeral containers; preemption for pod anti-affinity |
| `scripts/k8s-api-test.sh` | 65 checks with the official `kubectl` on the API machinery, against a fake HTTPS extension server: ValidatingAdmissionPolicy (bindings, parameters, `messageExpression`, Deny, Warn and Audit with `auditAnnotations`, `namespaceSelector`, `parameterNotFoundAction`); a CRD conversion webhook (writes and reads in both versions, the storage version and `storedVersions`, printer columns, merge patch, scale, replace and watch across versions, server-side apply whose managedFields keep each version's apiVersion and field names, failures and a wrong `caBundle`); an aggregated API server behind an APIService (availability, discovery merge, `kubectl apply` and `get` through the proxy, `X-Remote-User` and `X-Remote-Group`, RBAC before proxying, 503 when unavailable); API Priority and Fairness (mandatory objects, `Dangling`, `X-Kubernetes-PF-*` headers, exempt `system:masters`, queuing in a shuffle-sharded hand, 429 when queues are full or on Reject); `fieldValidation` Strict, Warn and Ignore on nested fields; and CBOR request and response bodies, including server-side apply |
| `scripts/k8s-machinery-test.sh` | 28 checks with the official `kubectl` and curl, plus 24 with client-go v0.35.0 (`scripts/k8s-pb-probe`): protobuf responses, lists, errors and watch streams read by `kubectl describe` and `kubectl events -w`, a protobuf request body for a kind without a hand-written decoder, custom resources answered like kube-apiserver (406 with a protobuf Status when protobuf comes first, 400 for protobuf bodies), CRDs and APIServices created, read, listed and watched over protobuf, no protobuf Table, the metadata client's PartialObjectMetadata; kube-apiserver's table columns with akd's own under `-o wide`; per-kind field selectors and their defaults, CRD `selectableFields`; a watch resuming from a resourceVersion taken before an `akd` restart and before an HA leader change (DELETED, MODIFIED and ADDED, 410 only when too old) |
| `scripts/k8s-ext-test.sh` | 83 checks with the official `kubectl`: HorizontalPodAutoscaler and `kubectl top`, OIDC tokens from a fake issuer, the audit log, Jobs (Indexed, `backoffLimitPerIndex`, `podFailurePolicy`, `successPolicy`, `suspend`, `activeDeadlineSeconds`, TTL, `kubectl wait`), readiness, liveness and startup probes, `preStop` and graceful termination, `sessionAffinity: ClientIP` and `externalTrafficPolicy` on node ports, `/openapi/v2`, and shell parameter and arithmetic expansion, `test` and `printf` |
| `scripts/csi-test.sh` | 57 checks against fake CSI drivers speaking gRPC over TCP and unix sockets: provisioning, a pod reading and writing the volume, attach and detach through VolumeAttachments, NodeStage and NodePublish on behalf of the node, online expansion, snapshots, restore and clones, reclaim policies, driver errors as events, and an `akd` restart |
| `scripts/linux-kernel-test.sh` | 79 checks for the kernel's Linux layer with the official `kubectl` and a 2-CPU QEMU kernel node (plus a serial-link node at the end): copy-on-write `fork`, shared anonymous and file mappings, process-shared mutexes, condition variables and semaphores, SIGBUS past the end of a mapped file, FSGSBASE, the vDSO, job control, `inotify`, akfs v2 links and renames, CPU shares and `limits.cpu`, NAT to outside addresses with NetworkPolicy egress, multi-container pods (init containers, sidecars over `127.0.0.1` and abstract AF_UNIX names, per-container logs, statuses, restarts and `--previous`, per-container readiness and liveness probes and `preStop`, deletion), and TCP to outside addresses relayed by `akd` from a node without an uplink |
| `scripts/linux-par-test.sh` | 34 checks that Linux pods do not queue on the node agent's big lock and a pod's threads and processes do not queue on each other, on a 2-CPU QEMU kernel node: two pods running a CPU- and syscall-heavy loop at the same time overlap in time, both make progress inside the overlap and have their syscalls and page faults handled in parallel (the exit line counts them and the big-lock acquisitions; at least 1.4x one pod's throughput under KVM), a 3-thread futex pod next to a forking copy-on-write pod, two threads of one pod and two processes of another doing per-thread syscalls and demand paging at the same time on the shared pod lock (counted in the exit line; at least 1.4x one worker under KVM), two threads and two processes of one pod doing file, pipe and AF_UNIX socket syscalls, mprotect and brk at the same time on the shared pod lock (per fd-table, open-file, pipe and socket locks; blocking pipe reads between them; at least 1.4x one worker under KVM), and two pods doing fsync'ed disk I/O while a third pod's loop runs on |
| `scripts/akfs-test.sh` | 6 checks (over 900 inside the test program) on the node-disk file system for Linux programs, on a 2-CPU QEMU kernel node with a disk: POSIX, OFD and `flock` locks on hostPath and in the container (conflicts, `F_GETLK`, splitting, `F_SETLKW`, release on close, `EDEADLK`, hard links, `/proc/locks`), locks across two pods sharing a hostPath (240 locked increments from 6 processes in 2 pods with each kind), relatime and `utimensat`, and the write-back page cache (`Dirty` in `/proc/meminfo`, fsync, `O_APPEND`, `ftruncate` to any size) |
| `scripts/swap-test.sh` | 26 checks of node memory with the official `kubectl` and two QEMU kernel nodes: a 256 MiB swap disk, a Burstable pod over its memory limit swapping out and back with every page intact (also after `fork`), LimitedSwap shares in `/proc/meminfo`, `VmSwap` and `pswpin`/`pswpout`, Guaranteed pods OOMKilled instead of swapping, demand-paged private file mappings, `oom_score_adj`, the node OOM killer sparing a Guaranteed pod, overcommit modes 0 and 2, and two pods at once running the node out of memory with node-wide reclaim swapping them out and every page intact, and a per-pod `memory.pressure` hook event with the pod's limit, swap and reclaimed bytes from the Linux layer |
| `scripts/oci-test.sh` | 120 checks for OCI images with the official `kubectl` and a QEMU kernel node: a stdlib Python registry with a multi-arch index, a Docker manifest list, layers with whiteouts and bearer auth, serving images built in the test from C and Rust programs compiled there and from this machine's busybox, tools, `ld.so` and libraries; pulls, imageID, events, command/args/env/workingDir overrides, logs, exit codes, a small shell with pipes and fork/execve/wait4, ConfigMap/Secret/emptyDir/hostPath volumes, imagePullSecrets, wrong credentials, digest mismatch, missing tags, pull policies and the cache, OnFailure/Always restarts, `kubectl run/create job/create deployment --image`, the scheduler's `feat.oci` constraint, busybox `sh -c` with a dozen tools, Rust std threads and pthreads on two CPUs, signal handlers, SIGTERM on delete with a graceful exit and SIGKILL after the grace period, dynamically linked C and Rust programs, a TCP/UDP server image behind Services reached by ClusterIP, Pod IP (IPv4 and IPv6), nc, AgentScript callers, `services/proxy` and `port-forward`, with NetworkPolicy, name resolution (the generated `resolv.conf` and `hosts` with `dnsConfig`, `hostAliases`, `dnsPolicy` None and Default; static and dynamic glibc `getaddrinfo` of Services, headless, dual-stack and ExternalName Services, SRV and PTR, DNS over TCP, `getent`, Rust `TcpStream::connect` by name, connecting by name to an image server and to an AgentScript serving pod, an AgentScript pod calling a Service by name), AF_UNIX (socketpair, SCM_RIGHTS between processes, path and abstract sockets, datagrams, seqpacket, SCM_CREDENTIALS), eventfd, timerfd, signalfd and loopback inside a pod |
| `scripts/quickstart-test.sh` | 36 checks: every command in this README's Quick start, kubectl and akv sections, run verbatim and in order as a reader would (the terminal session too), then each result checked, every process they started stopped; also that the Chinese and Japanese READMEs give the same commands |
| `scripts/agent-runtime-test.sh` | 146 checks on two simulated nodes: the new AgentScript values and `try`/`catch`, per-pod and shared memory that survives a control-plane restart, signed and namespaced hooks with full arguments, hook keys reloaded, rotated and revoked without a restart and signatures bound to the registering user, the admission hook, budgets, human approval with akctl and `kubectl create --raw`, timeouts, `par` lanes running at once with their own approvals and one shared budget, two-level approvals with several approvers, signed webhooks and `kubectl get`/`patch approvals`, tool quotas shared across pods, the audit log, and a pod whose node is killed mid-run resuming from its checkpoint on the other node without repeating a POST  Also: hooks signed with signer certificates from a cluster CA (chain, expiry, CRL revocation, CA rotation, OpenSSL interop), the replicated hook trust configuration, and approval notifications to Slack and by email over a local fake SMTP server with retries, over STARTTLS and SMTPS with a CA made at test time (a certificate from another CA is refused), the delivery log kept across a restart; per-pod `memory.pressure` and pod memory in PodMetrics; a shared scope's own memory quota; tool quota grants; hook kv kept across node and control-plane restarts with `cluster/` keys shared; a 180 KiB POST result served from the chunked cache after a reschedule. |
| `scripts/agent-harness-test.sh` | 67 checks on the model side against local fake Anthropic, OpenAI-compatible and MCP servers (no real API): keys from Secrets and never logged, SSE streaming into `logs -f`, 429/timeout retries, 5xx, budgets, rate limits, context summarizing, the agent loop with builtin, word and MCP tools (parallel MCP and node tool calls, ordered calls on the same URL), caps, hooks and NetworkPolicy on model-driven calls, HTTPS, transcripts, `/metrics`, `akctl eval` |
| `scripts/agent-multi-test.sh` | 96 checks on two simulated nodes: higher-order words, booleans, libm and regex backreferences on a node, typed word arguments, model-called ask/sub-agent/terminal tools, stdio and legacy-SSE MCP servers with resources, prompts, sampling and notifications, `AK_LLM_CMD` tool calls, token rate limits, rolling and billing-cycle budgets, LLM-as-judge evals, discovery by skill, the message bus, hand-off and delegation with budgets, decision replay against another model config, an agent loop that carries on after a reschedule, scoring schedule hooks, incremental checkpoints and pod-template annotations  The control plane stores checkpoints as a base plus deltas. |
| `scripts/harness-persist-test.sh` | 48 checks on the model harness state with `akd` killed with `kill -9` mid-run and, with three replicas, the leader killed: chat history continues, usage and an exhausted daily budget survive, an agent loop resumes and finishes with each side-effecting tool (a counting fake endpoint) run exactly once, a call cut off mid-flight ends in `outcome unknown` and is not repeated, transcript limits and retention trim old steps, deleting a pod or namespace cleans up, the state comes back from `state.json` plus the appended `state.log` (cross-checked after every append), and incremental replication matches the whole state  After the failover the new leader verifies certificate- and key-signed hooks with the trust configuration set on the old one. |
| `scripts/e2e.sh` | Hooks, ask, the agent loop on a kernel node, capabilities, fuel, per-pod and shared memory, VMX placement, rescheduling when a node dies |
| `scripts/ha-test.sh` | Three akd replicas on akv: kill the leader right after a write, minority partitions, snapshot catch-up, restart all from the logs, object uids unchanged across all of it; every replica's `state.json` plus `state.log` cross-checked after every append; the approval notification delivery log is on the new leader |
| `scripts/kernel-edge-test.sh` | 18 checks under QEMU TCG (2 skipped; 18–20 under KVM) on kernel entry edges: NMI storms from the local APIC on 1, 2 and 4 CPUs while user programs make syscalls, fault and migrate (registers, XMM, GS and per-CPU data checked), nested NMIs, NMIs in the `swapgs` windows, user `int3`/`ud2`/single step, non-canonical return addresses, a faulting `iretq`, machine checks injected through the QEMU monitor in user and kernel mode (the bad page taken out of service, a corrected error found by polling), the paranoid entries with FSGSBASE and with `fsgsbase=off`, and stack overflows reported through the double-fault handler; x2APIC only under KVM, CR2 kept across an NMI, an NMI before the IDT caught by the early boot IDT, the machine-check rendezvous of two CPUs |
| `scripts/bigmem-test.sh` | 7 checks on large memory under QEMU TCG, no control plane: 600 GiB and 2 TiB guests (`memory-backend-ram,reserve=off`, so the host only backs pages the guest touches) boot with every kernel stack guarded in its own higher-half region, the same stack mapping in process page tables, a direct map of all memory with 1 GiB pages (2 MiB with `gbpages=off`), frames above 512 GiB allocated and written, the frame bitmap outside the heap, then the 28-check selftest; a kernel thread stack overflow at 600 GiB hits its guard page and becomes a double fault with a crash record |
| `scripts/nested-test.sh` | An L2 guest under the kernel (KVM when available, TCG otherwise), on a 2-CPU VM next to the scheduler self-test, with NMIs sent to the CPU running the guest exiting to L1, two guests at once on two CPUs with timer interrupts exiting to L1 (on Intel too when every CPU has VMX), and a 2-vCPU guest that starts its AP through INIT/SIPI on an emulated x2APIC while a second task joins it and runs on the AP, the guest kernel's own APIC timer (one-shot, periodic, TSC-deadline, masked), NMIs (ICR, LINT1) and LVT error interrupts, `sleep` running on the guest's timer, guest vCPUs taken from the pod's cpu, and whether the APs started from the real-mode trampoline or from the paravirtual boot record it falls back to (AMD; TCG always falls back, KVM adds a warning when it does), and with `l2tramp=spin` an AP stuck in the trampoline restarted from the boot record by a watchdog; two pods' tasks sharing one vCPU of a 1-vCPU guest, preempted by the guest kernel on its own APIC timer with each task's tool calls going to its own host; the same timer self-test with the guest's local APIC switched to xAPIC mode and emulated through MMIO; a busy guest's TSC-deadline timer arriving within 3 ms (on AMD L1 kicks the guest at its deadline); `par` lanes on the guest's other vCPU |
| `scripts/l2-share-test.sh` | 8 checks on `akd` and two 1-CPU kernel nodes with one 1-vCPU guest slot: a second L2 pod of the same namespace joins the running guest as a second guest thread on vCPU 0, both pods progress at the same time, each pod's tool calls reach its own task host, a pod of another namespace waits for its own guest, and with `l2threads=1` the second pod waits too |
| `scripts/l2-ckpt-test.sh` | 11 checks on `akd` and two kernel nodes with an L2 sandbox: an L2 pod with `spec.agent.checkpoint` checkpoints from inside the guest, its node is killed, and it resumes in the other node's guest from the checkpoint; every step appears once and no `notify` is repeated |
| `scripts/smp-test.sh` | 40 checks on multi-CPU kernel nodes: self-tests on 1, 2 and 4 CPUs and with interrupts off, two CPU-bound pods running at once on a 2-CPU node, L2 pods next to a busy pod (two at once on AMD), L2 pods with `limits.cpu` 2 and 1 getting 2- and 1-vCPU guests, two L2 pods of one namespace sharing a 2-vCPU guest while a pod of another namespace waits for its own, a serving pod and a second pod staying responsive next to a busy loop on one CPU, a high-priority pod finishing first, `sleep`/`time`/`ms`, the APIC timer, MSI-X and IPI counters, per-CPU run queues in the stats line, device interrupts spread over both CPUs (`irqaff=spread`) and tickless idle |
| `scripts/akv-test.sh` | 61 checks on a 3-replica akv: leader crash, restart all, torn WAL, snapshot catch-up, leases, watch, learner join and promotion, leader removal and transfer, the official `etcdctl` over gRPC, and the same answers and etcdctl output as etcd 3.6.4 |
| `scripts/akv-ext-test.sh` | 58 checks on akv against etcd 3.6.4: gRPC gzip and watch fragments, member update, learner promotion and auto-promotion, periodic compaction, lease checkpoints across a leader change, a big snapshot sent to a new member in chunks, TLS and client certificates, auth and RBAC, snapshots restored from akv into etcd and from etcd into akv |
| `scripts/akv-bench.sh` | akv against etcd on the same machine, over gRPC and the JSON gateway |
| `scripts/multicluster-test.sh` | 96 checks on a federation and three member clusters without QEMU: join, divided replicas and overrides, ClusterOverridePolicy, drift on any field, dependencies, Jobs and DaemonSets, aggregated status, conflicts, failover when a member dies and failback, ServiceExport/ServiceImport with clusterset DNS, a cross-cluster `call` and `http` from an agent, the gateway's mutual TLS (wrong certificates refused), NetworkPolicy across clusters, RBAC and Hook propagation, unjoin |
| `scripts/fed-ha-test.sh` | 14 checks on three federation replicas: controllers only on the leader, a change after the leader is killed still reaches the members, the old leader returns as a follower |
| `scripts/fed-pull-test.sh` | 23 checks on a pull-mode member: join token and CA, not Ready until it connects, propagation, status, gateway certificates and services through the tunnel, a wrong token refused, reconnect after a restart, unjoin |
| `scripts/mcs-ext-test.sh` | 50 checks on multi-cluster services: weighted, topology and latency endpoint selection, cluster-directed names, headless imports, pod names and SRV across clusters, raw TCP and UDP across clusters, the caller's egress NetworkPolicy, gateway keys made in the members, certificate rotation and revocation |

GitHub Actions runs all of them on every push to `main`. It also boots the kernel under real KVM on AMD and Intel runners and runs L2 guests with nested paging. Images are published to GHCR as `ghcr.io/zhengjr9/agent-kernel/controller` `ghcr.io/zhengjr9/agent-kernel/node` and `ghcr.io/zhengjr9/agent-kernel/akv`, and each run uploads the kernel image as the `ak-kernel` artifact. `deploy/docker-compose.yml` starts a local cluster from those images.

## Scope

agent-kernel implements a large, tested subset of Kubernetes. It is not a drop-in replacement. Workloads are AgentScript, static ELF programs run by the node kernel, or OCI images whose Linux programs run under the kernel's Linux system call layer (threads, signals, TCP, UDP and AF_UNIX sockets, loopback, DNS through `/etc/resolv.conf`, eventfd/timerfd/signalfd, dynamic linking, copy-on-write fork, shared mappings, a vDSO, job control, inotify and NAT to outside IPv4 addresses, and swap to a node disk under Kubernetes LimitedSwap rules). The control plane is one Raft group; replicas can be added and removed online (one at a time), but a new replica's address is not pushed to nodes and clients, and changes made by controllers are committed every 200 ms rather than before they become visible on the leader. The shell in `exec -it` (and in `exec POD -- sh -c`) is a POSIX-style sh built into the control plane, not bash: it has globbing over the pod's volumes, subshells, command substitution, here-docs, functions, `if`/`for`/`while`/`case`, `read`, redirection by file descriptor with a separate stderr, traps, job control and pipeline stages that run concurrently, but no arrays, brace expansion or process substitution, and no external programs besides its built-ins and AgentScript. Admission webhooks see API requests only, not the objects that controllers inside `akd` create, and external CSI drivers' node plugins must run where `akd` can see their mount directory, because kernel nodes cannot run them: `akd` calls NodeStage and NodePublish for the node and serves the pod's file reads and writes from there. In multi-cluster federation the federation sends each member's API requests itself, in push mode or through a pull-mode tunnel, and cross-cluster traffic goes through the gateways as request/response `call`, `http`, `tcp` and `udp`. The model-side harness persists its state, and an agent loop resumes after a failover or a reschedule when the node resends the request, but token counts are estimated per model family and budgets are not reconciled against the provider's bill. Checkpoints do not cover L2-sandboxed or serving pods. On a node, the pods' programs run in parallel and a Linux pod's syscalls and page faults take only that pod's own read-write lock (per-thread syscalls, futexes, anonymous mmap/munmap and demand-zero or copy-on-write faults share it, so a pod's threads and processes handle those at the same time, while file, pipe, socket and process syscalls and the slower faults still take it exclusively and queue on each other), but tool calls, the network stack and the agent's state share one big lock, serving pods' requests run concurrently on their own threads but queue on that lock whenever they touch shared state, node ports on a node's own address are forwarded by the node itself per request or connection, not per packet (endpoints on another pod network, between simulated and kernel nodes, still go through `akd`), and L2 pods run several at once on any CPU (one slot per CPU while memory allows; on Intel only when every CPU has VMX, otherwise one at a time on the boot CPU). A multi-vCPU guest starts its APs through a paravirtual SIPI convention and an emulated x2APIC without APICv or AVIC, and two pods sharing one guest are separated from each other only by the AgentScript VM, so only pods of one namespace share. docs/DESIGN.md (sections 3 to 6) keeps an honest list of what is covered and what is not.

**Latest:** `binary` pods get a process model (copy-on-write fork, exec, wait, threads with TLS, signals, pipes, file descriptors with offsets, a vDSO clock and nice-weighted CPU shares), and KASLR moves the kernel's higher-half alias and stack region on every boot; Linux pods' file, pipe and AF_UNIX socket syscalls (and anonymous mprotect/brk) now run on the pod's shared lock with per-process fd tables and per-open-file, per-pipe and per-socket locks, and the node disk's akfs has POSIX/OFD/flock file locks shared across pods, relatime, and a journaled write-back page cache with readahead; the agent runtime's `memory.pressure` hooks now see each pod's memory against its `limits.memory` (the VM's and the kernel Linux layer's per-pod accounting, swap and reclaim, also shown in PodMetrics), approval emails go over STARTTLS or SMTPS with the server certificate checked and the delivery log is persisted and replicated, hook kv survives node and control-plane restarts with `cluster/` keys shared between nodes, shared memory scopes get their own quota (`ak-memory`), tool quotas are granted in batches instead of one round trip per call, and side-effecting results over 256 KiB are cached in chunks; the kernel's scheduler has a run queue per CPU with its own lock (wake-up placement that prefers the CPU a thread last ran on, idle stealing and a periodic pull, tickless idle on idle CPUs, device interrupts spread over the CPUs with `irqaff=`), and a Linux pod's lock is now a read-write lock, so the pod's threads and processes handle per-thread syscalls, futexes, anonymous mmap/munmap and demand-zero or copy-on-write faults at the same time under per-address-space locks, and signals reach threads on other CPUs by IPIL2 sandbox pods now checkpoint from inside the guest in the L1 format and resume in another node's guest after node loss, the control plane stores, persists and replicates checkpoints as a base plus deltas, hooks can be signed with certificates from a cluster CA (expiry, CRL revocation by serial, CA rotation) with the trust configuration replicated to every HA replica, approval notifications also go to Slack and by email over SMTP with per-policy retries, and schedule hook scores are normalized across the candidate nodes; serving pods handle requests concurrently on the node (a per-pod limit, backpressure, per-request timeouts and cancellation), a pod status change in HA serializes and replicates only the changed fields, and `--data-dir` appends changes to `state.log` instead of rewriting `state.json` every second; Linux pods have their own locks (syscalls, page faults and disk waits no longer queue on the node agent's big lock; two pods on a 2-CPU node run 2x one pod); two pods' tasks can now share one vCPU of an L2 guest (the guest kernel schedules them as threads, preempted on its own APIC timer, and routes each task's hypercalls to its own host), a task's `par` lanes run on the guest's other vCPUs, the guest's local APIC also works in xAPIC mode through emulated MMIO, and on AMD L1 kicks a busy guest out at its timer deadline instead of waiting for its own 10 ms tick; custom resources now answer protobuf the way kube-apiserver does (406 with a protobuf Status), CRDs and APIServices speak protobuf with client-go, the metadata client gets PartialObjectMetadata, node ports are forwarded by the nodes themselves from an endpoint table so they keep working while `akd` is down, and HA replicates a changed custom object without serializing the other objects of its CRD; the kernel's memory layout no longer depends on the amount of RAM (stacks in their own higher-half region with guard pages, a 1 GiB-page direct map up to 128 TiB, checked on 600 GiB and 2 TiB guests), and user programs' process-local syscalls skip the node's big lock; L2 guests now get an emulated local APIC timer (one-shot, periodic, TSC-deadline), LVT entries and NMI delivery on SVM and VMX (the guest kernel sleeps on its own timer), take their vCPU count from the pod's `limits.cpu` / `requests.cpu`, and on AMD first try a real-mode trampoline for their APs (not yet run on real hardware; a watchdog falls back to the paravirtual boot record); the API machinery now speaks protobuf for every built-in kind (responses, lists, errors, watch streams and request bodies, from a message table generated from k8s.io/api), prints kube-apiserver's table columns and field selectors, keeps the watch cache across restarts and HA leader changes, records managedFields per apiVersion through conversion webhooks, and replicates only the changed parts of big objects. NodePort Services are now served on every node's own address as kube-proxy does (kernel nodes on their uplink and pod network addresses, simulated nodes on `--node-ip`, with `externalTrafficPolicy` Local and Cluster, `sessionAffinity`, NetworkPolicy, TCP and UDP), and one task's tool calls run concurrently: the model's independent calls of one turn and AgentScript's new `par`. L2 sandboxes grew up: Intel VMX runs several guests at once on any CPU (a VMCS and VPID per vCPU, VMCLEAR and VMPTRLD when a thread changes CPU, the VMX preemption timer), and with `l2vcpus=N` a guest starts its own APs with INIT and SIPI through an emulated x2APIC, IPIs are injected, and a second L2 pod of the same namespace runs on the guest's AP next to the first. This round, too, moved four fronts at once. The `exec -it` shell became a POSIX-style sh: globbing over the pod's volumes, subshells, `$( )` and backticks, here-docs and here-strings, functions with `local` and `return`, `if`/`for`/`while`/`until`/`case`, `[[ ]]`, `read`, `2>` and `2>&1` with a real stderr, the full parameter expansion and arithmetic assignment, `set -e/-u/-x`, `trap`, `source`, a `> ` prompt for unfinished input, pipeline stages that run at the same time so `yes | head` ends, `nohup` and `disown`, and `kubectl exec POD -- sh -c` / `sh FILE`. On the workload and networking side of `akd` came the Gateway API (GatewayClass, Gateway, HTTPRoute with matches, filters, weighted backends and TLS listeners), `kubectl debug` with ephemeral containers, `kubectl cp` of binary files and node-local volumes, the legacy SPDY/3.1 upgrade for exec, attach, cp and port-forward, scheduling gates, RuntimeClass with pod overhead, StatefulSet `ordinals.start`, NetworkPolicy ports by protocol, EndpointSlice topology hints with `trafficDistribution`, and preemption that clears inter-pod anti-affinity and spread. The API machinery caught up with kube-apiserver: a fuller CEL (optional values, timestamps and durations, quantities, URLs, IPs and CIDRs, the strings, lists, sets and math libraries, cost limits) with typed values, `messageExpression`, `reason`, `optionalOldSelf` and transition rules on list maps in CRDs; ValidatingAdmissionPolicy with bindings, parameters and Deny, Warn and Audit actions; CRD conversion webhooks with a storage version; aggregated API servers behind APIService; API Priority and Fairness with shuffle-sharded fair queuing; `fieldValidation` Strict, Warn and Ignore on nested fields of every built-in kind; and CBOR. And kernel nodes now swap: a second virtio-blk disk is a swap area, an LRU ages pages by the accessed bit, `limits.memory` counts resident memory with Kubernetes LimitedSwap shares, a node out of memory runs an OOM killer by `oom_score_adj`, private file mappings and the heap and stack of native ELF programs are demand-paged and `overcommit` has Linux's three modes; on AMD several L2 guests run at once on any CPU and timer interrupts exit the guest, machine checks meet in a Monarch rendezvous on Intel, and NMIs before the IDT and CR2 across NMIs are handled. Before that: all four fronts moved at once. Agents learned to work together: pods advertise skills, find each other, talk over a per-namespace message bus, hand work over and delegate to child agents with budgets carved from their own, and `akctl replay` re-asks the model with a recorded history to show where another model or prompt would decide differently; around them came multi-level approvals with signed webhooks and `kubectl get approvals`, tool quotas across pods and time windows, rolling and billing-cycle budgets with token rate limits, per-model token estimates, stdio and legacy-SSE MCP with sampling, LLM-as-judge evals, higher-order AgentScript words and a fuller regex engine, incremental checkpoints, scoring schedule hooks, rotatable hook keys and model settings inherited from pod templates. In the kernel, pods run all their containers (init containers, sidecars and several containers sharing the network namespace and volumes, each with its own status, logs, restarts, `--previous`, probes and `preStop`); Linux programs got copy-on-write `fork`, shared mappings, process-shared futexes, SIGBUS past the end of a mapped file, a vDSO, FSGSBASE, job-control signals and `inotify`; pods reach networks outside the cluster through NAT on the node uplink, or through `akd` on nodes without one, with NetworkPolicy egress enforced; threads share CPU time by `requests.cpu` and `limits.cpu`; akfs v2 gained hard links, symlinks, rename, socket files and a block cache; and PCID, machine-check page isolation, NMIs in L2 guests exiting to L1 and symbolized crash backtraces hardened the kernel itself. The Kubernetes side of `akd` filled in: HorizontalPodAutoscaler with `kubectl top`, OIDC sign-in and an audit log; Jobs with Indexed completions, per-index retries, `podFailurePolicy`, `successPolicy`, `suspend`, deadlines and TTL; readiness, liveness and startup probes with `preStop` and graceful termination; `sessionAffinity: ClientIP` and `externalTrafficPolicy` on node ports; `/openapi/v2`; and parameter and arithmetic expansion, `test` and `printf` in the `exec -it` shell. And akv gained TLS, etcd auth and RBAC, bbolt snapshots that etcd restores and chunked snapshot transfer, while the federation became highly available, with endpoint selection by weight, topology and latency, headless multi-cluster services with SRV, cross-cluster TCP and UDP, egress policy on cross-cluster calls, member-generated gateway keys with rotation and revocation, and pull-mode members. Before that: programs in container images learned to find Services by name and talk over Unix sockets. Each image container gets a kubelet-style `/etc/resolv.conf` (`dnsPolicy`, `dnsConfig`), `/etc/hosts` with `hostAliases` and, when missing, `nsswitch.conf`; DNS queries over UDP or TCP to the node-local name server `169.254.20.10` are answered by the cluster DNS, so static and dynamic glibc, `getent` and Rust's `TcpStream::connect("web:80")` resolve Services, headless and ExternalName Services, SRV and PTR records. AgentScript pods on a kernel node now resolve Service names even when `akd` runs without `--dns`. AF_UNIX stream, datagram and seqpacket sockets work on paths and in the abstract namespace, with `socketpair`, `SCM_RIGHTS`, `SCM_CREDENTIALS` and `SO_PEERCRED`; `eventfd`, `timerfd` and `signalfd` join `epoll`; and `127.0.0.1`, `::1` and a pod's own address now connect inside the pod's network namespace. Before that: the kernel's Linux layer learned to run common container images. User programs now own the low half of every address space, and the kernel sits behind a higher-half alias and switches CR3 on every entry and exit as Linux's KPTI does, so non-PIE programs linked at 0x400000, such as busybox, load. Linux threads run as kernel threads on all of a node's CPUs (pthreads, Rust's `std::thread`, futexes with timeouts), and processes in a pipeline run at the same time. Signals reach handlers through Linux's signal frame and `rt_sigreturn`, and deleting a pod sends SIGTERM to pid 1, then SIGKILL after the grace period. TCP and UDP sockets live in the pod's own network namespace, so an image pod with `containerPort` serves behind Services, NetworkPolicy, `services/proxy` and `kubectl port-forward`. Dynamically linked programs load with the image's own `ld.so`, and `/proc`, `/dev` and `/etc/hosts` look as programs expect. Before that: OCI images, per-pod network namespaces and a dual-stack cluster, a model harness whose state survives failover, a paranoid kernel entry path, admission webhooks and external CSI drivers landed together. Before that: the agent harness, the agent runtime, the multi-core kernel, kernel memory and user mode, and multi-cluster federation landed together. Before that: akv's etcd v3 gRPC API, HA that records only the objects that changed with online membership changes, the encrypted cross-host pod network, pipes and job control in the `exec -it` shell, and every Quick start command in CI. Before that: the control plane's HA moved onto akv, and a real terminal for `kubectl exec -it`, a cross-host pod network (VXLAN overlay), live interactive `exec`/`attach` and Raft-based consistent storage landed.

## License

[Apache-2.0](LICENSE)
