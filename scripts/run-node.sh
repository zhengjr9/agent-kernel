#!/usr/bin/env bash
# 启动一个内核节点：COM1 → 控制台日志，COM2（或 AK_NET=1 时的 virtio-net 网卡）→ 控制面网关。
# 用法：scripts/run-node.sh <节点名> [控制面地址:端口] [额外 qemu 参数...]
# 环境变量：AK_KERNEL 内核路径，AK_LOGDIR 日志目录，AK_CONSOLE=stdio 控制台输出到 stdout，
#           AK_NODE_TOKEN 加入集群的引导令牌（控制面开了 --node-token 时需要），
#           AK_NET=1 用 virtio-net 网卡 + TCP/IP 连控制面（节点有 IP，Agent 能用 http 工具），
#           AK_HOSTFWD="tcp:127.0.0.1:P-:NODEPORT …" 再把宿主机的端口转到节点的上联地址（QEMU user 网络的 hostfwd），
#           AK_PODNET=127.0.0.1:47100 再加一块网卡接到这台宿主机的 Pod 网络交换机（akd --pod-net 或 ak-podnet），
#           交换机之间经覆盖网络互联时，不同宿主机上的节点也直连；交换机在别的机器上时用 AK_PODNET_LOCAL=本机地址，
#           AK_PODNET_NAME=名字 给 Pod 网络起名字（默认 l2；名字不同的节点不直连，经控制面转发），
#           AK_DISK=节点磁盘镜像（没有就建一个 AK_DISK_SIZE 大小的，默认 64M）给 hostPath / local 卷用，
#           AK_SWAP=交换区盘镜像（没有就建一个 AK_SWAP_SIZE 大小的，默认 128M，第 0 页写上签名 AKSWAP01）：
#           内核把冷的匿名页换到上面（Kubernetes 的 LimitedSwap，见 kernel/src/linuxswap.rs），
#           AK_CPUS=N 给虚拟机 N 个 CPU（默认 1；内核把它们都启动起来，任务槽默认也是 N），
#           AK_SLOTS=N 任务槽数（内核命令行 slots=N，默认等于 CPU 数），AK_MEM=虚拟机内存（默认 256M；内核按 PVH 内存表管理全部内存），
#           AK_KARGS="…" 追加到内核命令行的参数（比如 irq=poll 关掉中断、apic=xapic 不用 x2APIC），
#           AK_LINK=vsock 控制面链路走 virtio-vsock（宿主机要有 /dev/vhost-vsock，再跑 scripts/vsock-bridge.py
#           把 vsock 端口 AK_VSOCK_PORT（默认 7001）转到网关），AK_VSOCK_CID 指定 guest CID（默认按节点名算）。
# 每个节点都带一个 virtio-rng（内核随机数的种子），关机走 ACPI（akctl node poweroff 让 QEMU 正常退出）。
#           AK_SYMS=0 不给内核符号表（默认用 nm 从内核映像生成，经 -initrd 交给内核，崩溃回溯带函数名）。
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
FIRST=${CP%%,*}
CPHOST=${FIRST%:*}
CPPORT=${FIRST##*:}
if [[ "${AK_LINK:-}" == vsock ]]; then
  # vsock 链路：guest 连宿主机（CID 2）的 AK_VSOCK_PORT，vsock-bridge.py 把它转到网关
  H=$(printf '%s' "$NAME" | cksum | awk '{print $1}')
  CID=${AK_VSOCK_CID:-$((1000 + H % 60000))}
  LINK=(-serial null -device "vhost-vsock-pci,guest-cid=$CID")
  CMDLINE="node=$NAME vsock=${AK_VSOCK_PORT:-7001}"
elif [[ "${AK_NET:-0}" == 1 ]]; then
  # 网络模式：virtio-net 网卡接 QEMU user 网络（DHCP 给 10.0.2.15，10.0.2.2 是宿主机），
  # 控制面链路走 TCP（内核命令行 cp=IP:端口[,IP:端口…]），COM2 不接。
  # 多个地址（高可用的多个副本）时，内核连不上或被拒绝就换下一个。
  CPS=()
  IFS=',' read -ra ADDRS <<<"$CP"
  for a in "${ADDRS[@]}"; do
    h=${a%:*}; p=${a##*:}
    case "$h" in
      127.*|localhost) ip=10.0.2.2 ;;
      *[!0-9.]*) ip=$(getent ahostsv4 "$h" | awk 'NR==1{print $1}') ;;
      *) ip=$h ;;
    esac
    [[ "$ip" == 127.* ]] && ip=10.0.2.2
    CPS+=("$ip:$p")
  done
  # AK_HOSTFWD="tcp:127.0.0.1:16230-:30180 udp:127.0.0.1:16231-:30181"：宿主机的端口转到节点的上联地址
  # （测节点自己的地址上的 NodePort 用）
  FWD=""
  for f in ${AK_HOSTFWD:-}; do FWD="$FWD,hostfwd=$f"; done
  LINK=(-serial null -netdev "user,id=n0$FWD" -device virtio-net-pci,netdev=n0,disable-modern=on,romfile=)
  CMDLINE="node=$NAME cp=$(IFS=,; echo "${CPS[*]}")"
