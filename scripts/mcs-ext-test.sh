#!/usr/bin/env bash
# 多集群服务的扩展检查（multicluster-test.sh 之外的）：一个联邦 + 3 个成员集群（m1 ap/ap-a、m2 ap/ap-b、m3 eu/eu-a）。
#  - 选端点集群：按权重（fed.ak.agent/weight 3:1）、按拓扑（同 region 的优先）、按延迟（慢的集群测过以后不再选）
#  - 指定集群的名字 `<集群>.<svc>.<ns>.svc.clusterset.local`，`call` 只去那个集群
#  - 无头服务：ServiceImport 是 Headless 类型、每个导出集群一个地址，`<Pod>.<集群>.<svc>.<ns>.svc.clusterset.local`
#    只到那个 Pod，SRV 记录（ClusterSetIP 的和 Headless 的）
#  - 跨集群的原始 TCP 和 UDP（一问一答）
#  - 调用方的出站 NetworkPolicy 管跨集群调用（podSelector 按导出的 Service 的选择器，ipBlock 按 clusterset 地址）
#  - 网关证书：私钥在成员里生成（联邦只签 CSR、不知道私钥），按有效期的 2/3 轮换，akctl fed revoke 和退出时吊销，
#    别的成员的网关拒绝吊销了的证书
# 端口 14700–14739。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
A=./target/release/akctl
D=$ROOT/target/mcs-ext
rm -rf "$D" && mkdir -p "$D"
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
N=0
pass() { N=$((N + 1)); printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  for i in 1 2 3; do echo "--- m$i events"; M $i events 2>&1 | tail -12 || true; done
  for f in fed m1 m2 m3; do echo "--- $f"; tail -20 "$D/$f.log" 2>/dev/null || true; done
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
has() { local pat=$1 out; shift; out=$("$@" 2>&1) || true; grep -qE -- "$pat" <<<"$out"; }
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

cargo build --release -q
rnd() { head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
TF=fed-$(rnd); T1=m1-$(rnd); T2=m2-$(rnd); T3=m3-$(rnd)
printf '%s,fed-admin,system:masters\n' "$TF" > "$D/fed-tokens.csv"
for i in 1 2 3; do v=T$i; printf '%s,cluster-admin,system:masters\n' "${!v}" > "$D/m$i-tokens.csv"; done
FED=127.0.0.1:14700
declare -A API NODES GWY DNS
for i in 1 2 3; do
  API[$i]=127.0.0.1:147${i}0; NODES[$i]=127.0.0.1:147${i}1; GWY[$i]=127.0.0.1:147${i}2; DNS[$i]=127.0.0.1:147${i}3
done
F() { $A --server $FED --token "$TF" "$@"; }
M() { local i=$1 v=T$1; shift; $A --server "${API[$i]}" --token "${!v}" "$@"; }

for i in 1 2 3; do
  ./target/release/akd --api "${API[$i]}" --nodes "${NODES[$i]}" --dns "${DNS[$i]}" --fed-gateway "${GWY[$i]}" \
    --pod-index-base $((150 + i * 10)) --token-file "$D/m$i-tokens.csv" --data-dir "$D/m$i" 2>>"$D/m$i.log" &
  PIDS+=($!)
done
./target/release/akd --federation fed --api $FED --token-file "$D/fed-tokens.csv" --data-dir "$D/fed" 2>>"$D/fed.log" &
PIDS+=($!)
sleep 0.6
for i in 1 2 3; do
  for n in a b; do
    ./target/release/ak-node-sim --name "m$i-$n" --server "${NODES[$i]}" 2>>"$D/nodes.log" &
    PIDS+=($!)
  done
done

echo "== join"
F fed join m1 --cluster-server "http://${API[1]}" --cluster-token "$T1" --gateway "${GWY[1]}" --region ap --zone ap-a >/dev/null
F fed join m2 --cluster-server "http://${API[2]}" --cluster-token "$T2" --gateway "${GWY[2]}" --region ap --zone ap-b >/dev/null
F fed join m3 --cluster-server "http://${API[3]}" --cluster-token "$T3" --gateway "${GWY[3]}" --region eu --zone eu-a >/dev/null
wait_for "three member clusters are Ready" 20 bash -c "[[ \$($A --server $FED --token $TF fed clusters | grep -c ' True ') -eq 3 ]]"
gw_zone() { M "$1" get secret fed-gateway -n fed-system -o json | json "__import__('base64').b64decode(d['data']['zone']).decode()"; }
for i in 1 2 3; do wait_for "m$i's gateway Secret carries its zone" 20 eval "[[ \$(gw_zone $i) == *-? ]]"; done

# 一个 Service 的后端（按请求起 Pod），回答里有集群（节点名）；slow=1 时先睡 1.5 秒
svc_yaml() { # 名字 [慢]
  local prog='"served by " node cat " pod " cat "POD_NAME" env@ cat emit'
  [[ ${2:-} == slow ]] && prog="1500 sleep $prog"
  cat <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, labels: {app: $1}}
spec:
  replicas: 0
  template:
    metadata: {labels: {app: $1}}
    spec:
      fuel: 50000
      program: '$prog'
---
apiVersion: v1
kind: Service
metadata: {name: $1}
spec:
  selector: {app: $1}
  ports: [{name: http, port: 80, targetPort: 8080}]
EOF
}
export_yaml() { # 名字 权重 [方式]
  printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata:\n  name: %s\n  annotations: {fed.ak.agent/weight: "%s", fed.ak.agent/endpoint-selection: "%s"}\n' "$1" "$2" "${3:-}"
}
for i in 1 2; do svc_yaml wgt | M $i apply -f - >/dev/null; done
export_yaml wgt 3 weighted | M 1 apply -f - >/dev/null
export_yaml wgt 1 | M 2 apply -f - >/dev/null
for i in 1 3; do svc_yaml topo | M $i apply -f - >/dev/null; done
export_yaml topo 1 topology | M 1 apply -f - >/dev/null
export_yaml topo 1 | M 3 apply -f - >/dev/null
svc_yaml lat | M 1 apply -f - >/dev/null
svc_yaml lat slow | M 3 apply -f - >/dev/null
export_yaml lat 1 latency | M 1 apply -f - >/dev/null
export_yaml lat 1 | M 3 apply -f - >/dev/null
imp() { M "$1" get serviceimport "$2" -o json; }
both() { local o; o=$(imp "$1" "$2") && [[ $(json 'len(d["status"]["clusters"])' <<<"$o") == 2 && $(json 'd["status"]["endpointSelection"]' <<<"$o") == "$3" ]]; }
wait_for "m3 imports wgt from m1 and m2 (weighted)" 30 both 3 wgt weighted
wait_for "m2 imports topo from m1 and m3 (topology)" 30 both 2 topo topology
wait_for "m2 imports lat from m1 and m3 (latency)" 30 both 2 lat latency
imp 3 wgt > "$D/wgt.json"
[[ $(json '",".join(f"{c["cluster"]}:{c["weight"]}:{c["zone"]}" for c in d["status"]["clusters"])' < "$D/wgt.json") == "m1:3:ap-a,m2:1:ap-b" ]] \
  && pass "the ServiceImport lists each exporter's weight and zone" || fail "import: $(cat "$D/wgt.json")"
[[ $(json 'd["status"]["backend"]["selector"]["app"]+":"+str(d["status"]["backend"]["port"])' < "$D/wgt.json") == wgt:8080 ]] \
  && pass "and the backend's labels and port (for the caller's egress policy)" || fail "backend: $(cat "$D/wgt.json")"

echo "== endpoint selection"
calls() { # 名字 次数 → 一行一个回答
  local p=''; for _ in $(seq 1 "$2"); do p+="\"$1\" \"x\" call emit \"|\" emit "; done; echo "$p"
}
pod_yaml() { # 名字 标签 程序
  cat <<EOF
apiVersion: v1
kind: Pod
metadata: {name: $1, labels: {role: $2}}
spec:
  caps: [call, http]
  fuel: 200000
  program: '$3'
EOF
}
served() { M "$1" logs "$2" 2>/dev/null | tr '|' '\n' | grep -oE 'served by m[0-9]' | sed 's/served by //' | tr '\n' ' '; }
done8() { [[ $(served "$1" "$2" | wc -w) -ge $3 ]]; }
pod_yaml w-client c "$(calls wgt.default.svc.clusterset.local 8)" | M 3 apply -f - >/dev/null
wait_for "8 calls from m3 to wgt are answered" 90 done8 3 w-client 8
S=$(served 3 w-client); echo "    $S"
[[ $(grep -o m1 <<<"$S" | wc -l) == 6 && $(grep -o m2 <<<"$S" | wc -l) == 2 ]] \
  && pass "weighted: m1 (weight 3) answered 6 and m2 (weight 1) answered 2" || fail "weighted: $S"
pod_yaml t-client c "$(calls topo.default.svc.clusterset.local 4)" | M 2 apply -f - >/dev/null
wait_for "4 calls from m2 to topo are answered" 60 done8 2 t-client 4
S=$(served 2 t-client); echo "    $S"
[[ $S == "m1 m1 m1 m1 " ]] && pass "topology: m2 (region ap) always goes to m1 (ap), never to m3 (eu)" || fail "topology: $S"
pod_yaml l-client c "$(calls lat.default.svc.clusterset.local 6)" | M 2 apply -f - >/dev/null
wait_for "6 calls from m2 to lat are answered" 90 done8 2 l-client 6
S=$(served 2 l-client); echo "    $S"
[[ $(grep -o m3 <<<"$S" | wc -l) -le 1 && $(awk '{print $2 $3 $4 $5 $6}' <<<"$S") == m1m1m1m1m1 ]] \
  && pass "latency: after one try of the slow m3 every call goes to m1" || fail "latency: $S"
pod_yaml d-client c "$(calls m2.wgt.default.svc.clusterset.local 3)" | M 3 apply -f - >/dev/null
wait_for "3 calls from m3 to m2.wgt (a cluster-directed name) are answered" 60 done8 3 d-client 3
[[ $(served 3 d-client) == "m2 m2 m2 " ]] && pass "a cluster-directed name only goes to that cluster" || fail "directed: $(served 3 d-client)"
pod_yaml d-bad c '"m3.wgt.default.svc.clusterset.local" "x" call emit' | M 3 apply -f - >/dev/null
wait_for "a cluster that does not export the Service is an error" 30 has "cluster m3 does not export wgt" M 3 describe pod d-bad

echo "== headless services across clusters"
hl_pod() { # 名字
  cat <<EOF
apiVersion: v1
kind: Pod
metadata: {name: $1, labels: {app: hl}}
spec:
  containers: [{name: web, ports: [{containerPort: 8080}]}]
  program: '"pod " "POD_NAME" env@ cat " path " cat "REQUEST_PATH" env@ cat " on " cat node cat emit'
EOF
}
hl_svc='apiVersion: v1
kind: Service
metadata: {name: hl}
spec:
  clusterIP: None
  selector: {app: hl}
  ports: [{name: http, port: 8080}]'
hl_pod hl-a | M 1 apply -f - >/dev/null
hl_pod hl-b | M 2 apply -f - >/dev/null
hl_pod hl-c | M 2 apply -f - >/dev/null
for i in 1 2; do
  echo "$hl_svc" | M $i apply -f - >/dev/null
  printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: hl}\n' | M $i apply -f - >/dev/null
