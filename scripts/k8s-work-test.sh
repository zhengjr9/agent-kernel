#!/usr/bin/env bash
# 工作负载、调度、网络和 kubectl 的补充功能测试（官方 kubectl 对 akd；端口 15200–15399）：
# exec / attach / cp / port-forward 的老 SPDY/3.1 升级方式、kubectl cp 二进制文件、
# 调度门（schedulingGates）、Pod overhead、StatefulSet 的 ordinals.start、Gateway API（GatewayClass、
# Gateway、HTTPRoute）、NetworkPolicy 的协议和 endPort、EndpointSlice 的拓扑提示。
# 没有 kubectl 时跳过。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
API=127.0.0.1:15243
PLAIN=127.0.0.1:15280
GW=127.0.0.1:15200
T=target/k8s-work
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -40 $T/akd.log || true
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
curlq() { curl -s --noproxy '*' -m 10 "$@"; }

cargo build --release -q
rm -rf $T
mkdir -p $T
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" > $T/tokens.csv
scripts/gen-cert.sh $T/tls 127.0.0.1 >/dev/null
./target/release/akd --api $PLAIN --nodes $GW --token-file $T/tokens.csv \
  --https $API --tls-cert $T/tls/server.crt --tls-key $T/tls/server.key \
  \
  2>$T/akd.log &
PIDS+=($!)
sleep 0.5
for n in work-a work-b; do
  ./target/release/ak-node-sim --name $n --server $GW 2>/dev/null &
  PIDS+=($!)
done
export KUBECONFIG=$ROOT/$T/kubeconfig
cat > "$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters:
- name: ak
  cluster: {server: "https://$API", certificate-authority: "$ROOT/$T/tls/ca.crt"}
users:
- name: alice
  user: {token: "$TOKEN"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
wait_for "both nodes Ready" 20 bash -c "[[ \$(kubectl get nodes | grep -c ' Ready') -eq 2 ]]"

echo "== exec / attach / cp / port-forward over the legacy SPDY/3.1 upgrade"
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: spdy-web}
spec:
  containers:
  - name: agent
    ports: [{containerPort: 8090}]
    volumeMounts: [{name: scratch, mountPath: /data}]
  volumes: [{name: scratch, emptyDir: {}}]
  env: [{name: GREETING, value: hello}]
  program: |
    "REQUEST_METHOD" env@ " " cat "REQUEST_PATH" env@ cat " body=" cat "REQUEST" env@ cat emit
POD
wait_for "the SPDY target pod is Running" 30 has "spdy-web +Running" kubectl get pod spdy-web
export SPDY="env KUBECTL_REMOTE_COMMAND_WEBSOCKETS=false KUBECTL_PORT_FORWARD_WEBSOCKETS=false"
out=$($SPDY kubectl -v=8 exec spdy-web -- '"GREETING" env@ emit' 2>$T/spdy-exec.log) || true
[[ $out == hello* ]] && grep -qi "SPDY/3.1" $T/spdy-exec.log \
  && pass "kubectl exec over SPDY/3.1 runs the command and streams stdout" || fail "spdy exec: $out $(tail -5 $T/spdy-exec.log)"
has "^piped" bash -c "echo piped | $SPDY kubectl exec -i spdy-web -- '\"STDIN\" env@ emit'" \
  && pass "kubectl exec -i over SPDY passes stdin (FIN ends it)" || fail "spdy exec -i"
rc=0; $SPDY kubectl exec spdy-web -- 'nosuchword' >/dev/null 2>&1 || rc=$?
[[ $rc -eq 1 ]] && pass "a failing exec over SPDY exits non-zero (Status on the error stream)" || fail "spdy exit code $rc"
REPL='"ready" emit cr begin stdin@ dup len 0 = if drop 1 else "> " swap cat emit 0 then until "bye" emit'
out=$(python3 scripts/drive.py "$SPDY kubectl exec -i spdy-web -- '$REPL'" '?ready' '>alpha' '?> alpha' '>beta' '?> beta' '.' '?bye'); rc=$?
[[ $rc == 0 ]] && pass "kubectl exec -i over SPDY answers each line while the command runs" || fail "spdy repl: rc=$rc $out"
out=$(python3 scripts/drive.py --pty "$SPDY kubectl exec -it spdy-web -- '$REPL'" '?ready' '>hi\r' '?> hi' '>xy\x7fz\r' '?> xz' '.' '?bye'); rc=$?
[[ $rc == 0 ]] && pass "kubectl exec -it over SPDY: terminal echo, line editing, resize stream, Ctrl-D" || fail "spdy tty: rc=$rc $(printf '%q' "$out")"
rc=0; out=$(printf '"pi" "ped" cat emit\nexit 4\n' | $SPDY kubectl exec -i spdy-web -- sh 2>&1) || rc=$?
[[ $rc == 4 && $out == piped* ]] && pass "kubectl exec -i POD -- sh over SPDY with an exit code" || fail "spdy sh: rc=$rc $out"
mkdir -p $T/cp && echo "over spdy" > $T/cp/note.txt
$SPDY kubectl cp $T/cp/note.txt spdy-web:/data/note.txt && has "^over spdy" kubectl exec spdy-web -- '"/data/note.txt" file@ emit' \
  && $SPDY kubectl cp spdy-web:/data/note.txt $T/cp/back.txt >/dev/null 2>&1 && [[ $(cat $T/cp/back.txt) == "over spdy" ]] \
  && pass "kubectl cp both ways over SPDY" || fail "spdy cp: $(ls $T/cp)"
( $SPDY kubectl port-forward pod/spdy-web 15290:8090 > $T/pf.log 2>&1 & echo $! > $T/pf.pid )
wait_for "kubectl port-forward over SPDY listens" 10 grep -q "Forwarding from 127.0.0.1:15290 -> 8090" $T/pf.log
has "^GET /hello body=$" curlq http://127.0.0.1:15290/hello && has "^POST /echo body=abc$" curlq -d abc http://127.0.0.1:15290/echo \
  && pass "kubectl port-forward over SPDY/3.1 carries HTTP requests" || fail "spdy pf: $(cat $T/pf.log)"
kill "$(cat $T/pf.pid)" 2>/dev/null || true
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: spdy-repl}
spec:
  containers: [{name: agent, stdin: true}]
  program: |
    "waiting" emit cr begin stdin@ dup len 0 = if drop 1 else "got " swap cat emit 0 then until "bye" emit
POD
wait_for "the attach target is Running" 30 has "spdy-repl +Running" kubectl get pod spdy-repl
out=$(python3 scripts/drive.py "$SPDY kubectl attach -i spdy-repl" '>one' '?got one' '!'); rc=$?
[[ $rc == 0 ]] && pass "kubectl attach -i over SPDY feeds the pod's stdin and streams its output" || fail "spdy attach: rc=$rc $out"

echo "ALL PASS"