else
  # 串口链路只能接一个控制面地址（取第一个）
  LINK=(-chardev "socket,id=cp,host=$CPHOST,port=$CPPORT,reconnect=1" -serial chardev:cp)
  CMDLINE="node=$NAME"
fi
PODNET=()
if [[ -n "${AK_PODNET:-}" ]]; then
  # Pod 网络：QEMU 把以太网帧经 UDP 发给 akd 的交换机；本地端口和 MAC 都按节点名算，节点之间不冲突。
  # MAC 前缀 52:54:00:a4 让内核认出这是 Pod 网卡。
  H=$(printf '%s' "$NAME" | cksum | awk '{print $1}')
  LPORT=${AK_PODNET_PORT:-$((47200 + H % 700))}
  MAC=$(printf '52:54:00:a4:%02x:%02x' $(( (H >> 8) % 256 )) $(( H % 256 )))
  SWHOST=${AK_PODNET%:*}; SWPORT=${AK_PODNET##*:}
  LHOST=${AK_PODNET_LOCAL:-127.0.0.1}
  PODNET=(-netdev "dgram,id=pod,local.type=inet,local.host=$LHOST,local.port=$LPORT,remote.type=inet,remote.host=$SWHOST,remote.port=$SWPORT"
          -device "virtio-net-pci,netdev=pod,disable-modern=on,romfile=,mac=$MAC")
  [[ -n "${AK_PODNET_NAME:-}" ]] && CMDLINE="$CMDLINE podnet=$AK_PODNET_NAME"
fi
DISK=()
if [[ -n "${AK_DISK:-}" ]]; then
  [[ -f "$AK_DISK" ]] || truncate -s "${AK_DISK_SIZE:-64M}" "$AK_DISK"
  DISK=(-drive "file=$AK_DISK,if=none,format=raw,id=disk0" -device "virtio-blk-pci,drive=disk0,disable-modern=on")
fi
if [[ -n "${AK_SWAP:-}" ]]; then
  if [[ ! -f "$AK_SWAP" ]]; then
    truncate -s "${AK_SWAP_SIZE:-128M}" "$AK_SWAP"
    printf 'AKSWAP01' | dd of="$AK_SWAP" conv=notrunc status=none
  fi
  DISK+=(-drive "file=$AK_SWAP,if=none,format=raw,id=swap0" -device "virtio-blk-pci,drive=swap0,disable-modern=on")
fi
SYMS=()
if [[ "${AK_SYMS:-1}" != 0 ]] && "$ROOT/scripts/kernel-syms.sh" "$KERNEL" "$LOGDIR/$NAME.syms" 2>/dev/null; then
  SYMS=(-initrd "$LOGDIR/$NAME.syms")
fi
[[ -n "${AK_SLOTS:-}" ]] && CMDLINE="$CMDLINE slots=$AK_SLOTS"
[[ -n "${AK_KARGS:-}" ]] && CMDLINE="$CMDLINE $AK_KARGS"
exec qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -smp "${AK_CPUS:-1}" -m "${AK_MEM:-256M}" -display none -no-reboot \
  -serial "$CONSOLE" "${LINK[@]}" "${PODNET[@]}" "${DISK[@]}" -device virtio-rng-pci \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel "$KERNEL" "${SYMS[@]}" -append "$CMDLINE${AK_NODE_TOKEN:+ token=$AK_NODE_TOKEN}" "$@"
