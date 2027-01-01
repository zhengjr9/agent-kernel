#!/usr/bin/env bash
# 多核、中断和调度测试：真实的 QEMU 内核节点。
#   内核自检（1 / 2 / 4 个 CPU、关掉中断的轮询模式）→ akd + 两个内核节点：
#   smp-a 两个 CPU（两个任务槽）、smp-b 一个 CPU 两个任务槽 →
#   两个 CPU 密集的 Pod 在 smp-a 上同时跑（时间区间重叠、两个 CPU 都忙）并报告加速比 →
#   smp-b 上一个死循环的 Pod 跑着的时候，第二个 Pod 和一个服务型 Pod 照样及时响应（抢占）→
#   高优先级的 Pod 后到先完成 → sleep / time / ms 工具 → 控制台里的中断计数（APIC 定时器、MSI-X）→
#   每个 CPU 的运行队列、中断亲和（设备中断分到两个 CPU 上）、无时钟空闲。
# 加速比在 QEMU TCG 下受宿主机空闲 CPU 的限制，只报告；AK_SMP_STRICT=1（KVM）时要求至少 1.5 倍。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:21080
GW=127.0.0.1:21000
POD=127.0.0.1:21100
export AK_SERVER=$API
A=./target/release/akctl
KERNEL=kernel/target/x86_64-unknown-none/release/ak-kernel
LOGS=target/smp-nodes
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
N=0
pass() { N=$((N + 1)); printf '  PASS %s\n' "$1"; }
skip() { printf '  SKIP %s\n' "$1"; }
fail() { printf '  FAIL %s\n' "$1"; echo "--- akd log"; tail -20 target/smp-akd.log || true; for f in "$LOGS"/*.log; do echo "--- $f"; tail -25 "$f"; done; exit 1; }
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>/dev/null) || true; grep -qE -- "$pat" <<<"$out"; }
ACCEL=(-accel tcg -cpu max)
if [[ -w /dev/kvm ]]; then ACCEL=(-accel kvm -cpu host); fi

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
mkdir -p "$LOGS" target/smp
: > "$LOGS/smp-a.log"
: > "$LOGS/smp-b.log"

echo "== kernel self-tests (${ACCEL[*]})"
selftest() { # selftest <CPU 数> <额外的命令行参数> <日志>
  set +e
  timeout 120 qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -smp "$1" -m 256M -display none -no-reboot \
    -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -kernel $KERNEL -append "node=smp-selftest selftest=1 $2" > "$3" 2>&1
  local rc=$?
  set -e
  return $rc
}
for n in 1 2 4; do
  log=target/smp-selftest-$n.log
  rc=0; selftest "$n" "" "$log" || rc=$?
  grep -E '^\[(cpu|smp|sched-test|irq)\]' "$log" | sed 's/^/    /'
  [[ $rc -eq 33 ]] && grep -q '\[sched-test\] PASS' "$log" && pass "self-test with $n cpu(s): timer interrupts, sleep, preemption, priorities, mutex, events" \
    || fail "self-test with $n cpu(s) (qemu exit $rc)"
  grep -q "\[smp\]  $n cpu(s) online" "$log" && pass "$n cpu(s) online (INIT-SIPI-SIPI)" || fail "cpus online with -smp $n"
  if [[ $n -gt 1 ]]; then
    grep -q "busy threads ran on $n distinct cpu(s)" "$log" && pass "$n busy threads spread over $n cpus" || fail "smp spread with -smp $n"
  fi
done
rc=0; selftest 2 "irq=poll" target/smp-selftest-poll.log || rc=$?
[[ $rc -eq 33 ]] && grep -q "apic=off" target/smp-selftest-poll.log && grep -q '\[sched-test\] PASS' target/smp-selftest-poll.log \
  && pass "irq=poll: no interrupts, cooperative scheduling, self-test still passes" || fail "irq=poll self-test (qemu exit $rc)"

echo "== cluster: akd + smp-a (2 cpus, 2 slots) + smp-b (1 cpu, 2 slots)"
: > target/smp-akd.log
./target/release/akd --api $API --nodes $GW --pod-net $POD 2>>target/smp-akd.log &
PIDS+=($!)
sleep 0.5
rm -f target/smp/smp-a.img
AK_NET=1 AK_CPUS=2 AK_MEM=512M AK_PODNET=$POD AK_LOGDIR=$LOGS AK_DISK=target/smp/smp-a.img AK_KARGS="stats=2" \
  scripts/run-node.sh smp-a $GW >/dev/null 2>&1 &
PIDS+=($!)
AK_NET=1 AK_CPUS=1 AK_SLOTS=2 AK_PODNET=$POD AK_LOGDIR=$LOGS AK_KARGS="stats=2 l2vcpus=2" scripts/run-node.sh smp-b $GW >/dev/null 2>&1 &
PIDS+=($!)
wait_for "2 kernel nodes Ready" 90 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"
has '"cpu":"2".*"pods":"2"' $A get node smp-a && has '"taskSlots":2' $A get node smp-a \
  && pass "smp-a reports 2 cpus and 2 task slots" || fail "smp-a node: $($A get node smp-a)"
has '"cpu":"1".*"pods":"2"' $A get node smp-b && pass "smp-b reports 1 cpu and 2 task slots (slots=2)" || fail "smp-b node: $($A get node smp-b)"

# pod <名字> <节点> <程序> [额外的 spec 行]
pod() {
  $A delete pod "$1" >/dev/null 2>&1 || true
  printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n  nodeName: %s\n  fuel: 9900000\n%s  program: %s\n' \
    "$1" "$2" "${4:-}" "$3" | $A apply -f - >/dev/null
}
done_ok() { for p in "$@"; do has '"phase":"Succeeded"' $A get pod "$p" || return 1; done; }
waitp() { local t=$1; shift; for _ in $(seq 1 $((t * 5))); do done_ok "$@" && return 0; sleep 0.2; done; return 1; }
# 程序打印开始和结束时节点的毫秒时钟：同一个节点上的 Pod 可以直接比较区间
W='"ms . 0 3000000 0 do 1 + loop drop ms ."'
span() { $A logs "$1" | tr -s ' ' | sed 's/ *$//'; }

echo "== two CPU-bound pods on a 2-cpu node run at the same time"
pod alone smp-a "$W"
waitp 60 alone || fail "pod alone"
read -r s0 e0 <<<"$(span alone)"
T1=$((e0 - s0))
busy0=$(grep '\[irq\]' $LOGS/smp-a.log | tail -1 | grep -oE 'busy [0-9]+/[0-9]+' | cut -d' ' -f2)
# 一次 apply、同一轮派发（KVM 上一个 Pod 只跑七八十毫秒，分两次提交可能先后跑）
{ printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: par-1}\nspec:\n  nodeName: smp-a\n  fuel: 9900000\n  program: %s\n---\n' "$W"
  printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: par-2}\nspec:\n  nodeName: smp-a\n  fuel: 9900000\n  program: %s\n' "$W"
} | $A apply -f - >/dev/null
waitp 90 par-1 par-2 || fail "two pods on smp-a"
read -r s1 e1 <<<"$(span par-1)"
read -r s2 e2 <<<"$(span par-2)"
echo "    alone: ${T1} ms; together: par-1 $s1..$e1, par-2 $s2..$e2 (node ms clock)"
[[ $s1 -lt $e2 && $s2 -lt $e1 ]] && pass "the two pods' run intervals overlap (2 task slots)" || fail "no overlap: $s1..$e1 / $s2..$e2"
start=$(( s1 < s2 ? s1 : s2 )); end=$(( e1 > e2 ? e1 : e2 ))
WALL=$((end - start))
SPEED=$(( (e1 - s1 + e2 - s2) * 100 / (WALL > 0 ? WALL : 1) ))
SPEED_VS1=$(( 2 * T1 * 100 / (WALL > 0 ? WALL : 1) ))
echo "    2 pods took ${WALL} ms wall: throughput $((SPEED_VS1 / 100)).$(printf %02d $((SPEED_VS1 % 100)))x of one pod alone"
sleep 2.5
busy1=$(grep '\[irq\]' $LOGS/smp-a.log | tail -1 | grep -oE 'busy [0-9]+/[0-9]+' | cut -d' ' -f2)
echo "    busy ticks per cpu before: $busy0, after: $busy1"
b0a=${busy0%/*}; b0b=${busy0#*/}; b1a=${busy1%/*}; b1b=${busy1#*/}
[[ $((b1a - b0a)) -ge 5 && $((b1b - b0b)) -ge 5 ]] && pass "both cpus of smp-a were busy running pods" || fail "cpu busy ticks $busy0 -> $busy1"
if [[ "${AK_SMP_STRICT:-0}" == 1 ]]; then
  [[ $SPEED_VS1 -ge 150 ]] && pass "2 cpus: at least 1.5x the throughput of one pod" || fail "speedup only ${SPEED_VS1}%"
