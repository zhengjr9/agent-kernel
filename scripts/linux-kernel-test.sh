#!/usr/bin/env bash
# 内核给 Linux 程序（OCI 镜像容器）的进阶功能，在 QEMU 里的内核节点上跑（官方 kubectl 操作）：
#   写时复制的 fork（limits.memory 放不下两份缓冲区时 fork 照样成功、父子各写各的）、
#   MAP_SHARED 的匿名映射和 /dev/zero 映射在 fork 以后共用、MAP_SHARED 的文件映射在进程之间共享并且和 read/write 一致、
#   有线程的进程 fork 以后 pthread_join 照常返回；
#   vDSO（clock_gettime / gettimeofday / time / getcpu 不进内核，AT_SYSINFO_EHDR 指向 linux-vdso.so.1）；
#   作业控制的信号（SIGSTOP / SIGCONT / SIGTSTP、WUNTRACED / WCONTINUED、进程组的 kill）；inotify；
#   多容器 Pod（init 容器、sidecar、几个容器共用网络命名空间和卷，按容器的状态、日志、重启、--previous）；
#   没有上联网卡的节点（串口链路）上的集群外 TCP 连接经控制面转出去。
# 测试程序在 scripts/oci-progs/（mmtest.c、ktest.c），现场编译成静态 PIE，scripts/oci-registry.py 造镜像。
#
# 端口：仓库 14250，akd HTTPS 14243 / HTTP 14280，节点网关 14200，Pod 网络交换机 14260（节点那一头 14261、
# 串口节点 14262），集群外的服务 14290–14295。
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
gcc $CW -static-pie -o "$OUT/bin/ocibox" scripts/oci-progs/ocibox.c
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
    [["file", "bin/" + b, {"src": f"{out}/bin/{b}"}, "755"] for b in ["mmtest", "ktest", "ktest-dyn", "ocibox"]] + \
    [["file", l.lstrip("/"), {"src": os.path.realpath(l)}, "755"] for l in libs] + \
    [["symlink", "bin/" + t, "ocibox"] for t in ["sh", "cat", "echo", "write", "sleep", "exit", "true", "false"]]
images = [{"repo": "lk/progs", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]}, "layers": [{"entries": ents}]},
          # 多容器 Pod 的另一个镜像：同样的程序加一个标记文件（根文件系统的摘要不同）
          {"repo": "lk/side", "tags": ["1.0"], "config": {"Env": ["PATH=/bin", "SIDE_IMAGE=1"]},
           "layers": [{"entries": ents + [["file", "side-marker", {"text": "side image\n"}, "644"]]}]},
          # 串口链路的节点用的小镜像（只有静态的 ktest）
          {"repo": "lk/tiny", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]},
           "layers": [{"entries": [["dir", "bin"], ["file", "bin/ktest", {"src": f"{out}/bin/ktest"}, "755"]]}]}]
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
ok_run pshared '[mmtest, pshared, /tmp/pshared]' "^pshared: ok" \
  "process-shared mutex, condition variable and semaphore (futex keyed by the shared page) in MAP_SHARED anonymous and file mappings"
echo "    $(kubectl logs pshared | head -2 | tr '\n' ' ')"
ok_run sigbus '[mmtest, sigbus, /tmp/sigbus]' "^sigbus: ok" \
  "a shared file mapping past the end of the file: SIGBUS (BUS_ADRERR, si_addr) on access, EFAULT in read(), accessible after ftruncate"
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

if section fsgsbase "FSGSBASE"; then
for v in ktest ktest-dyn; do
  ok_run $v-fsgs "[$v, fsgsbase]" "^fsgsbase: (ok|not available)" \
    "$v: user-mode wrgsbase survives system calls, preemption, threads and fork; ARCH_GET_GS / ARCH_GET_FS agree with rdgsbase / rdfsbase"
