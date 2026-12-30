#!/usr/bin/env bash
# 进出内核的边界测试（QEMU，不需要控制面）：
#   - edgetest=1（1 / 2 / 4 个 CPU；CPU 有 FSGSBASE 时再用 fsgsbase=off 跑一轮 2 个 CPU 的）：本地 APIC 的自发 NMI 和发给其余 CPU 的 NMI、NMI 嵌套
#     （NMI 里 int3 解除屏蔽、挂起的 NMI 嵌进来、外层重跑；收尾窗口里的 NMI 改道）、内核态换成用户 GS
#     的窗口里来 NMI（偏执入口按 MSR_GS_BASE 判断）、用户态 int3 / ud2 / TF 单步被杀、带着 TF 做
#     SYSCALL 正常返回、返回地址非规范的进程被杀、iretq 在 ring 0 出错的修复；然后 NMI 风暴
#     （每个 CPU 不停地给自己和下一个 CPU 发 NMI，1 个 CPU 时脚本再经 QEMU 监视器的 nmi 命令从 LINT1 送）
#     里用户程序在所有 CPU 上做系统调用、出异常、换 CPU，检查寄存器 / XMM、GS 和每 CPU 数据；
#     NMI 处理里改写 CR2 后返回前改回来；`earlynmi=1`：装 IDT 之前的 NMI 由启动时的临时 IDT 接住；
#   - x2APIC 和 xAPIC 两条路径：有 KVM 时（-cpu host 带 x2APIC）各跑一遍；QEMU TCG 不模拟 x2APIC，
#     只跑 xAPIC，x2APIC 那一项记为 SKIP；
#   - 机器检查（edgetest=mce）：经 QEMU 监视器的 mce 命令往第二个 CPU 注入（Intel 的广播时两个 CPU 先会合，
#     Monarch 先读银行），先打在用户态（进程被杀、
#     内核照常），再打在内核态（停机、崩溃记录写进磁盘，akfs crash 读得出来）；
#   - crashtest=kstack：内核线程栈溢出踩到保护区，缺页的帧压不上去变成双重错误，IST1 上报告、写崩溃记录；
#     crashtest=dfault：直接造一个双重错误；crashtest=stack：启动栈溢出，同样经双重错误报告。
# 不用端口。AK_EDGE_SECS 改 NMI 风暴的时长（默认 6 秒）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
KERNEL=kernel/target/x86_64-unknown-none/release/ak-kernel
AKFS=./target/release/akfs
OUT=$ROOT/target/kernel-edge-test
SECS=${AK_EDGE_SECS:-6}
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
NPASS=0
NSKIP=0
pass() { printf '  PASS %s\n' "$1"; NPASS=$((NPASS + 1)); }
skip() { printf '  SKIP %s\n' "$1"; NSKIP=$((NSKIP + 1)); }
fail() { printf '  FAIL %s\n' "$1"; exit 1; }
ACCEL=(-accel tcg -cpu max)
KVM=0
if [[ -w /dev/kvm ]]; then ACCEL=(-accel kvm -cpu host); KVM=1; fi
if [[ ${AK_EDGE_REQUIRE_KVM:-0} == 1 && $KVM -eq 0 ]]; then fail "AK_EDGE_REQUIRE_KVM=1 but /dev/kvm is not usable"; fi
VENDOR=$(grep -m1 -o -E 'GenuineIntel|AuthenticAMD' /proc/cpuinfo || echo unknown)

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
mkdir -p "$OUT"

# 往 QEMU 监视器（unix socket）发一条命令
mon() {
  python3 - "$1" "$2" <<'PY'
import socket, sys, time
s = socket.socket(socket.AF_UNIX)
for _ in range(50):
    try:
        s.connect(sys.argv[1]); break
    except OSError:
        time.sleep(0.1)
s.settimeout(2)
def drain():
    buf = b""
    try:
        while not buf.endswith(b"(qemu) "):
            d = s.recv(4096)
            if not d: break
            buf += d
    except socket.timeout:
        pass
    return buf
drain()
s.sendall(sys.argv[2].encode() + b"\n")
import re
out = drain().decode(errors="replace")
out = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", out).replace("(qemu) ", "")
print("\n".join(l for l in out.splitlines() if l.strip() and sys.argv[2] not in l))
PY
}