fi

echo "== L2 sandbox pods on a 2-cpu node next to a busy pod (AMD: two guest slots, any cpu; Intel: the boot cpu, one at a time)"
L2P='"\"l2:\" emit node emit \" \" emit ms . 0 1000000 0 do 1 + loop drop ms ."'
{ printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: l2-a}\nspec:\n  nodeName: smp-a\n  fuel: 9900000\n  runtimeClassName: l2\n  program: %s\n---\n' "$L2P"
  printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: l2-b}\nspec:\n  nodeName: smp-a\n  fuel: 9900000\n  runtimeClassName: l2\n  program: %s\n' "$L2P"
} | $A apply -f - >/dev/null
pod l2-busy smp-a "$W"
waitp 120 l2-busy l2-a l2-b || fail "L2 pods: $($A get pods)"
has '^l2:smp-a' $A logs l2-a && has '^l2:smp-a' $A logs l2-b && pass "two runtimeClassName: l2 pods ran in the L2 sandbox next to a CPU-bound pod" \
  || fail "l2 logs: $($A logs l2-a) / $($A logs l2-b)"
[[ $(grep -cE "task [0-9]+: start \(.*runtime=l2" $LOGS/smp-a.log) -ge 2 ]] && pass "L2 tasks started with runtime=l2" || fail "no runtime=l2 in the log"
if grep -qE "\[l2\] +sandbox runtime ready \(runtimeClassName: l2, [2-9] guest slot\(s\), any cpu\)" $LOGS/smp-a.log; then
  read -r _ a0 a1 <<<"$(span l2-a)"
  read -r _ b0 b1 <<<"$(span l2-b)"
  echo "    l2-a $a0..$a1, l2-b $b0..$b1 (node ms clock)"
  [[ $a0 -lt $b1 && $b0 -lt $a1 ]] && pass "AMD: the two L2 guests ran at the same time (two slots, own second-level page tables)" \
    || fail "L2 pods did not overlap: $a0..$a1 / $b0..$b1"
