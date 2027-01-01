#!/usr/bin/env bash
# 内核测试（QEMU TCG）：内存管理、用户态进程、设备、文件系统、崩溃处理。
#
# 第一部分直接起 QEMU（不需要控制面）：
#   - 不同内存大小（-m 512M / 1G）下的启动自检：帧分配器、页表（W^X、保护页）、堆扩展、
#     ring 3 进程、系统调用、进程隔离、每个 CPU 上同时跑用户程序（自检里一共 27 项）；
#   - virtio-rng（modern 接口）、ACPI 关机和重启（QEMU 正常退出）；
#   - KASLR：两次开机别名和内核栈区的位置不一样，`nokaslr` 时是固定的第 256 / 257 项，崩溃记录里记着布局；
#   - 内核崩溃（空指针、栈溢出、panic）：寄存器和调用栈打到控制台、崩溃记录写进磁盘；
#   - 文件系统断电：一边写一边随机时刻 kill -9 QEMU，重新开机挂载后检查一致性，重复几轮；
#     回写缓存（追加、fsync、改名）也一样断电几轮：fsync 过的、改名返回过的都在，文件都是完整的记录；
#   - akfs v1 磁盘自动迁移成 v2。
# 第二部分起 akd + 一个内核节点（带磁盘）：
#   - 节点报告上次的崩溃（事件 + akctl node crash）、设备标签、内存大小；
#   - Pod 跑 hostPath 上的 ELF 用户程序（输出、退出码）、ConfigMap 里 base64 的程序；
#   - 只碰进程自己的系统调用不拿节点 agent 的大锁（节点日志里拿锁的次数远少于系统调用数）；
#   - 写内核内存的进程被杀、节点照常跑下一个 Pod；
#   - 系统调用自检程序在 hostPath 卷上跑通；目录和权限（runAsUser）经 hostPath 生效；
#   - 进程模型（proctest）：fork / exec / wait、管道、描述符、线程和 TLS、futex、信号、vDSO、按 nice 的 CPU 份额；
#   - akctl node poweroff：节点经 ACPI 关机，QEMU 退出码 0。
# 第三部分：vsock 链路（宿主机有 /dev/vhost-vsock 时才跑，否则跳过）。
#
# 端口：akd API 26380、节点网关 26300，vsock 端口 26390。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:26380
GW=127.0.0.1:26300
export AK_SERVER=$API
unset AK_TOKEN
A=./target/release/akctl
AKFS=./target/release/akfs
KERNEL=kernel/target/x86_64-unknown-none/release/ak-kernel
UBIN=kernel/user/target/x86_64-unknown-none/release
OUT=$ROOT/target/kernel-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
NPASS=0
pass() { printf '  PASS %s\n' "$1"; NPASS=$((NPASS + 1)); }
fail() { printf '  FAIL %s\n' "$1"; echo "--- akd log"; tail -30 "$OUT/akd.log" 2>/dev/null || true; exit 1; }
skip() { printf '  SKIP %s\n' "$1"; }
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
(cd kernel/user && cargo build --release --locked -q)
mkdir -p "$OUT"

# q <内存> <日志> <命令行> [额外 qemu 参数...]：跑一次 QEMU 到它自己退出，返回退出码
q() {
  local mem=$1 log=$2 cmdline=$3; shift 3
  set +e
  timeout 180 qemu-system-x86_64 -machine q35 -accel tcg -cpu max -m "$mem" -display none -no-reboot \
    -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 -kernel "$KERNEL" -append "$cmdline" "$@" >"$log" 2>&1
  local rc=$?
  set -e
  return $rc
}
disk() { echo "-drive file=$1,if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0,disable-modern=on"; }

