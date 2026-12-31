#!/usr/bin/env bash
# 每个节点自己的地址上的 NodePort（相当于每个节点上的 kube-proxy）：akd + 两个模拟节点（各有自己的回环地址
# 127.20.16.11 / .12，`--node-ip`）+ 一个 QEMU 内核节点（上联是 QEMU user 网络，宿主机经 hostfwd 连它的
# 10.0.2.15；Pod 网卡接 akd 的交换机，Pod 网络上节点的地址是 10.244.N.1）。
# 覆盖：节点端口开在每个节点的地址上（模拟节点的 --node-ip、内核节点的上联地址和 Pod 网络地址），
# externalTrafficPolicy Cluster（所有节点上的端点，Pod 看不到客户端地址）和 Local（只用收到请求的节点上的端点，
# 保留客户端地址，没有本地端点时 503），sessionAffinity: ClientIP，NetworkPolicy 的 ipBlock，HTTP、按行的 TCP、UDP，
# akd 自己的 --node-ports 监听照旧，Service 删掉以后节点关掉端口；最后停掉 akd，节点按自己手上的端点表接着转发
# （本节点的端点就地跑、同一个 Pod 网络上的直接连，NetworkPolicy、亲和、按行的、UDP 都照旧）。
# 端口只用 16200–16399 和 16199（节点端口 31600–31609，地址 127.20.16.0/24：Linux 上整个 127/8 都在回环上，不要 root）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:16200
GW=127.0.0.1:16201
export AK_SERVER=$API
A=./target/release/akctl
OUT=$ROOT/target/nodeport-test
NA=127.20.16.11
NB=127.20.16.12
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; wait 2>/dev/null || true; }
trap cleanup EXIT
PASSED=0
pass() { printf '  PASS %s\n' "$1"; PASSED=$((PASSED + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 "$OUT/akd.log" || true
  for n in sim-a sim-b; do echo "--- $n log"; tail -15 "$OUT/$n.log" || true; done
  echo "--- kernel-k console"; tail -25 "$OUT/nodes/kernel-k.log" || true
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
C() { curl -s --noproxy '*' --max-time 15 "$@"; }
# n 次请求里不同的回答有几种
distinct() { local n=$1; shift; for _ in $(seq 1 "$n"); do C "$@"; echo; done | sort -u | grep -c .; }
udpq() { python3 - "$@" <<'EOF'
import socket, sys
h, p = sys.argv[1].rsplit(":", 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(5)
if len(sys.argv) > 3:
    s.bind((sys.argv[3], 0))
for _ in range(6):
    s.sendto(sys.argv[2].encode(), (h, int(p)))
    try:
        print(s.recvfrom(2048)[0].decode()); break
    except socket.timeout:
        pass
EOF
}
# 按行的连接：几行发过去，每行一个回答（同一条连接）
lineq() { python3 - "$@" <<'EOF'
import socket, sys
h, p = sys.argv[1].rsplit(":", 1)
s = socket.create_connection((h, int(p)), timeout=15)
out = []
for line in sys.argv[2:]:
    s.sendall((line + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        b = s.recv(4096)
        if not b:
            break
        buf += b
    out.append(buf.decode().strip())
print("|".join(out))
EOF
}

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$OUT" && mkdir -p "$OUT/nodes"

echo "== cluster up: akd (pod network switch, its own --node-ports on 127.0.0.1) + 2 simulated nodes + 1 kernel node"
./target/release/akd --api $API --nodes $GW --pod-net 127.0.0.1:16210 --node-ports 127.0.0.1 2>"$OUT/akd.log" &
PIDS+=($!)
for _ in $(seq 1 50); do C "http://$API/healthz" >/dev/null && break; sleep 0.1; done
./target/release/ak-node-sim --name sim-a --server $GW --node-ip $NA 2>"$OUT/sim-a.log" &
PIDS+=($!)
./target/release/ak-node-sim --name sim-b --server $GW --node-ip $NB 2>"$OUT/sim-b.log" &
PIDS+=($!)
AK_NET=1 AK_PODNET=127.0.0.1:16210 AK_PODNET_PORT=16220 AK_LOGDIR=$OUT/nodes \
  AK_HOSTFWD="tcp:127.0.0.1:16230-:31600 tcp:127.0.0.1:16231-:31601 udp:127.0.0.1:16232-:31605 tcp:127.0.0.1:16233-:31604 tcp:127.0.0.1:16199-:31607" \
  ./scripts/run-node.sh kernel-k $GW >/dev/null 2>&1 &
PIDS+=($!)
wait_for "3 nodes Ready" 180 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 3 ]]"
has "$NA" $A get node sim-a -o json && pass "a simulated node reports its own address (--node-ip)" || fail "sim-a address: $($A get node sim-a -o json)"

echo "== serving pods on all three nodes and NodePort services"
cat > "$OUT/np.yaml" <<'YAML'
apiVersion: v1
kind: Pod
metadata: {name: web-a, labels: {app: web, at: a}}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "POD_NAME" env@ " peer=" cat "REQUEST_PEER" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: web-b, labels: {app: web, at: b}}
spec:
  nodeName: sim-b
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "POD_NAME" env@ " peer=" cat "REQUEST_PEER" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: web-k, labels: {app: web, at: k}}
spec:
  nodeName: kernel-k
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "POD_NAME" env@ " peer=" cat "REQUEST_PEER" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: chat-a, labels: {app: chat}}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{name: line-chat, containerPort: 7100}]}]
  program: |
    "POD_NAME" env@ ":" cat "REQUEST" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: udp-b, labels: {app: udp}}
