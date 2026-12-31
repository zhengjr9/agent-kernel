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
# has <正则> <命令...>：命令输出匹配即成功。先把输出收进变量再 grep，
# 免得 grep -q 提前退出时上游命令因为 SIGPIPE 失败（pipefail 下会被当成整条失败）。
has() { local pat=$1 out; shift; out=$("$@" 2>/dev/null) || true; grep -qE -- "$pat" <<<"$out"; }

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

echo "== cluster up (auth + RBAC + bootstrap token + persistence on)"
DATA=$ROOT/target/smoke-data
rm -rf "$DATA" && mkdir -p "$DATA"
ADMIN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
VIEW=view-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
BOT=bot-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
NODE_TOKEN=node-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n%s,bob,devs\n%s,agent-bot,agents\n' "$ADMIN" "$VIEW" "$BOT" > "$DATA/tokens.csv"
export AK_TOKEN=$ADMIN
# 给 https:// 出站测试用的网站证书（akd --egress-ca 信任这个 CA）
scripts/gen-cert.sh "$ROOT/target/smoke-tls" localhost 127.0.0.1 >/dev/null
start_akd() {
  ./target/release/akd --api $API --nodes $GW --node-ports 127.0.0.1 --data-dir "$DATA" --token-file "$DATA/tokens.csv" --node-token "$NODE_TOKEN" \
    --dns 127.0.0.1:27053 --egress-ca "$ROOT/target/smoke-tls/ca.crt" --pod-net 127.0.0.1:27100 \
    --pod-net-overlay 127.0.0.1:27110 --pod-net-peer 127.0.0.1:27120 --pod-net-vni 42 --pod-net-key "$ROOT/target/smoke-podnet.key" \
    2>>target/smoke-akd.log &
  AKD=$!
  PIDS+=($AKD)
  sleep 0.5
}
: > target/smoke-akd.log
# 覆盖网络的预共享密钥（两台“宿主机”一样）；“宿主机 C”故意用另一把
head -c 32 /dev/urandom | base64 > target/smoke-podnet.key
head -c 32 /dev/urandom | base64 > target/smoke-podnet-wrong.key
start_akd
# 跨宿主机的 Pod 网络：“宿主机 A”的交换机在 akd 里（27100，覆盖端口 27110），“宿主机 B”的交换机是单独的
# ak-podnet（27101，覆盖端口 27111），两台之间经 VXLAN（VNI 42）互联，包用同一把密钥加密。kernel-1 接 A，
# kernel-2 接 B，所以下面所有内核节点之间的 Pod 流量都走覆盖网络。A 和 B 之间隔着一个记录字节的 UDP 中继
# （A 把 B 写成 27120，B 把 A 写成 27121），用来检查线上没有明文。“宿主机 C”（27102，覆盖端口 27112）的
# 交换机用另一把密钥，B 也把它当对等宿主机，用来检查密钥不对的宿主机够不着 Pod。
: > target/smoke-podnet-wire.bin
python3 scripts/podnet-probe.py relay --a-side 127.0.0.1:27120 --a-target 127.0.0.1:27110 \
  --b-side 127.0.0.1:27121 --b-target 127.0.0.1:27111 --capture target/smoke-podnet-wire.bin >/dev/null 2>&1 &
PIDS+=($!)
AK_PODNET_STATS_SECS=2 ./target/release/ak-podnet --listen 127.0.0.1:27101 --overlay 127.0.0.1:27111 \
  --peer 127.0.0.1:27121,127.0.0.1:27112 --vni 42 --key target/smoke-podnet.key 2>target/smoke-podnet-b.log &
PIDS+=($!)
AK_PODNET_STATS_SECS=2 ./target/release/ak-podnet --listen 127.0.0.1:27102 --overlay 127.0.0.1:27112 \
  --peer 127.0.0.1:27111 --vni 42 --key target/smoke-podnet-wrong.key 2>target/smoke-podnet-c.log &
PIDS+=($!)
# kernel-1 用 virtio-net 网卡 + TCP/IP 连控制面，kernel-2 走串口；两个都再接一块 Pod 网卡到各自宿主机的交换机；
# kernel-1 还有一块 virtio-blk 磁盘（hostPath / local 卷）
mkdir -p "$ROOT/target/smoke-nodes" && rm -f "$ROOT/target/smoke-nodes/kernel-1.disk"
for n in kernel-1 kernel-2; do
  NET=0; [[ $n == kernel-1 ]] && NET=1
  DISK=""; [[ $n == kernel-1 ]] && DISK=$ROOT/target/smoke-nodes/kernel-1.disk
  SW=127.0.0.1:27100; [[ $n == kernel-2 ]] && SW=127.0.0.1:27101
  AK_DISK=$DISK AK_NET=$NET AK_PODNET=$SW AK_NODE_TOKEN=$NODE_TOKEN AK_LOGDIR=$ROOT/target/smoke-nodes ./scripts/run-node.sh $n $GW >/dev/null 2>&1 &
  PIDS+=($!)
done
wait_for "2 kernel nodes Ready" 60 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"
$A get nodes
wait_for "Node API reports Ready condition" 5 has '"type":"Ready","status":"True"' $A get node kernel-1

echo "== authentication and RBAC"
code=$(curl -s -o /dev/null -w '%{http_code}' "http://$API/api/v1/pods")
[[ "$code" == 401 ]] && pass "request without token is rejected (401)" || fail "no-token request returned $code"
./target/release/ak-node-sim --name intruder --token wrong-token --server $GW 2>/dev/null &
INTRUDER=$!
PIDS+=($INTRUDER)
sleep 2
! has intruder $A get nodes && has "node.rejected" $A events && pass "node with bad bootstrap token cannot join" || fail "bootstrap token"
kill $INTRUDER
$A apply -f examples/manifests/rbac.yaml
AK_TOKEN=$VIEW $A get pods >/dev/null && pass "viewer can list pods" || fail "viewer list"
[[ $(AK_TOKEN=$VIEW $A auth can-i delete pods) == no ]] && pass "viewer cannot delete pods" || fail "viewer can-i delete"
out=$(AK_TOKEN=$VIEW $A get secrets 2>&1 || true)
grep -q "Forbidden\|cannot list" <<<"$out" && pass "viewer cannot read secrets (403)" || fail "viewer secrets: $out"
echo '1 drop' | AK_TOKEN=$BOT $A hook add task.start - --owner agent-bot >/dev/null && pass "ai-agent role can register hooks" || fail "bot hook"
[[ $(AK_TOKEN=$BOT $A auth can-i create deployments) == no ]] && pass "ai-agent role cannot create deployments" || fail "bot deploy"
[[ $($A auth can-i create configmaps -n team-a --token "$ADMIN") == yes ]] && pass "admin (system:masters) can do anything" || fail "admin can-i"

