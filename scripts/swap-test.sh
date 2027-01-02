#!/usr/bin/env bash
# 内核节点的内存管理（官方 kubectl 操作，QEMU 里的内核节点）：
#   交换区（节点上第二块 virtio-blk 盘，签名 AKSWAP01）：Burstable 的 Pod 超出 limits.memory（常驻内存）时
#   冷页换到交换区、碰到时换回来，内容一页不差；fork 以后父子共用的交换项各自换回；munmap 放掉交换区的槽；
#   /proc/meminfo 的 SwapTotal（Kubernetes LimitedSwap 的份额）/ SwapFree、/proc/self/status 的 VmSwap、
#   /proc/vmstat 的 pswpout / pswpin；Guaranteed 的 Pod 不换出，超出上限就 OOMKilled；
#   私有文件映射按需分页（映射时不占内存，碰到才从文件读，写一页是写时复制）；
#   节点内存耗尽时 OOM killer 按 oom_score_adj 挑：BestEffort / Burstable 的大户被杀（OOMKilled），
#   Guaranteed 的 Pod 照常跑；/proc/self/oom_score_adj 能调高、不能调到 Pod 的初始值以下；
#   overcommit：默认的启发式拒绝比“内存 + 交换区”还大的映射，overcommit=2 按 CommitLimit 严格记账；
#   两个 Pod 同时把节点内存用完：全节点的回收替它们换出（写盘时不拿别的 Pod 的锁），每一页读回来都对。
# 测试程序是 scripts/oci-progs/memswap.c（现场编译成静态 PIE），scripts/oci-registry.py 造镜像。
#
# 端口：仓库 15650，akd HTTPS 15643 / HTTP 15680，节点网关 15600，Pod 网络交换机 15660（节点那一头 15661、15662）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for t in kubectl gcc qemu-system-x86_64 openssl curl; do
  command -v $t >/dev/null || { echo "SKIP: $t not installed"; exit 0; }
done
OUT=$ROOT/target/swap-test
REG=127.0.0.1:15650
API=127.0.0.1:15643
GW=127.0.0.1:15600
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
NPASS=0
pass() { printf '  PASS %s\n' "$1"; NPASS=$((NPASS + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -20 "$OUT/akd.log" 2>/dev/null || true
  echo "--- node log"; tail -40 "$OUT/swap-node.log" 2>/dev/null || true
  exit 1
}
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  if [[ $1 == has ]]; then fail "$what: $("${@:3}" 2>&1 | tail -8)"; fi
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>&1) || true; grep -qE -- "$pat" <<<"$out"; }
jp() { kubectl get pod "$1" -o jsonpath="$2" 2>/dev/null; }
phase_is() { [[ $(jp "$1" '{.status.phase}') == "$2" ]]; }
finished() { phase_is "$1" Succeeded || phase_is "$1" Failed; }
reason() { jp "$1" '{.status.containerStatuses[0].state.terminated.reason}'; }
code() { jp "$1" '{.status.containerStatuses[0].state.terminated.exitCode}'; }
# 日志里 `键=数` 的数
val() { grep -oE "(^| )$2=-?[0-9]+" <<<"$1" | head -1 | cut -d= -f2; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$OUT"
mkdir -p "$OUT/bin"
gcc -O2 -Wno-unused-result -static-pie -o "$OUT/bin/memswap" scripts/oci-progs/memswap.c

echo "== image and registry"
python3 - "$OUT" <<'PY'
import json, sys
out = sys.argv[1]
ents = [["dir", "bin"], ["dir", "tmp", "1777"], ["file", "bin/memswap", {"src": f"{out}/bin/memswap"}, "755"]]
images = [{"repo": "swap/progs", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]}, "layers": [{"entries": ents}]}]
json.dump({"users": {}, "images": images}, open(f"{out}/registry.json", "w"), indent=1)
PY
python3 scripts/oci-registry.py --port 15650 --spec "$OUT/registry.json" --digests "$OUT/digests.txt" 2>"$OUT/registry.log" &
PIDS+=($!)
for _ in $(seq 1 50); do curl -s --noproxy '*' -o /dev/null "http://$REG/v2/" && break; sleep 0.1; done