# edge <CPU 数> <日志> <命令行> [额外 qemu 参数...]：跑到 QEMU 自己退出，返回退出码
edge() {
  local n=$1 log=$2 cmdline=$3; shift 3
  set +e
  timeout 900 qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -smp "$n" -m 256M -display none -no-reboot \
    -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 -kernel "$KERNEL" -append "$cmdline" "$@" >"$log" 2>&1
  local rc=$?
  set -e
  return $rc
}

check_edge() { # check_edge <日志> <qemu 退出码> <说明>
  local log=$1 rc=$2 what=$3
  if [[ $rc -eq 33 ]] && grep -q "\[edgetest\] PASS" "$log"; then
    pass "$what: $(grep -o 'kernel edges: [0-9]*/[0-9]* pass' "$log")"
    grep -E "^\[edgetest\] (ok  |     )" "$log" | grep -E "every cpu handled|migrated|storm ran" | sed 's/^\[edgetest\] *ok */      /;s/^\[edgetest\] */      /' | cut -c1-200
  else
    grep -E "\[edgetest\]|!!!" "$log" | grep -v "ok  " || tail -20 "$log"
    fail "$what (qemu exit $rc)"
  fi
}

echo "== NMIs, nesting, paranoid entry, user int3/ud2/TF, bad iretq, NMI storm (${ACCEL[*]})"
for n in 1 2 4; do
  log=$OUT/edge-$n.log
  if [[ $n -eq 1 ]]; then
    # 单 CPU：自己发给自己的 NMI 总在内核态，经监视器的 nmi 命令（LINT1）从外面送 NMI 才能打进用户态
    sock=$OUT/mon-$n.sock
    rm -f "$sock"
    # 先清空日志：否则下面等提示时可能看到上一次的输出，在内核装好 IDT 之前就开始送 NMI（三重错误）
    : >"$log"
    set +e
    timeout 900 qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -smp 1 -m 256M -display none -no-reboot \
      -serial file:"$log" -monitor unix:"$sock",server,nowait -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
      -kernel "$KERNEL" -append "node=t edgetest=1 edgesecs=$SECS extnmi=1" 2>"$log.qemu" &
    QP=$!
    set -e
    PIDS+=($QP)
    : >"$log.mon"
    for _ in $(seq 1 3000); do grep -q "NMI storm for" "$log" 2>/dev/null && break; kill -0 $QP 2>/dev/null || break; sleep 0.1; done
    # 一个连接一直发 nmi（每 2 毫秒一次），直到风暴结束
    python3 - "$sock" "$log" >"$log.mon" 2>&1 <<'PY' || true
import socket, sys, time
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.setblocking(False)
sent = 0
while True:
    try:
        if b"storm ran" in open(sys.argv[2], "rb").read():
            break
    except OSError:
        pass
    try:
        for _ in range(25):
            s.sendall(b"nmi\n")
            sent += 1
            try:
                while s.recv(65536):
                    pass
            except BlockingIOError:
                pass
            time.sleep(0.002)
    except OSError:
        break  # QEMU 已经退出
print(f"sent {sent} nmi commands")
PY
    echo "      $(tail -1 "$log.mon") through the monitor"
    rc=0; wait $QP || rc=$?
    [[ -s "$log.qemu" ]] && sed 's/^/      qemu: /' "$log.qemu"
    check_edge "$log" $rc "1 cpu, external NMIs through the QEMU monitor (LINT1)"
  else
    rc=0; edge $n "$log" "node=t edgetest=1 edgesecs=$SECS earlynmi=1" || rc=$?
    check_edge "$log" $rc "$n cpus"
    # 装 IDT 之前给自己发的 NMI 由 boot.rs 的临时 IDT 接住（不是三重错误）
    grep -q "\[boot\] 1 NMI(s) before the IDT was loaded, handled by the early boot IDT (earlynmi=1 sent one)" "$log" \
      && pass "$n cpus: an NMI before the kernel's IDT is handled by the early boot IDT" || fail "$n cpus: early NMI: $(grep '\[boot\]' "$log" | head -2)"
  fi
  mode=$(grep -o "cpu(s), [a-z0-9]* apic" "$log" | head -1 | awk '{print $2}')
  echo "      local APIC mode: $mode"
