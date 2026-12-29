#!/usr/bin/env bash
# 内核给 Linux 程序（OCI 镜像容器）的进阶功能，在 QEMU 里的内核节点上跑（官方 kubectl 操作）：
#   写时复制的 fork（limits.memory 放不下两份缓冲区时 fork 照样成功、父子各写各的）、
#   MAP_SHARED 的匿名映射和 /dev/zero 映射在 fork 以后共用、MAP_SHARED 的文件映射在进程之间共享并且和 read/write 一致、
#   有线程的进程 fork 以后 pthread_join 照常返回；
#   vDSO（clock_gettime / gettimeofday / time / getcpu 不进内核，AT_SYSINFO_EHDR 指向 linux-vdso.so.1）；
#   作业控制的信号（SIGSTOP / SIGCONT / SIGTSTP、WUNTRACED / WCONTINUED、进程组的 kill）；inotify。
# 测试程序在 scripts/oci-progs/（mmtest.c、ktest.c），现场编译成静态 PIE，scripts/oci-registry.py 造镜像。
#
# 端口：仓库 14250，akd HTTPS 14243 / HTTP 14280，节点网关 14200，Pod 网络交换机 14260（节点那一头 14261）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for t in kubectl gcc qemu-system-x86_64 openssl curl; do
  command -v $t >/dev/null || { echo "SKIP: $t not installed"; exit 0; }