echo "== akd + a kernel node with a swap disk (512 MiB RAM, 256 MiB swap) + a node with overcommit=2"
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" >"$OUT/tokens.csv"
scripts/gen-cert.sh "$OUT/tls" 127.0.0.1 >/dev/null
./target/release/akd --api 127.0.0.1:15680 --nodes $GW --token-file "$OUT/tokens.csv" \
  --https $API --tls-cert "$OUT/tls/server.crt" --tls-key "$OUT/tls/server.key" \
  --image-cache "$OUT/image-cache" --pod-net 127.0.0.1:15660 2>"$OUT/akd.log" &
PIDS+=($!)
sleep 0.5
AK_NET=1 AK_DISK=$OUT/node.img AK_SWAP=$OUT/swap.img AK_SWAP_SIZE=256M AK_MEM=512M AK_CPUS=2 AK_SLOTS=4 \
  AK_PODNET=127.0.0.1:15660 AK_PODNET_PORT=15661 AK_LOGDIR=$OUT AK_NODE_TOKEN= ./scripts/run-node.sh swap-node $GW >/dev/null 2>&1 &
PIDS+=($!)
AK_NET=1 AK_MEM=256M AK_CPUS=1 AK_SLOTS=2 AK_PODNET=127.0.0.1:15660 AK_PODNET_PORT=15662 AK_KARGS="overcommit=2 overcommit_ratio=50" \
  AK_LOGDIR=$OUT AK_NODE_TOKEN= ./scripts/run-node.sh oc-node $GW >/dev/null 2>&1 &
PIDS+=($!)
export KUBECONFIG=$OUT/kubeconfig
cat >"$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters:
- name: ak
  cluster: {server: "https://$API", certificate-authority: "$OUT/tls/ca.crt"}