echo "== Pod"
$A apply -f examples/manifests/pod.json
wait_for "pod/hello Succeeded" 30 has '"phase":"Succeeded"' $A get pod hello
has "1 4 9 16 25 36 49 64 81 100" $A logs hello && pass "pod logs" || fail "pod logs"
has "Successfully assigned default/hello to kernel-[12]" $A describe pod hello && has "Completed .*agent exited successfully" $A describe pod hello \
  && pass "akctl describe shows the pod's events (Scheduled, Completed)" || fail "describe: $($A describe pod hello)"
has '"exitCode":0' $A get pod hello -o json && has '"nodeName":"kernel-[12]"' $A get pod hello -o json \
  && pass "pod status has containerStatuses and spec.nodeName" || fail "pod status: $($A get pod hello -o json)"
out=$($A apply -f examples/manifests/pod.json)
grep -q unchanged <<<"$out" && pass "apply is idempotent" || fail "apply idempotent: $out"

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

echo "== ConfigMap / Secret / env injection (YAML manifests)"
$A apply -f examples/manifests/agent-config.yaml
wait_for "pod/config-demo Succeeded" 30 has '"phase":"Succeeded"' $A get pod config-demo
has "greeting=hello from configmap token-len=12" $A logs config-demo && pass "pod reads ConfigMap and Secret via env@" || fail "env injection"
has '"token":"czNjcjN0LXRva2Vu"' $A get secret agent-creds && pass "secret data is base64 in the API" || fail "secret encoding"
out=$($A apply -f examples/manifests/agent-config.yaml)
grep -q "configmap/agent-settings unchanged" <<<"$out" && pass "re-apply reports unchanged" || fail "re-apply: $out"

echo "== optimistic concurrency"
old_rv=$($A get configmap agent-settings | grep -oE '"resourceVersion":"[0-9]+"' | grep -oE '[0-9]+')
$A patch configmap agent-settings -p '{"data":{"MODEL":"real"}}' >/dev/null
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ADMIN" -X PUT "http://$API/api/v1/namespaces/default/configmaps/agent-settings" \
  -d "{\"metadata\":{\"name\":\"agent-settings\",\"resourceVersion\":\"$old_rv\"},\"data\":{\"MODEL\":\"stale\"}}")
[[ "$code" == 409 ]] && pass "stale PUT rejected with 409" || fail "stale PUT returned $code"

echo "== rolling update, rollback, watch, label selectors"
$A apply -f examples/manifests/rolling.yaml
wait_for "greeter running agent loops" 40 bash -c \
  "$A get deployment greeter | grep -oE '\"completedRuns\":[0-9]+' | grep -qE ':([3-9]|[1-9][0-9]+)$'"
watch_out=$(curl -sN -H "Authorization: Bearer $ADMIN" "http://$API/api/v1/namespaces/default/pods?watch=true&timeoutSeconds=4&labelSelector=app%3Dgreeter" || true)
grep -q '"type":"ADDED"' <<<"$watch_out" && grep -qE '"type":"(MODIFIED|DELETED)"' <<<"$watch_out" \
  && pass "watch streams ADDED and MODIFIED/DELETED events" || fail "watch"
$A patch deployment greeter -p '{"spec":{"template":{"spec":{"env":[{"name":"VERSION","value":"v2"}]}}}}'
timeout 60 $A rollout status deployment greeter && pass "rollout to revision 2 complete" || fail "rollout status"
wait_for "revision-2 pods print v2" 40 bash -c \
  "p=\$($A get pods -l 'deployment.kubernetes.io/revision=2' | awk '\$3==\"Succeeded\"{print \$2; exit}'); [[ -n \$p ]] && $A logs \$p | grep -q '^v2 on kernel-'"
[[ $($A get pods -l 'app=greeter,deployment.kubernetes.io/revision=2' | tail -n +2 | wc -l) -ge 1 ]] && pass "label selector filters pods" || fail "selector"
$A rollout undo deployment greeter
wait_for "rollback brings back v1 (revision 3)" 40 bash -c \
  "p=\$($A get pods -l 'deployment.kubernetes.io/revision=3' | awk '\$3==\"Succeeded\"{print \$2; exit}'); [[ -n \$p ]] && $A logs \$p | grep -q '^v1 on kernel-'"
$A delete deployment greeter

echo "== Service: agents calling agents"
$A apply -f examples/manifests/service.yaml
wait_for "caller pod Succeeded" 40 has '"phase":"Succeeded"' $A get pod caller
has "echo: ping \(handled on kernel-" $A logs caller && pass "call routed to backend agent and answered" || fail "service call: $($A logs caller)"
has '"backends":\["echo-agent"\]' $A get service echo && pass "service lists its backend" || fail "service backends"
printf '"nope" "x" call emit' | $A run - --caps call --wait > target/smoke-call.out || true
grep -q 'service \\"nope\\" not found\|service "nope" not found' target/smoke-call.out && pass "call to missing service fails cleanly" || fail "missing service: $(cat target/smoke-call.out)"

echo "== ServiceAccount: agents act on the cluster under RBAC"
$A apply -f examples/manifests/serviceaccount.yaml
wait_for "inspector pod (view role) reads a pod through the api tool" 40 has "inspector read pod hello" $A logs inspector
wait_for "inspector-delete pod is refused (403)" 40 has '"phase":"Failed"' $A get pod inspector-delete
has "403.*system:serviceaccount:default:inspector.{0,3} cannot delete" $A get pod inspector-delete -o json \
  && pass "deny message names the ServiceAccount" || fail "inspector-delete: $($A get pod inspector-delete -o json)"
