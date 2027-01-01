#!/usr/bin/env bash
# 节点磁盘的文件系统（akfs v2）和 Linux 程序的文件语义，在 QEMU 里一个 2 个 CPU、带磁盘的内核节点上
# （测试程序 scripts/oci-progs/fstest.c，现场编译成静态 PIE）：
#   - 文件锁：一个 Pod 里 POSIX 记录锁、OFD 锁、flock 的语义（冲突、F_GETLK、拆分、F_SETLKW、关描述符放锁、
#     fork 不继承、EDEADLK、线程共用、OFD 的 dup / fork 共用、flock 和记录锁互不相干、硬链接、/proc/locks），
#     hostPath 和容器的内存文件系统各一遍；
#   - 两个 Pod 共用一个 hostPath：一个拿着写锁时另一个 F_SETLK 是 EAGAIN、F_GETLK 报别的 Pod（l_pid 0），
#     F_SETLKW 等到它退出；两个 Pod 各 3 个进程拿锁给同一个文件里的计数加 1（fcntl、OFD、flock 各一遍），
#     最后的数对得上。
#   - 访问时间：节点磁盘上的 atime / mtime / ctime、utimensat 系列，relatime 的规则；
#   - 回写的页缓存：不 fsync 的写留在内存里（/proc/meminfo 的 Dirty），读、stat 看得到，fsync 写回；ftruncate。
#
# 端口：仓库 16100，akd HTTPS 16143 / HTTP 16180，节点网关 16110，Pod 网络交换机 16160（节点那一头 16161）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for t in kubectl gcc qemu-system-x86_64 openssl curl; do
  command -v $t >/dev/null || { echo "SKIP: $t not installed"; exit 0; }
