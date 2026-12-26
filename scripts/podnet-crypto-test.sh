#!/usr/bin/env bash
# 覆盖网络加密的集成测试（不用 QEMU，几十秒）：两台“宿主机”的交换机（ak-podnet）之间隔着一个记录字节的
# UDP 中继（scripts/podnet-probe.py relay），两个假节点（UDP 套接字，和 QEMU 的 -netdev dgram 一样）分别接两台
# 交换机，互发带标记的以太网帧。
#   - 没有密钥：帧送到了，抓包里能看到标记（明文）；
#   - 同一把密钥：帧送到了，抓包里看不到标记；重放、篡改的包被丢掉并计数；
#   - 密钥不一样、一边有密钥一边没有：帧送不到，日志里有原因；
#   - 换密钥：一边持续互发帧，一边分几步改两边的密钥文件（热加载，不重启），一帧不丢；
#   - 测一下明文和加密时单播帧来回的延迟。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
B=./target/release/ak-podnet
PROBE="python3 scripts/podnet-probe.py"
OUT=$ROOT/target/podnet-crypto
mkdir -p "$OUT"
SWA=127.0.0.1:29401 SWB=127.0.0.1:29402
OVA=127.0.0.1:29411 OVB=127.0.0.1:29412
# 中继：A 把 B 写成 29420，B 把 A 写成 29421
RA=127.0.0.1:29420 RB=127.0.0.1:29421
N1=127.0.0.1:29431 N2=127.0.0.1:29432
K1=$(head -c 32 /dev/urandom | base64)
K2=$(head -c 32 /dev/urandom | base64)
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; wait 2>/dev/null || true; }
trap cleanup EXIT
PASSED=0
pass() { printf '  PASS %s\n' "$1"; PASSED=$((PASSED + 1)); }
fail() { printf '  FAIL %s\n' "$1"; for f in "$OUT"/a.log "$OUT"/b.log; do echo "--- $f"; tail -15 "$f" || true; done; exit 1; }

echo "== build"
cargo build --release -q --bin ak-podnet

SW_PIDS=()
# start_switches <A 的密钥参数> <B 的密钥参数>（空字符串表示不加密）
start_switches() {
  stop_switches
  : > "$OUT/a.log"; : > "$OUT/b.log"; : > "$OUT/capture.bin"
  # shellcheck disable=SC2086
  AK_PODNET_STATS_SECS=1 $B --listen $SWA --overlay $OVA --peer $RA $1 2>>"$OUT/a.log" &
  SW_PIDS+=($!); PIDS+=($!)
  # shellcheck disable=SC2086
  AK_PODNET_STATS_SECS=1 $B --listen $SWB --overlay $OVB --peer $RB $2 2>>"$OUT/b.log" &
  SW_PIDS+=($!); PIDS+=($!)
  $PROBE relay --a-side $RA --a-target $OVA --b-side $RB --b-target $OVB --capture "$OUT/capture.bin" >>"$OUT/relay.log" 2>&1 &
  RELAY=$!; SW_PIDS+=($RELAY); PIDS+=($RELAY)
  sleep 0.5
}
stop_switches() {
  for p in "${SW_PIDS[@]}"; do kill "$p" 2>/dev/null || true; wait "$p" 2>/dev/null || true; done
  SW_PIDS=()
}
exchange() { $PROBE exchange --n1 $N1 --sw1 $SWA --n2 $N2 --sw2 $SWB "$@"; }
# stat_ge <日志> <计数名> <至少>：等计数日志里这个计数到了这个数
stat_ge() {
  for _ in $(seq 1 30); do
    local v
    v=$(grep -oE "$2=[0-9]+" "$1" | tail -1 | cut -d= -f2)
    [[ -n "$v" && "$v" -ge "$3" ]] && return 0
    sleep 0.2
  done
  return 1
}
stat_of() { grep -oE "$2=[0-9]+" "$1" | tail -1 | cut -d= -f2; }

printf '%s\n' "$K1" > "$OUT/k1"
printf '# 另一把\n%s\n' "$K2" > "$OUT/k2"