done
if grep -q "FSGSBASE on" "$OUT/lk-node.log"; then
  has '^fsgsbase: ok' kubectl logs ktest-fsgs && pass "the CPU has FSGSBASE: the kernel turned it on and reports HWCAP2_FSGSBASE" || fail "fsgsbase not used"
else
  echo "  SKIP: this CPU has no FSGSBASE"
fi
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
grep -qE "exited with code 0 .*cpu weight 768[,)]" "$OUT/lk-node.log" && grep -qE "exited with code 0 .*cpu weight 256[,)]" "$OUT/lk-node.log" \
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

if section pods "multi-container pods: init containers, sidecars, several containers"; then
SIDE=$REG/lk/side:1.0
waitdone() { for _ in $(seq 1 ${2:-900}); do finished "$1" && break; sleep 0.2; done; }
clog() { kubectl logs "$1" -c "$2" 2>&1 || true; }
# init 容器按顺序写进 emptyDir（控制面的卷）和 hostPath（节点磁盘），主容器（两个镜像、挂载点不一样）读到
apply "apiVersion: v1
kind: Pod
metadata: {name: mc-init}
spec:
  restartPolicy: Never
  volumes:
  - {name: w, emptyDir: {}}
  - {name: h, hostPath: {path: /lk-mc, type: DirectoryOrCreate}}
  initContainers:
  - name: init1
    image: $IMG
    command: [ocibox, sh, -c, 'write /work/a.txt from-init1; echo init1 done']
    volumeMounts: [{name: w, mountPath: /work}]
  - name: init2
    image: $SIDE
    command: [ocibox, sh, -c, 'cat /work/a.txt; write /h2/b.txt from-init2; cat /side-marker']
    volumeMounts: [{name: w, mountPath: /work}, {name: h, mountPath: /h2}]
  containers:
  - name: app
    image: $IMG
    command: [ocibox, sh, -c, 'cat /work/a.txt; cat /data/b.txt; echo app ok']
    volumeMounts: [{name: w, mountPath: /work}, {name: h, mountPath: /data}]
  - name: helper
    image: $SIDE
    command: [ocibox, sh, -c, 'cat /w2/a.txt; cat /side-marker; echo SIDE_IMAGE=\$SIDE_IMAGE; echo helper ok']
    volumeMounts: [{name: w, mountPath: /w2}]"
waitdone mc-init
phase_is mc-init Succeeded && pass "a pod with two init containers and two containers (two images) succeeds" \
  || fail "mc-init: phase $(jp mc-init '{.status.phase}') $(jp mc-init '{.status}')"
has '^init1 done' clog mc-init init1 && pass "kubectl logs -c init1: the first init container's own output" || fail "init1 log: $(clog mc-init init1)"
L=$(clog mc-init init2)
grep -q '^from-init1' <<<"$L" && grep -q '^side image' <<<"$L" \
  && pass "the second init container runs after the first (reads its file from the emptyDir) in its own image" || fail "init2 log: $L"
L=$(clog mc-init app)
grep -q '^from-init1' <<<"$L" && grep -q '^from-init2' <<<"$L" && grep -q '^app ok' <<<"$L" \
  && pass "the main container reads both init containers' files (emptyDir on the control plane, hostPath on the node's disk)" || fail "app log: $L"
L=$(clog mc-init helper)
grep -q '^from-init1' <<<"$L" && grep -q '^SIDE_IMAGE=1' <<<"$L" && grep -q '^helper ok' <<<"$L" \
  && pass "the second container: its own image, image env and its own mount point (/w2) for the same emptyDir" || fail "helper log: $L"