done
hl_ready() { local o; o=$(imp 3 hl) && [[ $(json 'd["spec"]["type"]+str(len(d["spec"]["ips"]))+",".join(h for c in d["status"]["clusters"] for h in c["hosts"])' <<<"$o") == "Headless2hl-a,hl-b,hl-c" ]]; }
wait_for "m3's ServiceImport for hl is Headless with one address per cluster and the endpoint pods" 40 hl_ready
imp 3 hl > "$D/hl.json"
IP1=$(json '[c["ip"] for c in d["status"]["clusters"] if c["cluster"]=="m1"][0]' < "$D/hl.json")
IP2=$(json '[c["ip"] for c in d["status"]["clusters"] if c["cluster"]=="m2"][0]' < "$D/hl.json")
[[ $IP1 != "$IP2" && $(json '",".join(d["spec"]["ips"])' < "$D/hl.json") == "$IP1,$IP2" ]] && pass "spec.ips are m1's $IP1 and m2's $IP2" || fail "ips: $(cat "$D/hl.json")"
dq() { python3 scripts/dnsq.py "${DNS[3]}" "$@" | sort | tr '\n' ' '; }
[[ $(dq hl.default.svc.clusterset.local A) == "$(printf 'A %s\nA %s\n' "$IP1" "$IP2" | sort | tr '\n' ' ')" ]] && pass "hl.default.svc.clusterset.local has both addresses" || fail "dns: $(dq hl.default.svc.clusterset.local A)"
[[ $(dq m2.hl.default.svc.clusterset.local A) == "A $IP2 " && $(dq hl-a.m1.hl.default.svc.clusterset.local A) == "A $IP1 " ]] \
  && pass "<cluster>.hl and <pod>.<cluster>.hl resolve to that cluster's address" || fail "dns2: $(dq m2.hl.default.svc.clusterset.local A) / $(dq hl-a.m1.hl.default.svc.clusterset.local A)"