done
OUT=$ROOT/target/linux-kernel-test
REG=127.0.0.1:14250
API=127.0.0.1:14243
GW=127.0.0.1:14200
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
NPASS=0
pass() { printf '  PASS %s\n' "$1"; NPASS=$((NPASS + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -20 "$OUT/akd.log" 2>/dev/null || true
  echo "--- node log"; tail -40 "$OUT/lk-node.log" 2>/dev/null || true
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

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$OUT"
mkdir -p "$OUT/bin"
CW="-O2 -Wno-unused-result"
gcc $CW -pthread -static-pie -o "$OUT/bin/mmtest" scripts/oci-progs/mmtest.c
gcc $CW -pthread -static-pie -o "$OUT/bin/ktest" scripts/oci-progs/ktest.c
gcc $CW -pthread -o "$OUT/bin/ktest-dyn" scripts/oci-progs/ktest.c
PRE=$(cat /etc/ld.so.preload 2>/dev/null || true)
DYNLIBS=$(for l in $(ldd "$OUT/bin/ktest-dyn" 2>/dev/null | awk '/=>/ {print $3; next} $1 ~ /^\// {print $1}'); do
  [[ -n $PRE ]] && grep -qxF "$l" <<<"$PRE" && continue
  [[ -f $l ]] && echo "$l"
done | sort -u | tr '\n' ' ')

echo "== image and registry"
python3 - "$OUT" "$DYNLIBS" <<'PY'
import json, os, sys
out, libs = sys.argv[1], sys.argv[2].split()
dirs = set()
for l in libs:
    d = os.path.dirname(l).lstrip("/")
    while d and d not in dirs:
        dirs.add(d)
        d = os.path.dirname(d)
ents = [["dir", "bin"], ["dir", "tmp", "1777"]] + [["dir", d] for d in sorted(dirs)] + \
    [["file", "bin/" + b, {"src": f"{out}/bin/{b}"}, "755"] for b in ["mmtest", "ktest", "ktest-dyn"]] + \
    [["file", l.lstrip("/"), {"src": os.path.realpath(l)}, "755"] for l in libs]
images = [{"repo": "lk/progs", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]}, "layers": [{"entries": ents}]}]
json.dump({"users": {}, "images": images}, open(f"{out}/registry.json", "w"), indent=1)
PY
python3 scripts/oci-registry.py --port 14250 --spec "$OUT/registry.json" --digests "$OUT/digests.txt" 2>"$OUT/registry.log" &
PIDS+=($!)
for _ in $(seq 1 50); do curl -s --noproxy '*' -o /dev/null "http://$REG/v2/" && break; sleep 0.1; done

echo "== akd + a kernel node (QEMU, 2 CPUs)"
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" >"$OUT/tokens.csv"
scripts/gen-cert.sh "$OUT/tls" 127.0.0.1 >/dev/null
./target/release/akd --api 127.0.0.1:14280 --nodes $GW --token-file "$OUT/tokens.csv" \
  --https $API --tls-cert "$OUT/tls/server.crt" --tls-key "$OUT/tls/server.key" \
  --image-cache "$OUT/image-cache" --pod-net 127.0.0.1:14260 2>"$OUT/akd.log" &
PIDS+=($!)
sleep 0.5
AK_NET=1 AK_DISK=$OUT/node.img AK_MEM=768M AK_CPUS=2 AK_SLOTS=4 AK_PODNET=127.0.0.1:14260 AK_PODNET_PORT=14261 \
  AK_LOGDIR=$OUT AK_NODE_TOKEN= ./scripts/run-node.sh lk-node $GW >/dev/null 2>&1 &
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
wait_for "the kernel node is Ready" 120 bash -c "[[ \$(kubectl get nodes 2>/dev/null | grep -c ' Ready') -eq 1 ]]"

apply() { printf '%s\n' "$1" | kubectl apply -f - >/dev/null; }
IMG=$REG/lk/progs:1.0
run() { # run <名字> <命令 JSON 数组> [容器级 yaml（缩进 4）] [Pod 级 yaml（缩进 2）]
  apply "apiVersion: v1
kind: Pod
metadata: {name: $1}
spec:
  restartPolicy: Never
${4:-}
  containers:
  - name: app
    image: $IMG
    command: $2
${3:-}"
}
ok_run() { # ok_run <名字> <命令> <期待的日志行（正则）> <说明> [容器 yaml] [Pod yaml]
  run "$1" "$2" "${5:-}" "${6:-}"
  for _ in $(seq 1 900); do finished "$1" && break; sleep 0.2; done
  local L; L=$(kubectl logs "$1" 2>&1 || true)
  phase_is "$1" Succeeded && grep -qE -- "$3" <<<"$L" && pass "$4" || fail "$4: phase $(jp "$1" '{.status.phase}'): $L"
}

# LK_ONLY=名字 只跑那一节（调试用）
section() { echo "== $2"; [[ -z ${LK_ONLY:-} || ",${LK_ONLY}," == *",$1,"* ]]; }

if section cow "copy-on-write fork"; then
ok_run cow '[mmtest, cow, "40"]' "^cow: fork with 40 MiB ok" \
  "fork of a process with a 40 MiB buffer succeeds under limits.memory 64Mi (copy-on-write), the child's writes stay private" \
  "    resources: {limits: {memory: 64Mi}}"
grep -E "\[proc\] pid 1 of .*lk/progs.* exited with code 0" "$OUT/lk-node.log" >/dev/null && pass "the node log shows the Pod's exit" || fail "node log"
ok_run thrfork '[mmtest, thrfork]' "^thrfork: " "a thread that exits after its process forked is joined (clear_tid on a copy-on-write page)"
ok_run forkloop '[mmtest, forkloop, "30"]' "^forkloop: 30 forks" "30 forks of an 8 MiB process in a row"
echo "    $(kubectl logs forkloop | tail -1)"
fi

if section shm "shared mappings"; then
ok_run shm '[mmtest, shared]' "^shared: " "MAP_SHARED|MAP_ANONYMOUS and /dev/zero mappings stay shared after fork (both directions), MAP_PRIVATE does not"
ok_run fmap '[mmtest, file, /tmp/mapped]' "^file: " "MAP_SHARED file mappings in the container filesystem: shared between processes, coherent with read/write, msync"
ok_run fmapvol '[mmtest, file, /data/mapped]' "^file: " "MAP_SHARED file mappings on a hostPath volume on the node's disk" \
  "    volumeMounts: [{name: d, mountPath: /data}]" "  volumes: [{name: d, hostPath: {path: /lk-test, type: DirectoryOrCreate}}]"

fi

if section vdso "vDSO"; then
for v in ktest ktest-dyn; do
  L0=$(wc -l <"$OUT/lk-node.log")
  ok_run $v-vdso "[$v, vdso, \"3000\"]" "^vdso: 3000 x" "$v: AT_SYSINFO_EHDR / [vdso], clock_gettime / gettimeofday / time agree with the syscall and never go backwards, getcpu" \
    "    env: [{name: AK_STRACE, value: \"1\"}]"
  n=$(tail -n +"$L0" "$OUT/lk-node.log" | grep -cE "\[strace\] [0-9]+ 228\(" || true)
  [[ $n == 1 ]] && pass "$v: 3000 clock_gettime / gettimeofday / time calls made 0 system calls (only the test's one explicit SYS_clock_gettime)" \
    || fail "$v: $n clock_gettime system calls"
done
grep -q "\[vdso\] linux-vdso.so.1" "$OUT/lk-node.log" && pass "the kernel built the vDSO at boot" || fail "vdso boot line"
fi

if section jobctl "job control"; then
ok_run jobctl '[ktest, jobctl]' "^jobctl: " "SIGSTOP / SIGCONT / SIGTSTP, WUNTRACED / WCONTINUED, CLD_STOPPED / CLD_CONTINUED, kill(-pgid)"
fi

if section inotify "inotify"; then
ok_run inotify '[ktest, inotify, /tmp/watched]' "^inotify: " "inotify in the container filesystem: create / modify / close_write / moves with a cookie / attrib / delete / delete_self / rm_watch"
ok_run inotifyvol '[ktest, inotify, /data/watched]' "^inotify: " "inotify on a hostPath volume on the node's disk" \
  "    volumeMounts: [{name: d, mountPath: /data}]" "  volumes: [{name: d, hostPath: {path: /lk-inotify, type: DirectoryOrCreate}}]"
fi

if section fsops "file system: links, rename, socket files"; then
ok_run fsops '[ktest, fsops, /tmp/fs]' "^fsops: " "the container file system: hard links, symlinks, rename, AF_UNIX socket files"
ok_run fsopsvol '[ktest, fsops, /data/fs, /tmp]' "^fsops: " \
  "akfs v2 on the node's disk (hostPath): hard links, symlinks (followed by path lookup), atomic rename, socket files, EXDEV to the container file system" \
  "    volumeMounts: [{name: d, mountPath: /data}]" "  volumes: [{name: d, hostPath: {path: /lk-fsops, type: DirectoryOrCreate}}]"
fi

if section cpu "CPU shares by time (requests.cpu weights, limits.cpu bandwidth)"; then
# 两个 Pod 同一时刻开始，各两个线程空转 8 秒（节点 2 个 CPU）：按 requests.cpu 750m : 250m 分 CPU 时间
for w in heavy:750m light:250m; do
  run "cpu-${w%%:*}" '[ktest, spin, "10", "8", "2"]' "    resources: {requests: {cpu: ${w#*:}}}"
done
for _ in $(seq 1 600); do finished cpu-heavy && finished cpu-light && break; sleep 0.2; done
H=$(kubectl logs cpu-heavy | sed -n 's/.* used \([0-9]*\) ms cpu/\1/p'); L=$(kubectl logs cpu-light | sed -n 's/.* used \([0-9]*\) ms cpu/\1/p')
echo "    heavy (750m) $H ms, light (250m) $L ms of CPU in the same 8 s"
[[ -n $H && -n $L && $L -gt 0 ]] && python3 -c "import sys; r=$H/$L; sys.exit(0 if 2.0 <= r <= 5.0 else 1)" \
  && pass "CPU time is shared by requests.cpu weight at the same priority: $H ms vs $L ms (ratio $(python3 -c "print(round($H/$L, 2))"), weights 768:256)" \
  || fail "CPU shares: heavy $H ms, light $L ms"
grep -qE "exited with code 0 .*cpu weight 768\)" "$OUT/lk-node.log" && grep -qE "exited with code 0 .*cpu weight 256\)" "$OUT/lk-node.log" \
  && pass "the node log shows each Pod's CPU weight" || fail "weights in the node log"
# limits.cpu 300m：两个线程空转 5 秒，只能拿到大约 300m × 5 s = 1500 ms
ok_run cpu-limit '[ktest, spin, "0", "5", "2"]' "^spin: " "a Pod with limits.cpu 300m runs" "    resources: {requests: {cpu: 300m}, limits: {cpu: 300m}}"
C=$(kubectl logs cpu-limit | sed -n 's/.* used \([0-9]*\) ms cpu/\1/p')
[[ -n $C && $C -ge 900 && $C -le 2400 ]] && pass "limits.cpu 300m caps two spinning threads to $C ms of CPU in 5 s (CFS-style quota per 100 ms period)" \
  || fail "limits.cpu: $C ms"
grep -qE "cpu weight 307, quota 30 ms per 100 ms, throttled [1-9][0-9]* times" "$OUT/lk-node.log" && pass "the node log shows the quota and how often the Pod was throttled" \
  || fail "throttle log: $(grep 'quota' "$OUT/lk-node.log" | tail -2)"
fi

if section egress "egress to networks outside the cluster (NAT through the node uplink)"; then
# 宿主机上的回显服务（QEMU user 网络里是 10.0.2.2）：TCP 14290、14292，UDP 14291
python3 - 14290 14291 14292 <<'PY' 2>"$OUT/echo.log" &
import socket, sys, threading
def tcp(port):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port)); s.listen(8)
    while True:
        c, a = s.accept()
        d = c.recv(4096)
        c.sendall(b"echo:" + d.strip() + b" from " + str(a[0]).encode() + b"\n"); c.close()
