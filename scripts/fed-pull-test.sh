#!/usr/bin/env bash
# 拉模式的联邦成员：成员从里面往外连联邦的 --fed-tunnel，联邦不知道成员的 API 地址、不存成员的令牌。
#  - akctl fed join m2 --pull：加入令牌、CA 证书、成员 akd 的参数
#  - 成员没连上之前 Cluster 不 Ready；连上以后分发、状态汇总、网关证书（CSR 经隧道）、多集群服务照常
#  - 令牌不对的隧道被拒绝；成员重启后重新连上；退出时经隧道清理
# 端口 14770–14789。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
A=./target/release/akctl
D=$ROOT/target/fed-pull
rm -rf "$D" && mkdir -p "$D"
PIDS=()
declare -A MPID
cleanup() { for p in "${PIDS[@]}" "${MPID[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
N=0
pass() { N=$((N + 1)); printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  for f in fed m1 m2; do echo "--- $f"; tail -20 "$D/$f.log" 2>/dev/null || true; done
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
TF=fed-$(rnd); T1=m1-$(rnd); T2=m2-$(rnd)
printf '%s,fed-admin,system:masters\n' "$TF" > "$D/fed-tokens.csv"
printf '%s,cluster-admin,system:masters\n' "$T1" > "$D/m1-tokens.csv"
printf '%s,cluster-admin,system:masters\n' "$T2" > "$D/m2-tokens.csv"
FED=127.0.0.1:14770; TUN=127.0.0.1:14771
declare -A API=([1]=127.0.0.1:14772 [2]=127.0.0.1:14776)
declare -A NODES=([1]=127.0.0.1:14773 [2]=127.0.0.1:14777)
declare -A GWY=([1]=127.0.0.1:14774 [2]=127.0.0.1:14778)
declare -A DNS=([1]=127.0.0.1:14775 [2]=127.0.0.1:14779)
F() { $A --server $FED --token "$TF" "$@"; }
M() { local i=$1 v=T$1; shift; $A --server "${API[$i]}" --token "${!v}" "$@"; }

./target/release/akd --federation fed --api $FED --fed-tunnel $TUN --token-file "$D/fed-tokens.csv" --data-dir "$D/fed" 2>>"$D/fed.log" &
PIDS+=($!)
start_member() { # i [额外参数…]
  local i=$1; shift
  ./target/release/akd --api "${API[$i]}" --nodes "${NODES[$i]}" --dns "${DNS[$i]}" --fed-gateway "${GWY[$i]}" \
    --pod-index-base $((200 + i * 10)) --token-file "$D/m$i-tokens.csv" --data-dir "$D/m$i" "$@" 2>>"$D/m$i.log" &
  MPID[$i]=$!
}
start_member 1
sleep 0.6
for i in 1 2; do
  for n in a b; do
    ./target/release/ak-node-sim --name "m$i-$n" --server "${NODES[$i]}" 2>>"$D/nodes.log" &
    PIDS+=($!)
  done
done

echo "== join: m1 in push mode, m2 in pull mode"
F fed join m1 --cluster-server "http://${API[1]}" --cluster-token "$T1" --gateway "${GWY[1]}" >/dev/null
wait_for "the federation registered its tunnel address" 10 has "$TUN" F get configmap fed-tunnel -n fed-system -o json
OUT=$(F fed join m2 --pull --gateway "${GWY[2]}" --ca-out "$D/fed-ca.crt" --labels region=edge)
echo "$OUT"
FLAGS=$(sed -n 's/^  \(--fed-pull .*\)$/\1/p' <<<"$OUT")
[[ $FLAGS == "--fed-pull $TUN --fed-cluster m2 --fed-pull-token "*" --fed-ca $D/fed-ca.crt" ]] && pass "akctl fed join --pull prints the member's flags with the tunnel address" || fail "flags: $FLAGS"
openssl x509 -in "$D/fed-ca.crt" -noout -subject | grep -q "ak federation" && pass "and writes the federation CA certificate (only the certificate)" || fail "ca file"
F get cluster m2 -o json > "$D/c2.json"
[[ $(json 'd["spec"]["syncMode"]' < "$D/c2.json") == Pull && $(json 'd["spec"].get("apiEndpoint","")' < "$D/c2.json") == "" ]] \
  && pass "the Cluster has syncMode Pull and no API endpoint" || fail "cluster: $(cat "$D/c2.json")"
if F get secret m2-credentials -n fed-system >/dev/null 2>&1; then fail "the federation must not hold m2's credentials"; fi
pass "the federation holds no token for m2's API"
sleep 2
[[ $(F get cluster m2 -o json | json 'd.get("status",{}).get("ready","")') != True ]] && pass "m2 is not Ready before it connects" || fail "ready too early"
has "not connected" F fed clusters && pass "fed clusters says it is not connected" || fail "msg: $(F fed clusters)"

echo "== the member connects"
read -r -a PF <<<"$FLAGS"
start_member 2 "${PF[@]}"
wait_for "m2 connects its tunnel and becomes Ready" 20 bash -c "$A --server $FED --token $TF fed clusters | grep -q '^m2 .* True '"
grep -q "cluster m2 connected its tunnel" "$D/fed.log" && pass "the federation logged the tunnel" || fail "tunnel log"
grep -q "connected to the federation at $TUN as cluster m2" "$D/m2.log" && pass "m2 logged it" || fail "member log"
wait_for "m2's gateway certificate came through the tunnel (CSR signed)" 20 has '"tls.crt"' M 2 get secret fed-gateway -n fed-system -o json

cat > "$D/web.yaml" <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata: {name: web, labels: {app: web}}
spec:
  replicas: 4
  template:
    metadata: {labels: {app: web}}
    spec:
      containers: [{name: agent, ports: [{containerPort: 8080}]}]
      program: '"web on " node cat emit'
---
apiVersion: v1
kind: Service
metadata: {name: web}
spec:
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: web}
spec:
  resourceSelectors:
  - {apiVersion: apps/v1, kind: Deployment, name: web}
  - {apiVersion: v1, kind: Service, name: web}
  placement:
    clusterAffinity: {clusterNames: [m1, m2]}
    replicaScheduling: {replicaSchedulingType: Divided}
YAML
F apply -f "$D/web.yaml" >/dev/null
rep() { M "$1" get deployment web -o json 2>/dev/null | json 'd["spec"]["replicas"]' 2>/dev/null || true; }
wait_for "the Deployment is divided 2/2, m2 through its tunnel" 30 eval '[[ "$(rep 1)$(rep 2)" == 22 ]]'
wait_for "the binding sees 4/4 ready (status read through the tunnel)" 60 has "web-deployment .* 4/4" F fed bindings
printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: web}\n' | M 2 apply -f - >/dev/null
wait_for "m2's ServiceExport is imported into m1" 30 has '"cluster": "m2"|"cluster":"m2"' M 1 get serviceimport web -o json
cat > "$D/client.yaml" <<'YAML'
apiVersion: v1
kind: Pod
metadata: {name: client}
spec:
  caps: [http]
  program: '"GET" "http://m2.web.default.svc.clusterset.local/" "" http emit'