echo "== memory sizes, frame allocator, paging, user mode, syscalls, isolation (selftest)"
for mem in 512M 1G; do
  rc=0; q $mem "$OUT/selftest-$mem.log" "node=t selftest=1" -device virtio-rng-pci,disable-legacy=on || rc=$?
  mib=$(( ${mem%[MG]} * $([[ $mem == *G ]] && echo 1024 || echo 1) - 1 ))
  grep -q "\[mem\]  ram $mib MiB" "$OUT/selftest-$mem.log" && pass "-m $mem: the kernel finds $mib MiB in the PVH memory map" \
    || fail "-m $mem memory size: $(grep '\[mem\]' "$OUT/selftest-$mem.log")"
  n=$(grep -c "\[selftest\] ok  " "$OUT/selftest-$mem.log" || true)
  if [[ $rc -eq 33 ]] && grep -q "\[selftest\] memory + user mode: 28/28 pass" "$OUT/selftest-$mem.log"; then
    pass "-m $mem: selftest $n/28 (frames, W^X paging, copy-on-write, guard pages, heap growth, ring 3, syscalls, limits, isolation, every cpu)"
  else
    grep "\[selftest\]" "$OUT/selftest-$mem.log" | grep -v "ok  " || true
    fail "-m $mem selftest (qemu exit $rc)"
  fi
done
K1=$(grep -o '\[kaslr\] .*' "$OUT/selftest-512M.log" || true); K2=$(grep -o '\[kaslr\] .*' "$OUT/selftest-1G.log" || true)
[[ $K1 == "[kaslr] on: "* && $K2 == "[kaslr] on: "* && $K1 != "$K2" ]] \
  && pass "KASLR: the alias and kernel stack region move between boots ($(grep -oE 'alias 0x[0-9a-f]+' <<<"$K1") vs $(grep -oE 'alias 0x[0-9a-f]+' <<<"$K2"))" \
  || fail "kaslr: '$K1' / '$K2'"
L=$OUT/selftest-512M.log
grep -q "evil kwrite: write to kernel memory: exit 139" $L && grep -q "isolation: process A's memory is intact" $L \
  && pass "a process writing kernel memory is killed (exit 139) and the kernel keeps running; processes cannot see each other's pages" \
  || fail "isolation"
grep -q "evil spin: CPU time limit (timer preemption): exit 152" $L && pass "CPU time limit enforced by LAPIC time slices" || fail "cpu limit"
grep -q "\[rng\]  virtio-rng: 256 bytes of seed" $L && pass "virtio-rng (virtio 1.0 modern transport) seeds the kernel RNG" || fail "rng: $(grep rng $L)"
grep -qE "\[dev\]  .*acpi.*virtio-rng" $L && pass "devices found at boot are listed: $(grep -o '\[dev\].*' $L | cut -c8-)" || fail "devices"

echo "== ACPI power off and reboot"
rc=0; q 256M "$OUT/acpi-off.log" "node=t acpitest=off nokaslr" || rc=$?
grep -q "\[kaslr\] off (nokaslr): alias 0xffff800000000000 (slide 0x0), kernel stacks 0xffff808000000000 (slide 0x0)" "$OUT/acpi-off.log" \
  && pass "nokaslr keeps the fixed layout (alias at PML4 slot 256, kernel stacks at slot 257)" || fail "nokaslr: $(grep kaslr "$OUT/acpi-off.log")"
[[ $rc -eq 0 ]] && grep -q "PM1a_CNT 0x604" "$OUT/acpi-off.log" && pass "ACPI S5 (FADT PM1a_CNT, DSDT _S5_) powers the VM off: QEMU exit 0" || fail "acpi off (qemu exit $rc)"
rc=0; q 256M "$OUT/acpi-reboot.log" "node=t acpitest=reboot" || rc=$?
[[ $rc -eq 0 ]] && pass "ACPI reset register reboots the VM (QEMU -no-reboot exits 0)" || fail "acpi reboot (qemu exit $rc)"