users:
- name: alice
  user: {token: "$TOKEN"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
wait_for "both kernel nodes are Ready" 120 bash -c "[[ \$(kubectl get nodes 2>/dev/null | grep -c ' Ready') -eq 2 ]]"
grep -qE "\[swap\] virtio-blk #[0-9]: 256 MiB swap area \(65535 pages; swapbehavior LimitedSwap, overcommit 0\)" "$OUT/swap-node.log" \
  && pass "the node found the swap disk by its AKSWAP01 signature: $(grep '\[swap\]' "$OUT/swap-node.log" | head -1)" \
  || fail "swap disk: $(grep -E '\[(swap|disk)\]' "$OUT/swap-node.log")"
grep -q "\[disk\] virtio-blk 64 MiB, akfs" "$OUT/swap-node.log" && pass "the other virtio-blk disk is still the akfs data disk" \
  || fail "data disk: $(grep '\[disk\]' "$OUT/swap-node.log")"
! grep -q "\[swap\]" "$OUT/oc-node.log" && pass "a node without a swap disk has no swap" || fail "oc-node swap"

apply() { printf '%s\n' "$1" | kubectl apply -f - >/dev/null; }
IMG=$REG/swap/progs:1.0
run() { # run <名字> <节点> <命令 JSON 数组> [容器级 yaml（缩进 4）]
  apply "apiVersion: v1
kind: Pod
metadata: {name: $1}
spec:
  restartPolicy: Never
  nodeName: $2
  containers:
  - name: app
    image: $IMG
    command: $3
${4:-}"
}
wait_done() { for _ in $(seq 1 ${2:-900}); do finished "$1" && return 0; sleep 0.2; done; return 1; }

echo "== swap: a Burstable Pod over its memory limit swaps out its coldest pages (LimitedSwap)"
# requests = limits = 64Mi、没有 cpu：Burstable；份额 64 MiB / 473 MiB × 256 MiB ≈ 34.6 MiB；程序要 80 MiB。
# fork 以后子进程隔 8 页读一页：读回父子共用的槽进交换缓存（只读），没写过的页回收时指回原来的槽
run swapper swap-node '[memswap, swap, "80"]' "    resources: {requests: {memory: 64Mi}, limits: {memory: 64Mi}}"
wait_done swapper || fail "swapper did not finish"
L=$(kubectl logs swapper)
phase_is swapper Succeeded && grep -q "^verify: 0 bad words" <<<"$L" \
  && pass "80 MiB written and read back under limits.memory 64Mi: every page intact after swap-out and swap-in" \
  || fail "swapper: phase $(jp swapper '{.status.phase}') $(reason swapper): $L"
F=$(grep '^filled:' <<<"$L")
ST=$(val "$F" SwapTotal); VS=$(val "$F" VmSwap); RSS=$(val "$F" VmRSS)
# 节点内存是内核管理的可用页（[mem] 那一行的 usable frames），交换区 65535 页
NODE_MIB=$(grep -oE '[0-9]+ MiB usable frames' "$OUT/swap-node.log" | head -1 | cut -d' ' -f1)
WANT=$((64 * 65535 * 4 / NODE_MIB))
# （日志里的 MiB 是取整过的：差 1% 以内）
[[ $ST -ge $((WANT * 99 / 100)) && $ST -le $((WANT * 101 / 100)) ]] && pass "/proc/meminfo SwapTotal is the Pod's LimitedSwap share: $ST kB (64Mi / $NODE_MIB MiB node memory × 256 MiB)" \
  || fail "SwapTotal $ST: $F"
[[ $VS -ge 12000 && $RSS -le 65536 ]] && pass "/proc/self/status: VmRSS $RSS kB stays under the limit, VmSwap $VS kB swapped out" \
  || fail "VmRSS/VmSwap: $F"
V=$(grep '^verified:' <<<"$L")
[[ $(val "$V" pswpout) -gt 3000 && $(val "$V" pswpin) -gt 3000 ]] \
  && pass "/proc/vmstat counts the traffic: pswpout $(val "$V" pswpout), pswpin $(val "$V" pswpin)" || fail "vmstat: $V"
grep -q "^child verify: 0 bad words" <<<"$L" && grep -q "^child exit 0" <<<"$L" && grep -q "^verify again: 0 bad words" <<<"$L" \
  && pass "after fork the child reads the parent's swapped-out pages (shared swap slots), the parent's copy stays intact" \
  || fail "fork + swap: $L"
U=$(grep '^unmapped:' <<<"$L")
# 换出去的还有程序自己别的冷页（栈、数据段、stdio 的缓冲区），那 80 MiB 的槽都放掉了
[[ $(val "$U" VmSwap) -lt 1024 && $(($(val "$U" SwapFree) + $(val "$U" VmSwap))) -eq $(val "$U" SwapTotal) ]] \
  && pass "munmap frees the swap slots: VmSwap $(val "$U" VmSwap) kB left (the program's other cold pages), SwapFree + VmSwap = SwapTotal" \
  || fail "after munmap: $U"

echo "== two Pods at once run the node out of memory: node-wide reclaim swaps them out (disk writes outside the other Pods' locks)"
# 两个 Burstable Pod 的上限都比节点内存大，加起来 2 × 180 MiB 超过节点空闲内存的低水位：换出是全节点的回收
# （缺页的线程替别的 Pod 换出、kswapd），写盘的时候不拿着别的 Pod 的锁（swap.rs 的写回表：
# 写完之前读那个槽从内存复制）。两边的每一页读回来都对
for n in nsa nsb; do
  run $n swap-node '[memswap, swap, "180"]' "    resources: {requests: {memory: 200Mi}, limits: {memory: 1000Mi}}"
done
# CI 的 TCG 上两个 Pod 一起换进换出要 8 分钟左右（父进程最后还要把 180 MiB 全读一遍）：等到 20 分钟
for n in nsa nsb; do wait_done $n 4000 || fail "$n did not finish: $(kubectl logs $n 2>&1 | tail -2)"; done
LA=$(kubectl logs nsa); LB=$(kubectl logs nsb)
phase_is nsa Succeeded && phase_is nsb Succeeded && grep -q "^verify: 0 bad words" <<<"$LA" && grep -q "^verify: 0 bad words" <<<"$LB" \
  && grep -q "^child verify: 0 bad words" <<<"$LA" && grep -q "^child verify: 0 bad words" <<<"$LB" \
  && pass "two Pods wrote 180 MiB each at the same time (past the node free-memory watermark) and read every page back intact, parents and forked children" \
  || fail "node-wide swap: nsa $(jp nsa '{.status.phase}') $(reason nsa): $(tail -3 <<<"$LA") / nsb $(jp nsb '{.status.phase}') $(reason nsb): $(tail -3 <<<"$LB")"
SA=$(val "$(grep '^filled:' <<<"$LA")" VmSwap); SB=$(val "$(grep '^filled:' <<<"$LB")" VmSwap)
(( SA + SB > 8192 )) && pass "far below their own limits (1000Mi) they were swapped out by node-wide reclaim: VmSwap $SA kB and $SB kB after filling" \
  || fail "node-wide reclaim did not swap: VmSwap $SA / $SB ($(grep '^filled:' <<<"$LA") / $(grep '^filled:' <<<"$LB"))"
WB=$(tr -d '\r' <"$OUT/swap-node.log" | grep -oE "node swap-outs written outside other pods' locks [0-9]+" | grep -oE '[0-9]+$' | sort -n | tail -1)
(( ${WB:-0} > 0 )) && pass "node-wide reclaim wrote $WB swapped-out pages to disk with the other pods' locks released (node log)" \
  || fail "no deferred swap writes: $(grep -oE "node swap-outs written[^)]*\)" "$OUT/swap-node.log" | tail -2)"
