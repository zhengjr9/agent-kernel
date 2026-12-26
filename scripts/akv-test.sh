#!/usr/bin/env bash
# akv 的集成测试：起 3 个副本（真实进程、真实 fsync、本机 TCP），测读写、线性一致读、杀主副本、
# 重启追日志、全部重启后数据还在、快照追赶、租约过期和续期、watch、成员增减（learner 加入、提升、
# 删除）、换主、WAL 尾巴写坏。设了 ETCD_BIN（etcd 3.6 的可执行文件）时，还会起一个 etcd 集群，
# 用 scripts/akv-compat.py 对两边发同样的请求，比较回答。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build -q --release -p ak-kv
AKV=target/release/akv
BENCH=target/release/akv-bench
W=target/akv-test
rm -rf "$W"
mkdir -p "$W"
PASS=0
pass() { printf '  PASS %s\n' "$1"; PASS=$((PASS + 1)); }
fail() { printf '  FAIL %s\n' "$1"; kill_all; exit 1; }
declare -A PID
cport() { echo $((24000 + $1 * 10)); }
pport() { echo $((24001 + $1 * 10)); }
CLUSTER="1=http://127.0.0.1:$(pport 1),2=http://127.0.0.1:$(pport 2),3=http://127.0.0.1:$(pport 3)"
CLIENTS="1=http://127.0.0.1:$(cport 1),2=http://127.0.0.1:$(cport 2),3=http://127.0.0.1:$(cport 3)"
start() { # start N [额外参数]
  local n=$1; shift
  "$AKV" --name "${NAME:-$n}" --data-dir "$W/d$n" --listen-client-urls "http://127.0.0.1:$(cport "$n")" \
    --listen-peer-urls "http://127.0.0.1:$(pport "$n")" --initial-cluster "${INITIAL:-$CLUSTER}" \
    --initial-cluster-clients "$CLIENTS" "$@" 2>>"$W/akv$n.log" &
  PID[$n]=$!
}
stop() { kill -9 "${PID[$1]}" 2>/dev/null || true; wait "${PID[$1]}" 2>/dev/null || true; }
kill_all() { for n in "${!PID[@]}"; do kill -9 "${PID[$n]}" 2>/dev/null || true; done; [[ -n "${EPIDS:-}" ]] && kill $EPIDS 2>/dev/null || true; }
trap kill_all EXIT
b64() { printf '%s' "$1" | base64 -w0; }
post() { curl -s -m 10 "http://127.0.0.1:$(cport "$1")$2" -XPOST -d "$3"; }
put() { post "$1" /v3/kv/put "{\"key\":\"$(b64 "$2")\",\"value\":\"$(b64 "$3")\"}"; }
get() { # get N KEY [serializable] → 值（没有就是空）
  local s=""; [[ "${3:-}" == s ]] && s=',"serializable":true'
  post "$1" /v3/kv/range "{\"key\":\"$(b64 "$2")\"$s}" | python3 -c 'import sys,json,base64; d=json.load(sys.stdin); k=d.get("kvs"); print(base64.b64decode(k[0]["value"]).decode() if k else "")'
}
count() { # count N PREFIX [serializable]
  local s=""; [[ "${3:-}" == s ]] && s=',"serializable":true'
  local end; end=$(python3 -c 'import sys,base64; p=sys.argv[1].encode(); print(base64.b64encode(p[:-1]+bytes([p[-1]+1])).decode())' "$2")
  post "$1" /v3/kv/range "{\"key\":\"$(b64 "$2")\",\"range_end\":\"$end\",\"count_only\":true$s}" | python3 -c 'import sys,json; print(json.load(sys.stdin).get("count","0"))'
}
status() { post "$1" /v3/maintenance/status '{}'; }
ID4=none
# 主副本的成员编号 → 这个脚本里的副本号（第 4 个副本的编号由地址算出来）
leader() {
  local l
  l=$(status "$1" | python3 -c 'import sys,json; print(json.load(sys.stdin).get("leader","0"))' 2>/dev/null || echo 0)
  if [[ "$l" == "$ID4" ]]; then echo 4; else echo "$l"; fi
}
wait_for() { # wait_for 描述 秒数 命令…
  local what=$1 secs=$2; shift 2
  for ((i = 0; i < secs * 10; i++)); do if "$@" >/dev/null 2>&1; then pass "$what"; return 0; fi; sleep 0.1; done
  fail "$what"
}
has_leader() { for n in "$@"; do [[ "$(leader "$n")" != 0 ]] || return 1; done; }
eq() { [[ "$($2)" == "$1" ]]; }

