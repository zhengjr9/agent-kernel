#!/usr/bin/env bash
# 服务型 Pod 的请求并发处理（ak-agent 的 svcpar.rs）：akd + 一个模拟节点 + 一个 QEMU 内核节点（2 个 CPU，Pod 网卡
# 接 akd 的交换机）。每个请求在自己的请求线程里跑，同一个 Pod 的几个请求、不同 Pod 的请求同时跑：
# - 慢的请求（各睡 500 ms）：N 个同时来的请求一共只要一个请求的时间左右（以前一个一个跑，要 N 倍），
#   经控制面转来的（services/proxy → INVOKE）和直接连 Pod 地址的（模拟节点的 127.10.x.y）都是；内核节点上也是；
# - 注解 `ak.agent/max-concurrent-requests: "1"` 时还是一个一个跑；
# - 背压：并发 1、最多排队 1 时，同时来的 4 个请求有 2 个马上 503（SERVED status=busy，Pod 的 requestsFailed）；
# - 超时：`ak.agent/request-timeout: 1s` 的 Pod 的请求要睡 5 秒，1 秒左右回 504，程序被叫停；
# - 按行的连接：同一条连接上的行按顺序回答，别的连接不用等它；
# - Pod 删掉（UNSERVE）时在跑的请求做完。
# 端口只用 16300–16349（akd 的 API 16300、节点网关 16301、Pod 网络交换机 16310、内核节点的 Pod 网卡 16320）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:16300
GW=127.0.0.1:16301
export AK_SERVER=$API
A=./target/release/akctl
OUT=$ROOT/target/svcpar-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; wait 2>/dev/null || true; }
trap cleanup EXIT
PASSED=0
pass() { printf '  PASS %s\n' "$1"; PASSED=$((PASSED + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 "$OUT/akd.log" || true
  echo "--- sim-a log"; tail -20 "$OUT/sim-a.log" || true
  echo "--- kernel-k console"; tail -30 "$OUT/nodes/kernel-k.log" || true
  exit 1
}
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>/dev/null) || true; grep -qE -- "$pat" <<<"$out"; }
pod_ip() { $A get pod "$1" -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"].get("podIP",""))'; }
# 同时发 n 个 HTTP 请求：打印 "秒数 状态码…"（状态码按排好的顺序）
burst() { python3 - "$@" <<'EOF'
import sys, threading, time, urllib.request, urllib.error
url, n = sys.argv[1], int(sys.argv[2])
# 不走代理（环境里可能设了 HTTP_PROXY）
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
codes = [None] * n
bodies = [None] * n
def one(i):
    try:
        req = urllib.request.Request(url + ("&" if "?" in url else "?") + "i=%d" % i, method="POST", data=b"r%d" % i)
        with opener.open(req, timeout=60) as r:
            codes[i] = r.status; bodies[i] = r.read().decode()
    except urllib.error.HTTPError as e:
        codes[i] = e.code; bodies[i] = e.read().decode()
    except Exception as e:
        codes[i] = 0; bodies[i] = str(e)
t0 = time.time()
ts = [threading.Thread(target=one, args=(i,)) for i in range(n)]
for t in ts: t.start()
for t in ts: t.join()
print("%.2f %s" % (time.time() - t0, " ".join(str(c) for c in sorted(codes))))
with open(sys.argv[3] if len(sys.argv) > 3 else "/dev/null", "w") as f:
    for i in range(n): f.write("%d %s %s\n" % (i, codes[i], bodies[i]))
EOF
}
proxy() { echo "http://$API/api/v1/namespaces/default/services/$1/proxy/x"; }
secs() { awk '{print $1}' <<<"$1"; }
lt() { python3 -c "import sys; sys.exit(0 if float('$1') < float('$2') else 1)"; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$OUT" && mkdir -p "$OUT/nodes"

echo "== cluster up: akd (pod network switch) + a simulated node + a 2-CPU kernel node"
./target/release/akd --api $API --nodes $GW --pod-net 127.0.0.1:16310 2>"$OUT/akd.log" &
PIDS+=($!)
for _ in $(seq 1 50); do curl -s --noproxy '*' "http://$API/healthz" >/dev/null && break; sleep 0.1; done
./target/release/ak-node-sim --name sim-a --server $GW 2>"$OUT/sim-a.log" &
PIDS+=($!)
AK_NET=1 AK_CPUS=2 AK_PODNET=127.0.0.1:16310 AK_PODNET_PORT=16320 AK_LOGDIR=$OUT/nodes \
  ./scripts/run-node.sh kernel-k $GW >/dev/null 2>&1 &
PIDS+=($!)
wait_for "2 nodes Ready" 180 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"

cat > "$OUT/pods.yaml" <<'YAML'
apiVersion: v1
kind: Pod
metadata: {name: slow-sim, labels: {app: slow-sim}}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    500 sleep "done " "REQUEST" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: slow-sim}
spec: {selector: {app: slow-sim}, ports: [{port: 80, targetPort: 8080}]}
---
apiVersion: v1
kind: Pod
metadata:
  name: serial-sim
  labels: {app: serial-sim}
  annotations: {ak.agent/max-concurrent-requests: "1"}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    500 sleep "one at a time" emit
---
apiVersion: v1
kind: Service
metadata: {name: serial-sim}
spec: {selector: {app: serial-sim}, ports: [{port: 80, targetPort: 8080}]}
---
apiVersion: v1
kind: Pod
metadata:
  name: busy-sim
  labels: {app: busy-sim}
  annotations: {ak.agent/max-concurrent-requests: "1", ak.agent/max-queued-requests: "1"}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    1500 sleep "made it" emit
---
apiVersion: v1
kind: Service
metadata: {name: busy-sim}
spec: {selector: {app: busy-sim}, ports: [{port: 80, targetPort: 8080}]}
---
apiVersion: v1
kind: Pod
metadata:
  name: deadline-sim
  labels: {app: deadline-sim}
  annotations: {ak.agent/request-timeout: "1s"}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    5000 sleep "too late" emit
---
apiVersion: v1
kind: Service
metadata: {name: deadline-sim}
spec: {selector: {app: deadline-sim}, ports: [{port: 80, targetPort: 8080}]}
---
apiVersion: v1
kind: Pod
metadata: {name: lines-sim, labels: {app: lines-sim}}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{containerPort: 7100, name: line}]}]
  program: |
    "REQUEST" env@ "slow" = if 800 sleep then "<" "REQUEST" env@ cat ">" cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: slow-k, labels: {app: slow-k}}