has '"phase":"Succeeded"' $A get pod hello && pass "pod hello was not deleted" || fail "hello deleted"
wait_for "reporter pod (edit role) writes a ConfigMap" 40 has '"writtenBy":"kernel-[12]"' $A get configmap report -o json
wait_for "pod with the default ServiceAccount gets 403" 40 has '"phase":"Failed"' $A get pod anonymous
has 'system:serviceaccount:default:default' $A get pod anonymous -o json && pass "default ServiceAccount has no permissions" || fail "anonymous"
has 'api.*GET /api/v1/namespaces/default/pods/hello as default/inspector' $A events \
  && pass "api calls show up in the event stream" || fail "api event"
SATOK=$($A create token inspector --duration 600)
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $SATOK" "http://$API/api/v1/namespaces/default/pods")
[[ "$code" == 200 ]] && pass "TokenRequest token lists pods from outside the cluster" || fail "sa token list: $code"
code=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $SATOK" "http://$API/api/v1/namespaces/default/pods/hello")
[[ "$code" == 403 ]] && pass "the same token cannot delete (403)" || fail "sa token delete: $code"

echo "== DaemonSet, StatefulSet, CronJob"
$A apply -f examples/manifests/workloads.yaml
wait_for "DaemonSet runs a pod on every kernel node" 60 bash -c \
  "$A get pods -l daemonset-name=node-probe | awk '\$3==\"Succeeded\"{print \$4}' | sort -u | grep -c kernel- | grep -q 2"
has '"desiredNumberScheduled":2' $A get daemonset node-probe -o json && pass "daemonset status counts 2 nodes" || fail "ds status"
wait_for "StatefulSet pod counter-1 re-runs with its own memory (run 2)" 90 has "counter-1 run [2-9]" $A logs counter-1
wait_for "counter-0 has a stable name and memory too" 60 has "counter-0 run [1-9]" $A logs counter-0
has '"podNodes":\{"counter-0":"kernel-[12]","counter-1":"kernel-[12]"\}' $A get statefulset counter -o json \
  && pass "each StatefulSet ordinal is pinned to a node" || fail "sts sticky: $($A get statefulset counter -o json)"
wait_for "CronJob created and completed at least 2 jobs" 60 bash -c \
  "[[ \$($A get jobs | grep -c '^tick-.*Complete') -ge 2 ]]"
[[ $($A get jobs | grep -c '^tick-') -le 3 ]] && pass "CronJob trims job history (successfulJobsHistoryLimit 2)" || fail "cron history: $($A get jobs)"
$A get cronjobs
$A patch cronjob tick -p '{"spec":{"suspend":true}}' >/dev/null
$A delete daemonset node-probe >/dev/null
$A delete statefulset counter >/dev/null
wait_for "deleting the DaemonSet and StatefulSet removes their pods" 20 bash -c \
  "! $A get pods | grep -qE 'node-probe-|counter-'"

echo "== volumes: PVC / PV / StorageClass, file tools, StatefulSet claims"
$A apply -f examples/manifests/volumes.yaml
wait_for "PVC notes is Bound to a dynamically provisioned PV" 20 has "^notes +Bound +pvc-default-" $A get pvc
has "standard\(default\) +ak.agent/akd" $A get storageclasses && pass "default StorageClass standard exists" || fail "sc: $($A get sc)"
wait_for "writer pod writes a file into the volume" 40 has "wrote hello.txt" $A logs writer
$A apply -f examples/manifests/volumes-reader.yaml
wait_for "another pod reads the same file (read-only mount)" 40 has "read: hello from kernel-[12]" $A logs reader
wait_for "StatefulSet replica gets its own PVC data-journal-0" 20 has "^data-journal-0 +Bound" $A get pvc
wait_for "journal-0 counts its runs in its own volume" 60 has "journal-0 run [3-9]" $A logs journal-0
# journal-0 每跑完一轮就被重建，两轮之间 logs 可能是空的
jrun() { { $A logs journal-0 2>/dev/null || true; } | grep -oE 'run [0-9]+' | grep -oE '[0-9]+' | tail -1 || true; }
JRUN=""
for _ in $(seq 1 100); do JRUN=$(jrun); [[ -n "$JRUN" ]] && break; sleep 0.2; done
[[ -n "$JRUN" ]] || fail "could not read journal-0's run count"
has '"used":"[1-9]' $A get pv -o json && pass "PV status reports the bytes in use" || fail "pv used"

echo "== persistence: restart the control plane"
# 等改动落盘：最后一个改动（暂停 CronJob）出现在 state.json 或者追加写的 state.log 里，再多等一拍
wait_for "state changes written to disk" 20 bash -c "cat '$DATA/state.json' '$DATA/state.log' 2>/dev/null | grep -qa '\"suspend\":true'"
sleep 1.2
kill $AKD; wait $AKD 2>/dev/null || true
start_akd
wait_for "kernel nodes (serial and TCP) reconnect after restart" 60 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"
has '"MODEL":"real"' $A get configmap agent-settings && pass "configmap survived restart" || fail "configmap persisted"
has "echo: ping" $A logs caller && pass "pod output survived restart" || fail "pod persisted"
has 'bob-view' $A get clusterrolebindings -o json && pass "RBAC bindings survived restart" || fail "rbac persisted"
has '"suspend":true' $A get cronjob tick -o json && pass "suspended CronJob survived restart" || fail "cronjob persisted"
wait_for "journal-0 keeps counting from its volume after the restart (was run $JRUN)" 60 bash -c \
  "n=\$($A logs journal-0 | grep -oE 'run [0-9]+' | grep -oE '[0-9]+'); [[ -n \$n && \$n -gt $JRUN ]]"
$A delete statefulset journal >/dev/null
wait_for "deleting the StatefulSet keeps its PVC (retain policy)" 20 bash -c \
  "! $A get pods | grep -q journal- && $A get pvc | grep -qE '^data-journal-0 +Bound'"
$A delete pvc notes >/dev/null
wait_for "deleting a PVC deletes its dynamically provisioned PV" 20 bash -c "! $A get pv | grep -q default/notes"
[[ $(AK_TOKEN=$VIEW $A auth can-i delete pods) == no ]] && pass "RBAC still enforced after restart" || fail "rbac after restart"
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $SATOK" "http://$API/api/v1/namespaces/default/pods")
[[ "$code" == 200 ]] && pass "ServiceAccount token still valid after restart (signing key persisted)" || fail "sa token after restart: $code"
$A delete pod caller >/dev/null
$A apply -f examples/manifests/service.yaml >/dev/null
wait_for "new work runs after restart" 40 has '"phase":"Succeeded"' $A get pod caller