echo "== three replicas"
start 1; start 2; start 3
wait_for "a leader is elected and every replica knows it" 10 has_leader 1 2 3
L=$(leader 1)
[[ "$(leader 2)" == "$L" && "$(leader 3)" == "$L" ]] && pass "all replicas agree on the leader ($L)" || fail "leaders differ"

echo "== reads and writes"
for i in $(seq 1 300); do put $(( (i % 3) + 1 )) "k/$i" "v$i" >/dev/null; done
[[ "$(count 1 k/)" == 300 && "$(count 2 k/)" == 300 && "$(count 3 k/)" == 300 ]] \
  && pass "300 writes spread over all three endpoints are visible from each (linearizable reads)" || fail "counts: $(count 1 k/) $(count 2 k/) $(count 3 k/)"
F=$(( L % 3 + 1 ))
put "$F" fresh new >/dev/null
[[ "$(get "$F" fresh)" == new && "$(get $(( F % 3 + 1 )) fresh)" == new ]] && pass "a write through a follower is read back linearizably from another replica" || fail "fresh"
R=$("$BENCH" --endpoints "127.0.0.1:$(cport 1),127.0.0.1:$(cport 2),127.0.0.1:$(cport 3)" --clients 50 --total 5000 put 2>&1)
[[ "$R" == *"errors=0"* ]] && pass "5000 concurrent writes from 50 clients without an error ($(sed 's/.*requests_per_sec=\([0-9]*\).*/\1/' <<<"$R")/s)" || fail "bench: $R"

if [[ -n "${ETCD_BIN:-}" ]]; then
  echo "== the same requests against etcd and akv"
  EW="$W/etcd"
  mkdir -p "$EW"
  EC="e1=http://127.0.0.1:24501,e2=http://127.0.0.1:24511,e3=http://127.0.0.1:24521"
  EPIDS=""
  for i in 0 1 2; do
    "$ETCD_BIN" --name "e$((i + 1))" --data-dir "$EW/e$i" --listen-client-urls "http://127.0.0.1:$((24500 + i * 10))" \
      --advertise-client-urls "http://127.0.0.1:$((24500 + i * 10))" --listen-peer-urls "http://127.0.0.1:$((24501 + i * 10))" \
      --initial-advertise-peer-urls "http://127.0.0.1:$((24501 + i * 10))" --initial-cluster "$EC" \
      --initial-cluster-state new >"$EW/etcd$i.log" 2>&1 &
    EPIDS="$EPIDS $!"
  done
  # 一个新的 akv 集群（修订号要从头开始，和 etcd 对得上）
  ACL="11=http://127.0.0.1:24601,12=http://127.0.0.1:24611,13=http://127.0.0.1:24621"
  for i in 0 1 2; do
    "$AKV" --name "$((11 + i))" --data-dir "$W/c$i" --listen-client-urls "http://127.0.0.1:$((24600 + i * 10))" \
      --listen-peer-urls "http://127.0.0.1:$((24601 + i * 10))" --initial-cluster "$ACL" 2>>"$W/compat$i.log" &
    EPIDS="$EPIDS $!"
  done
  wait_for "the etcd cluster is healthy" 20 curl -sf -m 1 http://127.0.0.1:24500/health
  wait_for "the second akv cluster is healthy" 10 curl -sf -m 1 http://127.0.0.1:24610/health
  if python3 scripts/akv-compat.py 127.0.0.1:24500 127.0.0.1:24610 >"$W/compat.out" 2>&1; then
    pass "etcd $("$ETCD_BIN" --version | head -1 | awk '{print $3}') and akv answer $(tail -1 "$W/compat.out")"
  else
    cat "$W/compat.out"; fail "compat"
  fi
  kill $EPIDS 2>/dev/null || true
  EPIDS=""
