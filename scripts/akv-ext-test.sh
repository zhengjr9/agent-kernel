#!/usr/bin/env bash
# akv 的扩展检查（akv-test.sh 之外的）：gRPC 的 gzip 压缩和 watch 分片（用 Go 标准库写的小客户端，和 etcd
# 对照）、member update、没追上的 learner 不能提升、learner 自动提升、周期压缩、DB SIZE。
# 需要 ETCDCTL（etcd 3.6 的 etcdctl）；设了 ETCD_BIN 时对照 etcd；有 go（1.24 以上）时跑 gRPC 小客户端。
# 端口 14600–14799。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build -q --release -p ak-kv
AKV=$PWD/target/release/akv
W=$PWD/target/akv-ext-test
rm -rf "$W"
mkdir -p "$W"
ETCDCTL=${ETCDCTL:-}
if [[ -z "$ETCDCTL" && -n "${ETCD_BIN:-}" ]]; then ETCDCTL=$(dirname "$ETCD_BIN")/etcdctl; fi
[[ -x "$ETCDCTL" ]] || { echo "akv-ext-test needs ETCDCTL"; exit 1; }
PASS=0
pass() { printf '  PASS %s\n' "$1"; PASS=$((PASS + 1)); }
fail() { printf '  FAIL %s\n' "$1"; exit 1; }
PIDS=()
kill_all() { for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null || true; done; }
trap kill_all EXIT
declare -A PIDN
# akv 副本 N：客户端 14600+N*10，副本 14601+N*10
cport() { echo $((14600 + $1 * 10)); }
pport() { echo $((14601 + $1 * 10)); }
start() { # start N CLUSTER [参数…]
  local n=$1 cl=$2; shift 2
  "$AKV" --name "$n" --data-dir "$W/d$n" --listen-client-urls "http://127.0.0.1:$(cport "$n")" \
    --listen-peer-urls "${PEER:-http://127.0.0.1:$(pport "$n")}" --initial-cluster "$cl" \
    --initial-cluster-clients "${CLIENTS:-}" "$@" 2>>"$W/akv$n.log" &
  PIDN[$n]=$!; PIDS+=($!)
}
stop() { kill -9 "${PIDN[$1]}" 2>/dev/null || true; wait "${PIDN[$1]}" 2>/dev/null || true; }
ctl() { local ep=$1; shift; [[ $ep =~ ^[0-9]+$ ]] && ep="127.0.0.1:$(cport "$ep")"; "$ETCDCTL" --endpoints="$ep" --command-timeout=5s "$@" 2>&1 | sed '/^{"level"/d'; }
jget() { python3 -c 'import sys,json; d=json.load(sys.stdin); print(eval(sys.argv[1]))' "$1"; }
wait_for() { # wait_for 描述 秒数 命令…
  local what=$1 secs=$2; shift 2
  for ((i = 0; i < secs * 10; i++)); do if "$@" >/dev/null 2>&1; then pass "$what"; return 0; fi; sleep 0.1; done
  fail "$what"
}
leader_of() { ctl "$1" endpoint status -w json | jget 'd[0]["Status"].get("leader", 0)'; }
has_leader() { [[ "$(leader_of "$1")" != 0 ]]; }

C3="1=http://127.0.0.1:$(pport 1),2=http://127.0.0.1:$(pport 2),3=http://127.0.0.1:$(pport 3)"
CLIENTS="1=http://127.0.0.1:$(cport 1),2=http://127.0.0.1:$(cport 2),3=http://127.0.0.1:$(cport 3)"
echo "== a three-replica akv"
start 1 "$C3"; start 2 "$C3"; start 3 "$C3"
wait_for "the cluster elects a leader" 10 has_leader 1
L=$(leader_of 1); F=$(( L % 3 + 1 )); G=$(( F % 3 + 1 ))

ETCD_EP=""
if [[ -n "${ETCD_BIN:-}" ]]; then
  "$ETCD_BIN" --name e --data-dir "$W/etcd" --listen-client-urls http://127.0.0.1:14790 --advertise-client-urls http://127.0.0.1:14790 \
    --listen-peer-urls http://127.0.0.1:14791 --initial-advertise-peer-urls http://127.0.0.1:14791 \
    --initial-cluster e=http://127.0.0.1:14791 >"$W/etcd.log" 2>&1 &
  PIDS+=($!)
  ETCD_EP=127.0.0.1:14790
  wait_for "a single-member etcd is up" 20 curl -sf -m 1 http://$ETCD_EP/health
