#!/usr/bin/env bash
# 嵌套虚拟化测试：内核作为 L1 hypervisor，开启硬件虚拟化后用 VMRUN 跑一个 L2 guest。
#
# 有 /dev/kvm 时用 KVM + 宿主 CPU（GitHub Actions 的 AMD EPYC 机器，kvm_amd nested=1）；
# 没有时用 QEMU TCG 的 `-cpu max`（模拟 AMD-V 和嵌套页表），保证任何机器都能跑。
# AK_NESTED_REQUIRE_KVM=1 时没有 KVM 直接失败（CI 的 nested-virt job 用它）。
# AK_CPUS=N 给虚拟机 N 个 CPU（默认 2：AMD 上两个 L2 guest 同时跑在两个 CPU 上；Intel 上 L2 沙箱只在
# 启动处理器上跑，其余 CPU 同时在跑调度器自检），内存 512 MiB（AMD 上够两个槽：模板加私有页池最多占一半），
# AK_KARGS="…" 追加内核命令行参数（比如 apic=xapic 不用 x2APIC，l2vmx=single 让 Intel 用只在启动处理器上的老做法）；
# AK_L2VCPUS=N 是每个 L2 guest 的 vCPU 数（默认 2：guest 自己经模拟的 x2APIC 启动 AP，第二个任务加入在跑的 guest）。
# Intel 上每个 CPU 都 VMXON 成功时，几个 guest 也在不同的 CPU 上同时跑（VMCS 换 CPU 前 VMCLEAR）。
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
L2VCPUS=${AK_L2VCPUS:-2}
echo "== nested virtualization test ($MODE, $CPUS cpus)"
set +e
timeout 180 qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -smp "$CPUS" -m 512M -display none -no-reboot \
  -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel "$KERNEL" -append "node=nested-test selftest=1 vmtest=1 l2vcpus=$L2VCPUS ${AK_KARGS:-}" > "$LOG" 2>&1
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
  # Intel：每个 CPU 都 VMXON 了没有（KVM 的嵌套 VMX 上应该都行；l2vmx=single 强制老做法）
  if grep -q "virt=vmx" "$LOG"; then
    echo "    $(grep -m1 '^\[vmx\]  L2 guests' "$LOG")"
    if [[ " ${AK_KARGS:-} " != *" l2vmx=single "* && $CPUS -gt 1 ]]; then
      grep -q "^\[vmx\]  L2 guests on any cpu" "$LOG" \
        && echo "PASS: VMX on every cpu: L2 guests are not pinned, VMCS migrates with VMCLEAR/VMPTRLD" \
        || { echo "FAIL: VMX is not on every cpu: $(grep '^\[vmx\]' "$LOG")"; exit 1; }
    fi
  fi
  if grep -q "\[l2multi\] skipped" "$LOG"; then
    if [[ $CPUS -lt 2 ]] || grep -q "^\[vmx\]  L2 guests on the boot cpu only" "$LOG"; then
      echo "SKIP: several L2 guests at once ($(grep -o '\[l2multi\] skipped.*' "$LOG"))"
    else
      echo "FAIL: several L2 guests were skipped: $(grep '\[l2multi\]' "$LOG")"; exit 1
    fi
  else
    # 两个槽、第二个 guest 在 cpu 1 上，和第一个同时跑；guest 的长计算被时钟中断（Intel 上还有抢占定时器）打断退出到 L1
    grep -qE "\[l2multi\] [2-9] slot\(s\): two guests at once \(max running [2-9]\), the second on cpu 1, [1-9][0-9]* timer-interrupt exits to L1, slot reusable: true -> pass" "$LOG" \
      && echo "PASS: two L2 guests at once on two cpus (own second-level page tables, pools and VMCBs / VMCSs), timer interrupts exit L2 to L1 ($(grep -oE '[0-9]+ timer-interrupt exits' "$LOG"))" \
      || { echo "FAIL: several L2 guests: $(grep '\[l2multi\]' "$LOG")"; exit 1; }
  fi
  # 多 vCPU 的 guest：AP 经 INIT/SIPI 上线、vCPU 之间的 IPI、注入的中断、两个任务在同一个 guest 的两个 vCPU 上同时跑
  if [[ $L2VCPUS -ge 2 ]] && grep -q "guests run on the boot cpu only: 1 vCPU per guest" "$LOG"; then
    # Intel 上 guest 只在启动处理器上跑（l2vmx=single）：一个 guest 一个 vCPU
    grep -q "\[l2smp\] skipped" "$LOG" \
      && echo "SKIP: multi-vCPU L2 guest: guests run on the boot cpu only, so each guest gets one vCPU" \
      || { echo "FAIL: multi-vCPU L2 guest with guests on the boot cpu: $(grep '\[l2smp\]' "$LOG")"; exit 1; }
  elif [[ $L2VCPUS -ge 2 ]]; then
    grep -qE "\[l2smp\] [2-9] vCPUs per guest: AP online via INIT/SIPI \([1-9][0-9]* SIPI, [1-9] AP\(s\) online\), [1-9][0-9]* IPI\(s\) between vCPUs, [1-9][0-9]* interrupt\(s\) injected, two tasks on two vCPUs of one guest at once \(max [2-9]\), other namespace kept out: true, .* slot reusable: true -> pass" "$LOG" \
      && echo "PASS: a $L2VCPUS-vCPU L2 guest: the guest started its AP (INIT/SIPI through the emulated x2APIC), IPIs were injected, a second task ran on the AP next to the first ($(grep -oE '[0-9]+ TLB shootdown\(s\), [0-9]+ vCPU migration\(s\)' "$LOG"))" \
      || { echo "FAIL: multi-vCPU L2 guest: $(grep '\[l2smp\]' "$LOG")"; exit 1; }
  fi
  # guest 自己的本地 APIC 定时器（单次、周期、TSC-deadline、屏蔽）、ICR 和 LINT1 送的 NMI、ESR / LVT 错误中断；
  # guest 里的 sleep 用自己的定时器，不回到 L1
  grep -qE "\[l2timer\] guest APIC timer: l2timer: oneshot=ok periodic=ok\([0-9]+\) deadline=ok masked=ok nmi=1 lint1=1 esr=0x[0-9a-f]+ lvterr=1 divchg=ok\([0-9]+ms\) lowprio=(ok|skip); sleep 30 in the guest: slept [0-9]+ ms, 0 sleep call\(s\) to L1, .* -> pass" "$LOG" \
    && echo "PASS: the L2 guest kernel runs its own APIC timer (one-shot, periodic, TSC-deadline, masked, divide changed while counting), lowest-priority IPIs by processor priority, gets NMIs (ICR, LINT1) and LVT error interrupts, and sleeps on its timer ($(grep -oE '[0-9]+ timer expiries \([0-9]+ interrupt\(s\) injected\), [0-9]+ NMI\(s\) injected' "$LOG"))" \
    || { echo "FAIL: L2 guest timer / NMI: $(grep '\[l2timer\]' "$LOG")"; exit 1; }
  # Pod 的 CPU 定 guest 的 vCPU 数（2 个 CPU 时 2 → 2 个，1 个 CPU 时截到 1）
  # guest 只在启动处理器上跑时一个 guest 一个 vCPU：节点默认也是 1
  DEFV=$L2VCPUS
  grep -q "guests run on the boot cpu only: 1 vCPU per guest" "$LOG" && DEFV=1
  grep -qE "\[l2vcpus\] pod cpu 2 -> ([0-9])-vCPU guest \(expected \1: .*\), cpu 1 -> 1, no cpu -> $DEFV .* -> pass" "$LOG" \
    && echo "PASS: a pod's cpu sets its guest's vCPUs ($(grep -oE 'pod cpu 2 -> [0-9]-vCPU guest' "$LOG"), cpu 1 -> 1, none -> node default $DEFV)" \
    || { echo "FAIL: guest vCPUs from the pod's cpu: $(grep '\[l2vcpus\]' "$LOG")"; exit 1; }
  # 同一个 vCPU 上两个 Pod 的任务：guest 的两个线程按 guest 自己的 APIC 定时器抢占着轮流跑，工具调用各回各的宿主
  grep -qE "\[l2threads\] two tasks on one vCPU of a 1-vCPU guest: .* both progressing: true, [0-9]+ guest thread switch\(es\), [1-9][0-9]* by the guest's APIC timer \(time slice\), [2-9][0-9]* tool call\(s\) routed to their own task's L1 thread, slot reusable: true -> pass" "$LOG" \
    && echo "PASS: two pods' tasks share one guest vCPU: the guest kernel preempts them on its own APIC timer, each task's tool calls go to its own host ($(grep -oE '[0-9]+ by the guest.s APIC timer' "$LOG"))" \
    || { echo "FAIL: two tasks on one guest vCPU: $(grep '\[l2threads\]' "$LOG")"; exit 1; }
  # xAPIC 的 MMIO：guest 把 vCPU 0 切到 xAPIC 模式，定时器 / NMI 自检和 INIT / SIPI 都经 MMIO（L1 解码 mov、模拟）
  grep -qE "\[l2xapic\] guest switched vCPU 0 to xAPIC mode: l2xapic: base=0xfee00900 x2apic=false .*; [1-9][0-9]* MMIO access\(es\) emulated .* -> pass" "$LOG" \
    && grep -qE "\[l2xapic\] guest APIC timer: l2timer: oneshot=ok periodic=ok\([0-9]+\) deadline=ok masked=ok nmi=1 lint1=1 .* -> pass" "$LOG" \
    && echo "PASS: the guest's local APIC in xAPIC mode: timer, LVT, NMI, ESR and the ICR through emulated MMIO ($(grep -oE '[0-9]+ MMIO access\(es\)' "$LOG"), $(grep -oE '[0-9]+ SIPI\(s\) sent through the MMIO ICR' "$LOG"))" \
    || { echo "FAIL: xAPIC MMIO: $(grep '\[l2xapic\]' "$LOG")"; exit 1; }
  # guest 忙着时它的定时器：AMD 上 L1 临时改自己的 APIC 定时器把 guest 踢出来，Intel 上是 VMX 抢占定时器
  if grep -qE "\[l2tprec\] .* -> skip" "$LOG"; then
    echo "SKIP: busy guest timer precision ($(grep -o '\[l2tprec\].*' "$LOG"))"
  else
    grep -qE "\[l2tprec\] busy guest's TSC-deadline timer: l2tprec: late_us=[0-9,]+ max=[0-9]+ under_3ms=(8|9|10)/10; .* -> pass" "$LOG" \
      && echo "PASS: a busy guest's TSC-deadline timer fires within 3 ms at least 8 times out of 10 ($(grep -oE 'max=[0-9]+' "$LOG" | head -1) us late at most, $(grep -oE '[0-9]+ L1 timer kick\(s\)' "$LOG"))" \
      || { echo "FAIL: busy guest timer precision: $(grep '\[l2tprec\]' "$LOG")"; exit 1; }
  fi
  # par 的线在 guest 的另一个 vCPU 上
  if grep -q "\[l2par\] skipped" "$LOG"; then
    echo "SKIP: par lanes on the guest's other vCPUs ($(grep -o '\[l2par\] skipped.*' "$LOG"))"
  else
    grep -qE "\[l2par\] par in a 2-vCPU guest: [1-9] lane context\(s\) on another vCPU, [1-9][0-9]* tool call\(s\) from there, 3 tool call\(s\) from the lanes to the task's host -> pass" "$LOG" \
      && echo "PASS: par lanes ran on the guest's other vCPU, their tool calls went to the task's host" \
      || { echo "FAIL: par lanes in the guest: $(grep '\[l2par\]' "$LOG")"; exit 1; }
  fi
  # AMD：guest 的 AP 先试 16 位实模式的蹦床（Intel 上和 l2tramp=0 时走半虚拟化的启动记录）。
  # 上面的多 vCPU 检查已经要求 AP 上线；这里报告 AP 是怎么上线的：实模式蹦床，还是蹦床不行时退回的启动记录。
  # 两条路都不通时上面那项就失败了。蹦床还没在真实的 AMD 上跑过，所以 KVM 上退回启动记录只是警告（GitHub 的
  # ::warning 注解），不让 CI 失败；l2tramp=spin 时要求看门狗把卡在蹦床里的 AP 退回启动记录
  if grep -q "virt=svm" "$LOG" && [[ $L2VCPUS -ge 2 && " ${AK_KARGS:-} " != *" l2tramp=0 "* ]]; then
    FB=$(grep -oE "an AP started in real mode: .*; APs use the paravirtual boot record" "$LOG" | head -1 || true)
    FB=${FB#an AP started in real mode: }; FB=${FB%; APs use the paravirtual boot record}
    if [[ " ${AK_KARGS:-} " == *" l2tramp=spin "* && $MODE == tcg ]]; then
      [[ $FB == *"still in the trampoline after"* ]] \
        && echo "PASS: an AP stuck in the real-mode trampoline (canary jmp \$) was restarted from the paravirtual boot record by the watchdog ($FB)" \
        || { echo "FAIL: the trampoline watchdog did not restart a stuck AP: $(grep -E '\[l2vcpus\]|an AP started in real mode|trampoline canary' "$LOG")"; exit 1; }
    elif grep -qE "\[l2vcpus\] .*APs started from the real-mode trampoline so far: [1-9]" "$LOG"; then
      echo "PASS: the guest's APs started in 16-bit real mode from its trampoline ($(grep -oE 'real-mode trampoline so far: [0-9]+' "$LOG"))"
    elif grep -q "real-mode AP trampoline off: physical page" "$LOG"; then
      echo "SKIP: real-mode AP trampoline ($(grep -o 'physical page [0-9a-fx]* is in use' "$LOG")); the AP came up through the paravirtual boot record"
    elif [[ -n $FB ]]; then
      echo "SKIP: real-mode AP trampoline: $FB (the AP came up through the paravirtual boot record)"
      if [[ $MODE == kvm ]]; then
        echo "::warning title=nested-test::AMD KVM: the guest AP did not start from the real-mode trampoline ($FB); it came up through the paravirtual boot record"
      fi
    else
      echo "SKIP: the real-mode AP trampoline was not tried (the guest did not write it); the AP came up through the paravirtual boot record"
      if [[ $MODE == kvm ]]; then
        echo "::warning title=nested-test::AMD KVM: the real-mode AP trampoline was not tried"
      fi
    fi
  fi
  # guest 里的任务做检查点（和 L1 同一个格式，比邮箱大的分块送），L1 和 guest 互相从对方的检查点接着跑
  grep -qE "\[l2ckpt\] guest checkpoints: 6 of [0-9]+ bytes \(in chunks through the mailbox\) -> true; L1 resumed a guest checkpoint: 5 tool call\(s\) left -> true; the guest resumed an L1 checkpoint: 4 call\(s\) left -> true; a bad checkpoint restarted the guest task: .* -> true; .* -> pass" "$LOG" \
    && echo "PASS: tasks in the L2 guest checkpoint in the L1 format (a $(grep -oE 'guest checkpoints: 6 of [0-9]+' "$LOG" | grep -oE '[0-9]+$')-byte state in chunks), L1 resumes a guest checkpoint and the guest an L1 one, a bad checkpoint restarts the guest task" \
    || { echo "FAIL: L2 checkpoints: $(grep '\[l2ckpt\]' "$LOG")"; exit 1; }
  grep -q "\[sched-test\] PASS" "$LOG" \
    && echo "PASS: scheduler self-test on $(grep -oE '[0-9]+ cpu\(s\) online' "$LOG") ($(grep -oE 'apic=[a-z0-9]+' "$LOG" | head -1)) next to the L2 sandbox"
  exit 0
fi
echo "FAIL: nested virtualization test (qemu exit $rc)"
exit 1