echo "== kernel crash dumps and the crash record"
IMG=$OUT/crash.img
truncate -s 0 "$IMG" && truncate -s 32M "$IMG"
for kind in stack panic null; do
  rc=0; q 256M "$OUT/crash-$kind.log" "node=t crashtest=$kind" $(disk "$IMG") || rc=$?
  grep -q "backtrace (addr2line" "$OUT/crash-$kind.log" && grep -q "crash record written to the node disk" "$OUT/crash-$kind.log" \
    && [[ $rc -ne 0 && $rc -ne 33 ]] \
    && pass "crashtest=$kind: $(sed -n '/\[crashtest\]/,$p' "$OUT/crash-$kind.log" | grep -m1 -E 'kernel stack overflow|null pointer|kernel panic' | sed 's/^ *//;s/!!! //' | cut -c1-80) + backtrace, record on disk" \
    || fail "crash $kind (qemu exit $rc): $(tail -5 "$OUT/crash-$kind.log")"
done
# 先把输出整个拿下来再找（`| grep -q` 找到就退出，akfs 后面的行写进关掉的管道会报 EPIPE、让管道失败）
CR=$($AKFS crash "$IMG")
grep -q "null pointer dereference" <<<"$CR" && grep -qE "kaslr: on alias 0x[0-9a-f]+ \(slide 0x[0-9a-f]+\), kernel stacks 0x[0-9a-f]+" <<<"$CR" \
  && pass "the host tool reads the crash record back (akfs crash), with the KASLR layout" || fail "akfs crash: $CR"
# 符号表经 -initrd 交给内核（run-node.sh 也这样做）：回溯和崩溃记录带函数名
if scripts/kernel-syms.sh "$KERNEL" "$OUT/kernel.syms"; then
  SIMG=$OUT/crash-syms.img   # 单独一块盘：上面 null 的崩溃记录后面还要用
  truncate -s 0 "$SIMG" && truncate -s 32M "$SIMG"
  rc=0; q 256M "$OUT/crash-syms.log" "node=t crashtest=panic" -initrd "$OUT/kernel.syms" $(disk "$SIMG") || rc=$?
  grep -qE "\[crash\] kernel symbol table: [0-9]+ symbols" "$OUT/crash-syms.log" \
    && grep -qE "#[0-9]+ 0x[0-9a-f]+ .*(rust_begin_unwind|panic|crash_test|kmain)[^ ]*\+0x[0-9a-f]+" "$OUT/crash-syms.log" \
    && grep -qE "#[0-9]+ 0x[0-9a-f]+ [a-zA-Z_<].*\+0x" <<<"$($AKFS crash "$SIMG")" \
    && pass "with the symbol table (-initrd) the backtrace and the crash record name functions: $(grep -m1 -oE '#1 0x[0-9a-f]+ [^ ]+' "$OUT/crash-syms.log" | cut -c1-70)" \
    || fail "symbolized backtrace: $(grep -A6 backtrace "$OUT/crash-syms.log")"
else
  echo "  SKIP symbolized backtraces: no nm"
fi

echo "== filesystem: kill QEMU in the middle of writes, remount, check"
FS=$OUT/fs.img
truncate -s 0 "$FS" && truncate -s 32M "$FS"
for round in 1 2 3; do
  : >"$OUT/fs-write-$round.log"
  qemu-system-x86_64 -machine q35 -accel tcg -cpu max -m 256M -display none -no-reboot \
    -serial file:"$OUT/fs-write-$round.log" -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -kernel "$KERNEL" -append "node=t fstest=write fsn=1000000" $(disk "$FS") &
  QP=$!
  PIDS+=($QP)
  for _ in $(seq 1 300); do grep -q "fstest\] wrote" "$OUT/fs-write-$round.log" && break; sleep 0.2; done
  sleep $((RANDOM % 4 + 1)).$((RANDOM % 10))
  kill -9 $QP 2>/dev/null || true
  wait $QP 2>/dev/null || true
  last=$(grep -o "wrote [0-9]*" "$OUT/fs-write-$round.log" | tail -1)
  rc=0; q 256M "$OUT/fs-check-$round.log" "node=t fstest=check" $(disk "$FS") || rc=$?
  if [[ $rc -eq 33 ]] && grep -q "\[fstest\] PASS" "$OUT/fs-check-$round.log"; then
    pass "round $round: killed after '$last'; remount $(grep -q replayed "$OUT/fs-check-$round.log" && echo 'replayed the journal, ' || true)fsck clean, $(grep -o '[0-9]* file(s) hold a complete version' "$OUT/fs-check-$round.log")"
  else
    cat "$OUT/fs-check-$round.log"; fail "filesystem after crash round $round"
  fi
