#!/usr/bin/env bash
# 模型 harness 状态的持久化和复制：akd + 模拟节点 + 本地的假模型服务器（scripts/fake-llm.py，带一个会数调用次数的
# 假工具 POST /tool/<名字>）。不连任何真的模型 API。
#
# 单副本（--data-dir），每一项都在中途 kill -9 akd 再起来：
#   - chat 的历史接着用（同一个 Pod 第二轮看得到第一轮）；
#   - 用量和预算还在：重启前用完的按天预算重启后还是用完的，用量的数字一样；
#   - Agent 循环在等模型的时候 akd 被杀：重启后从最后一步接着做、做完，每个有副作用的工具都只执行一次；
#   - Agent 循环在有副作用的工具执行到一半时 akd 被杀：结果丢了，重启后不再做，循环以“结果未知”结束，
#     程序用 try 接住；
#   - 执行记录的上限（transcriptMaxSteps）和按时间清理（transcriptRetentionSeconds）；
#   - 会话、请求、预算的接口和 akctl，删 Pod、删命名空间时一起清掉。
# 高可用（3 个副本，AKD_HA_CHECK=1 交叉检查）：杀掉主副本以后 chat 历史、用量、用完的预算都在新的主副本上，
# Hook 签名的信任配置（在旧的主副本上设的 CA 和密钥表）在新的主副本上照样校验签名，
# 正在跑的 Agent 循环在新的主副本上接着做完、工具只执行一次；最后各副本的交叉检查没有对不上的。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
FAKE=13490
API=127.0.0.1:13480
GW=127.0.0.1:13470
KEY=sk-fake-persist-41c2
# 每次跑一个新目录（不删旧的；cargo clean 会清掉 target/）
D=$ROOT/target/harness-persist/run-$(date +%s)-$$
mkdir -p "$D"
PIDS=()
AKD=""
declare -A RPID
cleanup() {
  for p in "${PIDS[@]}" "${RPID[@]}" $AKD; do kill "$p" 2>/dev/null || true; done
}
trap cleanup EXIT
PASSED=0
pass() { printf '  PASS %s\n' "$1"; PASSED=$((PASSED + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 "$D/akd.log" 2>/dev/null || true
  for i in 1 2 3; do [[ -f $D/r$i.log ]] && { echo "--- replica $i"; tail -15 "$D/r$i.log"; }; done
  exit 1
}
expect() { if grep -qF -- "$2" <<<"$3"; then pass "$1"; else fail "$1: expected '$2' in: $3"; fi; }
expect_re() { if grep -qE -- "$2" <<<"$3"; then pass "$1"; else fail "$1: expected /$2/ in: $3"; fi; }
expect_not() { if grep -qF -- "$2" <<<"$3"; then fail "$1: did not expect '$2' in: $3"; else pass "$1"; fi; }

cargo build --release -q
A="./target/release/akctl --server $API"
python3 scripts/fake-llm.py $FAKE --key $KEY --log "$D/fake.log" 2>"$D/fake.err" &
PIDS+=($!)
for _ in $(seq 1 50); do curl -s "http://127.0.0.1:$FAKE/requests" >/dev/null 2>&1 && break; sleep 0.1; done
toolcount() { curl -s "http://127.0.0.1:$FAKE/toolcount" | python3 -c 'import json,sys; print(json.load(sys.stdin).get(sys.argv[1],0))' "$1"; }

start_akd() {
  ./target/release/akd --api $API --nodes $GW --data-dir "$D/single" 2>>"$D/akd.log" &
  AKD=$!
  for _ in $(seq 1 100); do curl -s "http://$API/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "akd did not start"
}
kill_akd() {
  kill -9 "$AKD"
  wait "$AKD" 2>/dev/null || true
  AKD=""
}
restart_akd() { kill_akd; sleep "${1:-1}"; start_akd; }

# 建 Pod（不等）；等 Pod 跑完并打印 [phase] 和输出
pod_json() { # 名字 caps 程序 注解JSON
  local capj
  capj=$(python3 -c 'import json,sys; print(json.dumps([c for c in sys.argv[1].split(",") if c]))' "$2")
  python3 -c 'import json,sys; print(json.dumps({"apiVersion":"v1","kind":"Pod","metadata":{"name":sys.argv[1],"annotations":json.loads(sys.argv[4])},"spec":{"program":sys.argv[2],"caps":json.loads(sys.argv[3]),"fuel":1000000}}))' \
    "$1" "$3" "$capj" "${4:-{\}}"
}
create_pod() { # api 命名空间 名字 caps 程序 [注解]
  pod_json "$3" "$4" "$5" "${6:-{\}}" >"$D/pod.json"
  curl -sf -XPOST "http://$1/api/v1/namespaces/$2/pods" --data-binary @"$D/pod.json" >/dev/null \
    || fail "create pod $2/$3"
}
wait_pod() { # api 命名空间 名字
  local phase=""
  for _ in $(seq 1 400); do
    phase=$(curl -s "http://$1/api/v1/namespaces/$2/pods/$3" | python3 -c 'import json,sys
try: print(json.load(sys.stdin).get("status",{}).get("phase",""))
except Exception: print("")')
    [[ $phase == Succeeded || $phase == Failed ]] && break
    sleep 0.25
  done
  printf '[%s] ' "$phase"
  curl -s "http://$1/api/v1/namespaces/$2/pods/$3/log"
}
mkns() { curl -sf -XPOST "http://$1/api/v1/namespaces" -d "{\"metadata\":{\"name\":\"$2\"}}" >/dev/null || true; }
cm() { # api 命名空间 名字 data(JSON)
  curl -s -XDELETE "http://$1/api/v1/namespaces/$2/configmaps/$3" >/dev/null
  curl -sf -XPOST "http://$1/api/v1/namespaces/$2/configmaps" -d "{\"metadata\":{\"name\":\"$3\"},\"data\":$4}" >/dev/null \
    || fail "create configmap $2/$3"
}
secret() { curl -sf -XPOST "http://$1/api/v1/namespaces/$2/secrets" -d "{\"metadata\":{\"name\":\"$3\"},\"stringData\":{\"apiKey\":\"$KEY\"}}" >/dev/null || fail "create secret"; }
model_cm() { # api 命名空间 [额外的键,]
  cm "$1" "$2" ak-model "{${3:-}\"provider\":\"openai\",\"model\":\"fake-gpt\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"priceInputPerMTok\":\"2\",\"priceOutputPerMTok\":\"8\",\"maxSteps\":\"6\",\"tools\":\"http\"}"
}
wait_until() { # 秒数 命令...
  local t=$1; shift
  for _ in $(seq 1 $((t * 5))); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done
  return 1
}
usage_of() { # api 命名空间 → "calls tokens cost"
  curl -s "http://$1/usage" | python3 -c 'import json,sys
d=json.load(sys.stdin); ns=[x for x in d["namespaces"] if x["namespace"]==sys.argv[1]]
print("%d %d %.9f" % (ns[0]["calls"], ns[0]["inputTokens"]+ns[0]["outputTokens"], ns[0]["costUSD"]) if ns else "none")' "$2"
}
# 有副作用的工具调用：POST 到假工具
fx() { printf 'TOOL http_request {\\"method\\":\\"POST\\",\\"url\\":\\"http://127.0.0.1:%s/tool/%s\\",\\"body\\":\\"x\\"}' "$FAKE" "$1"; }

echo "== single control plane with --data-dir: state survives kill -9"
# state.json + 追加写的 state.log（plog.rs）：每追加一条都从磁盘恢复一份和现在的状态比较
export AKD_PERSIST_CHECK=1
start_akd
./target/release/ak-node-sim --name hp-sim --server $GW 2>"$D/sim.log" &
PIDS+=($!)
wait_until 20 bash -c "$A nodes | grep -q ' Ready'" || fail "node did not join"
mkns $API hp
secret $API hp llm
model_cm $API hp

echo "-- chat history continues after a restart"
create_pod $API hp chat-1 ask '"c" "My name is Ada" chat . cr 7000 sleep "c" "who am I?" chat .'
wait_until 20 bash -c "$A session chat-1 c -n hp | grep -q 'assistant: echo: My name is Ada'" \
  || fail "first turn not saved: $($A sessions -A)"
pass "the first turn is saved as a session"
restart_akd 1
out=$(wait_pod $API hp chat-1)
expect "the second turn sees the first one after the restart" "who am I? (turn 2; first: My name is Ada)" "$out"
expect "akctl session shows both turns" "user: who am I?" "$($A session chat-1 c -n hp)"
expect_re "akctl sessions lists it" "^hp +chat-1 +c +4 +2 " "$($A sessions -n hp)"

echo "-- usage and budgets survive a restart"
mkns $API hpb
secret $API hpb llm
model_cm $API hpb '"budgets":"namespace/daily/tokens=1, model/monthly/usd=100",'
create_pod $API hpb b-1 ask '"one" ask . cr "two" ask .'
out=$(wait_pod $API hpb b-1)
expect "the daily namespace budget refuses the second call" "budget exhausted: namespace hpb has used" "$out"
expect_re "the refusal says when the window resets" "of its 1 daily tokens \\(resets at [0-9]{4}-[0-9]{2}-[0-9]{2}T00:00:00Z\\)" "$out"
before=$(usage_of $API hp)
before_b=$(usage_of $API hpb)
restart_akd 1
[[ $(usage_of $API hp) == "$before" && $(usage_of $API hpb) == "$before_b" ]] \
  && pass "usage is the same after the restart ($before)" || fail "usage changed: $before -> $(usage_of $API hp)"
create_pod $API hpb b-2 ask '"three" ask .'
out=$(wait_pod $API hpb b-2)
expect "an exhausted budget stays exhausted after the restart" "budget exhausted: namespace hpb has used" "$out"
b=$($A budgets -n hpb)
expect_re "akctl budgets marks it exhausted" "namespace +daily +tokens +1 .*EXHAUSTED" "$b"
expect_re "akctl budgets shows the monthly model budget" "model +monthly +usd +100 " "$b"
u=$(curl -s "http://$API/usage")
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); m=[x for x in d["models"] if x["namespace"]=="hp" and x["model"]=="fake-gpt"]; assert m and m[0]["daily"]["calls"]>=2 and m[0]["monthly"]["calls"]>=2, d' "$u" \
  && pass "usage has per-model ledgers with daily and monthly windows" || fail "usage json: $u"
expect_re "akctl usage shows today's tokens" "^hp +\\* +[0-9]+ +0 +[0-9]+ +[0-9]+ +[0-9.]+ +[1-9][0-9]* " "$($A usage)"

echo "-- an agent loop interrupted while waiting for the model resumes after a restart"
goal="R1 $(fx fx1)
R2 $(fx fx2)
SLEEP2 6"
create_pod $API hp agent-1 ask,http "\"$goal\" agent ."
wait_until 30 bash -c "[[ \$(curl -s http://127.0.0.1:$FAKE/toolcount | grep -c fx1) -ge 1 ]]" || fail "fx1 never ran"
sleep 1.5
r=$($A agentruns -n hp)
expect_re "akctl agentruns shows the loop at step 1" "^hp +agent-1 +agent +running +1 " "$r"
restart_akd 2
out=$(wait_pod $API hp agent-1)
expect "the loop finishes after the restart" "[Succeeded] done: http_request=ok fx2 #1" "$out"
sleep 1
[[ $(toolcount fx1) == 1 && $(toolcount fx2) == 1 ]] && pass "each side-effecting tool ran exactly once" \
  || fail "tool counts: $(curl -s http://127.0.0.1:$FAKE/toolcount)"
t=$($A transcript agent-1 -n hp)
expect "the transcript records the resume" "continuing after 1 model step(s); 0 of 0 tool call(s)" "$t"
expect_re "and the steps before the restart" "agent step 1 +fake-gpt" "$t"
expect_re "the resumed request is counted" '^[1-9]' "$(curl -s http://$API/metrics | grep -F 'ak_agent_resumed_total{namespace="hp",kind="agent"}' | awk '{print $NF}')"

echo "-- a side-effecting tool call in flight during a restart is not repeated"
goal="R1 TOOL http_request {\\\"method\\\":\\\"POST\\\",\\\"url\\\":\\\"http://127.0.0.1:$FAKE/tool/slowfx?sleep=3\\\",\\\"body\\\":\\\"x\\\"}"
create_pod $API hp agent-2 ask,http "try \"$goal\" agent . catch \"CAUGHT: \" . . end"
wait_until 30 bash -c "[[ \$(curl -s http://127.0.0.1:$FAKE/toolcount | grep -c slowfx) -ge 1 ]]" || fail "slowfx never ran"
kill_akd
# 工具在 akd 停着的时候做完：结果送不到控制面
sleep 5
start_akd
out=$(wait_pod $API hp agent-2)
expect "the program catches the agent's error" "[Succeeded] CAUGHT: " "$out"
expect "the loop ends with an outcome-unknown error" "outcome unknown: tool call call_1_0 (http_request) was sent to the node before the control plane restarted" "$out"
sleep 4
[[ $(toolcount slowfx) == 1 ]] && pass "the in-flight tool call was not repeated" || fail "slowfx ran $(toolcount slowfx) times"
expect "an agent.outcome-unknown event is recorded" "agent.outcome-unknown" "$(curl -s "http://$API/events?format=text")"

echo "-- retention limits trim transcripts"
cm $API ak-system ak-model '{"transcriptMaxSteps":"6"}'
create_pod $API hp trim-1 ask '"a" ask drop "b" ask drop "c" ask drop "d" ask .'
wait_pod $API hp trim-1 >/dev/null
j=$(curl -s "http://$API/transcripts/hp/trim-1")
python3 -c 'import json,sys; s=json.loads(sys.argv[1])["steps"]; assert len(s)==6 and s[0]["seq"]==3 and s[-1]["seq"]==8, [x["seq"] for x in s]' "$j" \
  && pass "transcriptMaxSteps keeps the newest 6 steps" || fail "transcript: $j"
restart_akd 1
j=$(curl -s "http://$API/transcripts/hp/trim-1")
python3 -c 'import json,sys; s=json.loads(sys.argv[1])["steps"]; assert len(s)==6 and s[0]["seq"]==3, s' "$j" \
  && pass "the trimmed transcript is what comes back after a restart" || fail "transcript after restart: $j"
cm $API ak-system ak-model '{"transcriptRetentionSeconds":"2"}'
wait_until 40 bash -c "[[ \$(curl -s -o /dev/null -w '%{http_code}' http://$API/transcripts/hp/trim-1) == 404 ]]" \
  && pass "transcriptRetentionSeconds drops old steps" || fail "old transcript still there: $($A transcripts -A)"
curl -s -XDELETE "http://$API/api/v1/namespaces/ak-system/configmaps/ak-model" >/dev/null

echo "-- the API and akctl manage sessions and transcripts; deletes clean up"
create_pod $API hp chat-2 ask '"x" "hello" chat drop "y" "there" chat .'
wait_pod $API hp chat-2 >/dev/null
expect "akctl session lists a pod's conversations" "chat-2" "$($A session chat-2 -n hp)"
expect "akctl session rm deletes one conversation" "1 conversation(s) of hp/chat-2 deleted" "$($A session rm chat-2 x -n hp)"
expect_not "the other one stays" " x " "$($A session chat-2 -n hp)"
expect "akctl transcript rm" "transcript of hp/chat-2 deleted" "$($A transcript rm chat-2 -n hp)"
[[ $(curl -s -o /dev/null -w '%{http_code}' "http://$API/transcripts/hp/chat-2") == 404 ]] \
  && pass "the transcript is gone" || fail "transcript still there"
create_pod $API hp chat-3 ask '"z" "bye" chat .'
wait_pod $API hp chat-3 >/dev/null
expect "a pod has its own usage ledger" '"pod":"chat-3"' "$(curl -s "http://$API/usage")"
for p in chat-2 chat-3; do curl -sf -XDELETE "http://$API/api/v1/namespaces/hp/pods/$p" >/dev/null || fail "delete pod $p"; done
[[ $(curl -s -o /dev/null -w '%{http_code}' "http://$API/sessions/hp/chat-2?conversation=y") == 404 && \
   $(curl -s -o /dev/null -w '%{http_code}' "http://$API/sessions/hp/chat-3?conversation=z") == 404 && \
   $(curl -s -o /dev/null -w '%{http_code}' "http://$API/transcripts/hp/chat-3") == 404 ]] \
  && pass "deleting a pod deletes its sessions and transcript" || fail "pod leftovers: $($A sessions -A) $($A transcripts -A)"
expect_not "and its usage ledger" '"pod":"chat-3"' "$(curl -s "http://$API/usage")"
curl -sf -XDELETE "http://$API/api/v1/namespaces/hpb" >/dev/null || fail "delete namespace"
wait_until 20 bash -c "! curl -s http://$API/usage | grep -q '\"namespace\":\"hpb\"'" \
  && pass "deleting a namespace deletes its ledgers" || fail "hpb ledgers left: $(curl -s http://$API/usage)"
grep -qE '\[persist\] replayed [1-9][0-9]* record' "$D/akd.log" \
  && pass "after kill -9 the state came back from state.json plus the records appended to state.log" || fail "no log replay: $(grep persist "$D/akd.log" | tail -5)"
M=$(curl -s "http://$API/metrics")
[[ $(awk '/^ak_persist_check_runs_total /{print $2}' <<<"$M") -gt 0 && $(awk '/^ak_persist_check_failures_total /{print $2}' <<<"$M") == 0 ]] \
  && ! grep -q "\[persist\] CHECK FAILED" "$D/akd.log" \
  && pass "every append to state.log restores to the current state ($(awk '/^ak_persist_log_records_total /{print $2}' <<<"$M") records)" \
  || fail "state log cross-check: $(grep '^ak_persist' <<<"$M")"
kill_akd
unset AKD_PERSIST_CHECK

echo "== high availability: three replicas, the leader is killed"
export AKD_HA_CHECK=1
export AK_HA_TOKEN=ha-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
HAPI=(x 127.0.0.1:13481 127.0.0.1:13482 127.0.0.1:13483)
HGW=(x 127.0.0.1:13471 127.0.0.1:13472 127.0.0.1:13473)
PEERS="1=${HAPI[1]}@127.0.0.1:13581,2=${HAPI[2]}@127.0.0.1:13582,3=${HAPI[3]}@127.0.0.1:13583"
ALL="${HAPI[1]},${HAPI[2]},${HAPI[3]}"
H="./target/release/akctl --server $ALL"
start_r() {
  mkdir -p "$D/r$1"
  ./target/release/akd --id "$1" --peers "$PEERS" --api "${HAPI[$1]}" --nodes "${HGW[$1]}" \
    --data-dir "$D/r$1" 2>>"$D/r$1.log" &
  RPID[$1]=$!
}
hstatus() { curl -s "http://${HAPI[$1]}/ha/status" 2>/dev/null || true; }
leader() { for i in 1 2 3; do [[ -n ${RPID[$i]:-} ]] && hstatus "$i" | grep -q '"role":"leader"' && { echo "$i"; return 0; }; done; return 1; }
kill_r() { kill -9 "${RPID[$1]}"; wait "${RPID[$1]}" 2>/dev/null || true; unset "RPID[$1]"; }
for i in 1 2 3; do start_r "$i"; done
wait_until 20 leader || fail "no leader"
L=$(leader)
pass "replica $L is the leader"
# Hook 签名的信任配置（CA 和密钥表）只在主副本上设一次，随复制到每个副本：副本不用各自放密钥文件
$H hook ca create "$D/hookca" --cn "ha hook CA" >/dev/null
$H hook cert issue "$D/hookca" "ha signer" --out "$D/hasigner" >/dev/null
HK=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf 'hak hmac-sha256 %s\n' "$HK" > "$D/hakeys"
./target/release/akctl --server "${HAPI[$L]}" hook trust set --ca "$D/hookca/ca.pem" --keys "$D/hakeys" >/dev/null || fail "hook trust set on the leader"
printf '1\n' > "$D/hb.ak"
./target/release/ak-node-sim --name hp-ha --server "${HGW[1]},${HGW[2]},${HGW[3]}" 2>"$D/sim-ha.log" &
PIDS+=($!)
wait_until 30 bash -c "$H nodes | grep -q 'hp-ha .*Ready'" || fail "node did not join the leader"
LA=${HAPI[$L]}
mkns "$LA" ha
secret "$LA" ha llm
model_cm "$LA" ha
mkns "$LA" hab
secret "$LA" hab llm
model_cm "$LA" hab '"budgetTokens":"1",'
create_pod "$LA" hab hb-1 ask '"one" ask . cr "two" ask .'
expect "the namespace budget is exhausted before the failover" "budget exhausted: namespace hab has used" "$(wait_pod "$LA" hab hb-1)"
before_b=$(usage_of "$LA" hab)
create_pod "$LA" ha hchat ask '"c" "My name is Grace" chat . cr 8000 sleep "c" "who am I?" chat .'
wait_until 20 bash -c "$H session hchat c -n ha | grep -q 'My name is Grace'" || fail "first turn not saved on the leader"
sleep 0.5
kill_r "$L"
wait_until 20 leader || fail "no new leader"
L2=$(leader)
pass "replica $L2 took over"
LA=${HAPI[$L2]}
./target/release/akctl --server "$LA" hook add heartbeat "$D/hb.ak" --owner ha --sign-cert "$D/hasigner.pem:$D/hasigner.key" >/dev/null \
  && ./target/release/akctl --server "$LA" hook add heartbeat "$D/hb.ak" --owner ha --sign "hak:$HK" >/dev/null \
  && pass "the new leader verifies certificate- and key-signed hooks with the replicated trust configuration (no key file on any replica)" \
  || fail "replicated hook trust: $(curl -s "http://$LA/hooktrust")"
out=$(wait_pod "$LA" ha hchat)
expect "chat history continues on the new leader" "who am I? (turn 2; first: My name is Grace)" "$out"
[[ $(usage_of "$LA" hab) == "$before_b" ]] && pass "usage is on the new leader ($before_b)" || fail "usage after failover: $(usage_of "$LA" hab)"
create_pod "$LA" hab hb-2 ask '"three" ask .'
expect "the exhausted budget is still exhausted on the new leader" "budget exhausted: namespace hab has used" "$(wait_pod "$LA" hab hb-2)"

echo "-- an agent loop survives a failover"
start_r "$L"
wait_until 30 bash -c "curl -s http://${HAPI[$L]}/ha/status | grep -q '\"role\":\"follower\"'" || fail "old leader did not rejoin"
sleep 2
goal="R1 $(fx hafx1)
R2 $(fx hafx2)
SLEEP2 6"
create_pod "$LA" ha hagent ask,http "\"$goal\" agent ."
wait_until 30 bash -c "[[ \$(curl -s http://127.0.0.1:$FAKE/toolcount | grep -c hafx1) -ge 1 ]]" || fail "hafx1 never ran"
sleep 1.5
kill_r "$L2"
wait_until 20 leader || fail "no leader after the second failover"
L3=$(leader)
LA=${HAPI[$L3]}
pass "replica $L3 took over"
out=$(wait_pod "$LA" ha hagent)
expect "the agent loop finishes on the new leader" "[Succeeded] done: http_request=ok hafx2 #1" "$out"
sleep 1
[[ $(toolcount hafx1) == 1 && $(toolcount hafx2) == 1 ]] && pass "each side-effecting tool ran exactly once across the failover" \
  || fail "tool counts: $(curl -s http://127.0.0.1:$FAKE/toolcount)"
expect "the transcript from before the failover is there" "agent step 1" "$($H transcript hagent -n ha)"
start_r "$L2"
wait_until 30 bash -c "curl -s http://${HAPI[$L2]}/ha/status | grep -q '\"role\":\"follower\"'" || fail "replica $L2 did not rejoin"
sleep 3
ok=1
for i in 1 2 3; do
  hstatus "$i" | grep -q '"leaderMismatches":0,"followerMismatches":0}' || ok=""
done
[[ -n $ok ]] && pass "incremental replication of the harness state matches the whole state on every replica" \
  || fail "cross-check: $(for i in 1 2 3; do hstatus "$i"; echo; done)"

echo "all $PASSED checks passed"