spec:
  nodeName: sim-b
  containers: [{name: agent, ports: [{containerPort: 7200, protocol: UDP}]}]
  program: |
    "dgram:" "REQUEST" env@ cat " peer=" cat "REQUEST_PEER" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: guard-a, labels: {app: guarded}}
spec:
  nodeName: sim-a
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "guarded peer=" "REQUEST_PEER" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: web}
spec:
  type: NodePort
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080, nodePort: 31600}]
---
apiVersion: v1
kind: Service
metadata: {name: web-local}
spec:
  type: NodePort
  externalTrafficPolicy: Local
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080, nodePort: 31601}]
---
apiVersion: v1
kind: Service
metadata: {name: web-sticky}
spec:
  type: NodePort
  selector: {app: web}
  sessionAffinity: ClientIP
  ports: [{port: 80, targetPort: 8080, nodePort: 31602}]
---
apiVersion: v1
kind: Service
metadata: {name: only-b}
spec:
  type: NodePort
  externalTrafficPolicy: Local
  selector: {at: b}
  ports: [{port: 80, targetPort: 8080, nodePort: 31603}]
---
apiVersion: v1
kind: Service
metadata: {name: chat}
spec:
  type: NodePort
  selector: {app: chat}
  ports: [{port: 7100, targetPort: 7100, nodePort: 31604}]
---
apiVersion: v1
kind: Service
metadata: {name: dgram}
spec:
  type: NodePort
  selector: {app: udp}
  ports: [{port: 7200, targetPort: 7200, protocol: UDP, nodePort: 31605}]
---
apiVersion: v1
kind: Service
metadata: {name: guarded}
spec:
  type: NodePort
  externalTrafficPolicy: Local
  selector: {app: guarded}
  ports: [{port: 80, targetPort: 8080, nodePort: 31606}]
---
apiVersion: v1
kind: Service
metadata: {name: web-rr}
spec:
  type: NodePort
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080, nodePort: 31607}]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: guarded-from-99}
spec:
  podSelector: {matchLabels: {app: guarded}}
  ingress:
  - from: [{ipBlock: {cidr: 127.20.16.99/32}}]
YAML
$A apply -f "$OUT/np.yaml" >/dev/null
wait_for "all six serving pods are Running" 120 \
  bash -c "[[ \$($A get pods | grep -cE '(web-a|web-b|web-k|chat-a|udp-b|guard-a) .*Running') -eq 6 ]]"
wait_for "sim-a opened the node ports on its own address" 20 has "nodePort 31600/http open on $NA" cat "$OUT/sim-a.log"
wait_for "the node port answers on sim-a's address" 30 has "^web-[abk] peer=$" C "http://$NA:31600/"

echo "== externalTrafficPolicy: Cluster on every node's address"
n=$(distinct 15 "http://$NA:31600/")
[[ $n -ge 2 ]] && pass "Cluster: sim-a's address spreads requests over pods on all nodes ($n different)" || fail "cluster spread: $n"
out=$(C "http://$NB:31600/")
[[ $out =~ ^web-[abk]\ peer=$ ]] && pass "Cluster: sim-b's address answers too, and the pod sees no client address (SNAT)" || fail "cluster sim-b: $out"