done
$AKFS fsck "$FS" >/dev/null && pass "host-side fsck agrees ($($AKFS fsck "$FS"))" || fail "host fsck"

echo "== filesystem write-back: kill QEMU in the middle of buffered appends, fsync and rename, remount, check"
# fstest=wb：4 个日志文件经回写缓存追加定长记录、每 7 条 fsync、每 25 条写临时文件再改名盖掉 cfg；
# 断电以后每个文件必须是从 0 开始连续的完整记录（某一次回写以后的样子），fsync 过的条数一定在，
# 改名返回过的 cfg 版本一定在而且完整
for round in 1 2 3; do
  WB=$OUT/wb-$round.img
  truncate -s 0 "$WB" && truncate -s 32M "$WB"
  : >"$OUT/wb-write-$round.log"
  qemu-system-x86_64 -machine q35 -accel tcg -cpu max -m 256M -display none -no-reboot \
    -serial file:"$OUT/wb-write-$round.log" -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -kernel "$KERNEL" -append "node=t fstest=wb fsn=1000000" $(disk "$WB") &
  QP=$!
  PIDS+=($QP)
  for _ in $(seq 1 300); do grep -q "fstest\] synced" "$OUT/wb-write-$round.log" && break; sleep 0.2; done
  sleep $((RANDOM % 4 + 1)).$((RANDOM % 10))
  kill -9 $QP 2>/dev/null || true
  wait $QP 2>/dev/null || true
  rc=0; q 256M "$OUT/wb-check-$round.log" "node=t fstest=wbcheck" $(disk "$WB") || rc=$?
  line=$(grep -o "wbcheck: .*" "$OUT/wb-check-$round.log" | tr -d '\r' | tail -1)
  bad=""
  for k in 0 1 2 3; do
    got=$(grep -oE "f$k [0-9]+" <<<"$line" | awk '{print $2}')
    want=$(grep -oE "synced f$k [0-9]+" "$OUT/wb-write-$round.log" | tail -1 | awk '{print $3}')
    [[ -n $got && ${got:-0} -ge ${want:-0} ]] || bad="$bad f$k:$got<$want"
  done
  gotc=$(grep -oE "cfg [0-9]+" <<<"$line" | awk '{print $2}')
  wantc=$(grep -oE "renamed cfg [0-9]+" "$OUT/wb-write-$round.log" | tail -1 | awk '{print $3}')
  [[ -z $wantc || ( -n $gotc && $gotc -ge $wantc ) ]] || bad="$bad cfg:$gotc<$wantc"
  if [[ $rc -eq 33 && -z $bad ]] && grep -q "\[fstest\] PASS" "$OUT/wb-check-$round.log"; then
    pass "write-back round $round: killed after $(grep -o "wrote [0-9]*" "$OUT/wb-write-$round.log" | tail -1) appends; fsck clean, every log is whole consecutive records ($(grep -oE 'records .*' <<<"$line" | cut -c1-60)), every fsync'ed record and the last renamed cfg (${wantc:-none}) survived"
  else
    cat "$OUT/wb-check-$round.log" | tail -5; fail "write-back after crash round $round:$bad"
  fi
  $AKFS fsck "$WB" >/dev/null || fail "host fsck of the write-back image"
