#!/usr/bin/env bash
# akv 和 etcd 在同一台机器上的对照压测：两边都是 3 个副本、各自的数据目录在同一块盘上、都开着 fsync。
# 同一时间只有一个集群在跑（另一个用 SIGSTOP 停住），免得抢 CPU。
#
#   ETCD_BIN=/path/to/etcd ETCD_BENCH=/path/to/benchmark scripts/akv-bench.sh
#
# 两边都测两条路：用 akv-bench 打 etcd v3 的 JSON 网关接口，用 etcd 官方的 benchmark 工具走 gRPC
# （设了 ETCD_BENCH 时；akv 的 gRPC 和 JSON 网关在同一个端口上）。输出一张 Markdown 表。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build -q --release -p ak-kv
AKV=$PWD/target/release/akv
BENCH=$PWD/target/release/akv-bench
W=$PWD/target/akv-bench
rm -rf "$W"
mkdir -p "$W"
PIDS_A=""; PIDS_E=""
cleanup() { kill -CONT $PIDS_A $PIDS_E 2>/dev/null || true; kill $PIDS_A $PIDS_E 2>/dev/null || true; }
trap cleanup EXIT
SCALE=${SCALE:-1}

CL="1=http://127.0.0.1:25001,2=http://127.0.0.1:25011,3=http://127.0.0.1:25021"
for i in 0 1 2; do
  "$AKV" --name $((i + 1)) --data-dir "$W/a$i" --listen-client-urls "http://127.0.0.1:$((25000 + i * 10))" \
    --listen-peer-urls "http://127.0.0.1:$((25001 + i * 10))" --initial-cluster "$CL" 2>"$W/akv$i.log" &
  PIDS_A="$PIDS_A $!"
done
AK=127.0.0.1:25000,127.0.0.1:25010,127.0.0.1:25020
if [[ -n "${ETCD_BIN:-}" ]]; then
  EC="e1=http://127.0.0.1:25101,e2=http://127.0.0.1:25111,e3=http://127.0.0.1:25121"
  for i in 0 1 2; do
    "$ETCD_BIN" --name "e$((i + 1))" --data-dir "$W/e$i" --listen-client-urls "http://127.0.0.1:$((25100 + i * 10))" \
      --advertise-client-urls "http://127.0.0.1:$((25100 + i * 10))" --listen-peer-urls "http://127.0.0.1:$((25101 + i * 10))" \
      --initial-advertise-peer-urls "http://127.0.0.1:$((25101 + i * 10))" --initial-cluster "$EC" \
      --initial-cluster-state new --quota-backend-bytes 8589934592 >"$W/etcd$i.log" 2>&1 &
    PIDS_E="$PIDS_E $!"
  done
fi
ET=127.0.0.1:25100,127.0.0.1:25110,127.0.0.1:25120
sleep 4

only_akv() { [[ -n "$PIDS_E" ]] && kill -STOP $PIDS_E; kill -CONT $PIDS_A; sleep 0.5; }
only_etcd() { kill -STOP $PIDS_A; kill -CONT $PIDS_E; sleep 0.5; }

# akv-bench 的一行 → "每秒 | 平均 | p99"
fmt_ours() { sed -E 's/.*requests_per_sec=([0-9]+).*avg_ms=([0-9.]+).*p99_ms=([0-9.]+).*/\1 | \2 ms | \3 ms/'; }
fmt_grpc() {
  awk '/Requests\/sec/ {r=$2} /Average/ {a=$2*1000} /99% in/ {p=$3*1000} END {printf "%d | %.3f ms | %.3f ms\n", r, a, p}'
}

row() { # row 名字 akv-bench 参数… -- etcd benchmark 参数…
  local name=$1; shift
  local ours=() grpc=() side=ours
  for a in "$@"; do
    if [[ $a == -- ]]; then side=grpc; continue; fi
    if [[ $side == ours ]]; then ours+=("$a"); else grpc+=("$a"); fi
  done
  only_akv
  local a; a=$("$BENCH" --endpoints "$AK" "${ours[@]}" | fmt_ours)
  local ag="- | - | -" eg="- | - | -" eb="- | - | -"
  if [[ -n "${ETCD_BENCH:-}" ]]; then
    ag=$("$ETCD_BENCH" --endpoints="$AK" "${grpc[@]}" 2>&1 | fmt_grpc)
  fi
  if [[ -n "$PIDS_E" ]]; then
    only_etcd
    eg=$("$BENCH" --endpoints "$ET" "${ours[@]}" | fmt_ours)
    if [[ -n "${ETCD_BENCH:-}" ]]; then
      eb=$("$ETCD_BENCH" --endpoints="$ET" "${grpc[@]}" 2>&1 | fmt_grpc)
    fi
  fi
  printf '| %s | %s | %s | %s | %s |\n' "$name" "$a" "$ag" "$eg" "$eb"
}

T=$((100000 * SCALE))
curl -s -m 5 http://127.0.0.1:25000/v3/kv/put -XPOST -d '{"key":"Zm9v","value":"YmFy"}' >/dev/null || true
[[ -n "$PIDS_E" ]] && curl -s -m 5 http://127.0.0.1:25100/v3/kv/put -XPOST -d '{"key":"Zm9v","value":"YmFy"}' >/dev/null || true
echo "| 场景 | akv 网关 每秒 | 平均 | p99 | akv gRPC 每秒 | 平均 | p99 | etcd 网关 每秒 | 平均 | p99 | etcd gRPC 每秒 | 平均 | p99 |"
echo "|---|---|---|---|---|---|---|---|---|---|---|---|---|"
row "写，1 个客户端" --clients 1 --total $((3000 * SCALE)) put --key-size 8 --val-size 256 \
  -- --conns=1 --clients=1 put --key-size=8 --val-size=256 --total=$((3000 * SCALE)) --key-space-size=100000
row "写，100 个客户端" --clients 100 --total $T put --key-size 8 --val-size 256 \
  -- --conns=100 --clients=100 put --key-size=8 --val-size=256 --total=$T --key-space-size=100000
row "写，1000 个客户端" --clients 1000 --total $((2 * T)) put --key-size 8 --val-size 256 \
  -- --conns=100 --clients=1000 put --key-size=8 --val-size=256 --total=$((2 * T)) --key-space-size=100000
row "比较后写的事务，100 个客户端" --clients 100 --total $T txn-put --key-size 8 --val-size 256 \
  -- --conns=100 --clients=100 txn-put --key-size=8 --val-size=256 --total=$T --key-space-size=100000
row "线性一致读，1 个客户端" --clients 1 --total $((5000 * SCALE)) range --key foo --consistency l \
  -- --conns=1 --clients=1 range foo --consistency=l --total=$((5000 * SCALE))
row "线性一致读，100 个客户端" --clients 100 --total $((2 * T)) range --key foo --consistency l \
  -- --conns=100 --clients=100 range foo --consistency=l --total=$((2 * T))
row "线性一致读，1000 个客户端" --clients 1000 --total $((2 * T)) range --key foo --consistency l \
  -- --conns=100 --clients=1000 range foo --consistency=l --total=$((2 * T))
row "本地读（serializable），100 个客户端" --clients 100 --total $((2 * T)) range --key foo --consistency s \
  -- --conns=100 --clients=100 range foo --consistency=s --total=$((2 * T))