def udp(port):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1", port))
    while True:
        d, a = s.recvfrom(4096); s.sendto(b"echo:" + d.strip() + b"\n", a)
for p in (int(sys.argv[1]), int(sys.argv[3])):
    threading.Thread(target=tcp, args=(p,), daemon=True).start()
udp(int(sys.argv[2]))
PY
PIDS+=($!)
sleep 0.5
ok_run egr-tcp '[ktest, tcp, 10.0.2.2, "14290"]' '^tcp 10.0.2.2:14290: answer "echo:hello from a pod from 127.0.0.1" \(local address 10\.244\.' \
  "a container connects over TCP to a host outside the cluster (source NAT through the node's uplink; the program sees its Pod IP)"
grep -qE "\[nat\]  pod 10\.244\.[0-9.]+:[0-9]+ -> 10\.0\.2\.2:14290 tcp via 10\.0\.2\.15:3[0-9]{4}" "$OUT/lk-node.log" \
  && pass "the node log shows the NAT mapping (pod address -> node uplink address)" || fail "nat log: $(grep '\[nat\]' "$OUT/lk-node.log" | tail -3)"
ok_run egr-udp '[ktest, udp, 10.0.2.2, "14291"]' '^udp 10.0.2.2:14291: answer "echo:hello from a pod"' "UDP to an outside address and back"
# NetworkPolicy 的出站规则：只放 10.0.2.2/32 的 TCP 14290
apply "apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: egress-limited}
spec:
  podSelector: {matchLabels: {app: egr}}
  policyTypes: [Egress]
  egress:
  - to: [{ipBlock: {cidr: 10.0.2.2/32}}]
    ports: [{protocol: TCP, port: 14290}]"