echo "== networking: virtio-net, DHCP, TCP link, http tool"
grep -q "dhcp: 10.0.2.15/24" target/smoke-nodes/kernel-1.log && grep -q "control plane on tcp 10.0.2.2:" target/smoke-nodes/kernel-1.log \
  && pass "kernel-1 got 10.0.2.15 by DHCP and talks to the control plane over TCP" || fail "net boot: $(tail -20 target/smoke-nodes/kernel-1.log)"
has '"type":"InternalIP","address":"10.0.2.15"' $A get node kernel-1 -o json && pass "Node status lists its InternalIP" || fail "node ip"
WWW=$ROOT/target/smoke-www
mkdir -p "$WWW" && echo "hello over virtio-net" > "$WWW/hello.txt"
(cd "$WWW" && exec python3 -m http.server 28099 --bind 127.0.0.1 >/dev/null 2>&1) &
PIDS+=($!)
sleep 0.5
$A apply -f examples/manifests/http-pod.yaml
wait_for "agent fetches a web page with the http tool" 60 has "hello over virtio-net" $A logs fetch
has '"hostIP":"10.0.2.15"' $A get pod fetch -o json && has '"podIP":"10.244\.' $A get pod fetch -o json && has '"nodeName":"kernel-1"' $A get pod fetch -o json \
  && pass "http pod was scheduled on the node with a network card (hostIP) and has a pod network IP (podIP)" || fail "fetch pod: $($A get pod fetch -o json)"
printf '"GET" "http://10.0.2.2:28099/missing" "" http emit' | $A run - --caps http --wait > target/smoke-http404.out 2>&1 || true
grep -q "HTTP 404" target/smoke-http404.out && pass "HTTP errors fail the task with the status code" || fail "http 404: $(cat target/smoke-http404.out)"

echo "== cluster DNS, ClusterIP, HTTPS egress"
$A apply -f examples/manifests/cluster-net.yaml
wait_for "agent reaches a Service by short name and FQDN (cluster DNS -> ClusterIP -> backend agent)" 90 \
  has "POST /greet: hi \(from kernel-2\) \| GET /status:  \(from kernel-2\)" $A logs greet-client
has '"service.http"' $A get events -o json && pass "the ClusterIP request shows up in the event stream" || fail "service.http event"
dig_out=$(python3 - <<'PY'
import socket, struct
q = struct.pack(">HHHHHH", 0x4242, 0x0100, 1, 0, 0, 0)
for l in "greeter.default.svc.cluster.local".split("."):
    q += bytes([len(l)]) + l.encode()
q += b"\0" + struct.pack(">HH", 1, 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2)
s.sendto(q, ("127.0.0.1", 27053)); r = s.recv(512)
print(".".join(str(b) for b in r[-4:]))
PY
)
CIP=$($A get svc greeter -o json | sed -nE 's/.*"clusterIP":"([0-9.]+)".*/\1/p' | sed -n 1p)
[[ -n "$CIP" && "$dig_out" == "$CIP" ]] && pass "cluster DNS answers greeter.default.svc.cluster.local with the ClusterIP ($CIP)" || fail "dns: got $dig_out, want $CIP"
printf '"GET" "http://no-such-svc/" "" http emit' | $A run - --caps http --wait > target/smoke-nxdomain.out 2>&1 || true
grep -q "no such host" target/smoke-nxdomain.out && pass "unknown service names fail with no such host" || fail "nxdomain: $(cat target/smoke-nxdomain.out)"
code=$(curl -s -o target/smoke-proxy.out -w '%{http_code}' -H "Authorization: Bearer $ADMIN" -X POST -d 'from outside' \
  "http://$API/api/v1/namespaces/default/services/greeter/proxy/ext")
[[ "$code" == 200 ]] && grep -q "POST /ext: from outside" target/smoke-proxy.out \
  && pass "services/greeter/proxy reaches the backend agent from outside the cluster" || fail "proxy $code: $(cat target/smoke-proxy.out)"
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $VIEW" "http://$API/api/v1/namespaces/default/services/greeter/proxy/ext")
[[ "$code" == 403 ]] && pass "the view role cannot use services/proxy (403)" || fail "view proxy returned $code"
mkdir -p "$ROOT/target/smoke-https" && echo "hello over tls" > "$ROOT/target/smoke-https/hello.txt"
python3 - "$ROOT/target/smoke-tls" "$ROOT/target/smoke-https" <<'PY' >/dev/null 2>&1 &
import http.server, ssl, sys, os, functools
os.chdir(sys.argv[2])
srv = http.server.HTTPServer(("127.0.0.1", 28443), http.server.SimpleHTTPRequestHandler)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(sys.argv[1] + "/server.crt", sys.argv[1] + "/server.key")
srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
srv.serve_forever()
PY
PIDS+=($!)
sleep 0.5
printf '"GET" "https://localhost:28443/hello.txt" "" http emit' | $A run - --caps http --wait > target/smoke-https.out 2>&1 || true
grep -q "hello over tls" target/smoke-https.out && pass "https:// goes out through the control plane with certificate checks" || fail "https: $(cat target/smoke-https.out)"
python3 - "$ROOT/target/smoke-tls" <<'PY' >/dev/null 2>&1 &
import http.server, ssl, sys
srv = http.server.HTTPServer(("127.0.0.1", 28444), http.server.SimpleHTTPRequestHandler)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
# 自签名、不是 --egress-ca 签的证书
import subprocess, tempfile
d = tempfile.mkdtemp()
subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1",
  "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost", "-keyout", d + "/k", "-out", d + "/c"], check=True, capture_output=True)
ctx.load_cert_chain(d + "/c", d + "/k")
srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
srv.serve_forever()
PY
PIDS+=($!)
sleep 1
printf '"GET" "https://localhost:28444/" "" http emit' | $A run - --caps http --wait > target/smoke-https-bad.out 2>&1 || true
grep -qiE "certificate|UnknownIssuer" target/smoke-https-bad.out && pass "an untrusted certificate is rejected" || fail "bad cert: $(cat target/smoke-https-bad.out)"