has NXDOMAIN dq hl-a.m2.hl.default.svc.clusterset.local A && pass "a pod name that is not an endpoint in that cluster is NXDOMAIN" || fail "nx"
S=$(dq _http._tcp.hl.default.svc.clusterset.local SRV)
[[ $S == *"8080 hl-a.m1.hl.default.svc.clusterset.local"*"8080 hl-b.m2.hl.default.svc.clusterset.local"*"8080 hl-c.m2.hl.default.svc.clusterset.local"* ]] \
  && pass "SRV for the headless import lists every endpoint as <pod>.<cluster>.hl" || fail "srv: $S"
VIPW=$(json 'd["spec"]["ips"][0]' < "$D/wgt.json")
S=$(dq _http._tcp.wgt.default.svc.clusterset.local SRV)
[[ $S == "SRV 0 100 80 wgt.default.svc.clusterset.local " ]] && pass "SRV for a ClusterSetIP import points at the clusterset name" || fail "srv2: $S"
P='"GET" "http://hl-c.m2.hl.default.svc.clusterset.local:8080/one" "" http emit "|" emit'
P+=" \"GET\" \"http://$IP1:8080/two\" \"\" http emit \"|\" emit"
P+=' "GET" "http://m2.hl.default.svc.clusterset.local:8080/three" "" http emit'
pod_yaml h-client c "$P" | M 3 apply -f - >/dev/null
wait_for "http from m3 to the headless service is answered" 60 has "three" M 3 logs h-client
O=$(M 3 logs h-client); echo "    $O"
grep -q "pod hl-c path /one on m2-" <<<"$O" && pass "http to hl-c.m2.hl reaches exactly the pod hl-c in m2" || fail "pod: $O"
grep -q "pod hl-a path /two on m1-" <<<"$O" && pass "http to m1's address of the headless import goes to m1" || fail "ip: $O"
grep -qE "pod hl-[bc] path /three on m2-" <<<"$O" && pass "http to m2.hl goes to an endpoint in m2" || fail "cluster: $O"