YAML
M 1 apply -f "$D/client.yaml" >/dev/null
wait_for "a pod in m1 reaches m2's Service through the gateways" 40 has "web on m2-" M 1 logs client

echo "== a wrong token, a restart, unjoin"
o=$(printf 'AK-TUNNEL/1 m2 not-the-token\n' | timeout 5 openssl s_client -connect $TUN -servername tunnel.fed.ak.agent -CAfile "$D/fed-ca.crt" -quiet 2>/dev/null || true)
[[ $o == ERR* ]] && pass "a tunnel with a wrong token is refused" || fail "wrong token: $o"
o=$(printf 'AK-TUNNEL/1 m1 whatever\n' | timeout 5 openssl s_client -connect $TUN -servername tunnel.fed.ak.agent -CAfile "$D/fed-ca.crt" -quiet 2>/dev/null || true)
[[ $o == ERR* ]] && pass "a push-mode cluster cannot open a tunnel" || fail "push: $o"
kill "${MPID[2]}"; wait "${MPID[2]}" 2>/dev/null || true
wait_for "with m2 down the federation marks it not Ready" 30 bash -c "! $A --server $FED --token $TF fed clusters | grep -q '^m2 .* True '"
start_member 2 "${PF[@]}"
wait_for "the restarted m2 reconnects and is Ready again" 30 bash -c "$A --server $FED --token $TF fed clusters | grep -q '^m2 .* True '"
F scale deployment web --replicas 6 >/dev/null
wait_for "and gets the new replica count (3/3)" 30 eval '[[ "$(rep 1)$(rep 2)" == 33 ]]'
F fed unjoin m2 >/dev/null
wait_for "unjoin removes the federation's objects from m2 through the tunnel" 30 eval '! M 2 get deployment web >/dev/null 2>&1'
if F get secret m2-pull -n fed-system >/dev/null 2>&1; then fail "the join token must be deleted"; fi
pass "and deletes m2's join token"
wait_for "m1 takes all 6 replicas" 30 eval '[[ "$(rep 1)" == 6 ]]'

echo "ALL $N CHECKS PASSED"
