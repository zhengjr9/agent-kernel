#!/usr/bin/env bash
# 启动一个内核节点：COM1 → 控制台日志，COM2 → 控制面 TCP 网关。
# 用法：scripts/run-node.sh <节点名> [控制面地址:端口] [额外 qemu 参数...]
# 环境变量：AK_KERNEL 内核路径，AK_LOGDIR 日志目录，AK_CONSOLE=stdio 控制台输出到 stdout，
#           AK_NODE_TOKEN 加入集群的引导令牌（控制面开了 --node-token 时需要）。
# 有 /dev/kvm 时自动用 KVM 并透传宿主 CPU（嵌套虚拟化需要宿主开启 nested=1）。
set -euo pipefail
NAME=${1:?node name}
CP=${2:-127.0.0.1:7000}
shift $(( $# >= 2 ? 2 : 1 ))
ROOT=$(cd "$(dirname "$0")/.." && pwd)
KERNEL=${AK_KERNEL:-$ROOT/kernel/target/x86_64-unknown-none/release/ak-kernel}
LOGDIR=${AK_LOGDIR:-$ROOT/target/nodes}
mkdir -p "$LOGDIR"
CONSOLE="file:$LOGDIR/$NAME.log"
[[ "${AK_CONSOLE:-file}" == stdio ]] && CONSOLE=stdio   # 容器里把内核控制台打到 stdout
ACCEL=(-accel tcg -cpu max)
if [[ -w /dev/kvm ]]; then ACCEL=(-accel kvm -cpu host); fi
exec qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -m 256M -display none -no-reboot \
  -serial "$CONSOLE" \
  -chardev "socket,id=cp,host=${CP%:*},port=${CP##*:},reconnect=1" -serial chardev:cp \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel "$KERNEL" -append "node=$NAME${AK_NODE_TOKEN:+ token=$AK_NODE_TOKEN}" "$@"
