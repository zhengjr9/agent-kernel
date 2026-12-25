#!/usr/bin/env bash
# 控制面高可用测试：3 个 akd 副本选主、复制状态；杀掉主副本后剩下的两个选出新主副本，
# 节点（2 个模拟节点 + 1 个走 virtio-net 的 QEMU 内核节点）自动连到新主副本，数据都在，
# 新任务照常调度；只剩一个副本时没有多数派，不能写。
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

echo "== kill the leader"
kill -9 "${RPID[$L]}"
unset "RPID[$L]"
wait_for "the two remaining replicas elect a new leader" 15 leader
NL=$(leader)
[[ "$NL" != "$L" ]] && pass "new leader is replica $NL" || fail "leader did not change"
has '"mode":"ha"' $A get configmap settings -o json && pass "configmap written before the failover is still there" || fail "configmap lost"
has "ran before the failover on ha-kernel" $A logs before && pass "pod output survived the failover" || fail "pod lost"
wait_for "all three nodes reconnect to the new leader" 60 bash -c "[[ \$($A get nodes | grep -c ' Ready') -eq 3 ]]"
grep -qE "connection lost|connected to control plane 10.0.2.2:4700" "$D/ha-kernel.log" \
  && pass "kernel node moved to another control-plane address" || fail "kernel reconnect: $(tail -5 "$D/ha-kernel.log")"
sed -e 's/before/after/g' -e 's/ran before the failover/ran after the failover/' "$D/pod1.yaml" > "$D/pod2.yaml"
$A apply -f "$D/pod2.yaml" >/dev/null
wait_for "new pods are scheduled by the new leader" 60 has "ran after the failover on ha-kernel" $A logs after

echo "== the old leader comes back as a follower"
start "$L"
wait_for "old leader rejoins as a follower" 15 bash -c "curl -s http://${API[$L]}/ha/status | grep -q '\"role\":\"follower\"'"
wait_for "it catches up with the new state" 15 bash -c \
  "AK_SERVER=${API[$L]} $A logs after | grep -q 'ran after the failover'"
[[ $(count_leaders) == 1 ]] && pass "still exactly one leader" || fail "leaders: $(count_leaders)"

echo "== without a majority there is no leader"
NL=$(leader)
others() { for i in 1 2 3; do [[ " $* " == *" $i "* ]] || echo "$i"; done; }
OTHER=$(others "$NL" | head -1)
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