done
# iretq 到非规范地址（不检查直接进）：真机上（CI 的 Intel 和 AMD 的 KVM 机器上都看到过）在 ring 0 报 #GP，
# 这时 GS 已经是用户的，走 ak_bad_iret 的修复；TCG 在 ring 3 报。KVM 上要求 ring 0 的修复真的走到，
# AMD 也接受 ring 3（不同代的 CPU 可能不一样）
ring=$(grep -o "faulted in ring [03][a-z ]*" "$OUT/edge-2.log" | head -1)
if [[ $KVM -eq 1 && $ring == "faulted in ring 0 at iretq"* ]]; then
  pass "$VENDOR: iretq to a non-canonical rip faults in ring 0 with the user's GS, fixed up as a user fault"
elif [[ $KVM -eq 1 && $VENDOR == AuthenticAMD && $ring == "faulted in ring 3"* ]]; then
  pass "AMD: iretq to a non-canonical rip faults in ring 3 (an ordinary user fault)"
elif [[ $KVM -eq 1 ]]; then
  fail "$VENDOR iretq fault: $ring"
else
  skip "iretq to a non-canonical rip in ring 0 on real hardware: TCG faults in ring 3 ($ring); the bad-SS case above covers the ring-0 fixup"
fi
echo "      single steps reported on the first instruction of the SYSCALL entry: $(grep -o 'syscall entry ignored: [0-9]*' "$OUT/edge-2.log" | grep -o '[0-9]*$')"
if [[ $KVM -eq 1 ]]; then
  grep -q "cpu(s), x2apic apic" "$OUT/edge-2.log" && pass "x2APIC path (ICR MSR) for self-NMIs and NMI IPIs" || fail "KVM with -cpu host should use x2APIC: $(grep -o 'cpu(s), [a-z0-9]* apic' "$OUT/edge-2.log")"
  rc=0; edge 2 "$OUT/edge-xapic.log" "node=t edgetest=1 edgesecs=$SECS apic=xapic" || rc=$?
  check_edge "$OUT/edge-xapic.log" $rc "2 cpus, apic=xapic (MMIO ICR)"
else
  grep -q "cpu(s), xapic apic" "$OUT/edge-2.log" && pass "xAPIC path (MMIO ICR, saving ICR_HI around an NMI send) for self-NMIs and NMI IPIs" || fail "xapic mode"
  skip "x2APIC path: QEMU TCG does not emulate x2APIC (CI's KVM runners run it with -cpu host)"
fi
# FSGSBASE：CPU 有的话上面几轮的偏执入口用 rdgsbase / wrgsbase；再用 fsgsbase=off 跑一轮按值判断（rdmsr）的老路径
if grep -q "FSGSBASE on" "$OUT/edge-2.log"; then
  echo "      the runs above used FSGSBASE (the paranoid entries save and restore GS with rdgsbase / wrgsbase)"
  rc=0; edge 2 "$OUT/edge-nofsgs.log" "node=t edgetest=1 edgesecs=$SECS fsgsbase=off" || rc=$?
  ! grep -q "FSGSBASE on" "$OUT/edge-nofsgs.log" && check_edge "$OUT/edge-nofsgs.log" $rc "2 cpus, fsgsbase=off (the paranoid entries compare MSR_GS_BASE)" \
    || fail "fsgsbase=off still turned FSGSBASE on"
else
  skip "FSGSBASE: this CPU does not have it (the paranoid entries compare MSR_GS_BASE)"
fi