echo "== the caller's egress NetworkPolicy"
cat > "$D/egress.yaml" <<EOF
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: locked}
spec:
  podSelector: {matchLabels: {role: locked}}
  policyTypes: [Egress]
  egress: [{to: [{podSelector: {matchLabels: {app: nothing}}}]}]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: by-label}
spec:
  podSelector: {matchLabels: {role: by-label}}
  policyTypes: [Egress]
  egress: [{to: [{podSelector: {matchLabels: {app: wgt}}}], ports: [{port: 8080}]}]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: by-ip}
spec:
  podSelector: {matchLabels: {role: by-ip}}
  policyTypes: [Egress]
  egress: [{to: [{ipBlock: {cidr: $VIPW/32}}]}]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: wrong-port}
spec:
  podSelector: {matchLabels: {role: wrong-port}}
  policyTypes: [Egress]
  egress: [{to: [{podSelector: {matchLabels: {app: wgt}}}], ports: [{port: 9999}]}]
EOF
M 3 apply -f "$D/egress.yaml" >/dev/null
for r in locked by-label by-ip wrong-port; do
  pod_yaml "e-$r" "$r" '"wgt.default.svc.clusterset.local" "x" call emit' | M 3 apply -f - >/dev/null
done
wait_for "a caller whose egress policy allows nothing there cannot call across clusters" 30 has "egress to port 8080 denied by NetworkPolicy" M 3 describe pod e-locked
wait_for "a podSelector on the exported Service's labels allows it (namespace sameness)" 40 has "served by m[12]" M 3 logs e-by-label
wait_for "an ipBlock with the clusterset IP allows it" 40 has "served by m[12]" M 3 logs e-by-ip
wait_for "the port in the egress rule is the backend's port (9999 does not allow 8080)" 30 has "egress to port 8080 denied" M 3 describe pod e-wrong-port
has "clusterset.deny.*egress to port 8080 denied" M 3 events && pass "the denial is an event in the caller's cluster" || fail "event: $(M 3 events | tail -5)"