done

echo "== akfs v1 disk migrates to v2"
V1=$OUT/v1.img
python3 - "$V1" <<'PY'
import sys, struct
img = bytearray(16 << 20)
img[0:8] = b"AKFS0001"
files = [("/hostpath/data/hello.txt", b"hello from a v1 disk"), ("/local-path/pvc-1/notes", b"n" * 3000)]
at = 65
for i, (name, data) in enumerate(files):
    sec = (len(data) + 511) // 512
    e = bytearray(128)
    e[:len(name)] = name.encode()
    e[100:116] = struct.pack("<IQI", len(data), at, sec)
    e[116] = 1
    o = 512 + i * 128
    img[o:o + 128] = e
    img[at * 512:at * 512 + len(data)] = data
    at += sec
open(sys.argv[1], "wb").write(img)
PY
rc=0; q 256M "$OUT/v1.log" "node=t fstest=ls" $(disk "$V1") || rc=$?
[[ $rc -eq 33 ]] && grep -q "migrated 2 file(s) from an akfs v1 disk" "$OUT/v1.log" && grep -q '/hostpath/data/hello.txt 20 bytes mode 644 uid 0: "hello from a v1 disk"' "$OUT/v1.log" \
  && pass "an akfs v1 disk is migrated in place: files keep their paths under real directories" || { cat "$OUT/v1.log"; fail "v1 migration"; }

echo "== control plane + a kernel node with a disk"
DISK=$OUT/node.img
cp "$IMG" "$DISK"   # 带着上面 crashtest 留下的崩溃记录
$AKFS put "$DISK" /opt/bin/hello "$UBIN/hello" --mode 755 >/dev/null
$AKFS put "$DISK" /opt/bin/evil "$UBIN/evil" --mode 755 >/dev/null
$AKFS put "$DISK" /opt/bin/systest "$UBIN/systest" --mode 755 >/dev/null
$AKFS put "$DISK" /opt/bin/fsutil "$UBIN/fsutil" --mode 755 >/dev/null
$AKFS put "$DISK" /opt/bin/proctest "$UBIN/proctest" --mode 755 >/dev/null
: >"$OUT/akd.log"
./target/release/akd --api $API --nodes $GW 2>>"$OUT/akd.log" &
PIDS+=($!)
sleep 0.5
AK_DISK=$DISK AK_MEM=512M AK_LOGDIR=$OUT ./scripts/run-node.sh ktest $GW >/dev/null 2>&1 &
NODE=$!
PIDS+=($NODE)
wait_for "kernel node ktest registers" 90 bash -c "$A get nodes | grep -q 'ktest *Ready'"
# CRASH 紧跟在 WELCOME 之后发出，可能比 NodeReady 晚到一点：等它出现，而不是只看一次
for _ in $(seq 1 75); do has 'node.crash.*previous boot crashed: CPU exception 14' $A get events && break; sleep 0.2; done
has 'node.crash.*previous boot crashed: CPU exception 14' $A get events && pass "the node reports the previous boot's kernel crash as an event" \
  || fail "crash event: $($A get events | tail -5)"
has "null pointer dereference" $A node crash ktest && pass "akctl node crash shows the registers and backtrace" || fail "akctl node crash"
$AKFS crash "$DISK" >/dev/null 2>&1 && fail "crash record still unreported" || true
J=$($A get node ktest -o json)
for l in ak.agent/dev.virtio-blk ak.agent/dev.virtio-rng ak.agent/dev.acpi ak.agent/feat.usermode; do
  grep -q "\"$l\":\"true\"" <<<"$J" || fail "label $l missing: $J"
done
pass "node labels carry the boot-time devices and kernel features (dev.virtio-blk, dev.virtio-rng, dev.acpi, feat.usermode)"