echo "== machine check (QEMU monitor mce): from user mode the process is killed, from kernel mode the kernel halts with a record"
IMG=$OUT/mce.img
truncate -s 0 "$IMG" && truncate -s 32M "$IMG"
log=$OUT/mce.log
sock=$OUT/mon-mce.sock
rm -f "$sock"
: >"$log"
# QEMU 只给 Intel family 6 model >= 14 的 CPU 模型做 MCA 广播（mce -b）：TCG 下把 max 的厂商和型号改成
# Intel 的（只影响这一次 QEMU），KVM 下 -cpu host 是什么就是什么（AMD 的跑不了广播，记为 SKIP）
MACCEL=("${ACCEL[@]}")
[[ $KVM -eq 0 ]] && MACCEL=(-accel tcg -cpu max,vendor=GenuineIntel,family=6,model=85,stepping=4)
set +e
timeout 600 qemu-system-x86_64 -machine q35 "${MACCEL[@]}" -smp 2 -m 256M -display none -no-reboot \
  -serial file:"$log" -monitor unix:"$sock",server,nowait -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel "$KERNEL" -append "node=t edgetest=mce mcepoll=500" \
  -drive file="$IMG",if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0,disable-modern=on 2>"$log.qemu" &
QP=$!
set -e
PIDS+=($QP)
waitlog() { for _ in $(seq 1 $(($2 * 10))); do grep -q "$1" "$log" 2>/dev/null && return 0; kill -0 $QP 2>/dev/null || return 1; sleep 0.1; done; return 1; }
# 状态：VAL | UC | EN | ADDRV（不带 PCC：处理器现场还能用），MCG_STATUS：RIPV | EIPV
MCI_USER=0xb400000000000000
waitlog "spinning on cpu1 in user mode; inject now" 300 || { cat "$log"; fail "mce: the user process did not start"; }
sleep 1
# -b：像 Intel 那样广播，别的 CPU 收到一份没有打开报告（EN）的银行
mon "$sock" "mce -b 1 1 $MCI_USER 0x3 0x5abc000 0" >"$log.mon" 2>&1 || true
BCAST=1
if grep -q "does not support MCA broadcast" "$log.mon"; then
  BCAST=0
  mon "$sock" "mce 1 1 $MCI_USER 0x3 0x5abc000 0" >>"$log.mon" 2>&1 || true
fi
# 等那一行写完：前面“inject now”那行也以“[edgetest] mce: ”开头，只等这个前缀会读到写了一半的行
waitlog "user process killed by the machine check, the kernel keeps running" 60 \
  && pass "#MC in user mode: $(grep -o 'process [0-9]* killed: machine check[^)]*)' "$log" | head -1), exit 135, kernel keeps running" \
  || { cat "$log" "$log.mon"; fail "mce from user mode"; }
waitlog "inject a corrected error now" 120 && grep -q "page 0x5abc000 poisoned: true, free: false" "$log" \
  && pass "bad page isolation: the page in the bank's address is out of service ($(grep -o 'poisoned pages: [0-9]*' "$log"))" \
  || { tail -20 "$log"; fail "poisoned page"; }
# 可纠正的错误：VAL | EN | ADDRV，没有 UC（不触发 #MC），轮询读到
mon "$sock" "mce 1 3 0x9400000000000000 0x0 0x4567000 0" >>"$log.mon" 2>&1 || true
waitlog "corrected errors seen by polling: [1-9]" 60 && grep -q "corrected error on cpu 1: bank 3 status=0x9400000000000000 addr=0x4567000" "$log" \
  && pass "a corrected error (no #MC) is found by polling the banks: $(grep -o 'corrected error on cpu 1: bank 3[^(]*' "$log" | head -1)" \
  || { tail -20 "$log"; cat "$log.mon"; fail "corrected error polling"; }
waitlog "all cpus idle in the kernel; inject now" 120 && grep -q "all cpus still answer NMIs: true" "$log" \
  && pass "after the user-mode #MC every cpu still answers NMIs" || { tail -20 "$log"; fail "cpus after mce"; }