fi

echo "== gRPC gzip and watch fragments"
if command -v go >/dev/null && go version | grep -qE 'go1\.(2[4-9]|[3-9][0-9])'; then
  go build -o "$W/probe" scripts/akv-grpc-probe.go
  for ep in "127.0.0.1:$(cport "$F")" $ETCD_EP; do
    P=$("$W/probe" put-gzip "$ep" z/k hello); R=$("$W/probe" range-gzip "$ep" z/k)
    [[ "$P" == *"encoding=gzip compressed=true" && "$R" == "value=hello encoding=gzip compressed=true" ]] \
      && pass "a gzip-compressed Put and Range on $ep, answered with gzip" || fail "gzip on $ep: $P / $R"
  done
  V=$(head -c 100000 /dev/zero | tr '\0' x)
  for ep in "127.0.0.1:$(cport "$F")" $ETCD_EP; do
    REV=$(ctl "$ep" put f/0 x -w json | jget 'd["header"]["revision"]')
    for i in $(seq 1 40); do ctl "$ep" put "f/$i" "$V" >/dev/null; done
    FR=$("$W/probe" watch-fragment "$ep" f/ "$((REV + 1))" 40)
    echo "    $ep: $FR"
    [[ "$FR" == "events=40 responses=2 fragmented=1" ]] && pass "watch with fragment splits 4 MB of history into 2 responses on $ep" || fail "fragment on $ep: $FR"
  done
else
  echo "  SKIP no go 1.24+ for the gRPC probe"
fi

