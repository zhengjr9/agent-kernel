#!/usr/bin/env bash
# 控制面高可用测试：3 个 akd 副本用 Raft 选主、复制日志；杀掉主副本后剩下的两个选出新主副本，
# 节点（2 个模拟节点 + 1 个走 virtio-net 的 QEMU 内核节点）自动连到新主副本，数据都在，
# 新任务照常调度；确认过的写入在主副本马上被杀掉后还在；落后太多的副本用快照追上；主副本只剩
# 自己时写入回 503 而且它退位；三个副本全部重启后状态从 Raft 日志恢复；只剩一个副本时没有主副本。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
A=./target/release/akctl
D=$ROOT/target/ha
rm -rf "$D" && mkdir -p "$D"
PIDS=()
declare -A RPID
cleanup() {
  for p in "${PIDS[@]}" "${RPID[@]}"; do kill "$p" 2>/dev/null || true; done
}
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  for i in 1 2 3; do echo "--- replica $i"; tail -15 "$D/r$i.log" 2>/dev/null || true; done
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

cargo build --release -q
[[ -f kernel/target/x86_64-unknown-none/release/ak-kernel ]] || (cd kernel && cargo build --release -q)
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" > "$D/tokens.csv"
export AK_TOKEN=$TOKEN
export AK_HA_TOKEN=ha-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
API=(x 127.0.0.1:48081 127.0.0.1:48082 127.0.0.1:48083)
GW=(x 127.0.0.1:47001 127.0.0.1:47002 127.0.0.1:47003)
PEERS="1=${API[1]},2=${API[2]},3=${API[3]}"
export AK_SERVER="${API[1]},${API[2]},${API[3]}"
NODES="${GW[1]},${GW[2]},${GW[3]}"

start() {
  local i=$1
  mkdir -p "$D/r$i"
  ./target/release/akd --id "$i" --peers "$PEERS" --api "${API[$i]}" --nodes "${GW[$i]}" \
    --data-dir "$D/r$i" --token-file "$D/tokens.csv" 2>>"$D/r$i.log" &
  RPID[$i]=$!
}
status() { curl -s "http://${API[$1]}/ha/status" 2>/dev/null || true; }
leader() {
  for i in 1 2 3; do
    if status "$i" | grep -q '"role":"leader"'; then echo "$i"; return; fi
  done
  return 1
}
count_leaders() {
  local n=0
  for i in 1 2 3; do status "$i" | grep -q '"role":"leader"' && n=$((n + 1)); done
  echo $n
}

echo "== 3 replicas elect a leader"
for i in 1 2 3; do start "$i"; done
wait_for "one replica becomes the leader" 15 leader
sleep 1
[[ $(count_leaders) == 1 ]] && pass "exactly one leader" || fail "leaders: $(count_leaders)"
L=$(leader)
F=$(( L % 3 + 1 ))
echo "  leader is replica $L, using follower $F for requests"

echo "== nodes join the leader"
for n in sim-a sim-b; do
  ./target/release/ak-node-sim --name $n --server "$NODES" 2>/dev/null &
  PIDS+=($!)
done
AK_NET=1 AK_LOGDIR=$D ./scripts/run-node.sh ha-kernel "$NODES" >/dev/null 2>&1 &
PIDS+=($!)
wait_for "2 simulated nodes and the kernel node are Ready" 90 bash -c \
  "[[ \$(AK_SERVER=${API[$F]} $A get nodes | grep -c ' Ready') -eq 3 ]]"
grep -q "control plane on tcp 10.0.2.2:47001,10.0.2.2:47002,10.0.2.2:47003" "$D/ha-kernel.log" \
  && pass "kernel node was given all three control-plane addresses" || fail "kernel cp list: $(tail -5 "$D/ha-kernel.log")"

echo "== followers forward requests to the leader"
AK_SERVER=${API[$F]} $A create configmap settings --from-literal mode=ha >/dev/null
has '"mode":"ha"' env AK_SERVER="${API[$L]}" $A get configmap settings -o json \
  && pass "write through a follower lands on the leader" || fail "follower write"
cat > "$D/pod1.yaml" <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: before}
spec:
  nodeSelector: {kubernetes.io/hostname: ha-kernel}
  program: |
    "ran before the failover on " node cat emit
