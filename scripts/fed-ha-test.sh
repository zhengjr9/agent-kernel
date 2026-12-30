#!/usr/bin/env bash
# 联邦控制面的高可用：3 个 akd --federation 副本（--peers，状态经 akv 复制）+ 2 个成员集群。
#  - 联邦控制器只在主副本上跑（跟随者的日志里没有分发、探测的动作）
#  - 杀掉主副本：新的主副本接着跑控制器（联邦里改了的副本数照样分到成员里），重启的旧主副本是跟随者
# 端口 14740–14769。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
A=./target/release/akctl
D=$ROOT/target/fed-ha
rm -rf "$D" && mkdir -p "$D"
PIDS=()
declare -A RPID MPID
cleanup() { for p in "${PIDS[@]}" "${RPID[@]}" "${MPID[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
N=0
pass() { N=$((N + 1)); printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  for f in f1 f2 f3 m1 m2; do echo "--- $f"; tail -15 "$D/$f.log" 2>/dev/null || true; done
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
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

cargo build --release -q
rnd() { head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
TF=fed-$(rnd); T1=m1-$(rnd); T2=m2-$(rnd)
printf '%s,fed-admin,system:masters\n' "$TF" > "$D/fed-tokens.csv"
printf '%s,cluster-admin,system:masters\n' "$T1" > "$D/m1-tokens.csv"
printf '%s,cluster-admin,system:masters\n' "$T2" > "$D/m2-tokens.csv"
export AK_HA_TOKEN=ha-$(rnd)
FAPI=(x 127.0.0.1:14741 127.0.0.1:14742 127.0.0.1:14743)
PEERS="1=${FAPI[1]},2=${FAPI[2]},3=${FAPI[3]}"
FEDS="${FAPI[1]},${FAPI[2]},${FAPI[3]}"
declare -A API=([1]=127.0.0.1:14751 [2]=127.0.0.1:14761)
declare -A NODES=([1]=127.0.0.1:14752 [2]=127.0.0.1:14762)
declare -A GWY=([1]=127.0.0.1:14753 [2]=127.0.0.1:14763)
declare -A DNS=([1]=127.0.0.1:14754 [2]=127.0.0.1:14764)
F() { $A --server "$FEDS" --token "$TF" "$@"; }
M() { local i=$1 v=T$1; shift; $A --server "${API[$i]}" --token "${!v}" "$@"; }

start_fed() {
  local i=$1
  mkdir -p "$D/f$i"
  ./target/release/akd --federation fed --id "$i" --peers "$PEERS" --api "${FAPI[$i]}" \
    --token-file "$D/fed-tokens.csv" --data-dir "$D/f$i" 2>>"$D/f$i.log" &
  RPID[$i]=$!
}
status() { curl -s --noproxy '*' "http://${FAPI[$1]}/ha/status" 2>/dev/null || true; }
leader() { for i in 1 2 3; do if status "$i" | grep -q '"role":"leader"'; then echo "$i"; return; fi; done; return 1; }
for i in 1 2; do
  ./target/release/akd --api "${API[$i]}" --nodes "${NODES[$i]}" --dns "${DNS[$i]}" --fed-gateway "${GWY[$i]}" \
    --pod-index-base $((40 + i * 10)) --token-file "$D/m$i-tokens.csv" --data-dir "$D/m$i" 2>>"$D/m$i.log" &
  MPID[$i]=$!
done
for i in 1 2 3; do start_fed "$i"; done
sleep 0.6
for i in 1 2; do
  ./target/release/ak-node-sim --name "m$i-a" --server "${NODES[$i]}" 2>>"$D/nodes.log" &
  PIDS+=($!)
done

echo "== three federation replicas"
wait_for "the federation replicas elect a leader" 20 leader
L=$(leader)
wait_for "the leader starts the federation controllers" 10 grep -q "this replica is the leader" "$D/f$L.log"
for i in 1 2 3; do
  [[ $i == "$L" ]] && continue
  grep -q "this replica is the leader" "$D/f$i.log" && fail "follower $i runs the controllers"
done
pass "the followers do not run the federation controllers"
crds_everywhere() {
  for i in 1 2 3; do
    curl -sf --noproxy '*' -H "Authorization: Bearer $TF" \
      "http://${FAPI[$i]}/apis/apiextensions.k8s.io/v1/customresourcedefinitions/clusters.fed.ak.agent" >/dev/null || return 1
  done
}
wait_for "the leader registered the federation CRDs (readable on every replica)" 20 crds_everywhere
for i in 1 2; do
  v=T$i
  out=$(F fed join "m$i" --cluster-server "http://${API[$i]}" --cluster-token "${!v}" --gateway "${GWY[$i]}" 2>&1) || fail "join m$i: $out"
done
wait_for "both members are Ready (joined through any replica)" 20 bash -c "[[ \$($A --server $FEDS --token $TF fed clusters | grep -c ' True ') -eq 2 ]]"

cat > "$D/web.yaml" <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata: {name: web, labels: {app: web}}
spec:
  replicas: 4
  template:
    metadata: {labels: {app: web}}
    spec:
      fuel: 20000
      containers: [{name: agent, ports: [{containerPort: 8080}]}]
      program: '"hi" emit'
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: web}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, name: web}]
  placement:
    clusterAffinity: {clusterNames: [m1, m2]}
    replicaScheduling: {replicaSchedulingType: Divided}
YAML
F apply -f "$D/web.yaml" >/dev/null
rep() { M "$1" get deployment web -o json 2>/dev/null | json 'd["spec"]["replicas"]' 2>/dev/null || true; }
is_reps() { [[ "$(rep 1)$(rep 2)" == "$1" ]]; }
wait_for "the Deployment is divided 2/2" 20 is_reps 22
for i in 1 2 3; do
  [[ $i == "$L" ]] && continue
  grep -qE "\[fed\] m[12]: created|\[fed\] cluster m[12] is Ready" "$D/f$i.log" && fail "follower $i acted on the members"
done
grep -qE "\[fed\] m[12]: created" "$D/f$L.log" && pass "only the leader probed the members and created the objects" || fail "leader log"

echo "== the leader dies"
kill -9 "${RPID[$L]}"; wait "${RPID[$L]}" 2>/dev/null || true
OLD=$L
new_leader() { local l; l=$(leader) && [[ $l != "$OLD" ]]; }
wait_for "the other two replicas elect a new leader" 20 new_leader
L=$(leader)
wait_for "the new leader starts the federation controllers" 10 grep -q "this replica is the leader" "$D/f$L.log"
F scale deployment web --replicas 6 >/dev/null
wait_for "a change made after the failover is propagated (3/3)" 30 is_reps 33
F fed clusters | grep -c ' True ' | grep -q 2 && pass "the new leader sees both members Ready" || fail "clusters: $(F fed clusters)"
start_fed "$OLD"
wait_for "the old leader comes back as a follower" 20 bash -c "curl -s --noproxy '*' http://${FAPI[$OLD]}/ha/status | grep -q '\"role\":\"follower\"'"
sleep 3
[[ $(grep -c "this replica is the leader" "$D/f$OLD.log") == 1 ]] && pass "and does not start the controllers again" || fail "old leader runs controllers"
F scale deployment web --replicas 2 >/dev/null
wait_for "the federation keeps working with the restarted replica (1/1)" 30 is_reps 11

echo "ALL $N CHECKS PASSED"