kubectl delete pod nsa nsb --wait=false >/dev/null

echo "== Guaranteed Pods do not swap (LimitedSwap): over the limit is OOMKilled"
run noswap swap-node '[memswap, swap, "48"]' "    resources: {requests: {memory: 32Mi, cpu: \"1\"}, limits: {memory: 32Mi, cpu: \"1\"}}"
wait_done noswap || fail "noswap did not finish"
[[ $(reason noswap) == OOMKilled && $(code noswap) == 137 ]] \
  && pass "a Guaranteed Pod writing 48 MiB under limits.memory 32Mi is OOMKilled (exit 137), nothing swapped" \
  || fail "noswap: $(reason noswap) $(code noswap): $(kubectl logs noswap 2>&1 | tail -3)"

echo "== demand paging of private file mappings"
run filemap swap-node '[memswap, file, "16"]' "    resources: {limits: {memory: 128Mi}}"
wait_done filemap || fail "filemap did not finish"
L=$(kubectl logs filemap)
B=$(val "$L" before); M=$(val "$L" mapped); H=$(val "$L" half)
phase_is filemap Succeeded && grep -q "bad=0 cow=private" <<<"$L" && [[ $((M - B)) -lt 1024 && $((H - M)) -ge 7000 && $((H - M)) -le 10000 ]] \
  && pass "a 16 MiB MAP_PRIVATE file mapping costs nothing until touched; touching half reads 8 MiB from the file ($((H - M)) kB); a write is copy-on-write" \
  || fail "filemap: $L"

echo "== oom_score_adj"
run adjup swap-node '[memswap, adj, "950"]' "    resources: {requests: {memory: 64Mi}, limits: {memory: 64Mi}}"
run adjdown swap-node '[memswap, adj, "-900"]' "    resources: {requests: {memory: 64Mi}, limits: {memory: 64Mi}}"
wait_done adjup && wait_done adjdown || fail "adj pods"
LU=$(kubectl logs adjup); LD=$(kubectl logs adjdown)
# Burstable 的初始值 1000 - 1000 × 64Mi / 节点内存 ≈ 865
[[ $(val "$LU" oom_score_adj) == 950 ]] && pass "writing 950 to /proc/self/oom_score_adj raises it: $LU" || fail "adjup: $LU"
D=$(val "$LD" oom_score_adj)
[[ $D -ge 800 && $D -le 999 ]] && pass "a Burstable Pod cannot lower it below its QoS value (kubelet's formula): $LD" || fail "adjdown: $LD"

echo "== node out of memory: the OOM killer picks by oom_score_adj"
# Guaranteed（-997）占 200 MiB；Burstable（requests 32Mi，oom_score_adj ≈ 938）一直要内存直到节点耗尽
# cpu 写 1 核：limits.cpu 也是程序一共能用的 CPU 时间的上限（100m 只有 1 秒），机器忙时 TCG 上写满 200 MiB 会超过 1 秒
run guar swap-node '[memswap, hog, "200"]' "    resources: {requests: {memory: 240Mi, cpu: \"1\"}, limits: {memory: 240Mi, cpu: \"1\"}}"
wait_for "the Guaranteed Pod holds 200 MiB" 120 has "holding 200 MiB" kubectl logs guar
run greedy swap-node '[memswap, grow, "1000"]' "    resources: {requests: {memory: 32Mi}, limits: {memory: 1000Mi}}"
wait_done greedy 1500 || fail "greedy did not finish: $(kubectl logs greedy 2>&1 | tail -2)"
G=$(kubectl logs greedy 2>&1 | tail -1)
[[ $(reason greedy) == OOMKilled && $(code greedy) == 137 ]] && ! grep -q "grew all" <<<"$G" \
  && pass "the Burstable Pod that ran the node out of memory is OOMKilled (last: $G)" \
  || fail "greedy: $(reason greedy) $(code greedy): $G"
