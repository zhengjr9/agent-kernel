#!/usr/bin/env bash
# akv 的集成测试：起 3 个副本（真实进程、真实 fsync、本机 TCP），测读写、线性一致读、杀主副本、
# 重启追日志、全部重启后数据还在、快照追赶、租约过期和续期、watch、成员增减（learner 加入、提升、
# 删除）、换主、WAL 尾巴写坏。设了 ETCD_BIN（etcd 3.6 的可执行文件）时，还会起一个 etcd 集群，
# 用 scripts/akv-compat.py 对两边发同样的 JSON 网关请求、用 scripts/akv-etcdctl.py 跑同样的 etcdctl
# 命令（gRPC），比较回答；同一个目录里有 etcdctl（或者设了 ETCDCTL）时，还用官方的 etcdctl 走 gRPC
# 测这个 3 副本集群（读写、事务、watch、租约、成员、换主、压缩、快照）。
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

ETCDCTL=${ETCDCTL:-}
if [[ -z "$ETCDCTL" && -n "${ETCD_BIN:-}" && -x "$(dirname "$ETCD_BIN")/etcdctl" ]]; then ETCDCTL=$(dirname "$ETCD_BIN")/etcdctl; fi
if [[ -n "$ETCDCTL" ]]; then
  echo "== the official etcdctl over gRPC"
  EPS="127.0.0.1:$(cport 1),127.0.0.1:$(cport 2),127.0.0.1:$(cport 3)"
  # ctl 副本号|地址列表 参数…：去掉 clientv3 的日志行；退出码是 etcdctl 的
  ctl() {
    local ep=$1; shift
    [[ $ep =~ ^[0-9]$ ]] && ep="127.0.0.1:$(cport "$ep")"
    "$ETCDCTL" --endpoints="$ep" --command-timeout=5s "$@" 2>&1 | sed '/^{"level"/d'
  }
  jget() { python3 -c 'import sys,json; d=json.load(sys.stdin); print(eval(sys.argv[1]))' "$1"; }
  L=$(leader 1); F=$(( L % 3 + 1 )); G=$(( F % 3 + 1 ))
  [[ "$(ctl "$F" put g/a 1)" == OK && "$(ctl "$G" get g/a --print-value-only)" == 1 ]] \
    && pass "etcdctl put through a follower, get from another replica" || fail "etcdctl put/get"
  CP=(); for i in $(seq 1 30); do ctl $(( i % 3 + 1 )) put "g/p/$i" "v$i" >/dev/null & CP+=($!); done; wait "${CP[@]}"
  N=$(ctl "$EPS" get g/p/ --prefix --count-only -w fields | sed -n 's/^"Count" : //p')
  [[ "$N" == 30 ]] && pass "30 concurrent etcdctl puts over all endpoints, get --prefix --count-only sees 30" || fail "count $N"
  R=$(ctl "$L" get g/p/1 -w json | jget 'd["kvs"][0]["mod_revision"]')
  ctl "$F" put g/p/1 changed >/dev/null
  [[ "$(ctl "$G" get g/p/1 --rev "$R" --print-value-only)" == v1 && "$(ctl "$G" get g/p/1 --print-value-only)" == changed ]] \
    && pass "get --rev reads the old value, get the new one" || fail "get --rev"
  OUT=$(ctl "$G" get g/p/ --prefix --keys-only --limit 3 --sort-by=KEY --order=DESCEND)
  [[ "$(grep -c . <<<"$OUT")" == 3 && "$(head -1 <<<"$OUT")" == g/p/9 ]] && pass "get --prefix --keys-only --limit --order=DESCEND" || fail "keys-only: $OUT"
  [[ "$(ctl "$F" del g/p/ --prefix)" == 30 && -z "$(ctl "$G" get g/p/ --prefix)" ]] && pass "del --prefix deletes 30 keys" || fail "del --prefix"
  # txn -i 的提示（compares: 之类）也打在标准输出上：去掉
  OUT=$(printf 'value("g/a") = "1"\n\nput g/t yes\nget g/a\n\nput g/t no\n\n' | ctl "$F" txn -i | sed '/^compares:$/d; /requests (get, put, del):$/d')
  OUT2=$(printf 'value("g/a") = "2"\n\nput g/t yes\n\nput g/u no\n\n' | ctl "$G" txn -i | sed '/^compares:$/d; /requests (get, put, del):$/d')
  [[ "$OUT" == $'SUCCESS\n\nOK\n\ng/a\n1' && "$OUT2" == $'FAILURE\n\nOK' && "$(ctl "$L" get g/t --print-value-only)" == yes ]] \
    && pass "txn -i takes the success and the failure branch" || fail "txn: $OUT / $OUT2"
  ( "$ETCDCTL" --endpoints="127.0.0.1:$(cport "$L")" watch --prefix g/w/ --prev-kv >"$W/ctl-watch.out" 2>&1 ) &
  WP=$!
  sleep 1
  ctl "$F" put g/w/1 a >/dev/null; ctl "$G" put g/w/1 b >/dev/null; ctl "$F" del g/w/1 >/dev/null
  saw_ctl() { [[ "$(grep -c '^PUT$' "$W/ctl-watch.out")" == 2 && "$(grep -c '^DELETE$' "$W/ctl-watch.out")" == 1 ]]; }
  wait_for "etcdctl watch on the leader streams puts and a delete made through the followers" 5 saw_ctl
  kill $WP 2>/dev/null || true; wait $WP 2>/dev/null || true
  grep -q '^a$' "$W/ctl-watch.out" && pass "watch --prev-kv carries the previous value" || fail "prev-kv: $(cat "$W/ctl-watch.out")"
  HIST=$(timeout 2 "$ETCDCTL" --endpoints="127.0.0.1:$(cport "$G")" watch g/p/1 --rev "$R" 2>/dev/null || true)
  [[ "$HIST" == $'PUT\ng/p/1\nv1\nPUT\ng/p/1\nchanged\nDELETE\ng/p/1' ]] && pass "watch --rev replays the history" || fail "watch --rev: $HIST"
  L1=$(ctl "$F" lease grant 2 | awk '{print $2}'); L2=$(ctl "$F" lease grant 2 | awk '{print $2}')
  ctl "$G" put g/short x --lease="$L1" >/dev/null; ctl "$G" put g/kept x --lease="$L2" >/dev/null
  ( "$ETCDCTL" --endpoints="127.0.0.1:$(cport "$F")" lease keep-alive "$L2" >"$W/ctl-ka.out" 2>&1 ) &
  KA=$!
  gone_ctl() { [[ -z "$(ctl "$L" get g/short)" ]]; }
  wait_for "a key on a 2 s lease (granted with etcdctl) is deleted when the lease expires" 8 gone_ctl
  sleep 1
  [[ "$(ctl "$L" get g/kept --print-value-only)" == x ]] && grep -q "keepalived with TTL(2)" "$W/ctl-ka.out" \
    && pass "etcdctl lease keep-alive through a follower keeps the other lease" || fail "keep-alive: $(head -3 "$W/ctl-ka.out")"
  TTL=$(ctl "$G" lease timetolive "$L2" --keys)
  [[ "$TTL" == *"granted with TTL(2s)"* && "$TTL" == *"attached keys([g/kept])"* ]] && pass "lease timetolive --keys lists the attached key" || fail "timetolive: $TTL"
  [[ "$(ctl "$G" lease list)" == *"$L2"* ]] && pass "lease list" || fail "lease list"
  kill $KA 2>/dev/null || true; wait $KA 2>/dev/null || true
  [[ "$(ctl "$G" lease revoke "$L2")" == "lease $L2 revoked" && -z "$(ctl "$L" get g/kept)" ]] && pass "lease revoke deletes the attached key" || fail "revoke"
  REV=$(ctl "$L" get g/a -w json | jget 'd["header"]["revision"]')
  [[ "$(ctl "$EPS" compaction "$REV")" == "compacted revision $REV" ]] && pass "compaction" || fail "compaction"
  E1=$(ctl "$G" get g/a --rev "$R" || true)
  E2=$(timeout 5 "$ETCDCTL" --endpoints="127.0.0.1:$(cport "$F")" watch g/a --rev "$R" 2>&1 || true)
  [[ "$E1" == "Error: etcdserver: mvcc: required revision has been compacted" && "$E2" == *"watch was canceled (etcdserver: mvcc: required revision has been compacted)"* ]] \
    && pass "get --rev and watch --rev before the compaction fail as in etcd" || fail "compacted: $E1 / $E2"
  ST=$(ctl "$EPS" endpoint status -w json)
  LEADERS=$(jget '",".join(sorted(set(str(x["Status"]["leader"]) for x in d)))' <<<"$ST")
  ISL=$(jget 'sum(1 for x in d if x["Status"]["leader"] == x["Status"]["header"]["member_id"])' <<<"$ST")
  [[ "$LEADERS" == "$L" && "$ISL" == 1 ]] && pass "endpoint status: all three report leader $L, exactly one is it" || fail "status: $LEADERS $ISL"
  [[ "$(ctl "$EPS" endpoint health --cluster | grep -c 'is healthy')" == 3 ]] && pass "endpoint health --cluster: three healthy members" || fail "health"
  same_hash() { [[ "$(ctl "$EPS" endpoint hashkv -w json | jget 'len(set(x["HashKV"]["hash"] for x in d))')" == 1 ]]; }
  wait_for "endpoint hashkv is the same on all three replicas" 5 same_hash
  ML=$(ctl "$G" member list)
  [[ "$(grep -c started <<<"$ML")" == 3 ]] && pass "member list shows three started members" || fail "member list: $ML"
  PH=$(ctl "$G" member add phantom --learner --peer-urls=http://127.0.0.1:24091)
  PID_HEX=$(sed -n 's/^Member *\([0-9a-f]*\) added.*/\1/p' <<<"$PH")
  [[ -n "$PID_HEX" && "$PH" == *"ETCD_INITIAL_CLUSTER_STATE=\"existing\""* ]] && pass "member add --learner" || fail "member add: $PH"
  ctl "$F" member list -w json | jget '[m for m in d["members"] if m["peerURLs"] == ["http://127.0.0.1:24091"]][0]["isLearner"]' | grep -q True \
    && pass "member list shows the new member as an unstarted learner" || fail "learner not listed"
  # 没起来的 learner 没追上：和 etcd 一样拒绝提升（经跟随者问的也由主副本判断）
  PR=$(ctl "$F" member promote "$PID_HEX" || true)
  [[ "$PR" == "Error: etcdserver: can only promote a learner member which is in sync with leader" ]] \
    && pass "member promote of a learner that has not caught up is refused as in etcd" || fail "promote: $PR"
  [[ "$(ctl "$G" member remove "$PID_HEX")" =~ ^Member\ +$PID_HEX\ removed\ from\ cluster && "$(ctl "$L" member list | grep -c .)" == 3 ]] \
    && pass "member remove, three members left" || fail "member remove"
  T=$F; TID=$(printf '%x' "$T")
  MV=$(ctl "$EPS" move-leader "$TID")
  moved() { [[ "$(leader "$G")" == "$T" ]]; }
  [[ "$MV" == "Leadership transferred from $(printf '%x' "$L") to $TID" ]] && pass "move-leader" || fail "move-leader: $MV"
  wait_for "every replica sees the new leader $T" 5 moved
  SN=$(ctl "$G" snapshot save "$W/ctl.snap")
  SZ=$(stat -c %s "$W/ctl.snap" 2>/dev/null || echo 0)
  [[ "$SN" == *"Snapshot saved at $W/ctl.snap"* && $((SZ % 512)) == 32 ]] && pass "snapshot save (etcd's bbolt format, sha256 at the end like etcd's)" || fail "snapshot: $SN"
  [[ "$(ctl "$EPS" defrag | grep -c Finished)" == 3 && -z "$(ctl "$EPS" alarm list)" ]] && pass "defrag and alarm list" || fail "defrag/alarm"
  L=$(leader 1)
fi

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
  if [[ -n "$ETCDCTL" ]]; then
    if python3 scripts/akv-etcdctl.py "$ETCDCTL" 127.0.0.1:24500 127.0.0.1:24610 >"$W/etcdctl-compat.out" 2>&1; then
      pass "etcd and akv print $(tail -1 "$W/etcdctl-compat.out")"
    else
      cat "$W/etcdctl-compat.out"; fail "etcdctl compat"
    fi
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
