#!/usr/bin/env bash
# 控制面高可用测试：3 个 akd 副本用 Raft 选主、复制日志；杀掉主副本后剩下的两个选出新主副本，
# 节点（2 个模拟节点 + 1 个走 virtio-net 的 QEMU 内核节点）自动连到新主副本，数据都在，
# 新任务照常调度；确认过的写入在主副本马上被杀掉后还在；落后太多的副本用快照追上；主副本只剩
# 自己时写入回 503 而且它退位；批准通知的投递记录随状态复制；三个副本全部重启后状态从 Raft 日志恢复；只剩一个副本时没有主副本；
# 在线改成员：一边写一边加第 4 个副本（learner 追上后升为投票成员），删掉一个跟随者，再删掉主副本自己。
# 所有副本都开着交叉检查（AKD_HA_CHECK=1）：增量复制的结果每次都和整个状态比较，最后要求没有对不上的。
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
  for i in 1 2 3 4; do echo "--- replica $i"; tail -15 "$D/r$i.log" 2>/dev/null || true; done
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
export AKD_HA_CHECK=1
# 每个副本的 state.json + state.log（增量持久化，plog.rs）也交叉检查：每追加一条都从磁盘恢复一份比较
export AKD_PERSIST_CHECK=1
API=(x 127.0.0.1:48081 127.0.0.1:48082 127.0.0.1:48083 127.0.0.1:48084)
GW=(x 127.0.0.1:47001 127.0.0.1:47002 127.0.0.1:47003 127.0.0.1:47004)
REPS=(1 2 3)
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
  for i in "${REPS[@]}"; do
    if status "$i" | grep -q '"role":"leader"'; then echo "$i"; return; fi
  done
  return 1
}
count_leaders() {
  local n=0
  for i in "${REPS[@]}"; do status "$i" | grep -q '"role":"leader"' && n=$((n + 1)); done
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
  "cat $D/r$F/state.json $D/r$F/state.log 2>/dev/null | grep -qa '\"mode\"'"
REP=$(status "$L")
TXNS=$(grep -oE '"transactions":[0-9]+' <<<"$REP" | cut -d: -f2)
OPS=$(grep -oE '"operations":[0-9]+' <<<"$REP" | cut -d: -f2)
OB=$(grep -oE '"operationBytes":[0-9]+' <<<"$REP" | cut -d: -f2)
# 状态在磁盘上的大小：基础快照加追加写的改动日志
SNAPB=$(cat "$D/r$L/state.json" "$D/r$L/state.log" 2>/dev/null | wc -c)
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

no_mismatch() { status "$1" | grep -q '"leaderMismatches":0,"followerMismatches":0}'; }
checked() { status "$1" | grep -oE '"runs":[0-9]+' | cut -d: -f2; }
ok=1
for i in 1 2 3; do no_mismatch "$i" && [[ $(checked "$i") -gt 0 ]] || ok=""; done
[[ -n "$ok" ]] && pass "incremental replication matches the whole state on every replica ($(checked "$L") checks on the leader, $(checked "$F") on follower $F)" \
  || fail "cross-check: $(for i in 1 2 3; do status "$i"; echo; done)"

echo "== the approval notification delivery log is replicated"
# 通知发到慢服务（只认 GET，POST 回 501：永久的失败，试一次就记下）
printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: ak-approval, namespace: default}\ndata:\n  notifyURLs: http://127.0.0.1:48099/hook\n  notifyEvents: requested\n---\napiVersion: v1\nkind: Pod\nmetadata: {name: wants-ok}\nspec:\n  nodeSelector: {kubernetes.io/hostname: sim-a}\n  caps: [notify]\n  program: |\n    "x" notify\n  agent: {approval: [notify], approvalTimeoutSeconds: 3600}\n' | $A apply -f - >/dev/null
deliv() { curl -s -H "Authorization: Bearer $TOKEN" "http://$1/approvals/notifications"; }
wait_for "the leader records the webhook delivery" 20 has '"channel":"webhook".*"error":"HTTP 501"' deliv "${API[$L]}"
DELIV=$(deliv "${API[$L]}" | grep -oE '"id":[0-9]+,"approval":[0-9]+' | head -1)
# 拒绝掉，Pod 跑完，不占 sim-a 的任务槽
$A approval deny "$(grep -oE '[0-9]+$' <<<"$DELIV")" --note "ha test" >/dev/null