echo "== no key: plaintext VXLAN (as before)"
start_switches "" ""
MARK=AK-PROBE-$(head -c 6 /dev/urandom | od -An -tx1 | tr -d ' \n')
exchange --payload "$MARK" && pass "without a key, frames cross the overlay" || fail "plaintext exchange"
$PROBE grep --capture "$OUT/capture.bin" --needle "$MARK" --expect present \
  && pass "without a key, the payload is visible on the wire" || fail "plaintext not visible?"
grep -q "PLAINTEXT" "$OUT/a.log" && pass "the switch says at startup that the overlay is plaintext" || fail "no plaintext warning"
PLAIN_PING=$($PROBE ping --n1 $N1 --sw1 $SWA --n2 $N2 --sw2 $SWB --count 2000 --size 1400 --label "plaintext")

echo "== same key on both hosts"
start_switches "--key $OUT/k1" "--key $OUT/k1"
grep -q "encrypted and authenticated with ChaCha20-Poly1305 (sending with key" "$OUT/a.log" \
  && pass "the switch says at startup that the overlay is encrypted (and which key id it sends with)" || fail "no crypto banner"
MARK=AK-PROBE-$(head -c 6 /dev/urandom | od -An -tx1 | tr -d ' \n')
exchange --payload "$MARK" && pass "with the same key, frames cross the overlay both ways" || fail "keyed exchange"
$PROBE grep --capture "$OUT/capture.bin" --needle "$MARK" --expect absent --min-bytes 200 \
  && pass "with a key, the payload never appears on the wire" || fail "plaintext on the wire with a key"
stat_ge "$OUT/b.log" received 2 && stat_ge "$OUT/a.log" sent 2 \
  && pass "sent/received counters show up in the stats line ($(grep 'overlay stats' "$OUT/b.log" | tail -1 | sed 's/.*overlay stats/overlay stats/'))" || fail "stats"
KEYED_PING=$($PROBE ping --n1 $N1 --sw1 $SWA --n2 $N2 --sw2 $SWB --count 2000 --size 1400 --label "chacha20-poly1305")