else
  skip "two L2 guests at once: $(grep -oE '\[l2\] +sandbox runtime[^$]*' $LOGS/smp-a.log | head -1)"
fi

echo "== an L2 pod's guest gets its vCPUs from the pod's cpu on smp-a (limits.cpu 2 -> 2 vCPUs, 1 -> 1; node default l2vcpus=1)"
L2V='"\"l2v:\" emit node emit 20 sleep"'
for c in 2 1; do
  pod l2-cpu$c smp-a "$L2V" "  runtimeClassName: l2
  containers: [{name: agent, resources: {limits: {cpu: \"$c\"}}}]
"
  waitp 120 l2-cpu$c || fail "L2 pod l2-cpu$c: $($A get pods)"
  has '^l2v:smp-a' $A logs l2-cpu$c && grep -qE "task [0-9]+: start \(.*runtime=l2, vcpus=$c" $LOGS/smp-a.log \
    && grep -qE "\[l2\] guest slot [0-9]: $c vCPU\(s\) \(the pod asked for $c; at most 4 per guest, 2 cpu\(s\) on the node\)" $LOGS/smp-a.log \
    && pass "a runtimeClassName: l2 pod with limits.cpu $c ran in a $c-vCPU guest" \
    || fail "l2-cpu$c: $($A logs l2-cpu$c) / $(grep -E 'runtime=l2|\[l2\] guest slot' $LOGS/smp-a.log | tail -2)"
done

echo "== two L2 pods of one namespace share a 2-vCPU guest on smp-b (one guest slot, l2vcpus=2)"
if grep -qE "\[l2\] +2 vCPU\(s\) per guest" $LOGS/smp-b.log; then
  # 第一个 Pod 的任务在 vCPU 0 上（中间 sleep 经 hypercall 回到 L1，guest 一直在），第二个加入这个 guest、在 AP 上跑；
  # 别的命名空间的 Pod 不加入，等这个 guest 拆掉以后自己开一个
  L2S='"\"l2s:\" emit node emit \" \" emit ms . 1500 sleep 0 200000 0 do 1 + loop drop ms ."'
  printf 'apiVersion: v1\nkind: Namespace\nmetadata: {name: l2-other}\n' | $A apply -f - >/dev/null
  { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: l2-c}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  runtimeClassName: l2\n  program: %s\n---\n' "$L2S"
    printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: l2-d}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  runtimeClassName: l2\n  program: %s\n' "$L2S"
  } | $A apply -f - >/dev/null
  waitp 120 l2-c l2-d || fail "L2 pods on smp-b: $($A get pods)"
  has '^l2s:smp-b' $A logs l2-c && has '^l2s:smp-b' $A logs l2-d && pass "two runtimeClassName: l2 pods ran on a node with one 2-vCPU guest slot" \
    || fail "l2 logs: $($A logs l2-c) / $($A logs l2-d)"
  grep -qE "\[l2\] guest slot 0: a second task runs on vCPU 1 \(2 vCPUs, same namespace\)" $LOGS/smp-b.log \
    && pass "the second pod's task joined the running guest and ran on its AP (vCPU 1)" \
    || fail "no join in the smp-b log: $(grep '\[l2\]' $LOGS/smp-b.log | tail -3)"
  read -r _ c0 c1 <<<"$(span l2-c)"
  read -r _ d0 d1 <<<"$(span l2-d)"
  echo "    l2-c $c0..$c1, l2-d $d0..$d1 (node ms clock)"
  [[ $c0 -lt $d1 && $d0 -lt $c1 ]] && pass "both tasks ran in the same guest at the same time (two vCPU threads on one cpu)" \
    || fail "L2 pods on smp-b did not overlap: $c0..$c1 / $d0..$d1"
  joins=$(grep -c "a second task runs on vCPU" $LOGS/smp-b.log)
  { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: l2-e}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  runtimeClassName: l2\n  program: %s\n---\n' "$L2S"
    printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: l2-o, namespace: l2-other}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  runtimeClassName: l2\n  program: %s\n' "$L2S"
  } | $A apply -f - >/dev/null
  waitp 120 l2-e || fail "L2 pod l2-e on smp-b: $($A get pods)"
  for _ in $(seq 1 600); do has '"phase":"Succeeded"' $A get pod l2-o -n l2-other && break; sleep 0.2; done
  read -r _ e0 e1 <<<"$(span l2-e)"
  read -r _ o0 o1 <<<"$($A logs l2-o -n l2-other | tr -s ' ' | sed 's/ *$//')"
  echo "    l2-e $e0..$e1, l2-o (namespace l2-other) $o0..$o1"
  [[ $(grep -c "a second task runs on vCPU" $LOGS/smp-b.log) -eq $joins && ( $o0 -ge $e1 || $e0 -ge $o1 ) ]] \
    && pass "a pod of another namespace did not join the guest (it waited for its own)" \
    || fail "l2-o shared the guest with l2-e: $e0..$e1 / $o0..$o1"