EOF
AK_SERVER=${API[$F]} $A apply -f "$D/pod1.yaml" >/dev/null
wait_for "pod runs on the kernel node" 60 has "ran before the failover on ha-kernel" $A logs before
sleep 1
for i in 1 2 3; do
  [[ $i == "$L" ]] && continue
  has '"mode":"ha"' env AK_SERVER="${API[$i]}" bash -c "curl -s -H 'Authorization: Bearer $TOKEN' http://${API[$L]}/api/v1/namespaces/default/configmaps/settings" \
    || fail "configmap missing"
done
wait_for "followers applied the replicated state" 10 bash -c \
  "grep -q '\"mode\"' $D/r$F/state.json"
REP=$(status "$L")
TXNS=$(grep -oE '"transactions":[0-9]+' <<<"$REP" | cut -d: -f2)
OPS=$(grep -oE '"operations":[0-9]+' <<<"$REP" | cut -d: -f2)
OB=$(grep -oE '"operationBytes":[0-9]+' <<<"$REP" | cut -d: -f2)
SNAPB=$(wc -c < "$D/r$L/state.json")
[[ ${OPS:-0} -gt 0 && $(( OB / TXNS )) -lt $SNAPB ]] && grep -q '"store":"akv"' <<<"$REP" \
  && pass "the leader writes per-object operations to akv ($TXNS transactions, $OPS operations, $(( OB / TXNS )) bytes per transaction; the whole state is $SNAPB bytes)" \
  || fail "replication stats: $REP"

echo "== pods in flight during the failover"
# 一个慢的 Web 服务（8 秒才回）：Pod 等它的时候杀主副本
python3 - <<'PY' >/dev/null 2>&1 &
import http.server, time
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(8)
        b = b"slow reply"
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("0.0.0.0", 48099), H).serve_forever()
PY
PIDS+=($!)
for _ in $(seq 1 50); do (exec 3<>/dev/tcp/127.0.0.1/48099) 2>/dev/null && break; sleep 0.1; done
cat > "$D/inflight.yaml" <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: inflight-sim}
spec:
  nodeSelector: {kubernetes.io/hostname: sim-a}
  caps: [kv, http]
  program: |
    "starts" kv@ dup len 0 = if drop "0" then num 1 + dup "starts" swap kv!
    "GET" "http://127.0.0.1:48099/" "" http emit " (starts=" emit . ")" emit
---
apiVersion: v1
kind: Pod
metadata: {name: inflight-kernel}
spec:
  nodeSelector: {kubernetes.io/hostname: ha-kernel}
  caps: [kv, http]
  program: |
    "starts" kv@ dup len 0 = if drop "0" then num 1 + dup "starts" swap kv!
    "GET" "http://10.0.2.2:48099/" "" http emit " (starts=" emit . ")" emit
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: counter}
spec:
  replicas: 1
  template:
    metadata:
      labels: {app: counter}
    spec:
      nodeSelector: {kubernetes.io/hostname: sim-b}
      caps: [kv]
      containers:
      - name: agent
        ports:
        - {containerPort: 8080}
      program: |
        "hits" kv@ dup len 0 = if drop "0" then num 1 + dup "hits" swap kv!
        "hit " emit . "on " emit node emit
---
apiVersion: v1
kind: Service
metadata: {name: counter}
spec:
  selector: {app: counter}
  ports:
  - {port: 80, targetPort: 8080}
EOF
$A apply -f "$D/inflight.yaml" >/dev/null
proxy() { curl -s -m 5 -H "Authorization: Bearer $TOKEN" "http://$1/api/v1/namespaces/default/services/counter/proxy/"; }
ok=""
for _ in $(seq 1 100); do
  [[ $($A get pods | grep -E '^default +inflight-' | grep -c Running) -eq 2 ]] && { ok=1; break; }
  sleep 0.2
done
[[ -n "$ok" ]] && pass "both in-flight pods are waiting on the slow server" \
  || fail "in-flight pods: $($A get pods) $($A logs inflight-sim) $($A logs inflight-kernel)"
wait_for "the serving pod is up before the failover" 3 has "hit 1 on sim-b" proxy "${API[$L]}"
sleep 1

echo "== kill the leader"
# 确认过的写入：回复以后马上杀掉主副本，新主副本上也要有
AK_SERVER=${API[$L]} $A create configmap acked --from-literal k=committed >/dev/null \
  && pass "a write is acknowledged by the leader" || fail "acked write"