spec:
  nodeName: kernel-k
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    500 sleep "kernel " "REQUEST" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: slow-k}
spec: {selector: {app: slow-k}, ports: [{port: 80, targetPort: 8080}]}
YAML
$A apply -f "$OUT/pods.yaml" >/dev/null
for p in slow-sim serial-sim busy-sim deadline-sim lines-sim slow-k; do
  wait_for "$p serves" 90 bash -c "$A get pods | grep -qE '^(default +)?$p .*Running'"
done
# 先各来一个，等端点就绪
for s in slow-sim serial-sim busy-sim slow-k; do
  wait_for "services/$s/proxy answers" 30 has " 200$" burst "$(proxy $s)" 1
done

echo "== same pod, concurrent requests through the control plane (services/proxy → INVOKE)"
r=$(burst "$(proxy slow-sim)" 8 "$OUT/b1.txt")
echo "    8 × 500 ms on sim-a: $r"
[[ "$r" == *" 200 200 200 200 200 200 200 200" ]] || fail "codes: $r $(cat "$OUT/b1.txt")"
lt "$(secs "$r")" 2.0 && pass "8 concurrent 500 ms requests to one pod finish in $(secs "$r") s (serially 4 s)" || fail "too slow: $r"
for i in 0 3 7; do grep -q "^$i 200 done r$i$" "$OUT/b1.txt" || fail "request $i got someone else's answer: $(cat "$OUT/b1.txt")"; done
pass "every request got its own answer"

echo "== direct connections to the pod IP (platform accept path)"
IP=$(pod_ip slow-sim)
r=$(burst "http://$IP:8080/direct" 8 "$OUT/b2.txt")
echo "    8 × 500 ms direct to $IP: $r"
[[ "$r" == *" 200 200 200 200 200 200 200 200" ]] && lt "$(secs "$r")" 2.0 \
  && pass "8 concurrent direct requests finish in $(secs "$r") s" || fail "direct: $r $(cat "$OUT/b2.txt")"

echo "== two pods at once"
burst "$(proxy slow-sim)" 4 "$OUT/b3a.txt" >"$OUT/b3a.out" &
bp=$!
r=$(burst "$(proxy slow-k)" 4 "$OUT/b3b.txt")
wait $bp
ra=$(cat "$OUT/b3a.out")
echo "    sim-a: $ra / kernel-k: $r"
lt "$(secs "$ra")" 2.0 && lt "$(secs "$r")" 3.0 && pass "requests to pods on two nodes run at the same time" || fail "two pods: $ra / $r"