[[ $(kubectl logs mc-init 2>/dev/null | tail -1) == "app ok" ]] && pass "kubectl logs without -c shows the default (first) container" || fail "default container log"
[[ $(jp mc-init '{.status.initContainerStatuses[*].name}') == "init1 init2" \
   && $(jp mc-init '{.status.initContainerStatuses[*].state.terminated.reason}') == "Completed Completed" \
   && $(jp mc-init '{.status.containerStatuses[*].name}') == "app helper" \
   && $(jp mc-init '{.status.containerStatuses[*].state.terminated.exitCode}') == "0 0" ]] \
  && pass "initContainerStatuses and containerStatuses: every container Completed with exit code 0" \
  || fail "statuses: $(jp mc-init '{.status.initContainerStatuses}') $(jp mc-init '{.status.containerStatuses}')"
SIDE_ID=$(jp mc-init '{.status.containerStatuses[1].imageID}')
grep -q "lk/side@sha256:$(grep 'lk/side:1.0' "$OUT/digests.txt" | awk '{print $2}' | sed 's/^sha256://')" <<<"$SIDE_ID" \
  && pass "the second container's imageID is its own image ($SIDE_ID)" || fail "imageID: $SIDE_ID / $(cat "$OUT/digests.txt")"
[[ $(kubectl get pod mc-init -o jsonpath='{.spec.initContainers[*].name} {.spec.containers[*].name}') == "init1 init2 app helper" ]] \
  && pass "the pod spec keeps all containers and init containers" || fail "spec: $(kubectl get pod mc-init -o jsonpath='{.spec}')"
has 'is not valid for pod mc-init' kubectl logs mc-init -c nosuch && pass "kubectl logs -c with an unknown container name is refused" || fail "bad container"
grep -qE "\[pod\] 4 containers: init1 \(init\), init2 \(init\), app \(main\), helper \(main\)" "$OUT/lk-node.log" \
  && pass "the node log shows the pod's containers in order" || fail "pod log line"

# sidecar（restartPolicy: Always 的 init 容器）：先起来、一直跑；主容器经回环 TCP 和抽象 AF_UNIX 名字连它
# （同一个网络命名空间）；主容器都结束以后 sidecar 收到 SIGTERM，Pod 成功
apply "apiVersion: v1
kind: Pod
metadata: {name: mc-side}
spec:
  restartPolicy: Never
  terminationGracePeriodSeconds: 5
  initContainers:
  - name: proxy
    image: $SIDE
    restartPolicy: Always
    command: [ktest, serve, '9000', mc-sock]
  containers:
  - name: app
    image: $IMG
    command: [ocibox, sh, -c, 'sleep 1; ktest tcp 127.0.0.1 9000']
  - name: unix
    image: $IMG
    command: [ocibox, sh, -c, 'sleep 1; ktest uconn mc-sock']"
waitdone mc-side
phase_is mc-side Succeeded && pass "a pod with a sidecar init container succeeds once its containers finish" \
  || fail "mc-side: $(jp mc-side '{.status.phase}') $(jp mc-side '{.status}')"
has '^tcp 127.0.0.1:9000: answer "side:hello from a pod"' clog mc-side app \
  && pass "a container reaches the sidecar over 127.0.0.1 (the pod's containers share the network namespace)" || fail "app: $(clog mc-side app)"
has '^uconn @mc-sock: answer "side:hello over a unix socket" \(my pid 3\)' clog mc-side unix \
  && pass "and over an abstract AF_UNIX name; each container has its own pid namespace (pid 1 is the shell, sleep was pid 2, ktest is pid 3)" || fail "unix: $(clog mc-side unix)"
L=$(clog mc-side proxy)
grep -q '^serve: listening on 9000 and @mc-sock (pid 1)' <<<"$L" && grep -q '^serve: SIGTERM' <<<"$L" \
  && pass "the sidecar ran as pid 1 of its container and got SIGTERM after the main containers finished" || fail "proxy: $L"
[[ $(jp mc-side '{.status.initContainerStatuses[0].restartPolicy}') == Always \
   && $(jp mc-side '{.status.initContainerStatuses[0].state.terminated.exitCode}') == 0 ]] \
  && pass "the sidecar's status: restartPolicy Always, terminated with exit code 0" || fail "sidecar status: $(jp mc-side '{.status.initContainerStatuses}')"