kill -9 "${RPID[$L]}"
unset "RPID[$L]"
wait_for "the two remaining replicas elect a new leader" 15 leader
NL=$(leader)
[[ "$NL" != "$L" ]] && pass "new leader is replica $NL" || fail "leader did not change"
has '"mode":"ha"' $A get configmap settings -o json && pass "configmap written before the failover is still there" || fail "configmap lost"
has '"k":"committed"' $A get configmap acked -o json && pass "the write acknowledged just before the leader was killed survived" || fail "acked write lost: $($A get configmaps 2>&1)"
has "ran before the failover on ha-kernel" $A logs before && pass "pod output survived the failover" || fail "pod lost"
wait_for "all three nodes reconnect to the new leader" 60 bash -c "[[ \$($A get nodes | grep -c ' Ready') -eq 3 ]]"
grep -qE "connection lost|connected to control plane 10.0.2.2:4700" "$D/ha-kernel.log" \
  && pass "kernel node moved to another control-plane address" || fail "kernel reconnect: $(tail -5 "$D/ha-kernel.log")"
for _ in $(seq 1 60); do [[ $($A get pods | grep -E '^default +inflight-' | grep -cE 'Succeeded|Failed') -eq 2 ]] && break; sleep 0.5; done
echo "  inflight-sim: $($A logs inflight-sim)"; echo "  inflight-kernel: $($A logs inflight-kernel)"
wait_for "the pod in flight on a sim node finishes once, without being run again" 40 \
  has "^slow reply \(starts=1 \)$" $A logs inflight-sim
wait_for "the pod in flight on the kernel node finishes once, without being run again" 40 \
  has "^slow reply \(starts=1 \)$" $A logs inflight-kernel
for p in inflight-sim inflight-kernel; do
  has '"attempts":1,' $A get pod $p -o json && pass "$p kept its first attempt (attempts=1)" || fail "$p attempts: $($A get pod $p -o json | grep -oE '"attempts":[0-9]+')"
done
has "pod.adopted" $A events && pass "the new leader adopted pods that were still running (pod.adopted events)" || fail "no pod.adopted event: $($A events | tail -20)"
wait_for "the serving pod keeps serving on the same node, with its state" 20 has "hit [2-9] on sim-b" proxy "${API[$NL]}"
has '"attempts":1,' $A get pods -l app=counter -o json && pass "the serving pod was not restarted" || fail "serving pod restarted: $($A get pods -l app=counter)"
sed -e 's/before/after/g' -e 's/ran before the failover/ran after the failover/' "$D/pod1.yaml" > "$D/pod2.yaml"
$A apply -f "$D/pod2.yaml" >/dev/null
wait_for "new pods are scheduled by the new leader" 60 has "ran after the failover on ha-kernel" $A logs after

echo "== the old leader comes back as a follower"
start "$L"
wait_for "old leader rejoins as a follower" 15 bash -c "curl -s http://${API[$L]}/ha/status | grep -q '\"role\":\"follower\"'"
wait_for "it catches up with the new state" 15 bash -c \
  "AK_SERVER=${API[$L]} $A logs after | grep -q 'ran after the failover'"
[[ $(count_leaders) == 1 ]] && pass "still exactly one leader" || fail "leaders: $(count_leaders)"

raft() { status "$1" | grep -oE "\"$2\":[0-9]+" | cut -d: -f2; }

echo "== a lagging replica catches up through a snapshot"
NL=$(leader)
others() { for i in 1 2 3; do [[ " $* " == *" $i "* ]] || echo "$i"; done; }
LAG=$(others "$NL" | sed -n 1p)
kill -9 "${RPID[$LAG]}"
unset "RPID[$LAG]"
for i in $(seq 1 150); do
  AK_SERVER=${API[$NL]} $A create configmap "bulk-$i" --from-literal "n=$i" >/dev/null || fail "bulk write $i"