if [[ $BCAST -eq 1 ]]; then
  ign=$(grep -o "without an enabled bank, ignored: [0-9]*" "$log" | grep -o "[0-9]*$")
  [[ ${ign:-0} -ge 1 ]] && pass "broadcast #MC (mce -b): the other cpu sees no enabled bank, ignores it and keeps running ($ign)" \
    || { tail -20 "$log"; fail "broadcast mce on the other cpu"; }
  # Monarch 会合：两个 CPU 都到了、按顺序读银行，没有等超时。会合只在 Intel 上做（AMD 每个 CPU 自己读），
  # TCG 下用的是 Intel 的型号；KVM 上 AMD 的机器有广播时记 SKIP
  if [[ $KVM -eq 1 && $VENDOR == AuthenticAMD ]]; then
    skip "broadcast #MC: the Monarch rendezvous is Intel only, this host is AMD ($(grep -o 'rendezvous rounds.*' "$log" | head -1))"
  else
  grep -qE "rendezvous rounds [1-9][0-9]*, last round 2 of 2 cpus arrived, monarch cpu [01], timeouts 0" "$log" \
    && pass "broadcast #MC: both cpus meet before reading the banks (Monarch rendezvous): $(grep -o 'rendezvous rounds.*' "$log" | head -1)" \
    || { grep "rendezvous" "$log"; fail "mce rendezvous"; }
  fi
else
  skip "broadcast #MC: QEMU does not broadcast machine checks on this cpu model (only Intel family 6 model >= 14)"
fi
sleep 1
# 广播时内核态的这一次也广播：两个 CPU 会合，cpu1 读到自己的银行、停机，cpu0 等停机的 NMI
if [[ $BCAST -eq 1 ]]; then
  mon "$sock" "mce -b 1 2 $MCI_USER 0x3 0x6789000 0" >>"$log.mon" 2>&1 || true
else
  mon "$sock" "mce 1 2 $MCI_USER 0x3 0x6789000 0" >>"$log.mon" 2>&1 || true
fi
rc=0; wait $QP || rc=$?
grep -q "CPU exception 18 (machine check)" "$log" && grep -q "machine check: bank 2 status=$MCI_USER addr=0x6789000" "$log" \
  && grep -q "crash record written to the node disk" "$log" && [[ $rc -ne 0 && $rc -ne 33 ]] \
  && pass "#MC in kernel mode: halts with the bank status and address printed, crash record on disk" \
  || { tail -30 "$log"; cat "$log.mon"; fail "mce from kernel mode (qemu exit $rc)"; }
grep -q "machine check" <<<"$($AKFS crash "$IMG")" && pass "the host tool reads the machine-check crash record (akfs crash)" || fail "akfs crash after mce: $($AKFS crash "$IMG" 2>&1 | head -5)"

echo "== kernel stack overflow and double faults (IST1, no triple fault)"
for kind in kstack stack dfault; do
  truncate -s 0 "$IMG" && truncate -s 32M "$IMG"
  rc=0; edge 2 "$OUT/crash-$kind.log" "node=t crashtest=$kind" -drive file="$IMG",if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0,disable-modern=on || rc=$?
  L=$OUT/crash-$kind.log
  case $kind in
    kstack) want="kernel stack overflow: kernel thread stack hit its guard page.*double fault, handled on IST1" ;;
    stack) want="kernel stack overflow: boot stack hit its guard page.*double fault, handled on IST1" ;;
    dfault) want="double fault: an exception while delivering another one \(handled on IST1\)" ;;
  esac
  grep -q "CPU exception 8 (double fault)" "$L" && grep -qE "$want" "$L" && grep -q "crash record written to the node disk" "$L" \
    && [[ $rc -ne 0 && $rc -ne 33 ]] && grep -q "double fault" <<<"$($AKFS crash "$IMG")" \
    && pass "crashtest=$kind: $(grep -m1 -oE 'kernel stack overflow: [a-z ]* hit its guard page|double fault: an exception while delivering another one' "$L") (double fault on IST1), record on disk" \
    || { tail -20 "$L"; fail "crashtest=$kind (qemu exit $rc)"; }
done

echo "kernel-edge-test: $NPASS passed, $NSKIP skipped"
