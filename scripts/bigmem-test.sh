#!/usr/bin/env bash
# 大内存的内核测试（QEMU TCG，不需要控制面，不用端口）：内核的虚拟地址布局和物理内存有多大无关。
#   - QEMU 给虚拟机 600 GiB、2 TiB 的内存（`memory-backend-ram,reserve=off`：宿主机上按需分配，
#     只占虚拟机碰过的页，几十 MiB），2 TiB 时 `-cpu max,phys-bits=44`（TCG 默认只有 40 位，1 TiB）；
#   - `memtest=1`（memtest.rs）：内核栈区在高半区自己的 PML4 项里，栈都有保护区、进程的页表里是同一个映射、
#     没有一块退回到堆上；直接映射覆盖全部内存（1 GiB 页；`gbpages=off` 时全用 2 MiB 页），
#     512 GiB 以上的页帧分得出来、读写得了；帧分配器的位图在 4 GiB 以上的物理内存里、不在堆上；
#     进程的页表里没有直接映射；堆扩展只在 512 GiB 以下；
#   - 同一次开机接着跑 `selftest=1`（帧分配器、W^X 页表、写时复制、ring 3 进程、每个 CPU 上的用户程序……）；
#   - 600 GiB 上 `crashtest=kstack`：内核线程栈溢出踩到保护区，经双重错误报“内核栈溢出”、写崩溃记录，
#     不是悄悄踩坏内存；
#   - 512 MiB 的对照：同样的布局、同样的检查。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
KERNEL=kernel/target/x86_64-unknown-none/release/ak-kernel
AKFS=./target/release/akfs
OUT=$ROOT/target/bigmem-test
NPASS=0
pass() { printf '  PASS %s\n' "$1"; NPASS=$((NPASS + 1)); }
fail() { printf '  FAIL %s\n' "$1"; exit 1; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
mkdir -p "$OUT"

# big <内存> <CPU 数> <-cpu 参数> <日志> <命令行> [额外 qemu 参数...]：跑到 QEMU 自己退出，返回退出码
big() {
  local mem=$1 n=$2 cpu=$3 log=$4 cmdline=$5; shift 5
  set +e
  timeout 600 qemu-system-x86_64 -machine q35,memory-backend=ram0 -object "memory-backend-ram,id=ram0,size=$mem,reserve=off" \
    -accel tcg -cpu "$cpu" -smp "$n" -m "$mem" -display none -no-reboot \
    -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 -kernel "$KERNEL" -append "$cmdline" "$@" >"$log" 2>&1
  local rc=$?
  set -e
  return $rc
}

memtest() { # memtest <名字> <内存> <CPU 数> <-cpu 参数> <检查数> [命令行附加]
  local name=$1 mem=$2 n=$3 cpu=$4 want=$5 extra=${6:-}
  local log=$OUT/$name.log
  rc=0; big "$mem" "$n" "$cpu" "$log" "node=t memtest=1 selftest=1 $extra" -device virtio-rng-pci || rc=$?
  if [[ $rc -eq 33 ]] && grep -q "\[memtest\] large memory: $want/$want pass" "$log" \
    && grep -q "\[selftest\] memory + user mode: 28/28 pass" "$log"; then
    pass "$name: memtest $want/$want + selftest 28/28 on $n cpu(s)"
    grep -E "^\[mem\]  (ram|4-level)" "$log" | sed 's/^/      /' | cut -c1-190
    grep -E "^\[memtest\] ok   (kernel stacks have|a kernel thread|the direct map|frame bitmap for|frames above)" "$log" \
      | sed 's/^\[memtest\] ok   /      /' | cut -c1-220
  else
    grep -E "\[memtest\]|\[selftest\] (FAIL|memory)|!!!|qemu-system" "$log" | grep -v "ok  " || tail -20 "$log"
    fail "$name (qemu exit $rc)"
  fi
}

echo "== same layout on a small machine"
memtest small-512M 512M 2 max 5

echo "== 600 GiB (more than the old 448 GiB stack area and the old 512 GiB frame limit)"
memtest big-600G 600G 2 max 8
L=$OUT/big-600G.log
grep -qE "identity map up to 0x9680000000 \(598 x 1 GiB \+ 0 x 2 MiB pages above 4 GiB\)" "$L" \
  && pass "600 GiB: the direct map uses 1 GiB pages up to the top of memory" || fail "1 GiB pages: $(grep '4-level' "$L")"
memtest big-600G-2m 600G 1 max 8 gbpages=off
grep -qE "\(0 x 1 GiB \+ [0-9]+ x 2 MiB pages above 4 GiB\)" "$OUT/big-600G-2m.log" \
  && pass "600 GiB with gbpages=off: the direct map falls back to 2 MiB pages" || fail "gbpages=off"

echo "== 2 TiB (phys-bits=44), 4 cpus"
memtest big-2T 2T 4 max,phys-bits=44 8

echo "== kernel thread stack overflow on a 600 GiB machine: guard page, double fault on IST1, crash record"
IMG=$OUT/crash.img
truncate -s 0 "$IMG" && truncate -s 32M "$IMG"
L=$OUT/crash-kstack.log
rc=0; big 600G 2 max "$L" "node=t crashtest=kstack" \
  -drive file="$IMG",if=none,format=raw,id=d0 -device virtio-blk-pci,drive=d0,disable-modern=on || rc=$?
grep -q "CPU exception 8 (double fault)" "$L" \
  && grep -qE "kernel stack overflow: kernel thread stack hit its guard page at 0xffff[89a-f][0-9a-f]+ .*double fault, handled on IST1" "$L" \
  && grep -q "crash record written to the node disk" "$L" && [[ $rc -ne 0 && $rc -ne 33 ]] \
  && grep -q "double fault" <<<"$($AKFS crash "$IMG")" \
  && pass "crashtest=kstack at 600 GiB: $(grep -m1 -oE 'kernel thread stack hit its guard page at 0x[0-9a-f]+' "$L"), record on disk (akfs crash)" \
  || { tail -20 "$L"; fail "crashtest=kstack at 600 GiB (qemu exit $rc)"; }

echo "bigmem-test: $NPASS passed"