grep -qE "\[oom\] node out of memory .* killed pid 1 \(memswap\) .*oom_score_adj 9[0-9]{2}" "$OUT/swap-node.log" \
  && pass "the node log says why: $(grep '\[oom\]' "$OUT/swap-node.log" | tail -1 | cut -c1-150)" || fail "oom log: $(grep '\[oom\]' "$OUT/swap-node.log")"
has "terminated|OOMKilled" jp greedy '{.status.containerStatuses[0].state.terminated.message}' \
  && pass "terminated.message: $(jp greedy '{.status.containerStatuses[0].state.terminated.message}' | cut -c1-120)" || fail "message"
phase_is guar Running && pass "the Guaranteed Pod (oom_score_adj -997) is still running" || fail "guar: $(jp guar '{.status.phase}')"
kubectl delete pod guar --wait=false >/dev/null

echo "== overcommit"
run commit0 swap-node '[memswap, commit, "4096"]'
run commit1 swap-node '[memswap, commit, "512"]'
run strict-big oc-node '[memswap, commit, "200"]'
run strict-ok oc-node '[memswap, commit, "64"]'
for p in commit0 commit1 strict-big strict-ok; do wait_done $p || fail "$p"; done
grep -q "overcommit_memory=0 commit 4096 MiB: Cannot allocate memory" <<<"$(kubectl logs commit0)" \
  && grep -q "overcommit_memory=0 commit 512 MiB: ok" <<<"$(kubectl logs commit1)" \
  && pass "overcommit 0 (heuristic): a 4 GiB mapping (more than RAM + swap) is ENOMEM, 512 MiB is fine" \
  || fail "overcommit 0: $(kubectl logs commit0) / $(kubectl logs commit1)"
grep -q "overcommit_memory=2 commit 200 MiB: Cannot allocate memory" <<<"$(kubectl logs strict-big)" \
  && grep -q "overcommit_memory=2 commit 64 MiB: ok" <<<"$(kubectl logs strict-ok)" \
  && pass "overcommit 2 (strict, ratio 50 on a 256 MiB node): 200 MiB is over CommitLimit, 64 MiB fits" \
  || fail "overcommit 2: $(kubectl logs strict-big) / $(kubectl logs strict-ok)"

echo "== memory.pressure per pod on a kernel node: the Linux layer's per-pod accounting, swap and reclaim"
A="./target/release/akctl --server 127.0.0.1:15680"
cat >"$OUT/memp.ak" <<'AK'
drop drop event "scope" get "pod" = if
  "memp " emit event "pod" get emit " " emit event "reason" get emit
  " limit=" emit event "limit" get . "swap=" emit event "swap" get . "reclaimed=" emit event "reclaimed" get .
then
AK
AK_TOKEN=$TOKEN $A hook add memory.pressure "$OUT/memp.ak" --owner memwatch >/dev/null
# 80 MiB 要放进 limits.memory 64Mi（加上 LimitedSwap 的份额）：换出去一部分，然后一直睡
run memhog swap-node '[memswap, hog, "80"]' "    resources: {requests: {memory: 64Mi}, limits: {memory: 64Mi}}"
mp() { AK_TOKEN=$TOKEN $A events | grep "memp memhog "; }
# 第一次可能在换出之前（刚到上限的四分之一以内，swap=0）：等到有一次带着换出的量
mps() { mp | grep -E " swap=[1-9]"; }
wait_for "the hog under limits.memory 64Mi triggers a per-pod memory.pressure after swapping" 240 mps
L=$(mps | tail -1)
echo "    $L"
S=$(val "$L" swap); R=$(val "$L" reclaimed)
grep -q "limit=67108864 " <<<"$L" && [[ ${S:-0} -gt 0 && ${R:-0} -ge $S ]] \
  && pass "the event has the pod's limit, its swap use and the pages reclaimed from it (the kernel's per-pod accounting)" \
  || fail "memory.pressure: $L"
kubectl delete pod memhog --wait=false >/dev/null 2>&1 || true

echo "swap-test: $NPASS checks passed"