done
OUT=$ROOT/target/akfs-test
REG=127.0.0.1:16100
API=127.0.0.1:16143
GW=127.0.0.1:16110
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
NPASS=0
pass() { printf '  PASS %s\n' "$1"; NPASS=$((NPASS + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -20 "$OUT/akd.log" 2>/dev/null || true
  echo "--- node log"; tail -40 "$OUT/fs-node.log" 2>/dev/null || true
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
jp() { kubectl get pod "$1" -o jsonpath="$2" 2>/dev/null; }
phase_is() { [[ $(jp "$1" '{.status.phase}') == "$2" ]]; }
finished() { phase_is "$1" Succeeded || phase_is "$1" Failed; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$OUT"
mkdir -p "$OUT/bin"
gcc -O2 -Wno-unused-result -pthread -static-pie -o "$OUT/bin/fstest" scripts/oci-progs/fstest.c
gcc -O2 -Wno-unused-result -static-pie -o "$OUT/bin/ocibox" scripts/oci-progs/ocibox.c

echo "== image and registry"
python3 - "$OUT" <<'PY'
import json, sys
out = sys.argv[1]
ents = [["dir", "bin"], ["dir", "tmp", "1777"],
        ["file", "bin/fstest", {"src": f"{out}/bin/fstest"}, "755"],
        ["file", "bin/ocibox", {"src": f"{out}/bin/ocibox"}, "755"]] + \
       [["symlink", "bin/" + t, "ocibox"] for t in ["sh", "cat", "echo", "write", "sleep", "true"]]
images = [{"repo": "fs/t", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]}, "layers": [{"entries": ents}]}]
json.dump({"users": {}, "images": images}, open(f"{out}/registry.json", "w"), indent=1)
PY
python3 scripts/oci-registry.py --port 16100 --spec "$OUT/registry.json" --digests "$OUT/digests.txt" 2>"$OUT/registry.log" &
PIDS+=($!)
for _ in $(seq 1 50); do curl -s --noproxy '*' -o /dev/null "http://$REG/v2/" && break; sleep 0.1; done

echo "== akd + a kernel node (QEMU, 2 CPUs, a disk)"
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" >"$OUT/tokens.csv"
scripts/gen-cert.sh "$OUT/tls" 127.0.0.1 >/dev/null
./target/release/akd --api 127.0.0.1:16180 --nodes $GW --token-file "$OUT/tokens.csv" \
  --https $API --tls-cert "$OUT/tls/server.crt" --tls-key "$OUT/tls/server.key" \
  --image-cache "$OUT/image-cache" --pod-net 127.0.0.1:16160 2>"$OUT/akd.log" &
PIDS+=($!)
sleep 0.5
start_node() {
  AK_NET=1 AK_DISK=$OUT/node.img AK_MEM=768M AK_CPUS=2 AK_SLOTS=8 AK_PODNET=127.0.0.1:16160 AK_PODNET_PORT=16161 \
    AK_LOGDIR=$OUT AK_NODE_TOKEN= ./scripts/run-node.sh fs-node $GW >/dev/null 2>&1 &
  NODE_PID=$!
  PIDS+=($NODE_PID)
}
start_node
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

# pod <名字> <命令 JSON 数组>：共用的 hostPath 卷挂在 /vol
pod() {
  printf '%s\n' "apiVersion: v1
kind: Pod
metadata: {name: $1}
spec:
  restartPolicy: Never
  containers:
  - name: app
    image: $REG/fs/t:1.0
    command: $2
    volumeMounts: [{name: vol, mountPath: /vol}]
  volumes: [{name: vol, hostPath: {path: /fs-vol, type: DirectoryOrCreate}}]"
}
wait_done() { for _ in $(seq 1 1500); do finished "$1" && return; sleep 0.2; done; }
ok() { phase_is "$1" Succeeded || fail "$1: phase $(jp "$1" '{.status.phase}'): $(kubectl logs "$1" 2>&1 | tail -5)"; }

echo "== file locks in one pod (hostPath and the container's own file system)"
pod locks '[fstest, locks, /vol]' | kubectl apply -f - >/dev/null
wait_done locks
ok locks
L=$(kubectl logs locks | tail -1)
[[ $L == "locks: "*" checks ok" ]] \
  && pass "POSIX, OFD and flock semantics on hostPath and in /tmp ($L): conflicts, F_GETLK, splitting, F_SETLKW, release on close, no inheritance, EDEADLK, threads, dup/fork sharing, hard links, /proc/locks" \
  || fail "locks: $(kubectl logs locks | tail -5)"

echo "== file locks across two pods sharing a hostPath"
{ pod hold '[fstest, hold, /vol/x.lk, /vol/x.mark, "1500"]'; echo ---; pod probe '[fstest, probe, /vol/x.lk, /vol/x.mark]'; } \
  | kubectl apply -f - >/dev/null
wait_done hold
wait_done probe
ok hold
ok probe
P=$(kubectl logs probe | tail -1)
W=$(grep -oE 'waited [0-9]+' <<<"$P" | grep -oE '[0-9]+' || echo 0)
(( W >= 300 )) \
  && pass "another pod's write lock: F_SETLK is EAGAIN, F_GETLK reports it with l_pid 0, F_SETLKW waited $W ms until that pod exited" \
  || fail "probe: $P"
for kind in fcntl ofd flock; do
  { pod cnt-a-$kind "[fstest, counter, /vol/cnt-$kind, $kind, \"3\", \"40\"]"; echo ---
    pod cnt-b-$kind "[fstest, counter, /vol/cnt-$kind, $kind, \"3\", \"40\"]"; } | kubectl apply -f - >/dev/null
done
for kind in fcntl ofd flock; do
  wait_done cnt-a-$kind
  wait_done cnt-b-$kind
  ok cnt-a-$kind
  ok cnt-b-$kind
done
pod cnt-show '[sh, -c, "cat /vol/cnt-fcntl /vol/cnt-ofd /vol/cnt-flock"]' | kubectl apply -f - >/dev/null
wait_done cnt-show
ok cnt-show
V=$(kubectl logs cnt-show | tr '\n' ' ')
[[ $V == "240 240 240 " ]] \
  && pass "2 pods x 3 processes x 40 locked read-modify-write increments of one hostPath file: 240 each with fcntl, OFD and flock locks" \
  || fail "counters: $V"

echo "== access times (relatime) and utimensat"
pod times '[fstest, times, /vol]' | kubectl apply -f - >/dev/null
wait_done times
ok times
T=$(kubectl logs times | tail -1)
[[ $T == "times: "*" checks ok" ]] \
  && pass "atime / mtime / ctime on the node disk ($T): utimensat, UTIME_NOW / UTIME_OMIT, futimens, utimes; relatime updates an atime older than mtime or a day, keeps a fresh one" \
  || fail "times: $(kubectl logs times | tail -5)"

echo "== write-back page cache on the node disk"
pod wb '[fstest, wb, /vol/wb.dat]' | kubectl apply -f - >/dev/null
wait_done wb
ok wb
B=$(kubectl logs wb | tail -1)
[[ $B == "wb: "*" checks ok"* ]] \
  && pass "buffered writes: ${B#wb: } (reads and stat see the dirty data, fsync writes it back, O_APPEND from two fds, ftruncate shrink / extend)" \
  || fail "wb: $(kubectl logs wb | tail -5)"

echo "akfs-test: $NPASS checks passed"
