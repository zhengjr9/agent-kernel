#!/usr/bin/env bash
# L2 沙箱里的任务的检查点（真实的 QEMU 内核节点）：`runtimeClassName: l2` 的 Pod 开了 `spec.agent.checkpoint`，
#   guest 里的 AgentScript 虚拟机每次工具调用成功以后把自己的状态序列化成和 L1 一样的检查点交回 L1，
#   L1 的 TaskHost 按 L1 的规矩（整份和增量）发给控制面。节点被杀以后 Pod 重新调度到另一个节点，
#   新节点的 guest 从检查点接着跑：前面的输出、循环进度都在，做过的有副作用的调用（notify、kv!）
#   按幂等键用控制面缓存的结果，不再做一遍。
#
# 端口：akd HTTP 16350，节点网关 16351。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
command -v qemu-system-x86_64 >/dev/null || { echo "SKIP: qemu-system-x86_64 not installed"; exit 0; }
API=127.0.0.1:16350
GW=127.0.0.1:16351
export AK_SERVER=$API
A=./target/release/akctl
LOGS=target/l2-ckpt-test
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

declare -A NODEPID
node() { # node <名字>
  AK_CPUS=1 AK_SLOTS=2 AK_LOGDIR=$LOGS AK_KARGS="l2slots=1 l2vcpus=1" scripts/run-node.sh "$1" $GW >/dev/null 2>&1 &
  PIDS+=($!)
  NODEPID[$1]=$!
}
./target/release/akd --api $API --nodes $GW 2>>$LOGS/akd.log &
PIDS+=($!)
sleep 0.5
node ck-a
node ck-b
wait_for "2 kernel nodes Ready" 120 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"
for n in ck-a ck-b; do
  grep -qE "\[l2\] +sandbox runtime ready \(runtimeClassName: l2" $LOGS/$n.log \
    || { skip "no L2 sandbox on $n: $(grep -E 'l2=|\[l2\]' $LOGS/$n.log | head -3 | tr '\n' ' ')"; exit 0; }
done

echo "== an L2 pod with checkpoints: its node is killed, it resumes on the other node"
# 每一步：notify（有副作用，带幂等键）、kv! 记进度、算一段、睡 4 秒（guest 自己的定时器），再打印这一步在哪个节点上做的
cat > $LOGS/ckpt.yaml <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: l2-long}
spec:
  runtimeClassName: l2
  caps: [notify, kv]
  fuel: 9000000
  agent: {checkpoint: true}
  program: |
    0 -> k
    6 0 do
      k 1 + -> k
      "l2step-" k cat notify
      "progress" k kv!
      0 50000 0 do i + loop drop 4000 sleep
      "step " emit k . "on " emit node emit cr
    loop
    "finished progress=" emit "progress" kv@ emit
EOF
$A apply -f $LOGS/ckpt.yaml >/dev/null
nodeof() { $A get pod l2-long -o json | python3 -c 'import json,sys; print(json.load(sys.stdin).get("spec",{}).get("nodeName") or "")'; }
bound() { [[ -n $(nodeof) ]]; }
wait_for "l2-long is bound to a node" 60 bound
FIRST=$(nodeof)
OTHER=ck-b; [[ $FIRST == ck-b ]] && OTHER=ck-a
echo "    running on $FIRST"
tid() { curl -s "http://$API/tasks" | python3 -c 'import json,sys; print(next(t["id"] for t in json.load(sys.stdin) if t["name"]=="l2-long"))'; }
ckseq() { curl -s "http://$API/checkpoints/$(tid)" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("seq",0))' 2>/dev/null || echo 0; }
# 检查点模式下每步 4 次调用（notify、kv!、sleep 和 node 也经 L1，各占一个编号）。第 2 步的 kv!（#6）做完以后
# 杀掉节点：这时任务在算、在睡 4 秒，没有做了一半的有副作用的调用。早了会杀在 notify / kv! 的 BEGIN 和 DONE
# 之间，控制面按“结果未知、不重做”让任务失败（这是该有的行为，不是这里要测的）
step2() { [[ $(ckseq) -ge 6 ]]; }
wait_for "the control plane has a checkpoint after step 2's kv! from $FIRST" 120 step2
SEQ=$(ckseq)
has '"phase":"Succeeded"' $A get pod l2-long && fail "the pod finished before its node could be killed (checkpoint seq $SEQ)"
has "^[0-9]+ +1 +[0-9]+ +$FIRST" $A checkpoints && pass "akctl checkpoints shows the latest checkpoint from $FIRST (seq $SEQ)" || fail "checkpoints: $($A checkpoints)"
kill "${NODEPID[$FIRST]}"
echo "    killed $FIRST"
wait_for "the pod is rescheduled to $OTHER and finishes" 240 has '"phase":"Succeeded"' $A get pod l2-long
out=$($A logs l2-long)
echo "$out" | sed 's/^/    /'
grep -q "finished progress=6" <<<"$out" && [[ $(grep -c "^step " <<<"$out") == 6 ]] \
  && pass "every step appears exactly once" || fail "output: $out"
grep -q "step 1 on $FIRST" <<<"$out" && grep -q "step 6 on $OTHER" <<<"$out" \
  && pass "early steps ran in $FIRST's guest and the rest in $OTHER's guest (resumed, not restarted)" || fail "where: $out"
grep -qE "\[l2\] guest slot [0-9]: the task resumes from a checkpoint of [0-9]+ bytes" $LOGS/$OTHER.log \
  && pass "$OTHER's L2 guest resumed the task from the checkpoint ($(grep -oE 'a checkpoint of [0-9]+ bytes' $LOGS/$OTHER.log | head -1))" \
  || fail "no resume in $OTHER's log: $(grep '\[l2\]' $LOGS/$OTHER.log | tail -5)"
grep -qE "task [0-9]+: start \(.*runtime=l2" $LOGS/$OTHER.log && pass "$OTHER ran it with runtime=l2" || fail "no runtime=l2 on $OTHER"
ev=$($A events)
counts=$(for k in 1 2 3 4 5 6; do grep -c "l2step-$k\b" <<<"$ev" || true; done | tr '\n' ' ')
[[ "$counts" == "1 1 1 1 1 1 " ]] && pass "no notify was repeated after the resume (each step's notify once: $counts)" || fail "notify counts: $counts"
has '"attempts":2' curl -s "http://$API/tasks/$(tid)" && pass "the pod ran twice (attempts=2)" || fail "attempts: $(curl -s "http://$API/tasks/$(tid)")"
echo "PASS: $N checks"