echo "== externalTrafficPolicy: Local keeps the client address and uses only the receiving node's endpoints"
outs=$(for _ in 1 2 3 4 5; do C --interface 127.20.16.98 "http://$NA:31601/"; echo; done | sort -u)
[[ "$outs" == "web-a peer=127.20.16.98" ]] && pass "Local on sim-a: only web-a, which sees the client address" || fail "local sim-a: $outs"
outs=$(for _ in 1 2 3 4 5; do C --interface 127.20.16.98 "http://$NB:31601/"; echo; done | sort -u)
[[ "$outs" == "web-b peer=127.20.16.98" ]] && pass "Local on sim-b: only web-b" || fail "local sim-b: $outs"
code=$(C -o "$OUT/nolocal.txt" -w '%{http_code}' "http://$NA:31603/")
[[ $code == 503 ]] && grep -q "no endpoints on node sim-a" "$OUT/nolocal.txt" \
  && pass "Local without an endpoint on the receiving node answers 503" || fail "nolocal: $code $(cat "$OUT/nolocal.txt")"
[[ $(C "http://$NB:31603/") =~ ^web-b ]] && pass "the same service on the node that has the endpoint works" || fail "only-b on sim-b"

echo "== sessionAffinity: ClientIP across nodes"
[[ $(distinct 6 --interface 127.20.16.98 "http://$NA:31602/") == 1 && $(distinct 6 --interface 127.20.16.97 "http://$NB:31602/") == 1 ]] \
  && pass "each client address sticks to one pod" || fail "affinity"
p1=$(C --interface 127.20.16.98 "http://$NA:31602/"); p2=$(C --interface 127.20.16.98 "http://$NB:31602/")
[[ "$p1" == "$p2" ]] && pass "the same client sticks to the same pod whichever node it comes in through" || fail "affinity across nodes: $p1 / $p2"

echo "== NetworkPolicy ipBlock on the client address (Local)"
[[ $(C --interface 127.20.16.99 "http://$NA:31606/") == "guarded peer=127.20.16.99" ]] \
  && pass "the allowed client address gets through" || fail "guarded allowed: $(C --interface 127.20.16.99 "http://$NA:31606/")"
code=$(C -o "$OUT/denied.txt" -w '%{http_code}' --interface 127.20.16.98 "http://$NA:31606/")
[[ $code == 403 ]] && pass "another client address is denied (403)" || fail "guarded denied: $code $(cat "$OUT/denied.txt")"

echo "== line-based TCP and UDP node ports"
out=$(lineq "$NB:31604" hello world)
[[ "$out" == "chat-a:hello|chat-a:world" ]] && pass "line-based TCP via sim-b reaches chat-a on sim-a, one connection, one answer per line" || fail "line: $out"
out=$(udpq "$NA:31605" hi 127.20.16.98)
[[ "$out" == "dgram:hi peer=" ]] && pass "UDP datagram via sim-a reaches udp-b on sim-b" || fail "udp: $out"

echo "== the kernel node: its uplink address (hostfwd) and its pod network address"
wait_for "kernel-k opened the node ports" 60 has "nodePort 31600/http open on 10\\.244\\.[0-9]+\\.1, 10\\.0\\.2\\.15" cat "$OUT/nodes/kernel-k.log"
out=$(C "http://127.0.0.1:16230/")
[[ $out =~ ^web-[abk]\ peer=$ ]] && pass "Cluster via the kernel node's uplink address (10.0.2.15:31600)" || fail "kernel uplink: $out"
outs=$(for _ in 1 2 3; do C "http://127.0.0.1:16231/"; echo; done | sort -u)
[[ "$outs" == "web-k peer=10.0.2.2" ]] && pass "Local via the kernel node: only web-k, which sees the client address (QEMU's 10.0.2.2)" || fail "kernel local: $outs"
out=$(udpq 127.0.0.1:16232 hey)
[[ "$out" == "dgram:hey peer=" ]] && pass "UDP via the kernel node's uplink address" || fail "kernel udp: $out"
out=$(lineq 127.0.0.1:16233 one two)
[[ "$out" == "chat-a:one|chat-a:two" ]] && pass "line-based TCP via the kernel node's uplink address" || fail "kernel line: $out"
NODEIP=$($A get node kernel-k -o json | python3 -c 'import json,sys; c=json.load(sys.stdin)["spec"]["podCIDR"]; print(c.rsplit(".",1)[0]+".1")')
cat > "$OUT/frompod.yaml" <<YAML
apiVersion: v1
kind: Pod
metadata: {name: from-pod}
spec:
  nodeName: kernel-k
  restartPolicy: Never
  caps: [http]
  program: |
    "GET" "http://$NODEIP:31601/" "" http emit