echo "== pod network, Endpoints, NetworkPolicy"
$A apply -f examples/manifests/pod-net.yaml
$A scale deployment counter --replicas 2
# 反亲和让两个 Pod 一个节点一个；每个 Pod 有自己的 IP（节点 /24 里分），两个内核节点在 10.244.0.0/16 的二层网络上
wait_for "serving pods on both kernel nodes show up as Endpoints on the pod network" 60 \
  bash -c "$A get endpoints | grep -E '^default +counter ' | grep -qE '10\.244\.[0-9.]+:8080,10\.244\.[0-9.]+:8080'"
$A get endpoints
has '"podCIDR":"10.244.' $A get node kernel-2 -o json && pass "kernel nodes report their pod network address (spec.podCIDR)" || fail "podCIDR"
has counter-clients $A get netpol && pass "kubectl-style get netpol lists the NetworkPolicy" || fail "get netpol"
$A apply -f examples/manifests/pod-net-clients.yaml
wait_for "an allowed client reaches the Service twice (counter keeps state between requests)" 60 \
  has "hit [0-9]+ on kernel-[12] from default/allowed-client \| hit [0-9]+ on kernel-[12] from default/allowed-client" $A logs allowed-client
wait_for "a client without role=client is denied by the NetworkPolicy" 30 has "denied by NetworkPolicy" $A logs blocked-client
has "direct over the pod network" $A events && pass "requests between kernel nodes go node to node over the pod network" || fail "no direct route: $($A events | grep service.route)"
# 这些请求跨过了“两台宿主机”：两边的交换机都经覆盖网络学到了对面节点的 MAC
grep -q "learned 52:54:00:a4:.* via peer 127.0.0.1:27121" target/smoke-podnet-b.log \
  && grep -q "\[akd\] learned 52:54:00:a4:.* via peer 127.0.0.1:27120" target/smoke-akd.log \
  && has '"ak.agent/podnet":"l2"' $A get node kernel-2 -o json \
  && pass "kernel-1 (host A switch in akd) and kernel-2 (host B, ak-podnet) talk over the VXLAN overlay" || fail "overlay: $(tail -5 target/smoke-podnet-b.log)"
podip_on() { for p in $($A get pods | awk '{for(i=1;i<=2;i++) if($i ~ /^counter-/) print $i}'); do $A get pod "$p" -o json | python3 -c 'import json,sys; j=json.load(sys.stdin); print(j["status"].get("podIP","")) if j["spec"].get("nodeName")==sys.argv[1] else None' "$1"; done | grep . | head -1 || true; }
IP2=$(podip_on kernel-2)
has '"podCIDR":"10\.244\.[0-9]+\.0/24"' $A get node kernel-2 -o json && [[ "$IP2" == 10.244.* ]] \
  && pass "the serving pod on kernel-2 has its own IP from the node's /24" || fail "pod ip: '$IP2' $($A get node kernel-2 -o json)"
# 密钥不对的宿主机 C 上的“节点”问 kernel-2 上 Pod 的 ARP：没人回答（B 认证不过，丢掉并计数）；
# 同样的 ARP 从宿主机 A（同一把密钥）问，kernel-2 经加密的覆盖网络回答
python3 scripts/podnet-probe.py arp --node 127.0.0.1:27130 --sw 127.0.0.1:27102 --target "$IP2" --expect no --timeout 4 \
  && sleep 2.5 && grep -qE "overlay stats.*dropped-auth=[1-9]" target/smoke-podnet-b.log \
  && grep -q "authentication failed" target/smoke-podnet-b.log \
  && pass "a host with a different key cannot reach pods: kernel-2 never sees its ARP, host B counts the auth failures" \
  || fail "wrong key host: $(tail -5 target/smoke-podnet-b.log)"
python3 scripts/podnet-probe.py arp --node 127.0.0.1:27131 --sw 127.0.0.1:27100 --target "$IP2" --expect yes --timeout 10 \
  && pass "the same ARP from host A (same key) is answered by kernel-2 across the encrypted overlay" || fail "arp from host A"
printf '"GET" "http://%s:8080/direct" "" http emit' "$IP2" | $A run - --caps http --node kernel-1 --wait > target/smoke-podip.out 2>&1 || true
grep -q "denied by NetworkPolicy" target/smoke-podip.out && pass "the receiving node enforces ingress rules on direct pod IP traffic" || fail "pod ip with policy: $(cat target/smoke-podip.out)"
# 同一个内核节点上两个服务型 Pod 用同一个端口：各有各的 IP，另一个节点按 Pod IP 分别连到它们
for n in 1 2; do printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: twin-%s}\nspec:\n  nodeName: kernel-1\n  containers: [{name: agent, ports: [{containerPort: 8090}]}]\n  program: |\n    "twin-%s" emit\n' $n $n | $A apply -f - >/dev/null; done
wait_for "two serving pods with the same port run on one kernel node" 60 bash -c "[[ \$($A get pods | grep -cE 'twin-[12] .*Running') -eq 2 ]]"
T1=$($A get pod twin-1 -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"].get("podIP",""))')
T2=$($A get pod twin-2 -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"].get("podIP",""))')
printf '"GET" "http://%s:8090/" "" http emit " " emit "GET" "http://%s:8090/" "" http emit' "$T1" "$T2" | $A run - --caps http --node kernel-2 --wait > target/smoke-twins.out 2>&1 || true
[[ "$T1" != "$T2" ]] && grep -q "twin-1 twin-2" target/smoke-twins.out \
  && pass "the other kernel reaches each same-port pod by its own IP over the L2 network" || fail "twins: $T1 $T2 $(cat target/smoke-twins.out)"
$A delete pod twin-1 >/dev/null 2>&1; $A delete pod twin-2 >/dev/null 2>&1 || true
# 覆盖网络是加密的：两边都说了；上面 kernel-1 按 Pod IP 连 kernel-2、kernel-2 连 kernel-1 上的 twin Pod 的请求都跨过了
# 两台“宿主机”，中继记下的字节里却没有这些 HTTP 请求和回答（明文时有 “HTTP/1.1”、路径和 Pod 的输出）
grep -q "encrypted and authenticated with ChaCha20-Poly1305" target/smoke-podnet-b.log \
  && grep -q "\[akd\] .*encrypted and authenticated with ChaCha20-Poly1305" target/smoke-akd.log \
  && python3 scripts/podnet-probe.py grep --capture target/smoke-podnet-wire.bin --needle "HTTP/1.1" --expect absent --min-bytes 2000 \
  && python3 scripts/podnet-probe.py grep --capture target/smoke-podnet-wire.bin --needle "/direct" --expect absent \
  && python3 scripts/podnet-probe.py grep --capture target/smoke-podnet-wire.bin --needle "twin-1" --expect absent \
  && pass "pod traffic between the hosts is encrypted: no HTTP request, path or pod output appears on the wire" || fail "overlay wire: $(python3 scripts/podnet-probe.py grep --capture target/smoke-podnet-wire.bin --needle HTTP/1.1 --expect absent)"
# 任意 TCP：kernel-1 上名字是 tcp-… 的端口收原始字节，kernel-2 上的 Agent 用 tcp 工具经 Service 名字和 Pod IP 连过去
cat <<'POD' | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: raw-echo, labels: {app: raw-echo}}
spec:
  nodeName: kernel-1
  containers: [{name: agent, ports: [{name: tcp-echo, containerPort: 7000}]}]
  program: |
    "raw:" "REQUEST" env@ cat " from " cat "REQUEST_SOURCE" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: raw-echo}