# 按容器重启（节点上做）：OnFailure，第一次退出 3，等 10 秒重启后成功；另一个容器不受影响
apply "apiVersion: v1
kind: Pod
metadata: {name: mc-restart}
spec:
  restartPolicy: OnFailure
  volumes: [{name: w, emptyDir: {}}]
  containers:
  - name: app
    image: $IMG
    command: [ocibox, sh, -c, 'cat /w/m && exit 0; write /w/m x; echo first run; exit 3']
    volumeMounts: [{name: w, mountPath: /w}]
  - name: steady
    image: $IMG
    command: [ocibox, sh, -c, 'sleep 14; echo steady done']"
wait_for "while it backs off, the failed container is waiting in CrashLoopBackOff with lastState exit code 3" 30 \
  bash -c "[[ \$(kubectl get pod mc-restart -o jsonpath='{.status.containerStatuses[0].state.waiting.reason} {.status.containerStatuses[0].lastState.terminated.exitCode} {.status.containerStatuses[1].state.running.startedAt}') == CrashLoopBackOff\ 3\ 20* ]]"
waitdone mc-restart 600
phase_is mc-restart Succeeded && [[ $(jp mc-restart '{.status.containerStatuses[0].restartCount}') == 1 \
   && $(jp mc-restart '{.status.containerStatuses[1].restartCount}') == 0 ]] \
  && pass "the container restarted once on the node (restartCount 1) and the pod succeeded; the other container did not restart" \
  || fail "mc-restart: $(jp mc-restart '{.status.phase}') $(jp mc-restart '{.status.containerStatuses}')"
has '^first run' kubectl logs mc-restart -c app --previous && ! has 'first run' clog mc-restart app \
  && pass "kubectl logs --previous shows the run before the restart, kubectl logs the current one" \
  || fail "previous: $(kubectl logs mc-restart -c app --previous 2>&1)"

# init 容器失败、restartPolicy Never：Pod 失败，主容器没起
apply "apiVersion: v1
kind: Pod
metadata: {name: mc-initfail}
spec:
  restartPolicy: Never
  initContainers:
  - {name: bad, image: $IMG, command: [ocibox, exit, '4']}
  containers:
  - {name: app, image: $IMG, command: [ocibox, echo, never]}"
waitdone mc-initfail
phase_is mc-initfail Failed && [[ $(jp mc-initfail '{.status.initContainerStatuses[0].state.terminated.exitCode}') == 4 \
   && $(jp mc-initfail '{.status.containerStatuses[0].state.waiting.reason}') == PodInitializing ]] \
  && pass "a failed init container fails the pod (restartPolicy Never); the main container never starts" \
  || fail "mc-initfail: $(jp mc-initfail '{.status}')"
[[ $(kubectl get pod mc-initfail -o jsonpath='{.status.conditions[?(@.type=="Initialized")].status}') == False ]] \
  && pass "the pod's Initialized condition is False" || fail "Initialized condition"

# restartPolicy Always（默认）：两个一直跑的容器都 Ready；删 Pod 时每个容器收到 SIGTERM，很快结束
apply "apiVersion: v1
kind: Pod
metadata: {name: mc-always}
spec:
  terminationGracePeriodSeconds: 5
  containers:
  - {name: web, image: $IMG, command: [ktest, serve, '9100', mc-a]}
  - {name: web2, image: $SIDE, command: [ktest, serve, '9101', mc-b]}"
wait_for "a pod with two long-running containers (restartPolicy Always) is Ready with both containers running" 120 \
  bash -c "[[ \$(kubectl get pod mc-always -o jsonpath='{.status.conditions[?(@.type==\"Ready\")].status} {.status.containerStatuses[*].ready}') == 'True true true' ]]"