done
wait_for "the leader compacts its log into a snapshot" 20 bash -c "[[ \$(curl -s http://${API[$NL]}/ha/status | grep -oE '\"snapshotIndex\":[0-9]+' | cut -d: -f2) -gt 0 ]]"
BEFORE=$(wc -l < "$D/r$LAG.log")
start "$LAG"
wait_for "the lagging replica installs the leader's snapshot" 30 bash -c "tail -n +$((BEFORE + 1)) '$D/r$LAG.log' | grep -q 'installed a snapshot'"
wait_for "it applies everything the leader committed" 30 bash -c \
  "c=\$(curl -s http://${API[$NL]}/ha/status | grep -oE '\"commitIndex\":[0-9]+' | cut -d: -f2); a=\$(curl -s http://${API[$LAG]}/ha/status | grep -oE '\"lastApplied\":[0-9]+' | cut -d: -f2); [[ \$a -gt 0 && \$(( c - a )) -le 3 ]]"
wait_for "its own state has the writes it missed" 15 grep -q 'bulk-150' "$D/r$LAG/state.json"
[[ $(raft "$NL" snapshotsSent) -gt 0 ]] && pass "the leader sent a snapshot ($(raft "$NL" snapshotsSent) so far)" || fail "no snapshot sent: $(status "$NL")"

echo "== a leader without a majority refuses writes and steps down"
NL=$(leader)
read -r O1 O2 <<<"$(others "$NL" | tr '\n' ' ')"
kill -9 "${RPID[$O1]}" "${RPID[$O2]}"
unset "RPID[$O1]" "RPID[$O2]"
code=$(curl -s -m 10 -o "$D/minority.out" -w '%{http_code}' -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"minority"},"data":{"a":"b"}}' \
  "http://${API[$NL]}/api/v1/namespaces/default/configmaps")
[[ $code == 503 ]] && grep -q "not committed by a majority" "$D/minority.out" \
  && pass "a write on a leader that lost its majority gets 503 instead of an acknowledgement" || fail "minority write: $code $(cat "$D/minority.out")"
wait_for "the isolated leader steps down" 8 bash -c "curl -s http://${API[$NL]}/ha/status | grep -q '\"role\":\"follower\"'"
code=$(curl -s -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" "http://${API[$NL]}/api/v1/namespaces/default/configmaps")
[[ $code == 503 ]] && pass "it no longer answers reads (503)" || fail "isolated read: $code"
start "$O1"; start "$O2"
wait_for "a leader is elected once the majority is back" 20 leader

echo "== all replicas restart; the state comes back from the raft logs"
for i in 1 2 3; do kill -9 "${RPID[$i]}" 2>/dev/null || true; unset "RPID[$i]"; done
sleep 0.5
# 不用 state.json：状态只能从 raft/ 下的快照和日志恢复
rm -f "$D"/r*/state.json
for i in 1 2 3; do start "$i"; done
wait_for "the restarted replicas elect a leader" 20 leader
L2=$(leader)
[[ $(raft "$L2" term) -gt 1 ]] && pass "the term kept counting up across the restart (term $(raft "$L2" term))" || fail "term: $(status "$L2")"
has '"mode":"ha"' $A get configmap settings -o json && has '"k":"committed"' $A get configmap acked -o json \
  && has '"n":"150"' $A get configmap bulk-150 -o json && pass "configmaps are restored from the logs" || fail "restore: $($A get configmaps 2>&1)"
has "ran after the failover on ha-kernel" $A logs after && pass "pod output is restored from the logs" || fail "pod restore"
all_applied() { for i in 1 2 3; do [[ $(raft "$i" lastApplied) -gt 0 ]] || return 1; done; }
wait_for "every replica applied the restored log" 20 all_applied

echo "== without a majority there is no leader"
NL=$(leader)
OTHER=$(others "$NL" | sed -n 1p)
kill -9 "${RPID[$NL]}" "${RPID[$OTHER]}"
unset "RPID[$NL]" "RPID[$OTHER]"
LAST=$(others "$NL" "$OTHER")
sleep 5
status "$LAST" | grep -q '"role":"leader"' && fail "a single replica must not become leader"
pass "the last replica alone does not become leader"
out=$(curl -s -H "Authorization: Bearer $TOKEN" "http://${API[$LAST]}/api/v1/namespaces/default/configmaps" || true)
grep -q "no leader" <<<"$out" && pass "API answers 503 (no leader) instead of accepting writes" || fail "no-quorum: $out"
start "$OTHER"
wait_for "a leader is elected again once a majority is back" 15 leader
has '"mode":"ha"' $A get configmap settings -o json && pass "data is intact" || fail "data after quorum loss"
echo "ha test passed"
