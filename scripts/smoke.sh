#!/usr/bin/env bash
# 冒烟测试：Kubernetes 风格 API 全链路跑在真实的 QEMU 内核节点上。
#   内核启动自检 → akd + 2 个内核节点 → apply Pod/Job/Deployment → 检查结果 → 扩缩容 → 级联删除
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:28080
GW=127.0.0.1:27000
export AK_SERVER=$API
A=./target/release/akctl
KERNEL=kernel/target/x86_64-unknown-none/release/ak-kernel
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() { printf '  FAIL %s\n' "$1"; echo "--- akd log"; tail -30 target/smoke-akd.log || true; exit 1; }
# wait_for <描述> <超时秒> <命令...>：命令成功即通过
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  fail "$what"
}
has() { local pat=$1; shift; "$@" 2>/dev/null | grep -qE -- "$pat"; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)

echo "== kernel selftest in QEMU"
set +e
timeout 60 qemu-system-x86_64 -machine q35 -accel tcg -cpu max -m 256M -display none -no-reboot \
  -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel $KERNEL -append "node=selftest selftest=1" > target/smoke-selftest.log 2>&1
rc=$?
set -e
cat target/smoke-selftest.log
[[ $rc -eq 33 ]] && pass "kernel boots and runs AgentScript" || fail "kernel selftest (qemu exit $rc)"

echo "== cluster up"
./target/release/akd --api $API --nodes $GW 2>target/smoke-akd.log &
PIDS+=($!)
sleep 0.5
for n in kernel-1 kernel-2; do
  AK_LOGDIR=$ROOT/target/smoke-nodes ./scripts/run-node.sh $n $GW >/dev/null 2>&1 &
  PIDS+=($!)
done
wait_for "2 kernel nodes Ready" 60 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"
$A get nodes
wait_for "Node API reports Ready condition" 5 has '"type":"Ready","status":"True"' $A get node kernel-1

echo "== Pod"
$A apply -f examples/manifests/pod.json
wait_for "pod/hello Succeeded" 30 has '"phase":"Succeeded"' $A get pod hello
has "1 4 9 16 25 36 49 64 81 100" $A logs hello && pass "pod logs" || fail "pod logs"
$A apply -f examples/manifests/pod.json | grep -q unchanged && pass "apply is idempotent" || fail "apply idempotent"

echo "== Job"
$A apply -f examples/manifests/job.json
wait_for "job/factorials Complete 6/6" 60 has '"succeeded":6.*"condition":"Complete"' $A get job factorials
$A get jobs
[[ $($A get pods | grep -c 'factorials-.*Succeeded') -eq 6 ]] && pass "job created 6 pods" || fail "job pod count"
has 'kernel-1' $A get pods && has 'kernel-2' $A get pods && pass "pods spread over both kernels" || fail "spread"

echo "== Deployment"
$A apply -f examples/manifests/deployment.json
wait_for "deployment keeps running agent loops (>=10 runs)" 60 bash -c \
  "$A get deployment memory-agent | grep -oE '\"completedRuns\":[0-9]+' | grep -qE ':([1-9][0-9]+)$'"
$A get deployments
$A scale deployment memory-agent --replicas 0
wait_for "scaled to 0 replicas" 20 has '"replicas":0,"readyReplicas":0' $A get deployment memory-agent
$A delete deployment memory-agent
wait_for "cascade delete removed its pods" 10 bash -c "! $A get pods | grep -q memory-agent-"
$A delete job factorials
wait_for "job pods deleted" 10 bash -c "! $A get pods | grep -q factorials-"

echo "== scheduling constraints"
$A apply -f examples/manifests/vmx-pod.json
sleep 1
has '"phase":"Pending"' $A get pod needs-vmx && pass "vmx pod stays Pending without VMX nodes" || fail "vmx pending"

echo
$A get pods
echo "smoke test passed"
