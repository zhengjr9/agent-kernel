#!/usr/bin/env bash
# 嵌套虚拟化测试：内核作为 L1 hypervisor，开启硬件虚拟化后用 VMRUN 跑一个 L2 guest。
#
# 有 /dev/kvm 时用 KVM + 宿主 CPU（GitHub Actions 的 AMD EPYC 机器，kvm_amd nested=1）；
# 没有时用 QEMU TCG 的 `-cpu max`（模拟 AMD-V 和嵌套页表），保证任何机器都能跑。
# AK_NESTED_REQUIRE_KVM=1 时没有 KVM 直接失败（CI 的 nested-virt job 用它）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
KERNEL=${AK_KERNEL:-$ROOT/kernel/target/x86_64-unknown-none/release/ak-kernel}
mkdir -p "$ROOT/target"
LOG=$ROOT/target/nested.log
if [[ -w /dev/kvm ]]; then
  ACCEL=(-accel kvm -cpu host); MODE=kvm
elif [[ "${AK_NESTED_REQUIRE_KVM:-0}" == 1 ]]; then
  echo "FAIL: /dev/kvm not available"; exit 1
else
  ACCEL=(-accel tcg -cpu max); MODE=tcg
fi
echo "== nested virtualization test ($MODE)"
set +e
timeout 120 qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -m 256M -display none -no-reboot \
  -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel "$KERNEL" -append "node=nested-test selftest=1 vmtest=1" > "$LOG" 2>&1
rc=$?
set -e
cat "$LOG"
if grep -q "\[vmtest\] PASS" "$LOG" && [[ $rc -eq 33 ]]; then
  echo "PASS: L2 guest ran under the kernel ($MODE): $(grep -o 'virt=[a-z]* l2=[a-z]*' "$LOG")"
  grep -qE "exits: (VMMCALL NPF|VMCALL EPT_VIOLATION) HLT" "$LOG" \
    && echo "PASS: L2 exits hypercall -> second-level page fault (memory isolated) -> HLT"
  grep -q "\[l2task\].*-> pass" "$LOG" \
    && echo "PASS: an AgentScript task ran inside the L2 sandbox, tool calls went back to L1"
  exit 0
fi
echo "FAIL: nested virtualization test (qemu exit $rc)"
exit 1
