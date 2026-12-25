#!/usr/bin/env bash
# 嵌套虚拟化测试：在 KVM 上用宿主 CPU 启动内核，内核作为 L1 hypervisor 开启 VMX。
# 没有 /dev/kvm 时跳过（退出码 0），方便在任何机器上跑。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
KERNEL=${AK_KERNEL:-$ROOT/kernel/target/x86_64-unknown-none/release/ak-kernel}
mkdir -p "$ROOT/target"
LOG=$ROOT/target/nested.log
if [[ ! -w /dev/kvm ]]; then
  echo "SKIP: /dev/kvm not available, nested virtualization not testable here"
  exit 0
fi
set +e
timeout 60 qemu-system-x86_64 -machine q35 -accel kvm -cpu host -m 256M -display none -no-reboot \
  -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel "$KERNEL" -append "node=nested-test selftest=1 vmtest=1" > "$LOG" 2>&1
rc=$?
set -e
cat "$LOG"
[[ $rc -eq 33 ]] || { echo "FAIL: kernel selftest under KVM (qemu exit $rc)"; exit 1; }
if grep -q "state=on" "$LOG"; then
  echo "PASS: VMXON succeeded, kernel is running as an L1 hypervisor"
else
  echo "NOTE: VMX not available to the guest ($(grep -o 'state=[a-z]*' "$LOG"))"
fi
if grep -q "\[vmtest\] PASS" "$LOG"; then
  echo "PASS: L2 guest launched and exited back to the kernel"
fi