fi

echo "== the leader dies"
OLD=$L
stop "$OLD"
REST=(); for n in 1 2 3; do if [[ $n != "$OLD" ]]; then REST+=("$n"); fi; done
new_leader() { local l; l=$(leader "${REST[0]}"); [[ "$l" != 0 && "$l" != "$OLD" ]]; }
wait_for "the other two elect a new leader" 10 new_leader
put "${REST[0]}" after-crash yes >/dev/null
[[ "$(get "${REST[1]}" after-crash)" == yes ]] && pass "writes and linearizable reads keep working with two of three" || fail "after crash"
start "$OLD"
caught_up() { [[ "$(get "$OLD" after-crash s)" == yes && "$(count "$OLD" k/ s)" == 300 ]]; }
wait_for "the restarted replica catches up from its WAL and the leader" 10 caught_up
[[ "$(leader "$OLD")" != "$OLD" ]] && pass "the restarted old leader does not disrupt the new one (PreVote)" || fail "disrupted"

echo "== every replica restarts"
REV=$(status 1 | python3 -c 'import sys,json; print(json.load(sys.stdin)["header"]["revision"])')
for n in 1 2 3; do stop $n; done
start 1; start 2; start 3
wait_for "the cluster comes back after all three were killed" 10 has_leader 1 2 3
REV2=$(status 1 | python3 -c 'import sys,json; print(json.load(sys.stdin)["header"]["revision"])')
[[ "$(count 2 k/)" == 300 && "$(get 3 fresh)" == new && "$REV2" == "$REV" ]] && pass "all data and the revision ($REV) survive (fsync'd WAL)" || fail "after restart: $(count 2 k/) rev $REV2 vs $REV"

echo "== a torn write at the end of a WAL"
stop 3
SEG=$(ls "$W/d3/wal/" | tail -1)
printf '\x40\x00\x00\x00\x01\x02\x03' >>"$W/d3/wal/$SEG"
start 3
wait_for "a replica with a half-written WAL record starts and catches up" 10 eq 300 "count 3 k/ s"

echo "== snapshots"
stop 3
for n in 1 2; do stop $n; start $n --snapshot-count 200; done
wait_for "two replicas with --snapshot-count 200 elect a leader" 10 has_leader 1 2
for i in $(seq 1 600); do put $(( (i % 2) + 1 )) "s/$i" "x" >/dev/null; done
# 快照文件在后台写：等它落盘
wait_for "the replicas wrote snapshots and compacted their logs" 10 bash -c "ls '$W/d1/snap/'*.snap >/dev/null 2>&1"
start 3 --snapshot-count 200
wait_for "a replica that missed 600 writes catches up through a snapshot" 15 eq 600 "count 3 s/ s"
grep -q . <(ls "$W/d3/snap/" 2>/dev/null) && pass "the lagging replica installed the leader's snapshot" || fail "no snapshot on 3"

echo "== leases"
post 1 /v3/lease/grant '{"TTL":"2","ID":"77"}' >/dev/null
post 1 /v3/lease/grant '{"TTL":"2","ID":"78"}' >/dev/null
post 2 /v3/kv/put "{\"key\":\"$(b64 short)\",\"value\":\"$(b64 x)\",\"lease\":\"77\"}" >/dev/null
post 2 /v3/kv/put "{\"key\":\"$(b64 kept)\",\"value\":\"$(b64 x)\",\"lease\":\"78\"}" >/dev/null
[[ "$(get 3 short)" == x ]] && pass "a key attached to a 2 s lease exists" || fail "lease put"
( for i in 1 2 3 4 5 6 7 8; do post 3 /v3/lease/keepalive '{"ID":"78"}' >/dev/null; sleep 0.5; done ) &
KA=$!
gone() { [[ -z "$(get 1 short)" ]]; }
wait_for "the key is deleted when its lease expires" 8 gone
[[ "$(get 1 kept)" == x ]] && pass "a lease kept alive through a follower keeps its key" || fail "keepalive"
wait $KA

