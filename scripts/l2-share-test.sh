#!/usr/bin/env bash
# L2 沙箱：两个 Pod 的任务共用一个 1 vCPU 的 guest（真实的 QEMU 内核节点，节点 agent 经 Isolator::split_for 加入）。
#   节点只有一个 guest 槽、guest 只有 1 个 vCPU（l2slots=1 l2vcpus=1）、两个任务槽：同一个命名空间的第二个
#   runtimeClassName: l2 的 Pod 没有空槽、也没有空 vCPU，就在 guest 的 vCPU 0 上当第二个 guest 线程
#   （guest 内核按自己的本地 APIC 定时器抢占着轮流跑两个线程）。两个 Pod 的运行区间重叠（都在前进），每个 Pod 的
#   工具调用（env@ 读自己的 POD_NAME）回到自己的 TaskHost：日志里只有自己的名字。别的命名空间的 Pod 不加入（等槽）。
#   l2threads=1 的节点上同一个命名空间的第二个 Pod 也只能等槽（对照）。
#
# 端口：akd HTTP 16480，节点网关 16400。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
command -v qemu-system-x86_64 >/dev/null || { echo "SKIP: qemu-system-x86_64 not installed"; exit 0; }
API=127.0.0.1:16480
GW=127.0.0.1:16400
export AK_SERVER=$API
A=./target/release/akctl
LOGS=target/l2-share-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
N=0
pass() { N=$((N + 1)); printf '  PASS %s\n' "$1"; }
skip() { printf '  SKIP %s\n' "$1"; }
fail() { printf '  FAIL %s\n' "$1"; echo "--- akd log"; tail -20 $LOGS/akd.log || true; for f in "$LOGS"/*.log; do echo "--- $f"; tail -40 "$f"; done; exit 1; }
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>/dev/null) || true; grep -qE -- "$pat" <<<"$out"; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$LOGS"
mkdir -p "$LOGS"

node() { # node <名字> <额外的内核参数>
  AK_CPUS=1 AK_SLOTS=2 AK_LOGDIR=$LOGS AK_KARGS="l2slots=1 l2vcpus=1 $2" scripts/run-node.sh "$1" $GW >/dev/null 2>&1 &
  PIDS+=($!)
}
./target/release/akd --api $API --nodes $GW 2>>$LOGS/akd.log &
PIDS+=($!)
sleep 0.5
node share-a ""
node share-b "l2threads=1"
wait_for "2 kernel nodes Ready" 120 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"
for n in share-a share-b; do
  grep -qE "\[l2\] +sandbox runtime ready \(runtimeClassName: l2, 1 guest slot\(s\)" $LOGS/$n.log \
    || { skip "no L2 sandbox on $n: $(grep -E 'l2=|\[l2\]' $LOGS/$n.log | head -3 | tr '\n' ' ')"; exit 0; }
done
grep -qE "\[l2\] +up to 2 task\(s\) per guest vCPU" $LOGS/share-a.log && grep -qE "\[l2\] +up to 1 task\(s\) per guest vCPU" $LOGS/share-b.log \
  && pass "share-a takes 2 tasks per guest vCPU, share-b (l2threads=1) one" || fail "l2threads: $(grep -h 'per guest vCPU' $LOGS/*.log)"

# 每一轮算一段，再用 env@ 读自己的 POD_NAME（工具调用回到 L1、交给这个 Pod 的 TaskHost）；开始和结束打印节点的毫秒时钟
PROG='"ms . 0 10 0 do 0 120000 0 do i + loop drop \"POD_NAME\" env@ emit \" \" emit loop ms ."'
pods() { # pods <节点> <名字:命名空间>...
  local node=$1; shift
  for p in "$@"; do
    printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s, namespace: %s}\nspec:\n  nodeName: %s\n  fuel: 9900000\n  runtimeClassName: l2\n  program: %s\n---\n' \
      "${p%%:*}" "${p##*:}" "$node" "$PROG"
  done | $A apply -f - >/dev/null
}
done_ok() { local ns=$1; shift; for p in "$@"; do has '"phase":"Succeeded"' $A get pod "$p" -n "$ns" || return 1; done; }
waitp() { local t=$1 ns=$2; shift 2; for _ in $(seq 1 $((t * 5))); do done_ok "$ns" "$@" && return 0; sleep 0.2; done; return 1; }
# 日志：开始时钟、10 个名字、结束时钟
span() { local l; l=$($A logs "$1" -n "$2" | tr -s ' ' | sed 's/ *$//'); set -- $l; echo "$1 ${!#}"; }
names() { $A logs "$1" -n "$2" | tr -s ' ' | tr ' ' '\n' | grep -vE '^[0-9]*$' | sort | uniq -c | sed 's/^ *//'; }
printf 'apiVersion: v1\nkind: Namespace\nmetadata: {name: share-other}\n' | $A apply -f - >/dev/null

echo "== two pods of one namespace share the 1-vCPU guest on share-a"
pods share-a sa-1:default sa-2:default
waitp 180 default sa-1 sa-2 || fail "pods on share-a: $($A get pods)"
grep -qE "\[l2\] guest slot 0: a task joins vCPU 0 as guest thread [0-9] next to 1 other task\(s\) \(same namespace; the guest's APIC timer preempts them\)" $LOGS/share-a.log \
  && pass "the second pod joined the running guest as a second guest thread on vCPU 0" \
  || fail "no thread join in the share-a log: $(grep '\[l2\]' $LOGS/share-a.log | tail -4)"
read -r a0 a1 <<<"$(span sa-1 default)"
read -r b0 b1 <<<"$(span sa-2 default)"
echo "    sa-1 $a0..$a1, sa-2 $b0..$b1 (node ms clock)"
[[ $a0 -lt $b1 && $b0 -lt $a1 ]] && pass "both pods progressed in the same guest at the same time (run intervals overlap)" \
  || fail "no overlap: $a0..$a1 / $b0..$b1"
[[ "$(names sa-1 default)" == "10 sa-1" && "$(names sa-2 default)" == "10 sa-2" ]] \
  && pass "each pod's tool calls (env@ POD_NAME) went to its own task host" \
  || fail "tool calls mixed up: sa-1: $(names sa-1 default | tr '\n' ' ') / sa-2: $(names sa-2 default | tr '\n' ' ')"
grep -qE "task [0-9]+: start \(.*runtime=l2" $LOGS/share-a.log && pass "the tasks started with runtime=l2" || fail "no runtime=l2 in the log"

echo "== a pod of another namespace does not join (it waits for the slot)"
J=$(grep -c "joins vCPU 0 as guest thread" $LOGS/share-a.log)
pods share-a sa-3:default sa-o:share-other
waitp 180 default sa-3 || fail "sa-3: $($A get pods)"
waitp 180 share-other sa-o || fail "sa-o: $($A get pods -n share-other)"
read -r c0 c1 <<<"$(span sa-3 default)"
read -r o0 o1 <<<"$(span sa-o share-other)"
echo "    sa-3 $c0..$c1, sa-o (namespace share-other) $o0..$o1"
[[ $(grep -c "joins vCPU 0 as guest thread" $LOGS/share-a.log) -eq $J && ( $o0 -ge $c1 || $c0 -ge $o1 ) ]] \
  && pass "the other namespace's pod ran in its own guest after the first one" \
  || fail "sa-o shared the guest: $c0..$c1 / $o0..$o1"

echo "== l2threads=1: the second pod waits for the slot instead (share-b)"
pods share-b sb-1:default sb-2:default
waitp 180 default sb-1 sb-2 || fail "pods on share-b: $($A get pods)"
read -r d0 d1 <<<"$(span sb-1 default)"
read -r e0 e1 <<<"$(span sb-2 default)"
echo "    sb-1 $d0..$d1, sb-2 $e0..$e1"
! grep -q "joins vCPU 0 as guest thread" $LOGS/share-b.log && [[ $d0 -ge $e1 || $e0 -ge $d1 ]] \
  && pass "with one task per vCPU the pods ran one after the other" || fail "share-b: $d0..$d1 / $e0..$e1"
echo "PASS: $N checks"