kubectl logs -f mc-always -c web2 >"$OUT/mc-follow.log" 2>&1 &
FOLLOW=$!
PIDS+=($FOLLOW)
wait_for "kubectl logs -f -c web2 follows the second container" 30 grep -q '^serve: listening on 9101 and @mc-b' "$OUT/mc-follow.log"
L0=$(wc -l <"$OUT/lk-node.log")
kubectl delete pod mc-always --wait=false >/dev/null
wait_for "deleting it stops both containers within the grace period: each exits 0 from its SIGTERM handler, neither restarts" 30 \
  bash -c "[[ \$(tail -n +$L0 '$OUT/lk-node.log' | tr -d '\r' | grep -cE '\[pod\] container web2? \(main\) exited with code 0\$') == 2 ]] && tail -n +$L0 '$OUT/lk-node.log' | grep -q 'the pod.s containers finished: exit code 0'"
wait_for "the deleted pod is gone" 30 bash -c "! kubectl get pod mc-always >/dev/null 2>&1"
wait_for "kubectl logs -f -c ends when the pod is gone" 30 bash -c "! kill -0 $FOLLOW 2>/dev/null"

# 单容器的 Pod：控制面重启，kubectl logs --previous 也有
apply "apiVersion: v1
kind: Pod
metadata: {name: one-prev}
spec:
  restartPolicy: OnFailure
  volumes: [{name: w, emptyDir: {}}]
  containers:
  - name: app
    image: $IMG
    command: [ocibox, sh, -c, 'cat /w/m && echo second run && exit 0; write /w/m x; echo first run; exit 2']
    volumeMounts: [{name: w, mountPath: /w}]"
waitdone one-prev 600
phase_is one-prev Succeeded && has '^first run' kubectl logs one-prev --previous && has '^second run' kubectl logs one-prev \
  && pass "a single-container pod: kubectl logs --previous after a restart" || fail "one-prev: $(kubectl logs one-prev --previous 2>&1)"

# 按容器的探针：第二个容器（sidecar 镜像）的 readinessProbe 前 6 次 503，它 Ready 之前 Pod 不 Ready、它的 ready 是 false、
# 第一个容器的 ready 是 true
apply "apiVersion: v1
kind: Pod
metadata: {name: mc-ready}
spec:
  containers:
  - {name: web, image: $IMG, command: [ktest, serve, '9300', mc-r]}
  - name: api
    image: $SIDE
    command: [ktest, httpd, '9301', '1000000', '6']
    ports: [{name: api, containerPort: 9301}]
    readinessProbe: {httpGet: {path: /ready, port: api}, periodSeconds: 1, failureThreshold: 1}"
wait_for "a container's own readinessProbe: while it fails, the pod is not Ready, that container is not ready and the other one is" 120 \
  bash -c "[[ \$(kubectl get pod mc-ready -o jsonpath='{.status.conditions[?(@.type==\"Ready\")].status} {.status.containerStatuses[*].ready} {.status.containerStatuses[1].state.running.startedAt}') == 'False true false 20'* ]]"
wait_for "once the second container's probe passes, the pod is Ready with both containers ready" 90 \
  bash -c "[[ \$(kubectl get pod mc-ready -o jsonpath='{.status.conditions[?(@.type==\"Ready\")].status} {.status.containerStatuses[*].ready}') == 'True true true' ]]"
has 'Readiness probe failed \(container api\): HTTP probe failed with statuscode: 503' kubectl get events --field-selector involvedObject.name=mc-ready \
  && pass "the Unhealthy events name the container" || fail "events: $(kubectl get events --field-selector involvedObject.name=mc-ready 2>&1 | tail -5)"
kubectl delete pod mc-ready --wait=false >/dev/null