spec:
  type: NodePort
  selector: {app: raw-echo}
  ports: [{name: tcp, port: 7, targetPort: 7000, nodePort: 30070}]
POD
wait_for "a raw TCP pod serves on kernel-1" 60 bash -c "$A get pods | grep -qE 'raw-echo .*Running'"
RIP=$($A get pod raw-echo -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"].get("podIP",""))')
printf '"raw-echo:7" "svc" tcp emit " | " emit "%s:7000" "ip" tcp emit' "$RIP" | $A run - --caps tcp --node kernel-2 --wait > target/smoke-tcp.out 2>&1 || true
grep -q "raw:svc from default/.* | raw:ip from default/" target/smoke-tcp.out \
  && pass "an agent on kernel-2 reaches a raw TCP pod on kernel-1 by Service name and by pod IP" || fail "tcp: $(cat target/smoke-tcp.out)"
np_out=$(python3 -c '
import socket
s = socket.create_connection(("127.0.0.1", 30070), timeout=20)
s.sendall(b"from-host"); s.shutdown(socket.SHUT_WR)
out = b""
while True:
    b = s.recv(4096)
    if not b: break
    out += b
print(out.decode(), end="")' 2>&1 || true)
[[ "$np_out" == "raw:from-host from " ]] && pass "a host client reaches the kernel pod through NodePort 30070 (raw TCP via the node link)" || fail "nodeport: $np_out"
$A delete pod raw-echo >/dev/null 2>&1; $A delete service raw-echo >/dev/null 2>&1 || true
# 按行的交互式 TCP：kernel-1 上的 line-… 端口，kernel-2 的 Agent 按 Pod IP 一次发两行（节点的 Pod 网卡按行交给 Pod），
# 宿主机经 NodePort 在一条连接上一行一行地问
cat <<'POD' | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: line-echo, labels: {app: line-echo}}
spec:
  nodeName: kernel-1
  containers: [{name: agent, ports: [{name: line-echo, containerPort: 7100}]}]
  program: |
    "<" "REQUEST" env@ cat ">" cat emit
---
apiVersion: v1
kind: Service
metadata: {name: line-echo}
spec:
  type: NodePort
  selector: {app: line-echo}
  ports: [{port: 71, targetPort: 7100, nodePort: 30071}]
POD
wait_for "a line-protocol pod serves on kernel-1" 60 bash -c "$A get pods | grep -qE 'line-echo .*Running'"
LIP=$($A get pod line-echo -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"].get("podIP",""))')
printf '"%s:7100" "a\nb\n" tcp emit' "$LIP" | $A run - --caps tcp --node kernel-2 --wait > target/smoke-line.out 2>&1 || true
grep -q "^<a>$" target/smoke-line.out && grep -q "^<b>$" target/smoke-line.out \
  && pass "the kernel pod NIC hands a line-protocol pod one line at a time" || fail "line: $(cat target/smoke-line.out)"
line_out=$(python3 -c '
import socket
s = socket.create_connection(("127.0.0.1", 30071), timeout=20)
f = s.makefile("rwb"); got = []
for m in ("x", "y"):
    f.write((m + "\n").encode()); f.flush(); got.append(f.readline().decode().strip())
print("|".join(got), end="")' 2>&1 || true)
[[ "$line_out" == "<x>|<y>" ]] && pass "a host client talks line by line to the kernel pod through NodePort 30071" || fail "line nodeport: $line_out"
$A delete pod line-echo >/dev/null 2>&1; $A delete service line-echo >/dev/null 2>&1 || true
# UDP：kernel-1 上 protocol: UDP 的端口，kernel-2 的 Agent 用 udp 工具经 Service 名字发数据报（直连 Pod 网卡），
# 宿主机经 UDP 的 NodePort 发（控制面经节点链路转过去）
cat <<'POD' | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: udp-echo, labels: {app: udp-echo}}
spec:
  nodeName: kernel-1
  containers: [{name: agent, ports: [{containerPort: 5300, protocol: UDP}]}]
  program: |
    "pong:" "REQUEST" env@ cat " from " cat "REQUEST_SOURCE" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: udp-echo}
spec:
  type: NodePort
  selector: {app: udp-echo}
  ports: [{port: 53, targetPort: 5300, protocol: UDP, nodePort: 30053}]
POD
wait_for "a UDP pod serves on kernel-1" 60 bash -c "$A get pods | grep -qE 'udp-echo .*Running'"
printf '"udp-echo:53" "k2" udp emit' | $A run - --caps udp --node kernel-2 --wait > target/smoke-udp.out 2>&1 || true
grep -q "pong:k2 from default/" target/smoke-udp.out \
  && pass "an agent on kernel-2 sends a UDP datagram to a kernel-1 pod by Service name and gets one back" || fail "udp: $(cat target/smoke-udp.out)"
udp_out=$(python3 -c '
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(20)
s.sendto(b"host", ("127.0.0.1", 30053))
print(s.recvfrom(2048)[0].decode(), end="")' 2>&1 || true)
[[ "$udp_out" == "pong:host from " ]] && pass "a host datagram to UDP NodePort 30053 reaches the kernel pod" || fail "udp nodeport: $udp_out"
$A delete pod udp-echo >/dev/null 2>&1; $A delete service udp-echo >/dev/null 2>&1 || true
wait_for "the denial is reported back as an event and counted on the pod" 10 has "networkpolicy.deny" $A events
$A delete networkpolicy counter-clients
printf '"GET" "http://%s:8080/direct" "" http emit' "$IP2" | $A run - --caps http --node kernel-1 --wait > target/smoke-podip.out 2>&1 || true
grep -q "hit [0-9]* on kernel-2" target/smoke-podip.out && pass "kernel-1 reaches a pod on kernel-2 by pod IP (10.244.x.y)" || fail "pod ip: $(cat target/smoke-podip.out)"
code=$(curl -s -o target/smoke-proxy2.out -w '%{http_code}' -H "Authorization: Bearer $ADMIN" "http://$API/api/v1/namespaces/default/services/counter/proxy/")
[[ "$code" == 200 ]] && grep -q "hit [0-9]* on kernel" target/smoke-proxy2.out && pass "services/proxy reaches a serving pod" || fail "proxy counter $code: $(cat target/smoke-proxy2.out)"
$A delete deployment counter >/dev/null; $A delete service counter >/dev/null
wait_for "deleting the Deployment removes the serving pods' Endpoints" 30 bash -c "! $A get pods | grep -q '^default *counter-'"

echo "== node-local disk (virtio-blk): hostPath and local-path volumes"
grep -q "\[disk\] virtio-blk 64 MiB, akfs" target/smoke-nodes/kernel-1.log && pass "kernel-1 found its virtio-blk disk and mounted akfs" || fail "no disk: $(grep disk target/smoke-nodes/kernel-1.log)"
has '"ephemeral-storage":"[1-9][0-9]*Mi"' $A get node kernel-1 -o json && pass "kernel-1 reports ephemeral-storage capacity" || fail "node disk capacity"
has "local-path .*WaitForFirstConsumer" $A get storageclass && pass "the built-in local-path storage class binds on first use" || fail "sc: $($A get storageclass)"
$A apply -f examples/manifests/local-disk.yaml
wait_for "disk-writer writes to hostPath and a local-path volume on the node with a disk" 60 has "wrote on kernel-1: hello.txt" $A logs disk-writer
has "^notes +Bound" $A get pvc && pass "the local-path PVC was bound once its first pod was scheduled" || fail "pvc: $($A get pvc)"
has '"values":\["kernel-1"\]' $A get pv -o json && has '"local":\{"path":"/local-path/' $A get pv -o json \
  && pass "the provisioned PV is a local volume pinned to kernel-1 (nodeAffinity)" || fail "pv: $($A get pv -o json)"
has 'selected-node":"kernel-1"' $A get pvc notes -o json && pass "PVC carries the volume.kubernetes.io/selected-node annotation" || fail "selected-node"
# 重启 kernel-1（同一块磁盘），数据还在
pkill -f "append node=kernel-1 " || true
wait_for "kernel-1 goes away" 20 bash -c "! $A get nodes | grep -q 'kernel-1 *Ready'"
AK_DISK=$ROOT/target/smoke-nodes/kernel-1.disk AK_NET=1 AK_PODNET=127.0.0.1:27100 AK_NODE_TOKEN=$NODE_TOKEN AK_LOGDIR=$ROOT/target/smoke-nodes \
  ./scripts/run-node.sh kernel-1 $GW >/dev/null 2>&1 &
PIDS+=($!)
wait_for "kernel-1 boots again with the same disk" 60 bash -c "$A get nodes | grep -q 'kernel-1 *Ready'"
grep -q "akfs: [1-9][0-9]* file(s)" target/smoke-nodes/kernel-1.log && pass "akfs on the disk still has the files after the reboot" || fail "akfs after reboot: $(grep disk target/smoke-nodes/kernel-1.log)"
cat <<'POD' | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: disk-reader}
spec:
  volumes:
  - {name: data, hostPath: {path: /data}}
  - {name: notes, persistentVolumeClaim: {claimName: notes, readOnly: true}}
  volumeMounts:
  - {name: data, mountPath: /in}
  - {name: notes, mountPath: /notes}
  program: |
    "/in/hello.txt" file@ emit " | " emit "/notes/n1.txt" file@ emit
    "/notes/n2.txt" "x" file!
POD
wait_for "a pod on the rebooted node reads both volumes back" 60 has "hello from kernel-1 \| first note" $A logs disk-reader
has "read-only file system" $A logs disk-reader && pass "a readOnly local volume rejects writes" || fail "readOnly: $($A logs disk-reader)"
$A delete pod disk-writer >/dev/null; $A delete pod disk-reader >/dev/null; $A delete pvc notes >/dev/null
wait_for "deleting the PVC removes the PV and its files from the node's disk" 30 grep -q "removed 1 file(s) under /local-path/" target/smoke-nodes/kernel-1.log

echo "== scheduling constraints"
[[ $($A get nodes -l virt=svm,l2=pass | grep -c ' Ready') -ge 2 ]] \
  && pass "kernel nodes report AMD-V with a passing L2 guest self-test (labels virt=svm, l2=pass)" || fail "virt labels"
$A apply -f examples/manifests/vmx-pod.json
wait_for "requireVmx pod runs on a node with hardware virtualization" 40 has '"phase":"Succeeded"' $A get pod needs-vmx
$A apply -f examples/manifests/nested-pods.yaml
wait_for "nodeSelector virt=svm,l2=pass schedules onto an L2-verified node" 40 has '"phase":"Succeeded"' $A get pod needs-l2
has "L2-verified node: kernel-" $A logs needs-l2 && pass "pod ran on a kernel node" || fail "needs-l2 output"
$A apply -f examples/manifests/l2-pod.yaml
wait_for "runtimeClassName: l2 pod runs inside the L2 sandbox" 60 has '"phase":"Succeeded"' $A get pod sandboxed
has "in L2 on kernel-[12], answer 42" $A logs sandboxed && pass "L2 task's tool calls (kv, node) are served by the L1 agent" || fail "sandboxed output: $($A logs sandboxed)"
L2NODE=$($A get pod sandboxed -o json | grep -oE '"nodeName":"kernel-[12]"' | grep -oE 'kernel-[12]' | sed -n 1p)
grep -q "runtime=l2" "target/smoke-nodes/$L2NODE.log" && pass "node log shows the task started with runtime=l2" || fail "runtime=l2 log"
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ADMIN" -H 'Content-Type: application/json' \
  -X POST "http://$API/api/v1/namespaces/default/pods" -d '{"metadata":{"name":"bad-rt"},"spec":{"program":"1 .","runtimeClassName":"gvisor"}}')
# 和 Kubernetes 的 RuntimeClass 准入一样：没有这个 RuntimeClass 时 403（pod rejected: RuntimeClass ... not found）
[[ "$code" == 403 ]] && pass "unknown runtimeClassName is rejected ($code)" || fail "bad runtime returned $code"
sleep 1
has '"phase":"Pending"' $A get pod needs-intel && pass "nodeSelector virt=vmx stays Pending (no Intel nodes)" || fail "needs-intel pending"

echo "== live output and stdin (attach -i, logs -f) on a kernel node"
# kernel-2 走串口链路：Pod 的 stdin@ 等 attach 送来的输入，输出边跑边送上来
cat <<'POD' | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: repl}
spec:
  nodeName: kernel-2
  containers: [{name: agent, stdin: true}]
  program: |
    "waiting" emit cr begin stdin@ dup len 0 = if drop 1 else "got " swap cat emit 0 then until "bye" emit