YAML
$A apply -f "$OUT/frompod.yaml" >/dev/null
wait_for "a pod on kernel-k reaches the node port on its node's pod network address ($NODEIP:31601)" 60 has "^web-k peer=10\\.244\\." $A logs from-pod

echo "== akd's own --node-ports listener keeps working"
[[ $(C "http://127.0.0.1:31600/") =~ ^web-[abk] ]] && pass "akd's node port on 127.0.0.1 still answers" || fail "akd node port"

echo "== deleting a service closes its node port on the nodes"
$A delete svc web >/dev/null
wait_for "sim-a closed node port 31600" 20 has "nodePort 31600: closed" cat "$OUT/sim-a.log"
[[ -z $(C "http://$NA:31600/" || true) ]] && pass "nothing answers on sim-a's 31600 any more" || fail "still open"

echo "== akd stopped: the nodes forward node-port traffic themselves (endpoint tables on the nodes)"
kill "${PIDS[0]}" 2>/dev/null || true
wait "${PIDS[0]}" 2>/dev/null || true
sleep 4
has "^web-a peer=127\\.20\\.16\\.98$" C --interface 127.20.16.98 "http://$NA:31601/" \
  && pass "akd down: Local on sim-a still answers from web-a with the client address" || fail "down local: $(C --interface 127.20.16.98 "http://$NA:31601/")"
outs=$(for _ in 1 2 3 4 5 6; do C "http://$NA:31607/"; echo; done | sort -u | tr '\n' ' ')
[[ "$outs" == "web-a peer= web-b peer= " ]] \
  && pass "akd down: Cluster on sim-a spreads over web-a (local) and web-b (sim-b, straight over the pod network); the pod sees no client address" || fail "down cluster: $outs"
[[ $(distinct 6 --interface 127.20.16.98 "http://$NA:31602/") == 1 && $(distinct 6 --interface 127.20.16.97 "http://$NB:31602/") == 1 ]] \
  && pass "akd down: sessionAffinity ClientIP still sticks per client" || fail "down affinity"
[[ $(C --interface 127.20.16.99 "http://$NA:31606/") == "guarded peer=127.20.16.99" ]] \
  && pass "akd down: the NetworkPolicy ipBlock still lets the allowed client in" || fail "down guarded allowed"
code=$(C -o /dev/null -w '%{http_code}' --interface 127.20.16.98 "http://$NA:31606/")
[[ $code == 403 ]] && pass "akd down: another client is still denied (403)" || fail "down guarded denied: $code"
out=$(lineq "$NB:31604" again more)
[[ "$out" == "chat-a:again|chat-a:more" ]] && pass "akd down: line-based TCP via sim-b reaches chat-a on sim-a directly" || fail "down line: $out"
out=$(udpq "$NA:31605" dn 127.20.16.98)
[[ "$out" == "dgram:dn peer=" ]] && pass "akd down: UDP via sim-a reaches udp-b on sim-b directly" || fail "down udp: $out"
code=$(C -o "$OUT/down503.txt" -w '%{http_code}' "http://$NA:31603/")
[[ $code == 503 ]] && grep -q "no endpoints on node sim-a" "$OUT/down503.txt" \
  && pass "akd down: Local without a local endpoint is still 503" || fail "down 503: $code"
outs=$(for _ in 1 2 3; do C "http://127.0.0.1:16231/"; echo; done | sort -u)
[[ "$outs" == "web-k peer=10.0.2.2" ]] && pass "akd down: Local via the kernel node's uplink address answers from web-k" || fail "down kernel local: $outs"
outs=$(for _ in 1 2 3; do C "http://127.0.0.1:16199/"; echo; done | sort -u)
[[ "$outs" == "web-k peer=" ]] \
  && pass "akd down: Cluster via the kernel node uses the endpoint it reaches without akd (web-k)" || fail "down kernel cluster: $outs"

echo "all $PASSED nodeport checks passed"
