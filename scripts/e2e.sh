#!/usr/bin/env bash
# 端到端演示 + 测试：控制面 + 2 个 QEMU 内核节点 + 1 个模拟 VMX 节点。
# 覆盖：注册、调度、Agent 记忆（按 Pod 隔离、共享作用域）、ask、内核节点上的 par、模型驱动的 Agent 循环、能力拒绝、燃料耗尽、AI Agent Hook 拦截与审计、
#       require=vmx 放置、节点掉线后任务重排。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:18080
GW=127.0.0.1:17000
export AK_SERVER=$API
A=./target/release/akctl
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; exit 1; }
expect() { # expect <描述> <期望子串> <实际输出>
  if grep -qF -- "$2" <<<"$3"; then pass "$1"; else echo "$3"; fail "$1 (want: $2)"; fi
}

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)

echo "== start control plane and nodes"
AK_LLM_CMD='sleep 4; printf "answer for %s" "$AK_NODE"' ./target/release/akd --api $API --nodes $GW 2>target/akd.log &
PIDS+=($!)
sleep 0.5
for n in kernel-1 kernel-2; do
  ./scripts/run-node.sh $n $GW >/dev/null 2>&1 &
  PIDS+=($!)
done
./target/release/ak-node-sim --name vmx-sim --vmx on --server $GW 2>target/vmx-sim.log &
SIM=$!
PIDS+=($SIM)
for _ in $(seq 1 60); do
  [[ $($A nodes | grep -c Ready || true) -ge 3 ]] && break
  sleep 0.5
done
out=$($A nodes); echo "$out"
expect "two kernels registered" "kernel-2" "$out"

echo "== AI Agent hooks"
$A hook add task.exit examples/hooks/audit-exit.ak --owner audit-agent >/dev/null
$A hook add tool.call examples/hooks/limit-ask.ak --owner policy-agent >/dev/null
sleep 1
expect "hooks installed on kernels" "kernel-1:ok" "$($A hook ls)"

echo "== tasks"
expect "hello runs in kernel" "1 4 9 16 25 36 49 64 81 100" "$($A run examples/hello.ak --node kernel-1 --wait)"
expect "recursion" "2432902008176640000" "$($A run examples/fact.ak --wait)"
# 记忆默认按 Pod 隔离：两个 Pod 各数各的；写同一个共享作用域（--kv-scope）时数到一起
$A run examples/memory.ak --caps kv --node kernel-2 --wait >/dev/null
expect "agent memory is private to each pod" "been run 1 time" "$($A run examples/memory.ak --caps kv --node kernel-2 --wait)"
$A run examples/memory.ak --caps kv --kv-scope runs --node kernel-2 --wait >/dev/null
expect "a shared memory scope is kept by the control plane across pods and nodes" "been run 2 time" "$($A run examples/memory.ak --caps kv --kv-scope runs --node kernel-1 --wait)"
expect "ask goes through control plane" "answer for kernel-1" "$($A run examples/ask.ak --caps ask --node kernel-1 --wait)"
# par：两条线同时问模型（每次 4 秒），在内核节点上一起等，一共 4 秒多而不是 8 秒
out=$(echo 'ms -> t0 [ [: "a" ask ;] [: "b" ask ;] ] par >json emit ms t0 - 7000 < if " concurrent" else " sequential" then emit' | $A run - --caps ask --node kernel-1 --wait)
expect "par runs two asks at once on a kernel node" '["answer for kernel-1","answer for kernel-1"] concurrent' "$out"
expect "capability denied" "capability denied" "$(echo '"q" ask .' | $A run - --node kernel-1 --wait)"
expect "fuel limit" "out of fuel" "$(echo 'begin 0 until' | $A run - --fuel 5000 --node kernel-1 --wait)"
long=$(printf 'x%.0s' $(seq 1 250))
expect "policy hook denies long ask" "denied by hook" "$(printf '"%s" ask emit' "$long" | $A run - --caps ask --node kernel-2 --wait)"
expect "audit hook emits events" "hook:1" "$($A events)"
expect "require=vmx lands on VMX node" "node=vmx-sim" "$($A run examples/hello.ak --require vmx --wait)"
# 模型驱动的 Agent 循环（模拟模型）：模型要的工具调用在内核节点上执行
sed 's/^  caps: \[ask, kv\]/  nodeName: kernel-1\n  caps: [ask, kv]/' examples/manifests/agent-loop.yaml | $A apply -f - >/dev/null
for _ in $(seq 1 100); do
  out=$($A logs agent-loop 2>/dev/null || true)
  [[ $out == *done* || $out == *error* ]] && break
  sleep 0.3
done
expect "agent loop runs model tool calls on a kernel node" "[mock-llm] done: kv_set=ok; word_triple=42" "$out"
# 记忆按 Pod 隔离、存在控制面里：模型经内核节点写的 kv 落在这个 Pod 自己的作用域里，程序最后也读得到
expect "the tool really ran in the kernel" "14" "$($A memory get pod/default/agent-loop n)"
expect "the pod reads back what the model's tool call stored" "14" "$($A logs agent-loop)"

echo "== failover (kernel node killed mid-task)"
kill $SIM; sleep 0.5   # 只留两个内核节点，保证任务落在内核上
id=$($A run examples/ask.ak --caps ask --node "" | grep -o '[0-9]\+')
for _ in $(seq 1 40); do
  node=$($A tasks | awk -v id="$id" '$1==id && $2=="Running"{print $3}')
  [[ -n "$node" ]] && break
  sleep 0.1
done
echo "  task $id running on $node; killing $node"
pkill -f "append node=$node"
out=$($A get "$id" | sed -n 1p); echo "  after kill: $out"
res=$(curl -s "http://$API/tasks/$id?format=text&wait=60" 2>/dev/null || $A get "$id")
expect "task rescheduled and finished" "Succeeded" "$res"
expect "task needed a second attempt" "attempts=2" "$res"

echo
$A tasks
echo "all e2e checks passed"
