#!/usr/bin/env bash
# 嵌套虚拟化测试：内核作为 L1 hypervisor，开启硬件虚拟化后用 VMRUN 跑一个 L2 guest。
#
# 有 /dev/kvm 时用 KVM + 宿主 CPU（GitHub Actions 的 AMD EPYC 机器，kvm_amd nested=1）；
# 没有时用 QEMU TCG 的 `-cpu max`（模拟 AMD-V 和嵌套页表），保证任何机器都能跑。
# AK_NESTED_REQUIRE_KVM=1 时没有 KVM 直接失败（CI 的 nested-virt job 用它）。
# AK_CPUS=N 给虚拟机 N 个 CPU（默认 2：AMD 上两个 L2 guest 同时跑在两个 CPU 上；Intel 上 L2 沙箱只在
# 启动处理器上跑，其余 CPU 同时在跑调度器自检），内存 512 MiB（AMD 上够两个槽：模板加私有页池最多占一半），
# AK_KARGS="…" 追加内核命令行参数（比如 apic=xapic 不用 x2APIC）。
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
CPUS=${AK_CPUS:-2}
echo "== nested virtualization test ($MODE, $CPUS cpus)"
set +e
timeout 180 qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -smp "$CPUS" -m 512M -display none -no-reboot \
  -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel "$KERNEL" -append "node=nested-test selftest=1 vmtest=1 ${AK_KARGS:-}" > "$LOG" 2>&1
rc=$?
set -e
cat "$LOG"
if grep -q "\[vmtest\] PASS" "$LOG" && [[ $rc -eq 33 ]]; then
  echo "PASS: L2 guest ran under the kernel ($MODE): $(grep -o 'virt=[a-z]* l2=[a-z]*' "$LOG")"
  grep -qE "exits: (VMMCALL NPF|VMCALL EPT_VIOLATION) HLT" "$LOG" \
    && echo "PASS: L2 exits hypercall -> second-level page fault (memory isolated) -> HLT"
  grep -q "\[l2task\].*-> pass" "$LOG" \
    && echo "PASS: an AgentScript task ran inside the L2 sandbox, tool calls went back to L1"
  grep -qE "\[l2nmi\].* [1-9][0-9]* NMI exits handled in L1 -> pass" "$LOG" \
    && echo "PASS: NMIs that hit the L2 guest exit to L1 and are handled there ($(grep -oE '[0-9]+ NMI exits' "$LOG"))"
  if grep -q "virt=svm" "$LOG"; then
    # AMD：两个槽、第二个 guest 在 cpu 1 上，和第一个同时跑；guest 的长计算被时钟中断打断退出到 L1
    grep -qE "\[l2multi\] [2-9] slot\(s\): two guests at once \(max running [2-9]\), the second on cpu 1, [1-9][0-9]* timer-interrupt exits to L1, slot reusable: true -> pass" "$LOG" \
      && echo "PASS: two L2 guests at once on two cpus (own second-level page tables, pools and VMCBs), timer interrupts exit L2 to L1 ($(grep -oE '[0-9]+ timer-interrupt exits' "$LOG"))" \
      || { echo "FAIL: several L2 guests: $(grep '\[l2multi\]' "$LOG")"; exit 1; }
  else
    grep -q "\[l2multi\] skipped" "$LOG" && echo "SKIP: several L2 guests (Intel: one slot on the boot cpu)"
  fi
  grep -q "\[sched-test\] PASS" "$LOG" \
    && echo "PASS: scheduler self-test on $(grep -oE '[0-9]+ cpu\(s\) online' "$LOG") ($(grep -oE 'apic=[a-z0-9]+' "$LOG" | head -1)) next to the L2 sandbox"
  exit 0
fi
echo "FAIL: nested virtualization test (qemu exit $rc)"
exit 1