# 按容器的 liveness 和 preStop：live 的 livenessProbe 前 3 次 200 然后 500，节点只重启这个容器（Pod 不重新调度，
# 另一个容器不重启）；删 Pod 时第二个容器的 preStop（sleep 4）先做完，然后两个容器收到 SIGTERM
apply "apiVersion: v1
kind: Pod
metadata: {name: mc-live}
spec:
  terminationGracePeriodSeconds: 20
  containers:
  - {name: steady, image: $IMG, command: [ktest, serve, '9310', mc-l]}
  - name: live
    image: $SIDE
    command: [ktest, httpd, '9311', '3', '0']
    ports: [{containerPort: 9311}]
    livenessProbe: {httpGet: {path: /live, port: 9311}, periodSeconds: 1, failureThreshold: 2}
    lifecycle: {preStop: {sleep: {seconds: 4}}}"
UID0=$(jp mc-live '{.metadata.uid}')
wait_for "a failing livenessProbe on the second container restarts only that container, on the node" 150 \
  bash -c "[[ \$(kubectl get pod mc-live -o jsonpath='{.status.containerStatuses[0].restartCount} {.status.containerStatuses[1].restartCount}') == '0 '[1-9]* ]]"
[[ $(jp mc-live '{.metadata.uid} {.status.phase}') == "$UID0 Running" ]] && has '^httpd: GET /live HTTP/1.. -> 500' kubectl logs mc-live -c live --previous \
  && pass "the pod is not rescheduled (same uid, Running); kubectl logs --previous shows the failing answers before the restart" \
  || fail "mc-live: $(jp mc-live '{.metadata.uid} {.status.phase}') / $UID0 $(kubectl logs mc-live -c live --previous 2>&1 | tail -3)"
has 'Container live failed liveness probe, will be restarted' kubectl get events --field-selector involvedObject.name=mc-live \
  && grep -q '\[pod\] stopping container live: container live failed liveness probe' "$OUT/lk-node.log" \
  && pass "a Killing event names the container and the node stops it" || fail "killing: $(kubectl get events --field-selector involvedObject.name=mc-live 2>&1 | tail -5)"
wait_for "the restarted container runs again" 60 bash -c "[[ \$(kubectl get pod mc-live -o jsonpath='{.status.containerStatuses[1].state.running.startedAt}') == 20* ]]"
L0=$(wc -l <"$OUT/lk-node.log")
T0=$(date +%s)
kubectl delete pod mc-live --wait=false >/dev/null
wait_for "deleting the pod: Terminating while the second container's preStop sleeps" 10 has "mc-live +[0-9]+/[0-9]+ +Terminating" kubectl get pod mc-live
wait_for "after the preStop both containers get SIGTERM and the pod is gone" 60 bash -c "! kubectl get pod mc-live >/dev/null 2>&1"
D=$(( $(date +%s) - T0 ))
tail -n +$L0 "$OUT/lk-node.log" | tr -d '\r' | grep -qE '\[pod\] container steady \(main\) exited with code 0$' && (( D >= 4 && D <= 30 )) \
  && pass "the pod went away after the 4s preStop (${D}s), its containers exiting 0 from SIGTERM" || fail "preStop: ${D}s $(tail -n +$L0 "$OUT/lk-node.log" | grep '\[pod\]' | tail -5)"
fi

if section relay "egress through the control plane (a node without an uplink: serial link)"; then
HOSTIP=$(hostname -I 2>/dev/null | tr ' ' '\n' | grep -E '^[0-9]+(\.[0-9]+){3}$' | grep -v '^127\.' | head -1 || true)
if [[ -z $HOSTIP ]]; then
  echo "  SKIP: this machine has no IPv4 address other than loopback"
else
# akd 这台机器上的服务（集群外）：14293 回显、14294 按请求的字节数发数据
python3 - 14293 14294 <<'PY' 2>"$OUT/relay-echo.log" &
import socket, sys, threading
def serve(port, fn):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", port)); s.listen(8)
    while True:
        c, a = s.accept()
        threading.Thread(target=fn, args=(c, a), daemon=True).start()
def echo(c, a):
    d = c.recv(4096)
    c.sendall(b"echo:" + d.strip() + b" from " + str(a[0]).encode() + b"\n"); c.close()