POD
wait_for "the stdin pod runs on kernel-2" 60 bash -c "$A get pods | grep -qE 'repl .*Running'"
( timeout 120 curl -sN -H "Authorization: Bearer $ADMIN" "http://$API/api/v1/namespaces/default/pods/repl/log?follow=true" > target/smoke-logs-f.out 2>&1 & echo $! > target/smoke-logs-f.pid )
wait_for "logs -f shows the kernel pod's output while it waits for input" 20 grep -q waiting target/smoke-logs-f.out
out=$(python3 scripts/wsattach.py "$API" "$ADMIN" "/api/v1/namespaces/default/pods/repl/attach?stdin=true&stdout=true" alpha beta); rc=$?
[[ $rc == 0 && $out == *"got alpha"*"got beta"*bye* ]] \
  && pass "attach -i feeds the kernel pod's stdin@ line by line and gets each answer live" || fail "attach -i: rc=$rc $out"
wait_for "logs -f streams the answers and ends when the pod ends" 20 bash -c '! kill -0 $(cat target/smoke-logs-f.pid) 2>/dev/null && grep -q "got beta" target/smoke-logs-f.out && grep -q bye target/smoke-logs-f.out'
$A delete pod repl >/dev/null 2>&1 || true

echo "== terminal (exec -it POD -- sh) on a kernel node"
cat <<'POD' | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: tty-host}
spec:
  nodeName: kernel-2
  containers: [{name: agent, ports: [{containerPort: 8097}]}]
  program: '"up" emit'