echo "== kill the leader"
# metadata.uid 随对象复制：切换主副本、整体重启以后都不变
uidof() { $A get "$1" "$2" -o json 2>/dev/null | grep -oE '"uid":"[0-9a-f-]{36}"' | head -1 || true; }
UID_CM=$(uidof configmap settings); UID_POD=$(uidof pod before)
[[ -n $UID_CM && -n $UID_POD ]] && pass "objects have UUID uids ($UID_CM)" || fail "uids: $UID_CM $UID_POD"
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
has "$DELIV" deliv "${API[$NL]}" && pass "the new leader has the notification delivery log ($DELIV)" || fail "delivery log after failover: $(deliv "${API[$NL]}")"
has "ran before the failover on ha-kernel" $A logs before && pass "pod output survived the failover" || fail "pod lost"
[[ $(uidof configmap settings) == "$UID_CM" && $(uidof pod before) == "$UID_POD" ]] \
  && pass "uids are the same on the new leader" || fail "uids after failover: $(uidof configmap settings) $(uidof pod before)"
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
wait_for "its own state has the writes it missed" 15 bash -c "cat '$D/r$LAG/state.json' '$D/r$LAG/state.log' 2>/dev/null | grep -qa 'bulk-150'"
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
rm -f "$D"/r*/state.json "$D"/r*/state.log
for i in 1 2 3; do start "$i"; done
wait_for "the restarted replicas elect a leader" 20 leader
L2=$(leader)
[[ $(raft "$L2" term) -gt 1 ]] && pass "the term kept counting up across the restart (term $(raft "$L2" term))" || fail "term: $(status "$L2")"
has '"mode":"ha"' $A get configmap settings -o json && has '"k":"committed"' $A get configmap acked -o json \
  && has '"n":"150"' $A get configmap bulk-150 -o json && pass "configmaps are restored from the logs" || fail "restore: $($A get configmaps 2>&1)"
has "ran after the failover on ha-kernel" $A logs after && pass "pod output is restored from the logs" || fail "pod restore"
[[ $(uidof configmap settings) == "$UID_CM" && $(uidof pod before) == "$UID_POD" ]] \
  && pass "uids are restored from the logs unchanged" || fail "uids after restart: $(uidof configmap settings) $(uidof pod before)"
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
start "$NL"
all_back() { for i in 1 2 3; do status "$i" | grep -qE '"role":"(leader|follower)"' || return 1; done; }
wait_for "all three replicas are back" 20 all_back

echo "== add a 4th replica while writes go on"
( for i in $(seq 1 120); do $A create configmap "live-$i" --from-literal "n=$i" >/dev/null 2>&1 || echo "write $i failed"; done ) > "$D/live.out" 2>&1 &
WP=$!
sleep 0.5
out=$($A ha add 4 "${API[4]}" 2>&1) || fail "ha add: $out"
grep -q "replica 4 added as a learner" <<<"$out" && pass "akctl ha add puts replica 4 in the cluster as a learner" || fail "ha add: $out"
PEERS4=$(sed -n 's/.*--peers \([^ ]*\) .*/\1/p' <<<"$out")
[[ $PEERS4 == *"4=${API[4]}@"* && $PEERS4 == *"1=${API[1]}@"* ]] \
  && pass "it prints the --peers to start the new replica with ($PEERS4)" || fail "peers hint: $out"
has '^4 .* learner ' $A ha members && pass "akctl ha members lists it as a learner" || fail "members: $($A ha members 2>&1)"
mkdir -p "$D/r4"
# 测试的端口在临时端口范围里，同一台机器上别的程序偶尔会占着一会儿：端口被占时等一下再起
for _ in $(seq 1 20); do
  ./target/release/akd --id 4 --join --peers "$PEERS4" --api "${API[4]}" --nodes "${GW[4]}" \
    --data-dir "$D/r4" --token-file "$D/tokens.csv" 2>>"$D/r4.log" &
  RPID[4]=$!
  sleep 1
  kill -0 "${RPID[4]}" 2>/dev/null && break
  tail -1 "$D/r4.log" | grep -q "Address already in use" || fail "replica 4 did not start: $(tail -3 "$D/r4.log")"
done
REPS+=(4)
wait_for "the leader promotes replica 4 to a voting member once it has caught up" 40 has '^4 .* (voter|leader) ' $A ha members
wait "$WP" || true
[[ ! -s "$D/live.out" ]] && pass "all 120 writes made while replica 4 joined were acknowledged" || fail "writes during the join: $(head -5 "$D/live.out")"
wait_for "replica 4 applied every write" 30 bash -c "cat '$D/r4/state.json' '$D/r4/state.log' 2>/dev/null | grep -qa '\"live-120\"'"
if grep -q "installed a snapshot" "$D/r4.log"; then
  pass "replica 4 caught up through the leader's snapshot"