echo "== kernel node"
r=$(burst "$(proxy slow-k)" 6 "$OUT/b4.txt")
echo "    6 × 500 ms on kernel-k: $r"
[[ "$r" == *" 200 200 200 200 200 200" ]] || fail "kernel codes: $r $(cat "$OUT/b4.txt")"
lt "$(secs "$r")" 2.5 && pass "6 concurrent 500 ms requests to a kernel-node pod finish in $(secs "$r") s (serially 3 s)" || fail "kernel too slow: $r"
grep -q "^4 200 kernel r4$" "$OUT/b4.txt" || fail "kernel answers mixed up: $(cat "$OUT/b4.txt")"

echo "== max-concurrent-requests: 1"
r=$(burst "$(proxy serial-sim)" 4 "$OUT/b5.txt")
echo "    4 × 500 ms, one at a time: $r"
[[ "$r" == *" 200 200 200 200" ]] && ! lt "$(secs "$r")" 1.9 && pass "an annotated pod still serves one request at a time ($(secs "$r") s)" || fail "serial: $r"

echo "== backpressure"
r=$(burst "$(proxy busy-sim)" 4 "$OUT/b6.txt")
echo "    4 requests, 1 running + 1 queued: $r"
[[ "$r" == *"200 200 503 503" ]] && pass "requests beyond the queue get 503 at once" || fail "backpressure: $r $(cat "$OUT/b6.txt")"
grep -q "too many requests" "$OUT/b6.txt" && pass "the 503 says the pod is busy" || fail "503 body: $(cat "$OUT/b6.txt")"
wait_for "rejected requests count as failed on the pod" 10 has '"requestsFailed":[1-9]' $A get pod busy-sim -o json

echo "== request timeout"
r=$(burst "$(proxy deadline-sim)" 2 "$OUT/b7.txt")
echo "    2 × 5 s with a 1 s timeout: $r"
[[ "$r" == *"504 504" ]] && lt "$(secs "$r")" 3.0 && pass "a request past its timeout gets 504 after about 1 s" || fail "timeout: $r $(cat "$OUT/b7.txt")"
wait_for "the timed-out handlers were stopped (SERVED err)" 10 has '"requestsFailed":[2-9]' $A get pod deadline-sim -o json

echo "== line connections keep their order"
LIP=$(pod_ip lines-sim)
line_out=$(python3 - "$LIP" <<'EOF'
import socket, sys, threading, time
ip = sys.argv[1]
res = {}
def conn(name, lines):
    s = socket.create_connection((ip, 7100), timeout=20)
    f = s.makefile("rwb")
    for l in lines:
        f.write((l + "\n").encode())
    f.flush()
    got = []
    for _ in lines:
        got.append((f.readline().decode().strip(), time.time()))
    res[name] = got
a = threading.Thread(target=conn, args=("a", ["slow", "b"]))
a.start()
time.sleep(0.1)
c = threading.Thread(target=conn, args=("c", ["c"]))
c.start()
a.join(); c.join()
order = "|".join(x[0] for x in res["a"])
first = "c-first" if res["c"][0][1] < res["a"][0][1] else "c-waited"
print(order, first)
EOF
)
echo "    $line_out"
[[ "$line_out" == "<slow>|<b> c-first" ]] && pass "lines on one connection are answered in order; another connection does not wait" || fail "lines: $line_out"

echo "== deleting a pod lets its running requests finish"
burst "$(proxy slow-sim)" 3 "$OUT/b8.txt" >"$OUT/b8.out" &
bp=$!
sleep 0.2
$A delete pod slow-sim >/dev/null
wait $bp
r=$(cat "$OUT/b8.out")
echo "    $r"
[[ "$r" == *"200 200 200" ]] && pass "requests already running when the pod was deleted still got their answers" || fail "drain: $r $(cat "$OUT/b8.txt")"

echo "== served counters"
has '"requestsServed":(1[0-9]|[2-9][0-9])' $A get pod slow-k -o json && pass "requestsServed counts every concurrent request" || fail "served: $($A get pod slow-k -o json | grep -o '"requests[A-Za-z]*":[0-9]*')"

echo "svcpar-test: $PASSED checks passed"