def bulk(c, a):
    n = int(c.makefile().readline())
    c.sendall(bytes((i * 7) & 0xff for i in range(n))); c.close()
threading.Thread(target=serve, args=(int(sys.argv[1]), echo), daemon=True).start()
serve(int(sys.argv[2]), bulk)
PY
PIDS+=($!)
AK_NET=0 AK_MEM=512M AK_CPUS=1 AK_PODNET=127.0.0.1:14260 AK_PODNET_PORT=14262 \
  AK_LOGDIR=$OUT AK_NODE_TOKEN= ./scripts/run-node.sh lk-serial $GW >/dev/null 2>&1 &
PIDS+=($!)
wait_for "a second kernel node on a serial link (no uplink NIC) is Ready" 120 \
  bash -c "kubectl get node lk-serial 2>/dev/null | grep -q ' Ready'"
TINY=$REG/lk/tiny:1.0
spod() { # spod <名字> <命令> [标签]：钉在串口节点上
  apply "apiVersion: v1
kind: Pod
metadata: {name: $1, labels: {app: ${3:-relay}}}
spec:
  restartPolicy: Never
  nodeName: lk-serial
  containers:
  - name: app
    image: $TINY
    command: $2"
  for _ in $(seq 1 900); do finished "$1" && break; sleep 0.2; done
}
spod rl-tcp "[ktest, tcp, $HOSTIP, '14293']"
has "^tcp $HOSTIP:14293: answer \"echo:hello from a pod from $HOSTIP\"" kubectl logs rl-tcp \
  && pass "a container on a node without an uplink connects over TCP outside the cluster (akd connects for it)" \
  || fail "rl-tcp: $(jp rl-tcp '{.status.phase}') $(kubectl logs rl-tcp 2>&1)"
grep -qE "\[nat\]  pod 10\.244\.[0-9.]+ -> $HOSTIP:14293 tcp via the control plane" "$OUT/lk-serial.log" \
  && pass "the node log shows the connection relayed through the control plane" || fail "relay log: $(grep '\[nat\]' "$OUT/lk-serial.log" | tail -3)"
spod rl-bulk "[ktest, bulk, $HOSTIP, '14294', '300000']"
SUM=$(python3 -c "print(sum((i * 7) & 0xff for i in range(300000)))")
has "^bulk: 300000 bytes sum $SUM\$" kubectl logs rl-bulk \
  && pass "300000 bytes come back intact over the relayed connection (poll + non-blocking reads)" || fail "rl-bulk: $(kubectl logs rl-bulk 2>&1)"
spod rl-refused "[ktest, tcp, $HOSTIP, '14295']"
has "^tcp $HOSTIP:14295: connect error 111" kubectl logs rl-refused \
  && pass "a refused connection is ECONNREFUSED in the container" || fail "rl-refused: $(kubectl logs rl-refused 2>&1)"
apply "apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: relay-limited}
spec:
  podSelector: {matchLabels: {app: relay-pol}}
  policyTypes: [Egress]
  egress:
  - to: [{ipBlock: {cidr: $HOSTIP/32}}]
    ports: [{protocol: TCP, port: 14293}]"
spod rl-pol-ok "[ktest, tcp, $HOSTIP, '14293']" relay-pol
spod rl-pol-no "[ktest, bulk, $HOSTIP, '14294', '10']" relay-pol
has '^tcp .*: answer "echo:' kubectl logs rl-pol-ok && has '^bulk .*: connect error 111' kubectl logs rl-pol-no \
  && pass "NetworkPolicy egress holds for relayed connections (allowed port works, other port refused)" \
  || fail "relay policy: $(kubectl logs rl-pol-ok 2>&1) / $(kubectl logs rl-pol-no 2>&1)"
kubectl delete networkpolicy relay-limited >/dev/null
fi
fi

echo "linux-kernel-test: $NPASS checks passed"