pod() { # pod <名字> <yaml 的 spec 部分>
  printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n%s\n' "$1" "$2" | $A apply -f - >/dev/null
}
phase() { $A get pod "$1" -o json | grep -o '"phase":"[A-Za-z]*"' | head -1 | cut -d'"' -f4; }
phase_is() { [[ $(phase "$1") == "$2" ]]; }
exitcode() { $A get pod "$1" -o json | grep -o '"exitCode":[0-9]*' | head -1 | cut -d: -f2; }
BINVOL='  volumes:
  - {name: bin, hostPath: {path: /opt/bin}}
  - {name: data, hostPath: {path: /data}}
  volumeMounts:
  - {name: bin, mountPath: /bin, readOnly: true}
  - {name: data, mountPath: /data}'

pod hello "  binary: /bin/hello
  args: [\"exit=7\", \"from-a-pod\"]
  env: [{name: GREETING, value: hi}]
$BINVOL"
wait_for "an ELF user program from a hostPath volume runs as a pod" 60 phase_is hello Failed
has "hello from user mode: pid=[0-9]+ uid=0" $A logs hello && has "args: /bin/hello exit=7 from-a-pod" $A logs hello && has "env GREETING=hi" $A logs hello \
  && pass "its output (argv, env) is the pod log" || fail "hello logs: $($A logs hello)"
[[ $(exitcode hello) == 7 ]] && pass "its exit code (7) is the container's exitCode" || fail "exit code: $(exitcode hello)"

# 只碰进程自己的系统调用（getpid、读时钟、随机数、扩大堆、写标准输出）和按需分页不拿节点 agent 的大锁：
# 节点日志里这个进程拿锁的次数远少于系统调用数（只在每个时间片的 tick / 送输出、每 256 个系统调用的 tick 时拿）
pod busy "  binary: /bin/hello
  args: [\"busy=20000\"]
  fuel: 3000000
$BINVOL"
wait_for "a pod doing 60000 process-local syscalls finishes" 120 phase_is busy Succeeded
has "busy: 20000 rounds done" $A logs busy || fail "busy logs: $($A logs busy | tail -3)"
BL=$(tr -d '\r' <"$OUT/ktest.log" | grep -oE "exited with code 0 \([0-9]+ ms cpu, peak [0-9]+ KiB, [0-9]+ syscalls, node lock taken [0-9]+ times[,)]" \
  | awk '{s=$(NF-6)+0; k=$(NF-1)+0; if (s >= 60000) print s, k}' | tail -1)
read -r BS BK <<<"${BL:-0 0}"
(( BS >= 60000 && BK * 20 < BS )) \
  && pass "process-local syscalls skip the node agent's big lock: $BS syscalls, the lock taken $BK times" \
  || fail "big lock: '$BL' $(grep -E 'exited with code 0 .*syscalls' "$OUT/ktest.log" | tail -3)"

pod evil "  binary: /bin/evil
  args: [kwrite]
$BINVOL"
wait_for "a pod whose process writes kernel memory fails" 60 phase_is evil Failed
has "segmentation fault: write to (a read-only or protected page|an unmapped address) at 0xffff800000100000 \(kernel memory\)" $A logs evil && [[ $(exitcode evil) == 139 ]] \
  && pass "the process is killed (segfault, exit 139)" || fail "evil: $($A logs evil) code $(exitcode evil)"
pod after "  program: '\"node still runs: \" emit node emit'"
wait_for "the node keeps running pods afterwards" 60 has "node still runs: ktest" $A logs after

pod systest "  binary: /bin/systest
  args: [/data]
  caps: [kv]
  fuel: 2000000
$BINVOL"
wait_for "syscall selftest program on a hostPath volume" 90 has "systest: [0-9]+/[0-9]+ ok" $A logs systest
has "systest: ([0-9]+)/\1 ok" $A logs systest && [[ $(phase systest) == Succeeded ]] && pass "all syscalls pass: $($A logs systest | grep -o 'systest: .*')" \
  || fail "systest: $($A logs systest)"

echo "== the binary ABI's process model: fork, exec, wait, pipes, descriptors, threads, TLS, signals, vDSO, CPU shares"
pod proctest "  binary: /bin/proctest
  args: [/bin/hello, /data, shares]
  fuel: 5000000
$BINVOL"
done_phase() { [[ $(phase "$1") == Succeeded || $(phase "$1") == Failed ]]; }
wait_for "the process-model selftest pod finishes" 240 done_phase proctest
PT=$($A logs proctest)
if grep -qE "proctest: ([0-9]+)/\1 ok" <<<"$PT" && [[ $(phase proctest) == Succeeded ]]; then
  pass "$(grep -o 'proctest: [0-9/]* ok' <<<"$PT"): fork (copy-on-write) / exec / wait, pipes, fd offsets and O_CLOEXEC, threads + PT_TLS + futex, signal handlers / masks / default actions / SIGSEGV handler, vDSO clock"
else
  grep -E "FAIL|proctest:" <<<"$PT" || true; fail "proctest: $(tail -5 <<<"$PT")"
fi
grep -q "ok   CPU shares follow nice" <<<"$PT" && pass "time-based CPU shares inside a pod: $(grep -o 'nice 0: [0-9]* ms, nice 10: [0-9]* ms' <<<"$PT")" || fail "cpu shares"
PS=$(tr -d '\r' <"$OUT/ktest.log" | grep -oE '[0-9]+ forks, [0-9]+ execs, [0-9]+ threads, [0-9]+ signals' | sort -k1nr | head -1)
[[ -n $PS && ${PS%% *} -gt 10 ]] && pass "the node log counts the pod's forks, execs, threads and signals: $PS" || fail "proc stats: '$PS'"

# 删 Pod：宽限期里进程先收到 SIGTERM，它的处理函数写一个文件再退出
pod term "  terminationGracePeriodSeconds: 3
  binary: /bin/proctest
  args: [term, /data/term.txt]
$BINVOL"
# 跑着的 binary Pod 的输出不实时送：看节点日志里第二个 proctest 起来了，再给它一点时间装好处理函数
started2() { [[ $(tr -d '\r' <"$OUT/ktest.log" | grep -c '/bin/proctest started') -ge 2 ]]; }
wait_for "a pod waiting for SIGTERM runs" 60 started2
sleep 2
$A delete pod term >/dev/null
gone() { ! $A get pod "$1" >/dev/null 2>&1; }
wait_for "the deleted pod goes away" 60 gone term
pod term-check "  binary: /bin/fsutil
  args: [cat, /data/term.txt]
$BINVOL"
wait_for "deleting a binary pod sends SIGTERM first: its handler ran and wrote a file before exiting" 60 has "cat /data/term.txt: got SIGTERM" $A logs term-check

echo "== directories and permissions through hostPath (VFS shared by user programs and the agent's file tools)"
pod fs-root "  binary: /bin/fsutil
  args: [id, mkdir, /data/private, \"700\", write, /data/private/secret, s3cret, write, /data/public.txt, hello, chmod, /data/public.txt, \"644\", mkdir, /data/shared, \"777\", ls, /data]
$BINVOL"
wait_for "root pod creates a 0700 directory, a 0644 file and a 0777 directory" 60 phase_is fs-root Succeeded
has "ls /data: .*private/.*public.txt.*shared/" $A logs fs-root && pass "readdir lists directories with a trailing /" || fail "ls: $($A logs fs-root)"
pod fs-user "  securityContext: {runAsUser: 1000, runAsGroup: 1000}
  binary: /bin/fsutil
  args: [id, cat, /data/public.txt, cat, /data/private/secret, write, /data/public.txt, x, write, /data/shared/mine, yes, stat, /data/shared/mine]
$BINVOL"
wait_for "pod with runAsUser 1000 finishes" 60 phase_is fs-user Failed
L=$($A logs fs-user)
grep -q "id: uid=1000 gid=1000" <<<"$L" && grep -q "cat /data/public.txt: hello" <<<"$L" \
  && grep -q "cat /data/private/secret: error -13 (permission denied)" <<<"$L" \
  && grep -q "write /data/public.txt: error -13 (permission denied)" <<<"$L" \
  && grep -q "stat /data/shared/mine: mode=100644 uid=1000 gid=1000" <<<"$L" && [[ $(exitcode fs-user) == 13 ]] \
  && pass "uid 1000 reads 0644, is denied a 0700 dir and writes to root's file, owns what it creates in a 0777 dir (exit 13 = EACCES)" \
  || fail "permissions: $L"
pod fs-agent "  securityContext: {runAsUser: 1000}
  volumes: [{name: data, hostPath: {path: /data}}]
  volumeMounts: [{name: data, mountPath: /data}]
  program: '\"/data/shared/mine\" file@ emit \" | \" emit \"/data/\" files emit \" | \" emit \"/data/public.txt\" \"no\" file!'"
wait_for "an AgentScript pod with runAsUser 1000 sees the same files and permissions" 60 has "yes \| private/" $A logs fs-agent
has "public.txt: permission denied" $A logs fs-agent && pass "the agent's file! is denied too (same VFS, same credentials)" || fail "agent perms: $($A logs fs-agent)"

echo "== a binary delivered base64-encoded in a ConfigMap"
{
  printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: progs}\ndata:\n  hello: '
  base64 -w0 "$UBIN/hello"
  printf '\n'
} | $A apply -f - >/dev/null
pod cm-hello "  volumes: [{name: progs, configMap: {name: progs}}]
  volumeMounts: [{name: progs, mountPath: /progs}]
  binary: /progs/hello
  args: [from-configmap]"
wait_for "a pod runs an ELF program read from a ConfigMap volume (base64)" 60 has "args: /progs/hello from-configmap" $A logs cm-hello

echo "== node power off through ACPI"
$A node poweroff ktest | grep -q "poweroff requested" || fail "akctl node poweroff"
rc=0
for _ in $(seq 1 150); do kill -0 $NODE 2>/dev/null || break; sleep 0.2; done
if kill -0 $NODE 2>/dev/null; then fail "QEMU still running after poweroff"; fi
wait $NODE || rc=$?
[[ $rc -eq 0 ]] && grep -q "\[acpi\] power off requested by the control plane" "$OUT/ktest.log" \
  && pass "akctl node poweroff: the kernel powers off through ACPI, QEMU exits 0" || fail "poweroff (qemu exit $rc)"
has "powering off" $A get events && pass "the power-off is recorded as a node event" || fail "power event: $($A get events | tail -3)"

echo "== vsock control-plane link"
if [[ -w /dev/vhost-vsock ]]; then
  python3 scripts/vsock-bridge.py --port 26390 --to $GW >"$OUT/vsock-bridge.log" 2>&1 &
  PIDS+=($!)
  sleep 0.5
  AK_LINK=vsock AK_VSOCK_PORT=26390 AK_LOGDIR=$OUT ./scripts/run-node.sh kvsock $GW >/dev/null 2>&1 &
  PIDS+=($!)
  wait_for "a node whose control-plane link is virtio-vsock registers" 90 bash -c "$A get nodes | grep -q 'kvsock *Ready'"
  pod vs "  nodeName: kvsock
  program: '\"over vsock: \" emit node emit'"
  wait_for "a pod runs on the vsock node" 60 has "over vsock: kvsock" $A logs vs
else
  skip "no writable /dev/vhost-vsock on this host (modprobe vhost_vsock); the vsock link was not exercised"
fi

echo "kernel-test: $NPASS checks passed"