echo "== raw TCP and UDP across clusters"
cat > "$D/raw.yaml" <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: tcp-echo, labels: {app: tcp-echo}}
spec:
  containers: [{name: agent, ports: [{name: tcp-echo, containerPort: 7000}]}]
  program: '"echo:" "REQUEST" env@ cat " on " cat node cat emit'
---
apiVersion: v1
kind: Service
metadata: {name: tcp-echo}
spec:
  selector: {app: tcp-echo}
  ports: [{name: raw, port: 7, targetPort: 7000}]
---
apiVersion: v1
kind: Pod
metadata: {name: udp-echo, labels: {app: udp-echo}}
spec:
  containers: [{name: agent, ports: [{containerPort: 5300, protocol: UDP}]}]
  program: '"pong:" "REQUEST" env@ cat " on " cat node cat emit'
---
apiVersion: v1
kind: Service
metadata: {name: udp-echo}
spec:
  selector: {app: udp-echo}
  ports: [{name: dns, port: 53, targetPort: 5300, protocol: UDP}]
EOF
M 1 apply -f "$D/raw.yaml" >/dev/null
for x in tcp-echo udp-echo; do
  printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: %s}\n' "$x" | M 1 apply -f - >/dev/null
  wait_for "m3 imports $x" 30 has '"cluster": "m1"|"cluster":"m1"' M 3 get serviceimport "$x" -o json
done
cat > "$D/raw-client.yaml" <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: raw-client}
spec:
  caps: [tcp, udp]
  program: '"tcp-echo.default.svc.clusterset.local:7" "over tcp" tcp emit " | " emit "udp-echo.default.svc.clusterset.local:53" "over udp" udp emit'
EOF
M 3 apply -f "$D/raw-client.yaml" >/dev/null
wait_for "a pod in m3 talks raw TCP and UDP to m1's pods by their clusterset names" 40 has "echo:over tcp on m1-[ab] \| pong:over udp on m1-[ab]" M 3 logs raw-client
M 3 logs raw-client; echo

echo "== gateway certificates: CSR, rotation, revocation"
sec() { M "$1" get secret "$2" -n fed-system -o json | json "__import__('base64').b64decode(d['data'].get('$3','')).decode()"; }
for i in 1 2 3; do
  sec $i fed-gateway tls.crt > "$D/c$i.crt"; sec $i fed-gateway-key tls.key > "$D/k$i.key"
  [[ -z $(sec $i fed-gateway tls.key) && -s "$D/k$i.key" ]] || fail "m$i: the gateway Secret must not carry a key"
  [[ $(openssl x509 -in "$D/c$i.crt" -pubkey -noout) == "$(openssl pkey -in "$D/k$i.key" -pubout)" ]] || fail "m$i: certificate and key do not match"