echo "== watch"
WD=$(b64 w/); WE=$(b64 w0)
( curl -s -N -m 6 "http://127.0.0.1:$(cport 1)/v3/watch" -XPOST -d "{\"create_request\":{\"key\":\"$WD\",\"range_end\":\"$WE\"}}" >"$W/watch.out" ) &
WP=$!
sleep 0.5
for i in 1 2 3 4 5; do put 2 "w/$i" "$i" >/dev/null; done
post 3 /v3/kv/deleterange "{\"key\":\"$(b64 w/1)\"}" >/dev/null
saw() { [[ $(grep -o '"key"' "$W/watch.out" | wc -l) -ge 6 ]] && grep -q DELETE "$W/watch.out"; }
wait_for "a watch on one replica streams puts and deletes made through others" 5 saw
kill $WP 2>/dev/null || true

echo "== membership"
P4=$(pport 4)
ADD=$(post 1 /v3/cluster/member/add "{\"peerURLs\":[\"http://127.0.0.1:$P4\"],\"isLearner\":true}")
ID4=$(python3 -c 'import sys,json; print(json.loads(sys.argv[1])["member"]["ID"])' "$ADD")
[[ "$ADD" == *isLearner* ]] && pass "member add --learner" || fail "member add: $ADD"
NAME=$ID4 INITIAL="$CLUSTER,$ID4=http://127.0.0.1:$P4" start 4 --initial-cluster-state existing
wait_for "the learner catches up" 10 eq 600 "count 4 s/ s"
learner() { status 4 | grep -q '"isLearner":true'; }
learner && pass "the new member is a learner" || fail "not a learner"
post 1 /v3/cluster/member/promote "{\"ID\":\"$ID4\"}" | grep -q members && pass "the learner is promoted to a voter" || fail "promote"
voters() { [[ $(post 2 /v3/cluster/member/list '{}' | grep -o '"ID"' | wc -l) == 4 ]] && ! post 2 /v3/cluster/member/list '{}' | grep -q isLearner; }
wait_for "member list shows four voters" 5 voters
L=$(leader 1)
LID=$L; [[ $L == 4 ]] && LID=$ID4
post 2 /v3/cluster/member/remove "{\"ID\":\"$LID\"}" >/dev/null
stop "$L"
REST=(); for n in 1 2 3 4; do if [[ $n != "$L" ]]; then REST+=("$n"); fi; done
OLD=$L
wait_for "after removing the leader the remaining three elect a new one" 10 new_leader
put "${REST[0]}" after-remove ok >/dev/null
[[ "$(get "${REST[2]}" after-remove)" == ok && $(post "${REST[1]}" /v3/cluster/member/list '{}' | grep -o '"ID"' | wc -l) == 3 ]] \
  && pass "the cluster keeps working with three members" || fail "after remove"

echo "== leadership transfer"
known() { [[ "$(leader "${REST[0]}")" != 0 ]]; }
wait_for "the three remaining members agree on a leader" 5 known
L=$(leader "${REST[0]}")
T=""
for n in "${REST[@]}"; do
  if [[ $n != "$L" ]]; then T=$n; break; fi
done
TID=$T; [[ $T == 4 ]] && TID=$ID4
post "$L" /v3/maintenance/transfer-leadership "{\"targetID\":\"$TID\"}" >/dev/null || true
is_t() { [[ "$(leader "${REST[0]}")" == "$T" ]]; }
wait_for "transfer-leadership moves the leader to member $T" 5 is_t

echo "akv test passed ($PASS checks)"