else
  skip "2-vCPU L2 guest on smp-b: $(grep -oE '\[l2\] +(sandbox|[0-9]+ vCPU)[^$]*' $LOGS/smp-b.log | head -2 | tr '\n' ' ')"
fi

echo "== preemption on a 1-cpu node: a busy loop does not starve a second pod or a serving pod"
# 服务 Pod 的回答带上节点的毫秒时钟，忙循环 Pod 打印开始和结束的节点时钟：
# 同一个节点的时钟可以直接比较，所以能确认回答确实是在忙循环跑着的时候给出的。
# 忙循环受 fuel 上限约束：KVM 上只跑一两百毫秒，TCG 上几秒，所以不等它变成 Running，
# 起完马上连着发请求，事后用两边的节点时钟对齐。
printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: echo, labels: {app: echo}}\nspec:\n  nodeName: smp-b\n  containers: [{name: agent, ports: [{containerPort: 8080}]}]\n  program: |\n    "pong " emit ms emit\n---\napiVersion: v1\nkind: Service\nmetadata: {name: echo}\nspec:\n  selector: {app: echo}\n  ports: [{port: 80, targetPort: 8080}]\n' \
  | $A apply -f - >/dev/null
wait_for "serving pod echo is Running on smp-b" 60 has '"phase":"Running"' $A get pod echo
SPIN='"ms . 0 3000000 0 do 1 + loop drop ms ."'
hits=0 maxlat=0 tries=0
for attempt in 1 2 3; do
  pod spin smp-b "$SPIN"
  : >target/smp/answers
  for i in $(seq 1 400); do
    t0=$(date +%s%N)
    body=$(curl -s --max-time 10 "http://$API/api/v1/namespaces/default/services/echo/proxy/" || true)
    t1=$(date +%s%N)
    echo "$(( (t1 - t0) / 1000000 )) $body" >>target/smp/answers
    if (( i % 5 == 0 )) && has '"phase":"(Succeeded|Failed)"' $A get pod spin; then break; fi
  done
  waitp 60 spin || fail "spin pod: $($A get pod spin)"
  read -r ss se <<<"$(span spin)"
  tries=$attempt
  # 落在忙循环区间里的回答
  read -r hits maxlat <<<"$(awk -v s="$ss" -v e="$se" '$2=="pong" && $3>=s && $3<=e {n++; if ($1>m) m=$1} END {print n+0, m+0}' target/smp/answers)"
  (( hits > 0 )) && break