done
pass "every member generated its own gateway key; the federation's certificate is for that key and carries no key"
has "CERTIFICATE REQUEST" M 1 get configmap fed-gateway-csr -n fed-system -o json && pass "the member's CSR is in fed-system/fed-gateway-csr" || fail "csr"
B=$(sed -n 2p "$D/k1.key")
if grep -rqF "$B" "$D/fed"; then fail "the federation's state must not contain a member's private key"; fi
pass "the federation's state never held a member's private key"
GW1="m1.gateway.fed.ak.agent:${GWY[1]##*:}"
sec 1 fed-gateway ca.crt > "$D/ca.crt"
gw1() { curl -s --noproxy '*' --max-time 10 --resolve "$GW1:127.0.0.1" --cacert "$D/ca.crt" --cert "$1" --key "$2" "https://$GW1/healthz"; }
has "ok: federation gateway of cluster m1" gw1 "$D/c2.crt" "$D/k2.key" && pass "m2's own key and certificate work at m1's gateway" || fail "gw: $(gw1 "$D/c2.crt" "$D/k2.key")"
serial() { openssl x509 -in "$1" -noout -serial | cut -d= -f2; }
S1=$(serial "$D/c1.crt")
# 轮换：有效期改成 30 秒，过了 2/3（约 20 秒）成员换新私钥重新请求
F patch cluster m1 -p '{"metadata":{"annotations":{"fed.ak.agent/gateway-certificate-seconds":"30"}}}' >/dev/null
short() { sec 1 fed-gateway tls.crt > "$D/c1b.crt"; local a b; a=$(date -d "$(openssl x509 -in "$D/c1b.crt" -noout -startdate | cut -d= -f2)" +%s); b=$(date -d "$(openssl x509 -in "$D/c1b.crt" -noout -enddate | cut -d= -f2)" +%s); [[ $((b - a)) -le 40 ]]; }
wait_for "the federation re-signs m1's certificate with the new lifetime (30s)" 20 short
S2=$(serial "$D/c1b.crt")
rotated() { sec 1 fed-gateway tls.crt > "$D/c1c.crt"; sec 1 fed-gateway-key tls.key > "$D/k1c.key"; [[ $(serial "$D/c1c.crt") != "$S2" && $(openssl x509 -in "$D/c1c.crt" -pubkey -noout) == "$(openssl pkey -in "$D/k1c.key" -pubout)" ]] && ! cmp -s "$D/k1.key" "$D/k1c.key"; }
wait_for "m1 rotates its key at 2/3 of the lifetime and gets a new certificate for the new key" 45 rotated
has "switched to the new gateway key" cat "$D/m1.log" && pass "m1 logged the switch" || fail "rotation log"
pod_yaml r-client c '"m2.wgt.default.svc.clusterset.local" "x" call emit' | M 1 apply -f - >/dev/null
wait_for "after the rotation m1 still calls m2 through the gateways" 40 has "served by m2" M 1 logs r-client
# 吊销
F fed revoke m2 >/dev/null
revoked2() { [[ $(gw1 "$D/c2.crt" "$D/k2.key") == *"is revoked by the federation"* ]]; }
wait_for "akctl fed revoke m2: m1's gateway refuses m2's old certificate" 20 revoked2
has "certificate $(serial "$D/c2.crt" | tr 'A-F' 'a-f') of cluster \"m2\" is revoked" cat "$D/m1.log" && pass "m1's gateway logged the revoked certificate" || fail "revoke log"
newcert2() { sec 2 fed-gateway tls.crt > "$D/c2b.crt"; [[ $(serial "$D/c2b.crt") != "$(serial "$D/c2.crt")" ]]; }
wait_for "m2 requests a new certificate with a new key and gets it" 30 newcert2
pod_yaml v-client c '"m1.wgt.default.svc.clusterset.local" "x" call emit' | M 2 apply -f - >/dev/null
wait_for "with the new certificate m2 calls m1 again" 40 has "served by m1" M 2 logs v-client
# 退出的集群的证书也吊销
sec 3 fed-gateway tls.crt > "$D/c3.crt"
has "ok: federation gateway" gw1 "$D/c3.crt" "$D/k3.key" || fail "m3 cert before unjoin"
F fed unjoin m3 >/dev/null
wait_for "after m3 unjoins, m1's gateway refuses m3's certificate" 30 eval '[[ $(gw1 "$D/c3.crt" "$D/k3.key") == *"is revoked"* ]]'

echo "ALL $N CHECKS PASSED"
