#!/usr/bin/env bash
# akv 的扩展检查（akv-test.sh 之外的）：gRPC 的 gzip 压缩和 watch 分片（用 Go 标准库写的小客户端，和 etcd
# 对照）、member update、没追上的 learner 不能提升、learner 自动提升、周期压缩、DB SIZE、大快照分块发给新成员。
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
GO_OK=""
if command -v go >/dev/null && go version | grep -qE 'go1\.(2[4-9]|[3-9][0-9])'; then
  GO_OK=1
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
# 改一个跟随者的副本地址（改主副本的话，别的副本的回答送不到它那里，它要等重启以后才收得到）
L=$(leader_of 1); F=$(( L % 3 + 1 )); G=$(( F % 3 + 1 ))
U=$G; UX=$(printf '%x' "$U")
UP=$(ctl "$L" member update "$UX" --peer-urls=http://127.0.0.1:14699 || true)
[[ "$UP" =~ ^Member\ +$UX\ updated\ in\ cluster ]] && pass "member update prints what etcdctl prints for etcd" || fail "member update: $UP"
ctl "$L" member list -w json | jget '[m for m in d["members"] if m["ID"] == '"$U"'][0]["peerURLs"]' | grep -q 14699 \
  && pass "member list shows the new peer URL" || fail "member list after update"
stop "$U"
NEWC=$(sed "s|$U=http://127.0.0.1:$(pport "$U")|$U=http://127.0.0.1:14699|" <<<"$C3")
PEER=http://127.0.0.1:14699 start "$U" "$NEWC"
ctl "$L" put mu/after-move yes >/dev/null
moved() { [[ "$(ctl "$U" get mu/after-move --consistency=s --print-value-only)" == yes ]]; }
wait_for "the member restarted on the new peer URL keeps replicating" 10 moved
E1=$(ctl "$L" member update 99 --peer-urls=http://127.0.0.1:14698 || true)
E2=$(ctl "$L" member update "$UX" --peer-urls=http://127.0.0.1:$(pport "$L") || true)
[[ "$E1" == "Error: etcdserver: member not found" && "$E2" == "Error: etcdserver: Peer URLs already exists" ]] \
  && pass "member update of a missing member and to a used URL fail as in etcd" || fail "update errors: $E1 / $E2"
if [[ -n "$ETCD_EP" ]]; then
  EID=$(ctl $ETCD_EP member list -w json | jget '"%x" % d["members"][0]["ID"]')
  EU=$(ctl $ETCD_EP member update "$EID" --peer-urls=http://127.0.0.1:14791)
  EE=$(ctl $ETCD_EP member update 99 --peer-urls=http://127.0.0.1:14698 || true)
  [[ "$EU" =~ ^Member\ +$EID\ updated\ in\ cluster && "$EE" == "$E1" ]] && pass "etcd prints the same for member update" || fail "etcd member update: $EU / $EE"
fi
C3=$NEWC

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

echo "== lease checkpoints"
# leaseck 检查点参数…：三个副本 6 7 8，2 秒的检查点间隔，30 秒的租约，6 秒后杀主副本，打印新主副本上的剩余秒数
leaseck() {
  local LC="6=http://127.0.0.1:$(pport 6),7=http://127.0.0.1:$(pport 7),8=http://127.0.0.1:$(pport 8)"
  local LCC="6=http://127.0.0.1:$(cport 6),7=http://127.0.0.1:$(cport 7),8=http://127.0.0.1:$(cport 8)"
  # 客户端地址要告诉每个副本：跟随者把 TimeToLive 转给主副本
  for n in 6 7 8; do rm -rf "$W/d$n"; CLIENTS="$LCC" start "$n" "$LC" "$@"; done
  for ((i = 0; i < 100; i++)); do has_leader 6 && break; sleep 0.1; done
  local l id left
  l=$(leader_of 6)
  id=$(ctl "$l" lease grant 30 | awk '{print $2}')
  sleep 6
  stop "$l"
  local o=6; [[ $l == 6 ]] && o=7
  for ((i = 0; i < 100; i++)); do [[ "$(leader_of "$o")" != 0 && "$(leader_of "$o")" != "$l" ]] && break; sleep 0.1; done
  # 直接问新的主副本（跟随者转发时主副本可能正好又换了，那时跟随者按自己记的到期时间回答）
  local nl; nl=$(leader_of "$o")
  left=$(ctl "$nl" lease timetolive "$id" | sed -n 's/.*remaining(\([0-9-]*\)s).*/\1/p')
  for n in 6 7 8; do stop "$n"; done
  echo "$left"
}
WITH=$(leaseck --experimental-enable-lease-checkpoint --experimental-lease-checkpoint-interval 1s)
WITHOUT=$(leaseck)
echo "    remaining after a leader change: $WITH s with checkpoints, $WITHOUT s without"
[[ -n "$WITH" && "$WITH" -le 26 && "$WITH" -ge 18 ]] && pass "with lease checkpoints the new leader keeps counting down from the checkpoint" || fail "with checkpoints: $WITH"
[[ -n "$WITHOUT" && "$WITHOUT" -ge 28 ]] && pass "without checkpoints the new leader restarts the TTL (etcd's default)" || fail "without: $WITHOUT"

echo "== big snapshots go to a new member in chunks"
for n in 1 2 3 4; do stop "$n"; done
rm -rf "$W"/d1 "$W"/d2 "$W"/d3 "$W"/d4
AKV_SNAPSHOT_CHUNK=65536 CLIENTS="" start 1 "$C1" --snapshot-count 30
wait_for "a single member with --snapshot-count 30" 10 has_leader 1
BIG=$(head -c 100000 /dev/zero | tr '\0' 'x')
for i in $(seq 1 30); do ctl 1 put "big/$i" "$i-$BIG" >/dev/null; done
for i in $(seq 1 30); do ctl 1 put "small/$i" "$i" >/dev/null; done
ADD=$(ctl 1 member add two --peer-urls=http://127.0.0.1:$(pport 2))
ID2=$(sed -n 's/^Member *\([0-9a-f]*\) added.*/\1/p' <<<"$ADD")
"$AKV" --name "$((16#$ID2))" --data-dir "$W/d2" --listen-client-urls "http://127.0.0.1:$(cport 2)" --listen-peer-urls "http://127.0.0.1:$(pport 2)" \
  --initial-cluster "$C1,$((16#$ID2))=http://127.0.0.1:$(pport 2)" --initial-cluster-state existing 2>>"$W/akv2.log" &
PIDN[2]=$!; PIDS+=($!)
got_all() { [[ "$(ctl 2 get big/ --prefix --count-only --consistency=s -w fields | sed -n 's/^"Count" : //p')" == 30 && "$(ctl 2 get small/30 --print-value-only --consistency=s)" == 30 ]]; }
wait_for "the new member has every key (3 MB of values)" 30 got_all
CH=$(sed -n 's/.*sent the snapshot at index [0-9]* to member [0-9a-f]*: \([0-9]*\) bytes in \([0-9]*\) chunks.*/\2/p' "$W/akv1.log" | tail -1)
[[ -n "$CH" && "$CH" -ge 40 ]] && pass "the leader sent the snapshot in $CH chunks of 64 KiB" || fail "chunks: $(grep -i snapshot "$W/akv1.log" | tail -3)"
grep -q "received the snapshot at index .* in $CH chunks" "$W/akv2.log" && pass "the new member put the chunks together" || fail "receiver log"
[[ "$(ctl 2 get big/7 --print-value-only --consistency=s)" == "7-$BIG" ]] && pass "a 100 KB value is intact on the new member" || fail "value"
ctl 1 put after-snap yes >/dev/null
wait_for "replication goes on after the snapshot" 10 eval '[[ "$(ctl 2 get after-snap --print-value-only --consistency=s)" == yes ]]'
stop 2; stop 1

echo "== TLS for clients and peers, client certificates"
for n in 1 2; do stop "$n" 2>/dev/null || true; done
PKI=$W/pki; mkdir -p "$PKI"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 -subj "/CN=akv-test-ca" \
  -keyout "$PKI/ca.key" -out "$PKI/ca.crt" 2>/dev/null
mkcert() { # mkcert 名字（CN），SAN 127.0.0.1，服务端和客户端都能用
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$1" -keyout "$PKI/$1.key" -out "$PKI/$1.csr" 2>/dev/null
  printf 'subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n' >"$PKI/ext.cnf"
  openssl x509 -req -in "$PKI/$1.csr" -CA "$PKI/ca.crt" -CAkey "$PKI/ca.key" -CAcreateserial -days 30 \
    -extfile "$PKI/ext.cnf" -out "$PKI/$1.crt" 2>/dev/null
}
mkcert server; mkcert root; mkcert alice; mkcert bob
# 另一个 CA 签的证书（不该被接受）
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 -subj "/CN=evil" \
  -keyout "$PKI/evil.key" -out "$PKI/evil.crt" 2>/dev/null
TLSARGS=(--cert-file "$PKI/server.crt" --key-file "$PKI/server.key" --trusted-ca-file "$PKI/ca.crt" --client-cert-auth
  --peer-cert-file "$PKI/server.crt" --peer-key-file "$PKI/server.key" --peer-trusted-ca-file "$PKI/ca.crt" --peer-client-cert-auth)
ST="1=https://127.0.0.1:$(pport 1),2=https://127.0.0.1:$(pport 2),3=https://127.0.0.1:$(pport 3)"
SC="1=https://127.0.0.1:$(cport 1),2=https://127.0.0.1:$(cport 2),3=https://127.0.0.1:$(cport 3)"
for n in 1 2 3; do
  rm -rf "$W/d$n"
  "$AKV" --name "$n" --data-dir "$W/d$n" --listen-client-urls "https://127.0.0.1:$(cport "$n")" \
    --listen-peer-urls "https://127.0.0.1:$(pport "$n")" --initial-cluster "$ST" --initial-cluster-clients "$SC" \
    "${TLSARGS[@]}" 2>>"$W/tls$n.log" &
  PIDN[$n]=$!; PIDS+=($!)
done
TEP="https://127.0.0.1:$(cport 1),https://127.0.0.1:$(cport 2),https://127.0.0.1:$(cport 3)"
tctl() { local who=$1; shift; "$ETCDCTL" --endpoints="${TE:-$TEP}" --cacert "$PKI/ca.crt" --cert "$PKI/$who.crt" --key "$PKI/$who.key" --command-timeout=5s "$@" 2>&1 | sed '/^{"level"/d'; }
tls_up() { [[ "$(tctl alice endpoint status -w json | jget 'len(set(x["Status"].get("leader", 0) for x in d) - {0})')" == 1 ]]; }
wait_for "three replicas with https client and peer URLs (peer client certificates required) elect a leader" 15 tls_up
TL=$(tctl alice endpoint status -w json | jget 'd[0]["Status"]["leader"]'); TF=$(( TL % 3 + 1 ))
[[ "$(TE=https://127.0.0.1:$(cport $TF) tctl alice put tls/k v)" == OK && "$(TE=https://127.0.0.1:$(cport $(( TF % 3 + 1 ))) tctl alice get tls/k --print-value-only)" == v ]] \
  && pass "etcdctl over TLS with a client certificate: put through a follower, get from another" || fail "tls put/get"
NOCERT=$("$ETCDCTL" --endpoints="https://127.0.0.1:$(cport 1)" --cacert "$PKI/ca.crt" --dial-timeout=2s --command-timeout=3s get tls/k 2>&1 | tail -1 || true)
EVIL=$("$ETCDCTL" --endpoints="https://127.0.0.1:$(cport 1)" --cacert "$PKI/ca.crt" --cert "$PKI/evil.crt" --key "$PKI/evil.key" --dial-timeout=2s --command-timeout=3s get tls/k 2>&1 | tail -1 || true)
[[ "$NOCERT" == Error:* && "$EVIL" == Error:* ]] && pass "--client-cert-auth refuses clients without a certificate or with one from another CA" || fail "no cert: $NOCERT / $EVIL"
J=$(curl -s --cacert "$PKI/ca.crt" --cert "$PKI/alice.crt" --key "$PKI/alice.key" "https://127.0.0.1:$(cport 2)/v3/kv/range" -d "{\"key\":\"$(printf tls/k | base64)\"}")
J1=$(curl -s --http1.1 --cacert "$PKI/ca.crt" --cert "$PKI/alice.crt" --key "$PKI/alice.key" "https://127.0.0.1:$(cport 3)/v3/kv/range" -d "{\"key\":\"$(printf tls/k | base64)\"}")
[[ "$J" == *'"value":"dg=="'* && "$J1" == *'"value":"dg=="'* ]] && pass "the JSON gateway over https (HTTP/2 and HTTP/1.1)" || fail "gateway: $J / $J1"
[[ "$(tctl alice member list | grep -c 'https://127.0.0.1')" == 3 ]] && pass "member list shows https peer and client URLs" || fail "member list"
TLID=$(tctl alice lease grant 2 | awk '{print $2}')
TE=https://127.0.0.1:$(cport $TF) tctl alice put tls/leased x --lease="$TLID" >/dev/null
( "$ETCDCTL" --endpoints="https://127.0.0.1:$(cport $TF)" --cacert "$PKI/ca.crt" --cert "$PKI/alice.crt" --key "$PKI/alice.key" lease keep-alive "$TLID" >"$W/tls-ka.out" 2>&1 ) &
TKA=$!
sleep 4
[[ "$(tctl alice get tls/leased --print-value-only)" == x ]] && pass "a lease kept alive through a follower over TLS (renewal forwarded to the leader over https)" || fail "tls keepalive"
kill $TKA 2>/dev/null || true; wait $TKA 2>/dev/null || true

echo "== auth and RBAC over TLS: client certificate CNs as users, restarts"
tctl root user add root:rootpw >/dev/null
tctl root user add alice --no-password >/dev/null
tctl root role add tlsread >/dev/null
tctl root role grant-permission tlsread read tls/ --prefix >/dev/null
tctl root user grant-role alice tlsread >/dev/null
[[ "$(tctl root auth enable)" == "Authentication Enabled" ]] && pass "auth enable (etcdctl adds the root role)" || fail "auth enable"
[[ "$(tctl alice get tls/k --print-value-only)" == v ]] && pass "the certificate CN alice reads with its role, without a password" || fail "cn read"
[[ "$(tctl alice put tls/k x)" == "Error: etcdserver: permission denied" ]] && pass "alice may not write" || fail "cn write"
[[ "$(tctl bob get tls/k)" == "Error: etcdserver: permission denied" ]] && pass "a certificate whose CN is no user is denied" || fail "bob"
[[ "$(tctl root put tls/k2 y)" == OK ]] && pass "the CN root writes" || fail "root"
[[ "$(tctl alice --user root:rootpw put tls/k3 z)" == OK ]] && pass "a password token beats the certificate CN" || fail "token"
for n in 1 2 3; do stop "$n"; done
for n in 1 2 3; do
  "$AKV" --name "$n" --data-dir "$W/d$n" --listen-client-urls "https://127.0.0.1:$(cport "$n")" \
    --listen-peer-urls "https://127.0.0.1:$(pport "$n")" --initial-cluster "$ST" --initial-cluster-clients "$SC" \
    "${TLSARGS[@]}" 2>>"$W/tls$n.log" &
  PIDN[$n]=$!; PIDS+=($!)
done
wait_for "the TLS cluster comes back after all three restart" 15 tls_up
st_after() { [[ "$(tctl root auth status | head -1)" == "Authentication Status: true" && "$(tctl alice put tls/k x)" == "Error: etcdserver: permission denied" ]]; }
wait_for "users, roles and auth enable survive the restart (WAL replay)" 10 st_after

if [[ -n "${ETCD_BIN:-}" ]]; then
  echo "== snapshots in etcd's format: akv -> etcdutl restore -> etcd, etcd -> akv --restore-snapshot"
  ETCDUTL=$(dirname "$ETCD_BIN")/etcdutl
  for n in 1 2 3; do stop "$n"; done
  rm -rf "$W/d1"
  CLIENTS="" start 1 "$C1"
  wait_for "a fresh akv" 10 has_leader 1
  for i in $(seq 1 60); do ctl 1 put "sn/$((i % 9))" "v$i" >/dev/null; done
  SL=$(ctl 1 lease grant 600 | awk '{print $2}')
  ctl 1 put sn/leased x --lease="$SL" >/dev/null; ctl 1 del sn/3 >/dev/null; ctl 1 compaction 40 >/dev/null; ctl 1 put sn/after y >/dev/null
  [[ "$(ctl 1 snapshot save "$W/akv.db")" == *"Snapshot saved at"* ]] && pass "etcdctl snapshot save from akv" || fail "save"
  [[ "$("$ETCDUTL" snapshot status "$W/akv.db" -w json | jget 'd["revision"]')" == "$(ctl 1 get sn/after -w json | jget 'd["header"]["revision"]')" ]] \
    && pass "etcdutl snapshot status reads akv's snapshot (bbolt) and sees the revision" || fail "status"
  rm -rf "$W/er"
  "$ETCDUTL" snapshot restore "$W/akv.db" --data-dir "$W/er" --name r1 --initial-cluster r1=http://127.0.0.1:14771 \
    --initial-advertise-peer-urls http://127.0.0.1:14771 >"$W/restore.log" 2>&1 && pass "etcdutl snapshot restore of akv's snapshot" || { cat "$W/restore.log"; fail "restore"; }
  "$ETCD_BIN" --name r1 --data-dir "$W/er" --listen-client-urls http://127.0.0.1:14770 --advertise-client-urls http://127.0.0.1:14770 \
    --listen-peer-urls http://127.0.0.1:14771 --initial-advertise-peer-urls http://127.0.0.1:14771 \
    --initial-cluster r1=http://127.0.0.1:14771 >"$W/er.log" 2>&1 &
  RPID=$!; PIDS+=($RPID)
  wait_for "etcd starts on the data restored from akv's snapshot" 20 curl -sf -m 1 http://127.0.0.1:14770/health
  same() { [[ "$(ctl "$1" "${@:3}")" == "$(ctl "$2" "${@:3}")" ]]; }
  # -w json 的 kvs（header 里的编号两边不一样）
  kvs() { ctl "$1" get "${@:2}" -w json | jget '(d["header"]["revision"], d.get("kvs"))'; }
  same_kvs() { [[ "$(kvs "$1" "${@:3}")" == "$(kvs "$2" "${@:3}")" ]]; }
  ER=127.0.0.1:14770
  same_kvs 1 $ER sn/ --prefix && same_kvs 1 $ER sn/1 --rev 41 && same 1 $ER lease list && same 1 $ER get sn/1 --rev 39 \
    && pass "the restored etcd has the same keys, history after the compaction, compaction point and leases" || fail "restored contents"
  H1=$(ctl 1 endpoint hashkv -w json | jget 'd[0]["HashKV"]["hash"]'); H2=$(ctl $ER endpoint hashkv -w json | jget 'd[0]["HashKV"]["hash"]')
  [[ "$H1" == "$H2" ]] && pass "and the same endpoint hashkv ($H1)" || fail "hash $H1 / $H2"
  for i in $(seq 1 20); do ctl $ER put "sn/e$((i % 4))" "w$i" >/dev/null; done
  ctl $ER compaction "$(ctl $ER get sn/e1 -w json | jget 'd["header"]["revision"] - 5')" >/dev/null
  ctl $ER snapshot save "$W/etcd.db" >/dev/null
  stop 1
  RC="1=http://127.0.0.1:$(pport 1),2=http://127.0.0.1:$(pport 2),3=http://127.0.0.1:$(pport 3)"
  for n in 1 2 3; do rm -rf "$W/d$n"; CLIENTS="" start "$n" "$RC" --restore-snapshot "$W/etcd.db"; done
  wait_for "three akv members restored from etcd's snapshot elect a leader" 15 has_leader 1
  same_kvs $ER 2 sn/ --prefix && same_kvs $ER 3 sn/e1 --rev "$(ctl $ER get sn/e1 -w json | jget 'd["header"]["revision"] - 3')" \
    && pass "akv restored from etcd's snapshot has the same keys and history" || fail "akv restored contents"
  H3=$(ctl $ER endpoint hashkv -w json | jget 'd[0]["HashKV"]["hash"]'); H4=$(ctl 3 endpoint hashkv -w json | jget 'd[0]["HashKV"]["hash"]')
  [[ "$H3" == "$H4" ]] && pass "and the same endpoint hashkv as etcd ($H3)" || fail "hash $H3 / $H4"
  [[ "$(ctl 2 put sn/new z)" == OK && "$(ctl 3 get sn/new --print-value-only)" == z ]] && pass "the restored akv cluster takes writes" || fail "write after restore"
  kill $RPID 2>/dev/null || true
  for n in 1 2 3; do stop "$n"; done

  echo "== etcdctl user / role / auth against etcd and akv"
  for n in 1 2 3; do stop "$n"; done
  rm -rf "$W/d1" "$W/etcd2"
  CLIENTS="" start 1 "$C1"
  "$ETCD_BIN" --name e2 --data-dir "$W/etcd2" --listen-client-urls http://127.0.0.1:14780 --advertise-client-urls http://127.0.0.1:14780 \
    --listen-peer-urls http://127.0.0.1:14781 --initial-advertise-peer-urls http://127.0.0.1:14781 \
    --initial-cluster e2=http://127.0.0.1:14781 >"$W/etcd2.log" 2>&1 &
  PIDS+=($!)
  wait_for "a fresh etcd" 20 curl -sf -m 1 http://127.0.0.1:14780/health
  wait_for "a fresh akv" 10 has_leader 1
  if python3 scripts/akv-auth.py "$ETCDCTL" 127.0.0.1:14780 "127.0.0.1:$(cport 1)" >"$W/auth-compat.out" 2>&1; then
    pass "etcd and akv print $(tail -1 "$W/auth-compat.out") (users, roles, permissions, tokens, denials)"
  else
    cat "$W/auth-compat.out"; fail "auth compat"
  fi
fi

echo "akv ext test passed ($PASS checks)"