else
  pass "replica 4 caught up through the log"
fi
status 4 | grep -qE '"role":"(follower|leader)"' && status 4 | grep -q '"replicas":4,' \
  && pass "replica 4 reports 4 voting replicas" || fail "replica 4 status: $(status 4)"
has '"n":"120"' env AK_SERVER="${API[4]}" $A get configmap live-120 -o json \
  && pass "replica 4 serves requests (as a follower it forwards them to the leader)" || fail "replica 4 does not serve"
AK_SERVER=${API[4]} $A create configmap via-4 --from-literal k=v >/dev/null && has '"k":"v"' $A get configmap via-4 -o json \
  && pass "a write through replica 4 is committed" || fail "write through replica 4"

echo "== remove a follower"
NL=$(leader)
RF=$(for i in 1 2 3 4; do [[ $i != "$NL" ]] && echo "$i"; done | sed -n 1p)
out=$($A ha remove "$RF" 2>&1) || fail "ha remove $RF: $out"
grep -q "replica $RF removed" <<<"$out" && pass "akctl ha remove takes follower $RF out" || fail "remove: $out"
wait_for "the cluster no longer lists replica $RF" 10 bash -c "! $A ha members | grep -q '^$RF '"
kill "${RPID[$RF]}"; unset "RPID[$RF]"
REPS=($(for i in "${REPS[@]}"; do [[ $i != "$RF" ]] && echo "$i"; done))
$A create configmap after-follower --from-literal k=1 >/dev/null && pass "writes are committed by the 3 remaining replicas" || fail "write after removing a follower"
[[ $($A ha members | grep -cE ' (voter|leader) ') -eq 3 ]] && pass "3 voting members left" || fail "members: $($A ha members)"

echo "== remove the leader"
NL=$(leader)
out=$($A ha remove "$NL" 2>&1) || fail "ha remove $NL: $out"
grep -q "it was the leader and steps down" <<<"$out" && pass "akctl ha remove takes the leader (replica $NL) out" || fail "remove leader: $out"
wait_for "the removed leader steps down" 10 bash -c "curl -s http://${API[$NL]}/ha/status | grep -q '\"role\":\"removed\"'"
REPS=($(for i in "${REPS[@]}"; do [[ $i != "$NL" ]] && echo "$i"; done))
wait_for "the two remaining replicas elect a new leader" 20 leader
N2=$(leader)
[[ $N2 != "$NL" ]] && pass "new leader is replica $N2" || fail "leader did not change"
kill "${RPID[$NL]}"; unset "RPID[$NL]"
export AK_SERVER=$(for i in "${REPS[@]}"; do echo "${API[$i]}"; done | paste -sd,)
has '"mode":"ha"' $A get configmap settings -o json && has '"k":"committed"' $A get configmap acked -o json \
  && has '"n":"150"' $A get configmap bulk-150 -o json && has '"n":"120"' $A get configmap live-120 -o json \
  && has '"k":"1"' $A get configmap after-follower -o json && has '"k":"v"' $A get configmap via-4 -o json \
  && pass "data is intact after the membership changes" || fail "data after membership changes: $($A get configmaps 2>&1 | tail -5)"
$A create configmap after-leader --from-literal k=2 >/dev/null && has '"k":"2"' $A get configmap after-leader -o json \
  && pass "writes are committed by the 2 remaining replicas" || fail "write after removing the leader"
[[ $($A ha members | grep -cE ' (voter|leader) ') -eq 2 ]] && pass "2 voting members left" || fail "members: $($A ha members)"
ok=1
for i in "${REPS[@]}"; do no_mismatch "$i" && [[ $(checked "$i") -gt 0 ]] || ok=""; done
[[ -n "$ok" ]] && pass "incremental replication still matches the whole state on the remaining replicas" \
  || fail "cross-check: $(for i in "${REPS[@]}"; do status "$i"; echo; done)"
! grep -l "\[persist\] CHECK FAILED" "$D"/r*.log && grep -q '^ak_persist_check_runs_total [1-9]' <<<"$(curl -s -H "Authorization: Bearer $TOKEN" "http://${API[$(leader)]}/metrics")" \
  && pass "every replica's state.json plus state.log restored to its state at every append" || fail "state log cross-check"
echo "ha test passed"