POD
wait_for "the pod for the terminal runs on kernel-2" 60 bash -c "$A get pods | grep -qE 'tty-host .*Running'"
TTYURL="/api/v1/namespaces/default/pods/tty-host/exec?command=sh&stdin=true&stdout=true&tty=true"
rc=0; out=$(python3 scripts/wstty.py "$API" "$ADMIN" "$TTYURL" '#100x30' '~$ ' '>node emit\r' '~kernel-2' '~$ ' \
  '>tty@ emit\r' '~100x30' '~$ ' '>"raw" tty! key@ "[" swap cat "]" cat emit\r' '>z' '~[z]' '~$ ' \
  '>cat emitX\x7f\x1b[H"q" "r" \r' '~qr' '~$ ' '>exit 2\r') || rc=$?
[[ $rc == 2 ]] && pass "the terminal on a kernel node: shell prompt, commands run on kernel-2, terminal size, a raw single key, line editing, exit code" \
  || fail "kernel tty: rc=$rc $(printf '%q' "${out: -500}")"
# 同一个终端里的管道、export 的变量和作业控制：Ctrl-Z 经串口链路让 kernel-2 上的程序挂起（STOP），fg 接着跑（CONT）
rc=0; out=$(python3 scripts/wstty.py "$API" "$ADMIN" "$TTYURL" '~$ ' \
  '>node emit | "[" "STDIN" env@ cat "]" cat emit\r' '~[kernel-2]' '~$ ' \
  '>export K=val; "K" env@ "<" swap cat ">" cat emit | grep val && echo yes-ok\r' '~<val>' '~yes-ok' '~$ ' \
  '>"w" "ait" cat emit stdin@ "got " swap cat emit\r' '~wait' '>\x1a' '~Stopped' '~$ ' \
  '>fg\r' '~stdin@' '>back\r' '~got back' '~$ ' '>exit 4\r') || rc=$?
[[ $rc == 4 ]] && pass "the shell on a kernel node: a pipe into AgentScript's STDIN, export to env@, Ctrl-Z and fg of a program on kernel-2" \
  || fail "kernel shell jobs: rc=$rc $(printf '%q' "${out: -500}")"
$A delete pod tty-host >/dev/null 2>&1 || true

echo "== resources"
$A apply -f examples/manifests/resources.yaml
wait_for "limits.memory: the kernel node's VM kills a memory hog (OOMKilled)" 40 has '"reason":"OOMKilled"' $A get pod mem-hog -o json
has '"exitCode":137' $A get pod mem-hog -o json && pass "OOMKilled container exits with 137" || fail "exit code: $($A get pod mem-hog -o json)"
wait_for "limits.memory is enforced inside the L2 sandbox too" 60 has '"reason":"OOMKilled"' $A get pod mem-hog-l2 -o json
wait_for "limits.cpu caps the fuel (10m = 10000 instructions)" 40 has '"fuelUsed":1000[0-9],|out of fuel' $A get pod cpu-capped -o json
has '"reason":"Unschedulable: 0/2 nodes are available: 2 Insufficient memory"' $A get pod fits-nowhere -o json \
  && pass "a 64Gi memory request stays Pending: Insufficient memory" || fail "fits-nowhere: $($A get pod fits-nowhere -o json)"

echo
$A get pods
echo "smoke test passed"