done
echo "    spin ran $ss..$se (node ms); $hits answer(s) inside it, slowest ${maxlat} ms (attempt $tries)"
[[ $hits -gt 0 && $maxlat -lt 3000 ]] \
  && pass "serving pod answers within 3 s while a busy loop runs on the same cpu" \
  || fail "answers during spin: $hits, slowest ${maxlat} ms; $(head -3 target/smp/answers | tr '\n' ' ')"
# 第二个 Pod 要在忙循环跑着的时候跑完，才说明同一个 CPU 上它没被饿死。
# KVM 上忙循环只跑七八十毫秒，比控制面派发两个 Pod 之间的间隔还短，
# 所以两个 Pod 用一次 apply 一起提交，同一轮派发下去，再看节点时钟。
qok=0
for attempt in 1 2 3 4 5; do
  for p in spin quick; do $A delete pod "$p" >/dev/null 2>&1 || true; done
  for _ in $(seq 1 50); do has '"phase"' $A get pod spin || has '"phase"' $A get pod quick || break; sleep 0.1; done
  { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: spin}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  program: %s\n---\n' "$SPIN"
    printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: quick}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  program: %s\n' '"ms . \" quick \" emit ms ."'
  } | $A apply -f - >/dev/null
  t0=$(date +%s%N)
  waitp 30 quick || fail "quick pod"
  t1=$(date +%s%N)
  QL=$(( (t1 - t0) / 1000000 ))
  waitp 60 spin || fail "spin pod"
  read -r ss se <<<"$(span spin)"
  read -r qs _ qe <<<"$(span quick)"
  echo "    second pod: $qs..$qe, busy loop $ss..$se (node ms), ${QL} ms wall (attempt $attempt)"
  if [[ $qe -ge $ss && $qe -le $se ]]; then qok=1; break; fi
done
[[ $qok == 1 && $QL -lt 5000 ]] && pass "a second pod finishes while the busy loop is still running (within 5 s)" \
  || fail "quick $qs..$qe vs spin $ss..$se, ${QL} ms"