echo "== replay and tampering"
R0=$(stat_of "$OUT/b.log" dropped-replay)
MARK=AK-REPLAY-$(head -c 6 /dev/urandom | od -An -tx1 | tr -d ' \n')
exchange --payload "$MARK" >/dev/null || fail "exchange before replay"
# 中继把记下的 A→B 的包再发一遍；B 一个也不收（节点 2 收不到第二份）
python3 - "$N2" "$SWB" "$MARK" "$RELAY" <<'EOF' && pass "replayed packets are not delivered again" || fail "replay delivered"
import os, select, signal, socket, sys, time
h, p = sys.argv[1].rsplit(":", 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind((h, int(p)))
sh, sp = sys.argv[2].rsplit(":", 1)
s.sendto(b"\xff" * 6 + bytes([0x52, 0x54, 0, 0xa4, 0xff, 2]) + b"\x88\xb5hello", (sh, int(sp)))
time.sleep(0.3)
while select.select([s], [], [], 0.05)[0]: s.recvfrom(65536)
os.kill(int(sys.argv[4]), signal.SIGUSR1)
end = time.time() + 2
while time.time() < end:
    if select.select([s], [], [], 0.2)[0]:
        f, _ = s.recvfrom(65536)
        if sys.argv[3].encode() in f:
            print("replayed frame delivered"); sys.exit(1)
EOF
stat_ge "$OUT/b.log" dropped-replay $((R0 + 1)) && grep -q "replayed or too old" "$OUT/b.log" \
  && pass "the receiver counts the replays (dropped-replay $R0 -> $(stat_of "$OUT/b.log" dropped-replay)) and logs why" || fail "replay not counted"
A0=$(stat_of "$OUT/b.log" dropped-auth)
kill -USR2 "$RELAY"; sleep 0.3
MARK=AK-TAMPER-$(head -c 6 /dev/urandom | od -An -tx1 | tr -d ' \n')
T=$(exchange --payload "$MARK" --timeout 1 2>&1 || true)
kill -USR2 "$RELAY"; sleep 0.3
grep -q "node-1 -> node-2 delivered=False" <<<"$T" && pass "a tampered packet is not delivered" || fail "tampered packet delivered: $T"
stat_ge "$OUT/b.log" dropped-auth $((A0 + 1)) && grep -q "authentication failed" "$OUT/b.log" \
  && pass "a packet with one flipped bit fails authentication (dropped-auth $A0 -> $(stat_of "$OUT/b.log" dropped-auth))" || fail "tampering not detected"
exchange --payload "AK-AFTER-TAMPER" && pass "traffic flows again after the tampering stops" || fail "after tamper"

echo "== different keys / key on one side only"
start_switches "--key $OUT/k1" "--key $OUT/k2"
exchange --payload "AK-WRONG-KEY" --expect no --timeout 1.5 && pass "hosts with different keys cannot reach each other" || fail "wrong key delivered"
stat_ge "$OUT/b.log" dropped-auth 1 && stat_ge "$OUT/a.log" dropped-auth 1 && grep -q "authentication failed" "$OUT/a.log" \
  && pass "both sides count and log the authentication failures" || fail "wrong key not counted"
start_switches "--key $OUT/k1" ""
exchange --payload "AK-HALF-KEY" --expect no --timeout 1.5 && pass "a keyed host and an unkeyed host cannot reach each other" || fail "half key delivered"
sleep 1.2
grep -q "requires encryption" "$OUT/a.log" && pass "the keyed host refuses plaintext VXLAN packets" || fail "plaintext accepted by keyed host"
grep -q "this switch has no --pod-net-key" "$OUT/b.log" && pass "the unkeyed host says it got encrypted packets it cannot read" || fail "unkeyed host silent"
printf 'short\n' > "$OUT/bad"
if $B --listen 127.0.0.1:29409 --overlay 127.0.0.1:29419 --peer $RA --key "$OUT/bad" 2>"$OUT/bad.log"; then fail "short key accepted"; fi
grep -q "too short" "$OUT/bad.log" && pass "a key shorter than 32 bytes is refused at startup" || fail "short key message"
AK_PODNET_KEY="$K1" $B --listen 127.0.0.1:29409 --overlay 127.0.0.1:29419 --peer $RA 2>"$OUT/env.log" &
EP=$!; PIDS+=($EP); sleep 0.5; kill $EP; wait $EP 2>/dev/null || true
grep -q "ChaCha20-Poly1305" "$OUT/env.log" && pass "AK_PODNET_KEY works instead of --key" || fail "env key"

echo "== key rotation without restarting or losing frames"
printf '%s\n' "$K1" > "$OUT/ka"; printf '%s\n' "$K1" > "$OUT/kb"
start_switches "--key $OUT/ka" "--key $OUT/kb"
$PROBE rotate --n1 $N1 --sw1 $SWA --n2 $N2 --sw2 $SWB --files "$OUT/ka,$OUT/kb" --old "$K1" --new "$K2" --phase-secs 3 \
  && pass "rotating the key on both hosts in three steps loses no frame" || fail "frames lost during rotation"
[[ $(grep -c "pod network keys reloaded" "$OUT/a.log") -ge 3 && $(grep -c "pod network keys reloaded" "$OUT/b.log") -ge 3 ]] \
  && pass "both switches reloaded their key file at every step" || fail "reload log"
[[ $(stat_of "$OUT/a.log" dropped-auth) == 0 && $(stat_of "$OUT/b.log" dropped-auth) == 0 ]] \
  && pass "no packet failed authentication during the rotation" || fail "auth drops during rotation"
# 换完以后只认新密钥：只有旧密钥的交换机进不来
stop_switches
start_switches "--key $OUT/ka" "--key $OUT/k1"
exchange --payload "AK-OLD-KEY" --expect no --timeout 1.5 && pass "after the rotation a host with only the old key is shut out" || fail "old key still works"
stop_switches

echo "== cost"
echo "  $PLAIN_PING"
echo "  $KEYED_PING"
echo "== $PASSED checks passed"