echo "== member update"
ID3=$(printf '%x' 3)
UP=$(ctl "$L" member update "$ID3" --peer-urls=http://127.0.0.1:14699)
[[ "$UP" =~ ^Member\ +3\ updated\ in\ cluster ]] && pass "member update prints what etcdctl prints for etcd" || fail "member update: $UP"
ctl "$F" member list -w json | jget '[m for m in d["members"] if m["ID"] == 3][0]["peerURLs"]' | grep -q 14699 \
  && pass "member list shows the new peer URL" || fail "member list after update"
stop 3
PEER=http://127.0.0.1:14699 start 3 "1=http://127.0.0.1:$(pport 1),2=http://127.0.0.1:$(pport 2),3=http://127.0.0.1:14699"
ctl "$L" put mu/after-move yes >/dev/null
moved() { [[ "$(ctl 3 get mu/after-move --consistency=s --print-value-only)" == yes ]]; }
wait_for "member 3 restarted on the new peer URL keeps replicating" 10 moved
E1=$(ctl "$L" member update 99 --peer-urls=http://127.0.0.1:14698 || true)
E2=$(ctl "$L" member update "$ID3" --peer-urls=http://127.0.0.1:$(pport 1) || true)
[[ "$E1" == "Error: etcdserver: member not found" && "$E2" == "Error: etcdserver: Peer URLs already exists" ]] \
  && pass "member update of a missing member and to a used URL fail as in etcd" || fail "update errors: $E1 / $E2"
if [[ -n "$ETCD_EP" ]]; then
  EID=$(ctl $ETCD_EP member list -w json | jget '"%x" % d["members"][0]["ID"]')
  EU=$(ctl $ETCD_EP member update "$EID" --peer-urls=http://127.0.0.1:14791)
  EE=$(ctl $ETCD_EP member update 99 --peer-urls=http://127.0.0.1:14698 || true)
  [[ "$EU" =~ ^Member\ +$EID\ updated\ in\ cluster && "$EE" == "$E1" ]] && pass "etcd prints the same for member update" || fail "etcd member update: $EU / $EE"
fi

echo "== learners"
P4=http://127.0.0.1:$(pport 4)
ADD=$(ctl "$G" member add four --learner --peer-urls=$P4)
ID4=$(sed -n 's/^Member *\([0-9a-f]*\) added.*/\1/p' <<<"$ADD")
PR=$(ctl "$G" member promote "$ID4" || true)
[[ "$PR" == "Error: etcdserver: can only promote a learner member which is in sync with leader" ]] \
  && pass "a learner that has not started yet is not promoted (asked through a follower)" || fail "promote: $PR"
for i in $(seq 1 200); do echo "put l/$i $i"; done | sed 's/^put //' | while read -r k v; do ctl "$L" put "$k" "$v" >/dev/null; done
NAME4=$((16#$ID4))
"$AKV" --name "$NAME4" --data-dir "$W/d4" --listen-client-urls "http://127.0.0.1:$(cport 4)" --listen-peer-urls "$P4" \
  --initial-cluster "$C3,$NAME4=$P4" --initial-cluster-state existing 2>>"$W/akv4.log" &
PIDN[4]=$!; PIDS+=($!)
caught() { [[ "$(ctl 4 get l/ --prefix --count-only --consistency=s -w fields | sed -n 's/^"Count" : //p')" == 200 ]]; }
wait_for "the learner catches up" 15 caught
[[ "$(ctl "$G" member promote "$ID4")" =~ ^Member\ +$ID4\ promoted ]] && pass "the caught-up learner is promoted through a follower" || fail "promote after catch-up"
voter4() { ctl "$L" member list -w json | jget '[m for m in d["members"] if "%x" % m["ID"] == "'"$ID4"'"][0].get("isLearner", False)' | grep -q False; }
wait_for "member list shows it as a voter" 5 voter4

echo "== learner auto-promotion (--auto-promote-learners)"
for n in 1 2 3 4; do stop "$n"; done
rm -rf "$W"/d1 "$W"/d2 "$W"/d3 "$W"/d4
C1="1=http://127.0.0.1:$(pport 1)"
CLIENTS="1=http://127.0.0.1:$(cport 1)" start 1 "$C1" --auto-promote-learners
wait_for "a single-member cluster with --auto-promote-learners" 10 has_leader 1
for i in $(seq 1 50); do ctl 1 put "ap/$i" x >/dev/null; done
ADD=$(ctl 1 member add two --learner --peer-urls=http://127.0.0.1:$(pport 2))
ID2=$(sed -n 's/^Member *\([0-9a-f]*\) added.*/\1/p' <<<"$ADD")
"$AKV" --name "$((16#$ID2))" --data-dir "$W/d2" --listen-client-urls "http://127.0.0.1:$(cport 2)" --listen-peer-urls "http://127.0.0.1:$(pport 2)" \
  --initial-cluster "$C1,$((16#$ID2))=http://127.0.0.1:$(pport 2)" --initial-cluster-state existing --auto-promote-learners 2>>"$W/akv2.log" &
PIDN[2]=$!; PIDS+=($!)
auto() { ctl 1 member list -w json | jget 'all(not m.get("isLearner", False) for m in d["members"]) and len(d["members"]) == 2' | grep -q True; }
wait_for "the leader promotes the learner by itself once it caught up" 15 auto
grep -q "promoting it to a voter" "$W/akv1.log" && pass "the leader logged the automatic promotion" || fail "no log"
stop 2

echo "== periodic compaction and DB SIZE"
stop 1; rm -rf "$W/d1"
CLIENTS="" start 1 "$C1" --auto-compaction-mode periodic --auto-compaction-retention 2s
wait_for "a member with --auto-compaction-mode periodic --auto-compaction-retention 2s" 10 has_leader 1
R0=$(ctl 1 put pc/a 1 -w json | jget 'd["header"]["revision"]')
for i in $(seq 1 20); do ctl 1 put pc/a "$i" >/dev/null; done
compacted() { [[ "$(ctl 1 get pc/a --rev "$R0" || true)" == "Error: etcdserver: mvcc: required revision has been compacted" ]]; }
wait_for "revisions older than the retention are compacted by the leader" 15 compacted
grep -q "periodic compaction to revision" "$W/akv1.log" && pass "the compaction was the periodic compactor's" || fail "no periodic log"
DB=$(ctl 1 endpoint status -w json | jget 'd[0]["Status"]["dbSize"]')
[[ "$DB" -ge 24576 ]] && pass "endpoint status reports the data size in bytes ($DB)" || fail "db size $DB"

echo "akv ext test passed ($PASS checks)"