pol() { # pol <名字> <命令>：带 app=egr 标签的 Pod
  apply "apiVersion: v1
kind: Pod
metadata: {name: $1, labels: {app: egr}}
spec:
  restartPolicy: Never
  containers:
  - name: app
    image: $IMG
    command: $2"
  for _ in $(seq 1 600); do finished "$1" && break; sleep 0.2; done
}
pol egp-ok '[ktest, tcp, 10.0.2.2, "14290"]'
has '^tcp 10.0.2.2:14290: answer' kubectl logs egp-ok && pass "NetworkPolicy egress: the allowed ipBlock and port still work" || fail "egp-ok: $(kubectl logs egp-ok)"
pol egp-port '[ktest, tcp, 10.0.2.2, "14292"]'
has '^tcp 10.0.2.2:14292: connect error 111' kubectl logs egp-port && pass "NetworkPolicy egress: another port on the same host is refused at once (ECONNREFUSED from a TCP reset)" \
  || fail "egp-port: $(kubectl logs egp-port)"
pol egp-udp '[ktest, udp, 10.0.2.2, "14291"]'
has '^udp 10.0.2.2:14291: no answer' kubectl logs egp-udp && pass "NetworkPolicy egress: UDP not in the policy is dropped" || fail "egp-udp: $(kubectl logs egp-udp)"
grep -q "denied by NetworkPolicy egress" "$OUT/lk-node.log" && pass "the node log shows the denied flows" || fail "denied log"
ok_run egr-other '[ktest, tcp, 10.0.2.2, "14292"]' '^tcp 10.0.2.2:14292: answer' "Pods the policy does not select are not restricted"
kubectl delete networkpolicy egress-limited >/dev/null
fi

echo "linux-kernel-test: $NPASS checks passed"