waitp 90 spin || fail "spin pod"
# 两个 Pod 一次 apply、同一轮派发：KVM 上一个只跑七八十毫秒，分两次提交可能根本碰不上
tok=0
for attempt in 1 2 3; do
  for p in pre-1 pre-2; do $A delete pod "$p" >/dev/null 2>&1 || true; done
  for _ in $(seq 1 50); do has '"phase"' $A get pod pre-1 || has '"phase"' $A get pod pre-2 || break; sleep 0.1; done
  { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: pre-1}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  program: %s\n---\n' "$W"
    printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: pre-2}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  program: %s\n' "$W"
  } | $A apply -f - >/dev/null
  waitp 120 pre-1 pre-2 || fail "two pods on smp-b"
  read -r s1 e1 <<<"$(span pre-1)"
  read -r s2 e2 <<<"$(span pre-2)"
  echo "    on one cpu: pre-1 $s1..$e1, pre-2 $s2..$e2 (attempt $attempt)"
  [[ $s1 -lt $e2 && $s2 -lt $e1 ]] && { tok=1; break; }
done
[[ $tok == 1 ]] && pass "two CPU-bound pods on one cpu are time-sliced (intervals overlap)" || fail "no time slicing: $s1..$e1 / $s2..$e2"
sleep 2.5
grep '\[irq\]' $LOGS/smp-b.log | tail -1 | grep -qE 'preemptions=[1-9]' && pass "timer preemptions counted on smp-b" \
  || fail "no preemptions: $(grep '\[irq\]' $LOGS/smp-b.log | tail -1)"

echo "== priorities: a high-priority pod started later finishes first (1 cpu)"
for pc in smp-high:1000 smp-low:-10; do
  curl -s -o /dev/null -X POST -H 'Content-Type: application/json' "http://$API/apis/scheduling.k8s.io/v1/priorityclasses" \
    -d "{\"apiVersion\":\"scheduling.k8s.io/v1\",\"kind\":\"PriorityClass\",\"metadata\":{\"name\":\"${pc%:*}\"},\"value\":${pc#*:}}"
done
has 'smp-high' curl -s "http://$API/apis/scheduling.k8s.io/v1/priorityclasses" || fail "PriorityClass create"
# 节点慢（TCG，一个 Pod 跑一秒以上）时先起低优先级的，等它在跑再起高优先级的：
# 高的后开始、先跑完，说明它抢占了低的。节点快（KVM，一个 Pod 只跑七八十毫秒，
# 比控制面两次派发的间隔还短）时两个一次 apply、低的写在前面、同一轮派发：高的先跑完。
pok=0
for attempt in 1 2 3; do
  for p in low high; do $A delete pod "$p" >/dev/null 2>&1 || true; done
  for _ in $(seq 1 50); do has '"phase"' $A get pod low || has '"phase"' $A get pod high || break; sleep 0.1; done
  if [[ $T1 -ge 1000 ]]; then
    pod low smp-b "$W" '  priorityClassName: smp-low
'
    for _ in $(seq 1 150); do has '"phase":"Running"' $A get pod low && break; sleep 0.2; done
    sleep 0.2
    pod high smp-b "$W" '  priorityClassName: smp-high
'
  else
    { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: low}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  priorityClassName: smp-low\n  program: %s\n---\n' "$W"
      printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: high}\nspec:\n  nodeName: smp-b\n  fuel: 9900000\n  priorityClassName: smp-high\n  program: %s\n' "$W"
    } | $A apply -f - >/dev/null
  fi
  waitp 120 low high || fail "priority pods"
  read -r ls le <<<"$(span low)"
  read -r hs he <<<"$(span high)"
  echo "    low $ls..$le ($((le - ls)) ms), high $hs..$he ($((he - hs)) ms) (attempt $attempt)"
  if [[ $T1 -ge 1000 ]]; then
    [[ $he -lt $le && $hs -gt $ls ]] && { pok=1; PMSG="started later and finished first (preempted the low one)"; break; }
  else
    [[ $he -lt $le ]] && { pok=1; PMSG="submitted together with a low-priority one, finished first"; break; }
  fi
done
grep -q "prio=1" $LOGS/smp-b.log && grep -q "prio=3" $LOGS/smp-b.log && pass "RUN carries the cpu priority (prio=1 / prio=3)" || fail "prio in RUN"
[[ $pok == 1 ]] && pass "the high-priority pod $PMSG" || fail "priority order"

echo "== sleep / time / ms"
pod sleeper smp-b '"ms 1500 sleep ms swap - . time ."'
waitp 30 sleeper || fail "sleeper"
read -r slept now <<<"$(span sleeper)"
host=$(date +%s)
echo "    slept ${slept} ms, node time $now (host $host), fuel $($A get pod sleeper | grep -oE '"fuelUsed":[0-9]+')"
[[ $slept -ge 1500 && $slept -lt 4000 ]] && pass "sleep 1500 blocks for ~1.5 s" || fail "slept $slept"
(( now > host - 600 && now < host + 600 )) && pass "time is the wall clock (CMOS RTC)" || fail "time $now vs $host"
has '"fuelUsed":[0-9]{1,2}[,}]' $A get pod sleeper && pass "sleeping does not burn fuel" || fail "fuel: $($A get pod sleeper)"

echo "== interrupts"
sleep 2.5
last=$(grep '\[irq\]' $LOGS/smp-a.log | tail -1)
echo "    smp-a: $last"
grep -qE 'timer=[1-9][0-9]{2,}' <<<"$last" && grep -qE 'msix=[1-9]' <<<"$last" \
  && pass "smp-a: APIC timer and virtio-net MSI-X interrupts counted" || fail "irq counters: $last"
grep -q 'control link on virtio-net (MSI-X interrupts)' $LOGS/smp-a.log && pass "control link is interrupt-driven" || fail "link irq"
grep -qE 'resched_ipi=[1-9]' <<<"$last" && pass "reschedule IPIs between cpus" || fail "no IPIs: $last"

echo "== per-cpu run queues, interrupt affinity, tickless idle"
# 每个 CPU 一个运行队列：统计行按 CPU 列出排队数、切换次数、拉过来 / 偷来的线程
grep -qE ' rq=[0-9]+/[0-9]+ runs=[1-9][0-9]*/[1-9][0-9]* pulls=[0-9]+/[0-9]+ cpu_steals=[0-9]+/[0-9]+ affine=[0-9]+/[0-9]+' <<<"$last" \
  && pass "per-cpu run queues in the stats line: $(grep -oE 'rq=[0-9/]+ runs=[0-9/]+' <<<"$last")" || fail "rq stats: $last"
# 中断亲和（默认 spread）：设备（上联和 Pod 网络的 virtio-net、virtio-blk）从 1 号 CPU 起轮流分，两个 CPU 都收到设备中断
aff=$(grep -E '^\[irq\]  (virtio|serial)' $LOGS/smp-a.log | tr -d '\r')
grep -q -- '-> cpu0' <<<"$aff" && grep -q -- '-> cpu1' <<<"$aff" && grep -q 'virtio-blk' <<<"$aff" \
  && pass "irqaff=spread: $(sed -E 's/.*\]  ([a-z-]+): .* -> (cpu[0-9]+)/\1->\2/' <<<"$aff" | tr '\n' ' ')" || fail "irq affinity: $aff"
read -r d0 d1 <<<"$(grep -oE 'dev_per_cpu=[0-9]+/[0-9]+' <<<"$last" | grep -oE '[0-9]+' | tr '\n' ' ')"
(( ${d0:-0} > 0 && ${d1:-0} > 0 )) && pass "device interrupts handled on both cpus ($d0 / $d1)" || fail "device irqs per cpu: $last"
# 无时钟空闲：1 号 CPU 空闲时停过时钟（0 号一直有时钟）
read -r z0 z1 <<<"$(grep -oE 'nohz=[0-9]+/[0-9]+' <<<"$last" | grep -oE '[0-9]+' | tr '\n' ' ')"
(( ${z0:-1} == 0 && ${z1:-0} > 0 )) && pass "tickless idle: cpu1 stopped its tick $z1 times, cpu0 keeps it" || fail "nohz: $last"

echo "smp test passed ($N checks)"
