#!/usr/bin/env bash
# Agent 运行时、harness 和多 Agent 这一轮的集成测试：akd + 两个模拟节点，用模拟模型和本地的假服务器，
# 不连任何真的模型 API。端口只用 14000–14199。
# 覆盖：AgentScript 的匿名词和高阶词、布尔和 null、数学函数、正则（节点上跑）；模型调用的带类型参数、
# ask_model / sub_agent / terminal 工具和 model.after Hook；stdio 和老的 HTTP+SSE 的 MCP 服务器（资源、
# 提示词、服务器发来的 sampling 请求和通知）；AK_LLM_CMD 的工具调用；按 token 限速；滚动窗口的预算；
# 评测的模型打分和多次采样；Pod 重新调度到别的节点以后 Agent 循环接着做；
# 以及（后面几节）批准、工具预算、消息总线、能力发现、委派和决策回放。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:14080
GW=127.0.0.1:14070
WEB=14012
SSE=14010
HOOK=14014
OUT=target/agent-multi-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
PASSED=0
pass() { printf '  PASS %s\n' "$1"; PASSED=$((PASSED + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -40 $OUT/akd.log || true
  for n in sim-1 sim-2; do echo "--- $n log"; tail -15 "$OUT/$n.log" 2>/dev/null || true; done
  exit 1
}
expect() { if grep -qF -- "$2" <<<"$3"; then pass "$1"; else fail "$1: expected '$2' in: $3"; fi; }
expect_re() { if grep -qE -- "$2" <<<"$3"; then pass "$1"; else fail "$1: expected /$2/ in: $3"; fi; }
expect_not() { if grep -qF -- "$2" <<<"$3"; then fail "$1: did not expect '$2' in: $3"; else pass "$1"; fi; }
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>/dev/null) || true; grep -qE -- "$pat" <<<"$out"; }

cargo build --release -q
rm -rf $OUT && mkdir -p $OUT

# 一个记账的 HTTP 服务：GET /slow 慢慢回（记开始了几次），GET /slow-started，其余回 ok
python3 - "$WEB" > $OUT/web.log 2>&1 <<'PY' &
import http.server, sys, time, threading
slow = [0]
lock = threading.Lock()
class H(http.server.BaseHTTPRequestHandler):
    def reply(self, b):
        b = b.encode()
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        if self.path == "/slow":
            with lock: slow[0] += 1
            time.sleep(4); return self.reply("slow-ok")
        if self.path == "/slow-started":
            with lock: return self.reply(str(slow[0]))
        self.reply("ok")
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0); body = self.rfile.read(n).decode()
        with open(sys.argv[2] if len(sys.argv) > 2 else "/dev/null", "a") as f: pass
        self.reply("posted " + body)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
PIDS+=($!)
python3 scripts/fake-mcp.py --sse $SSE 2>$OUT/fake-mcp.log &
PIDS+=($!)

start_akd() {
  ./target/release/akd --api $API --nodes $GW --data-dir $OUT/data 2>>$OUT/akd.log &
  AKD=$!
  PIDS+=($AKD)
  for _ in $(seq 1 50); do curl -s "http://$API/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
}
start_node() {
  # 多 Agent 那几节要几个 Pod 同时跑：给模拟节点 8 个任务槽
  ./target/release/ak-node-sim --name "$1" --server $GW --slots 8 2>>"$OUT/$1.log" &
  eval "PID_${1//-/_}=$!"
  PIDS+=($!)
}
start_akd
start_node sim-1
A="./target/release/akctl --server $API"
wait_for "sim-1 joins" 15 has "sim-1 +Ready" $A nodes

run_pod() { # 命名空间 名字 caps(逗号分隔) 程序 [注解 JSON] [spec 的额外字段 JSON]
  local ns=$1 name=$2 caps=$3 prog=$4 ann=${5:-"{}"} extra=${6:-"{}"}
  python3 -c 'import json,sys
spec={"program":sys.argv[2],"caps":[c for c in sys.argv[3].split(",") if c],"fuel":2000000}
spec.update(json.loads(sys.argv[5]))
print(json.dumps({"apiVersion":"v1","kind":"Pod","metadata":{"name":sys.argv[1],"annotations":json.loads(sys.argv[4])},"spec":spec}))' \
    "$name" "$prog" "$caps" "$ann" "$extra" >$OUT/pod.json
  curl -sf -XPOST "http://$API/api/v1/namespaces/$ns/pods" --data-binary @$OUT/pod.json >/dev/null \
    || fail "create pod $ns/$name"
  wait_pod "$ns" "$name"
}
wait_pod() {
  local ns=$1 name=$2 phase=""
  for _ in $(seq 1 400); do
    phase=$(curl -s "http://$API/api/v1/namespaces/$ns/pods/$name" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status",{}).get("phase",""))')
    [[ $phase == Succeeded || $phase == Failed ]] && break
    sleep 0.2
  done
  printf '[%s] ' "$phase"
  curl -s "http://$API/api/v1/namespaces/$ns/pods/$name/log"
}
mkns() { curl -sf -XPOST "http://$API/api/v1/namespaces" -d "{\"metadata\":{\"name\":\"$1\"}}" >/dev/null || true; }
cm() { # 命名空间 名字 data(JSON)
  curl -s -XDELETE "http://$API/api/v1/namespaces/$1/configmaps/$2" >/dev/null
  curl -sf -XPOST "http://$API/api/v1/namespaces/$1/configmaps" -d "{\"metadata\":{\"name\":\"$2\"},\"data\":$3}" >/dev/null \
    || fail "create configmap $1/$2"
}
transcript() { curl -s "http://$API/transcripts/$1/$2?format=text"; }

echo "== AgentScript on a node: quotations, higher-order words, booleans, math, regex"
prog=': scale -> k [: k * ;] map ;
[ 1 2 3 ] 10 scale >json emit " " emit
[ 5 1 4 ] [: neg ;] sort-by >json emit " " emit
[ 1 2 3 4 ] [: 2 mod 0 = ;] filter 0 [: + ;] reduce .
"{\"ok\":true,\"v\":null}" json> dup "ok" get . "v" get type .
pi 2 / sin . 1000 log10 . 2 0.5 pow 2 sqrt = .
"bob@ex.com" "(?<u>\\w+)@(?<h>[\\w.]+)" match-named "h" get emit " " emit
"aa bb aa" "(\\w+) \\w+ \\1" match? .
"2026-12-29" "(\\d+)-(\\d+)-(\\d+)" "$3/$2/$1" replace-re emit'
out=$(run_pod default vm-words "" "$prog")
expect "closures, map / sort-by / filter / reduce run on the node" "[10,20,30] [5,4,1] 6 " "$out"
expect "JSON booleans and null keep their types" "true null " "$out"
expect "libm functions" "1.0 3.0 1 " "$out"
expect "named groups, backreferences and replace-re" "ex.com 1 29/12/2026" "$out"

echo "== typed arguments for words the pod exports to the model"
prog=': kind ( x -- s ) dup type swap len cat ;
: scale ( n by -- m ) * ;
"TOOL word_kind {\"x\":[1,2,3]}
TOOL word_scale {\"n\":\"6\",\"by\":7}
TOOL word_scale {\"n\":\"six\",\"by\":7}" agent .'
out=$(run_pod default typed ask "$prog" '{"model.ak.dev/words":"kind(x:list): kind of a value; scale(n:int, by:int): multiply"}')
expect "a list argument arrives as an AgentScript list" "word_kind=list3" "$out"
expect "integers arrive as integers (6*7=42, strings are coerced)" "word_scale=42" "$out"
expect "a bad typed argument goes back to the model as an error" "word_scale=error: argument n must be an integer" "$out"

echo "== the model calls ask / sub_agent / terminal tools"
prog='"TOOL ask_model {\"prompt\":\"inner question\"}
TOOL sub_agent {\"goal\":\"nested goal\",\"max_steps\":2}
TOOL terminal_size {}
TOOL terminal_write {\"text\":\"hello user\"}" agent .'
out=$(run_pod default mtools ask "$prog" '{"model.ak.dev/tools":"model, terminal"}')
expect "ask_model answers a one-off question" "ask_model=[mock-llm] inner question" "$out"
expect "sub_agent runs a nested agent loop" "sub_agent=[mock-llm] nested goal" "$out"
expect "terminal_size works without a terminal" "terminal_size=80x24" "$out"
expect "terminal_write shows text" "terminal_write=shown" "$out"
t=$(transcript default mtools)
expect "the transcript records the nested agent" "nested agent (depth 1)" "$t"
out=$(run_pod default mtools2 ask,kv '"TOOL ask_model {\"prompt\":\"x\"}" agent .' '{"model.ak.dev/tools":"kv"}')
expect "model tools are opt-in (not offered without tools: model)" 'ask_model=error: unknown tool "ask_model"' "$out"
hid=$(printf '%s' 'event "answer" get "classified" contains? not' | $A hook add model.after - --owner multi-test | grep -o '[0-9]\+' | head -1)
out=$(run_pod default mtools3 ask '"TOOL ask_model {\"prompt\":\"classified plans\"}" agent .' '{"model.ak.dev/tools":"ask_model"}')
expect "model.after on the node withholds an answer the model asked for" "answer withheld by hook #$hid at model.after" "$out"
$A hook rm "$hid" >/dev/null

echo "== MCP over stdio (registered in ak-system) and the legacy HTTP+SSE transport"
mkns ak-system
mkns mcp
cm ak-system ak-model "{\"mcpStdio\":\"fs=python3 $ROOT/scripts/fake-mcp.py --stdio\"}"
cm mcp ak-model '{"mcpServers":"fs=stdio:fs","mcpSampling":"true"}'
prog='"TOOL mcp_fs_add {\"a\":2,\"b\":3}
TOOL mcp_fs_read_resource {\"uri\":\"mem://notes/1\"}
TOOL mcp_fs_get_prompt {\"name\":\"review\",\"arguments\":{\"lang\":\"Rust\"}}
TOOL mcp_fs_ask_model {\"prompt\":\"hello from mcp\"}" agent .'
out=$(run_pod mcp m-stdio ask,http "$prog")
expect "a stdio MCP server's tool" "mcp_fs_add=5" "$out"
expect "MCP resources are offered to the model" "mcp_fs_read_resource=the secret is 42" "$out"
expect "MCP prompts are offered to the model" "mcp_fs_get_prompt=user: Review this Rust code" "$out"
expect "the server's sampling request is answered with the pod's model" "mcp_fs_ask_model=model said: [mock-llm] hello from mcp" "$out"
t=$(transcript mcp m-stdio)
expect "the sampling call is in the pod's transcript" "mcp.sampling:fs" "$t"
cm mcp ak-model "{\"mcpServers\":\"fs=stdio:nope\"}"
out=$(run_pod mcp m-stdio-bad ask,http '"TOOL mcp_fs_add {}" agent .')
expect_re "an unregistered stdio server is refused" "no stdio MCP server .nope. is registered" "$(transcript mcp m-stdio-bad)"
cm mcp ak-model "{\"mcpStdio\":\"x=sh\"}"
out=$(run_pod mcp m-stdio-ns ask '"q" ask .')
expect "namespaces cannot register stdio commands" "mcpStdio is only honoured in the ak-system/ak-model ConfigMap" "$out"
cm mcp ak-model '{}'
prog='"TOOL mcp_old_echo {\"text\":\"over sse\"}
TOOL mcp_old_grow {}
TOOL mcp_old_ask_model {\"prompt\":\"x\"}" agent .'
out=$(run_pod mcp m-sse ask,http "$prog" "{\"model.ak.dev/mcp\":\"old=http://127.0.0.1:$SSE/sse\"}")
expect "Streamable HTTP falls back to the legacy HTTP+SSE transport" "mcp_old_echo=echo: over sse" "$out"
expect "sampling is refused unless the pod allows it" "sampling refused: sampling is not enabled for this pod" "$out"
t=$(transcript mcp m-sse)
expect "server notifications are recorded (log message)" "log info: grew a tool" "$t"
expect_re "tools/list_changed makes the harness list the tools again" "tool list changed: [0-9]+ tool\\(s\\): .*mcp_old_extra" "$t"

echo "== AK_LLM_CMD (provider cmd) with tool calls"
mkns cmdns
cat > $OUT/llm.sh <<'SH'
#!/bin/sh
in=$(cat)
case "$in" in
  *"Tool result: "*) echo "final: $(printf '%s' "$in" | grep 'Tool result: ' | tail -1 | sed 's/Tool result: //')";;
  *) test -f "$AK_LLM_REQUEST" && echo 'TOOL kv_get {"key":"k"}' || echo "no request file";;
esac
SH
chmod +x $OUT/llm.sh
cm cmdns ak-model "{\"provider\":\"cmd\",\"command\":\"$ROOT/$OUT/llm.sh\"}"
out=$(run_pod cmdns c-agent ask,kv '"k" "from-kv" kv! "read k" agent .' '{"model.ak.dev/tools":"kv"}')
expect "the command asked for a tool and got its result" "final: from-kv" "$out"

echo "== token rate limits and rolling-window budgets"
mkns lim
cm lim ak-model '{"tokensPerMinute":"40"}'
long=$(python3 -c 'print(" ".join(["word"] * 80))')
out=$(run_pod lim l-tpm ask "\"$long\" ask .")
expect_re "a request bigger than the per-minute token limit is refused" "needs about [0-9]+ tokens but namespace lim is limited to 40 tokens per minute" "$out"
cm lim ak-model '{"budgets":"namespace/rolling-24h/calls=1"}'
out=$(run_pod lim l-roll ask '"a" ask drop "b" ask .')
expect_re "the rolling window budget refuses the second call" "1 of its 1 rolling-1d calls \\(starts to free up at [0-9T:-]+Z\\)" "$out"
b=$($A -n lim budgets)
expect_re "akctl budgets shows the rolling window" "namespace +rolling-1d +calls" "$b"
cm lim ak-model '{"billingCycleDay":"15","budgets":"namespace/billing/calls=100"}'
b=$(curl -s "http://$API/budgets/lim")
expect "the billing-cycle budget resets on the 15th" '"period":"billing"' "$b"
expect_re "billing cycle reset time" '"resetsAt":"[0-9]{4}-[0-9]{2}-15T00:00:00Z"' "$b"

echo "== evaluation: LLM-as-judge and several samples"
cat > $OUT/judge.eval <<'EVAL'
== capital
caps: ask
program: "Tokyo is the capital of Japan" ask .
samples: 3
judge: |
  REQUIRE Tokyo
  REQUIRE Japan
== half
caps: ask
program: "only Tokyo" ask .
samples: 2
judge-min: 0.8
judge: |
  REQUIRE Tokyo
  REQUIRE Japan
EVAL
ev=$($A eval $OUT/judge.eval --json || true)
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); t={x["task"]:x for x in d["tasks"]}
assert t["capital"]["passed"] and t["capital"]["samples"]==3 and t["capital"]["samplesPassed"]==3, t["capital"]
assert t["capital"]["judgeMean"]==1.0 and t["capital"]["passRateCI95"][0] > 0.4, t["capital"]
assert not t["half"]["passed"] and t["half"]["judgeMean"]==0.5, t["half"]
assert "judge score 0.50 >= 0.80" in t["half"]["failedChecks"][0], t["half"]
assert d["passed"]==1 and d["total"]==2' "$ev" && pass "akctl eval scores with the judge model and reports sample statistics" || fail "eval: $ev"
u=$($A usage)
expect_re "the judge's calls are charged to the namespace (pod eval-judge)" "eval-judge" "$u"

echo "== multi-agent: message bus, discovery by skill, hand-off and delegation"
mkns team
start_bg() { # 命名空间 名字 caps 程序 [注解 JSON]：不等它跑完
  python3 -c 'import json,sys
print(json.dumps({"apiVersion":"v1","kind":"Pod","metadata":{"name":sys.argv[1],"annotations":json.loads(sys.argv[4])},"spec":{"program":sys.argv[2],"caps":[c for c in sys.argv[3].split(",") if c],"fuel":2000000}}))' \
    "$2" "$4" "$3" "${5:-{\}}" >$OUT/pod.json
  curl -sf -XPOST "http://$API/api/v1/namespaces/$1/pods" --data-binary @$OUT/pod.json >/dev/null || fail "create pod $1/$2"
}
# 两个会 summarize 的工人：工作队列 skill/summarize 上一条只给一个
worker='"skill/summarize" sub
begin "skill/summarize" 600000 recv dup "data" get "summary(" swap cat ")" cat node " by " swap cat cat reply 0 until'
start_bg team w1 bus "$worker" '{"agent.ak.dev/skills":"summarize, translate","agent.ak.dev/description":"summarizes text"}'
start_bg team w2 bus "$worker" '{"agent.ak.dev/skills":"summarize"}'
wait_for "both workers are discoverable by skill" 20 has '"pod":"w1".*"pod":"w2"|"pod":"w2".*"pod":"w1"' curl -s "http://$API/agents?namespace=team&skill=summarize"
wait_for "w1 is running" 30 has ' w1 +Running' $A -n team agents
wait_for "w2 is running" 30 has ' w2 +Running' $A -n team agents
ag=$($A -n team agents --skill translate)
expect_re "akctl agents --skill lists the agent with its description" "team +w1 +Running .*summarize,translate +summarizes text" "$ag"
expect_not "akctl agents --skill filters by skill" " w2 " "$ag"
prog='"summarize" agents len . "nobody" agents len .
"summarize" "doc one" handoff emit cr
"skill/summarize" "doc two" 20000 request emit cr
"summarize" "doc three" handoff emit'
out=$(run_pod team boss bus "$prog")
expect "agents finds two summarizers and none for an unknown skill" "2 0 " "$out"
expect "handoff goes to a summarizer and returns its reply" "summary(doc one) by sim-" "$out"
expect "request with a reply address on the work queue" "summary(doc two) by sim-" "$out"
expect "a third job is answered too" "summary(doc three) by sim-" "$out"
out=$(run_pod team noskill bus '"cooking" "x" handoff emit')
expect "handoff to a skill nobody offers fails at once" 'no running agent in namespace team offers skill "cooking"' "$out"
out=$(run_pod team nocap "" '"t" "x" pub')
expect "the bus needs cap bus" "capability denied: 'pub' needs cap 'bus'" "$out"
for w in w1 w2; do curl -s -XDELETE "http://$API/api/v1/namespaces/team/pods/$w" >/dev/null; done
q=$(curl -s "http://$API/bus/team/skill/summarize")
n=$(python3 -c 'import json,sys; print(len(json.loads(sys.argv[1])))' "$q")
[[ $n == 3 ]] && pass "the work queue kept the 3 jobs (each handled once)" || fail "queue has $n messages: $q"
# 发布 / 订阅：两个订阅者各收一份，集群外也能发
sub='"news" sub "ready" emit cr "news" 30000 recv dup "from" get emit " " emit "data" get emit cr "news" 30000 recv "data" get emit'
start_bg team s1 bus "$sub"
start_bg team s2 bus "$sub"
# 运行中的 Pod 的输出要有人跟着看才送出来：按总线上登记的订阅者等
wait_for "both subscribers are registered on the topic" 20 has '"subscribers":\["s1","s2"\]' curl -s "http://$API/bus/team"
out=$(run_pod team pub1 bus '"news" "hello all" pub "published" emit')
expect "pub returns" "published" "$out"
$A -n team bus publish news "from outside" >/dev/null || fail "akctl bus publish"
for p in s1 s2; do
  o=$(wait_pod team $p)
  expect "$p got the pod's message with its sender" "pub1 hello all" "$o"
  expect "$p got the message published from outside the cluster" "from outside" "$o"
done
t=$($A -n team bus)
expect_re "akctl bus lists the topics" '"topic":"news","messages":2' "$t"
out=$(run_pod team waiter bus '"quiet" 300 recv emit')
expect "recv times out with an error" "timeout: no message on quiet within 300 ms" "$out"

echo "== delegation: a child agent with a budget carved from the parent's"
cm team ak-model '{"budgets":"pod/total/calls=50"}'
prog='"summarize the report" "{\"budgetTokens\":500,\"maxSteps\":3}" delegate emit cr
"second goal" "{\"caps\":[\"ask\",\"http\"]}" try delegate catch error-msg end emit'
out=$(run_pod team parent ask,delegate,bus "$prog")
expect "the child agent ran the goal and the parent got its answer" "[mock-llm] summarize the report" "$out"
expect "a child cannot get caps the parent does not have" 'the parent pod does not have cap "http"' "$out"
ev=$(curl -s "http://$API/api/v1/namespaces/team/events")
expect "the delegation is an event" "team/parent delegated to parent-d" "$ev"
gone=$(curl -s -o /dev/null -w '%{http_code}' "http://$API/api/v1/namespaces/team/pods/parent-d1")
[[ $gone == 404 ]] && pass "the finished child pod is removed" || fail "child pod still there ($gone)"
b=$(curl -s "http://$API/budgets/team/parent")
expect_re "the child's model calls are charged to the parent's ledger" '"used":[1-9]' "$b"
out=$(run_pod team nodelegate ask '"x" "{}" delegate emit')
expect "delegate needs cap delegate" "capability denied: 'delegate' needs cap 'delegate'" "$out"
# 模型也能发现和交给别的 Agent（工具组 agents）
start_bg team w3 bus "$worker" '{"agent.ak.dev/skills":"summarize"}'
wait_for "a worker for the model" 20 has '"pod":"w3"' curl -s "http://$API/agents?namespace=team&skill=summarize"
prog='"TOOL find_agents {\"skill\":\"summarize\"}
TOOL handoff {\"skill\":\"summarize\",\"text\":\"from the model\"}" agent .'
out=$(run_pod team mboss ask,bus "$prog" '{"model.ak.dev/tools":"agents"}')
expect_re "the model finds agents by skill" 'find_agents=\[\{[^]]*"pod":"w3"' "$out"
expect "the model hands a task to another agent" "handoff=summary(from the model) by sim-" "$out"
curl -s -XDELETE "http://$API/api/v1/namespaces/team/pods/w3" >/dev/null

echo "== decision replay from the transcript"
mkns rp
prog='"TOOL kv_get {\"key\":\"k\"}
TOOL notify {\"text\":\"side effect\"}" agent .'
out=$(run_pod rp rp1 ask,kv,notify "$prog" '{"model.ak.dev/tools":"kv, notify"}')
expect "the agent loop ran" "[mock-llm] done: kv_get=" "$out"
expect_re "each model step is a decision in the transcript" "decision +agent .*\"step\":1" "$(transcript rp rp1)"
tools_before=$(curl -s "http://$API/events?format=text" | grep -c 'agent.tool' || true)
r=$($A -n rp replay rp1)
expect "replaying with the same model makes the same decisions" "2 of 2 step(s) the same" "$r"
expect_re "the replay shows the recorded tool calls" '1 +same +kv_get\{"key":"k"\} notify' "$r"
tools_after=$(curl -s "http://$API/events?format=text" | grep -c 'agent.tool' || true)
[[ $tools_before == "$tools_after" ]] && pass "the replay runs no tools (no new agent.tool events)" || fail "tool events $tools_before -> $tools_after"
cat > $OUT/replay.sh <<'SH'
#!/bin/sh
in=$(cat)
case "$in" in
  *"Tool result: "*) echo "final: other answer";;
  *) echo 'TOOL kv_get {"key":"other"}'; echo 'TOOL notify {"text":"side effect"}';;
esac
SH
chmod +x $OUT/replay.sh
cm rp replay-b "{\"provider\":\"cmd\",\"command\":\"$ROOT/$OUT/replay.sh\"}"
j=$($A -n rp replay rp1 --config replay-b -o json)
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); v=[s["verdict"] for s in d["steps"]]
assert v==["different-args","different-answer"], v
assert d["firstDivergence"]==1 and d["matched"]==0 and d["model"].startswith("cmd/") and d["recordedModel"]=="mock/mock", d
assert d["steps"][0]["replayed"]["calls"][0]["args"]=={"key":"other"}, d' "$j" \
  && pass "replaying with another configuration finds where the decisions diverge" || fail "replay: $j"
expect "the replay's model calls are charged to the namespace (pod replay:rp1)" "replay:rp1" "$($A usage)"
expect "the replay is an event" "replayed 2 step(s) of rp/rp1" "$(curl -s "http://$API/events?format=text")"
r=$(curl -s -XPOST "http://$API/replay/rp/nobody")
expect "replaying a pod without decisions says so" "no recorded agent decisions for rp/nobody" "$r"

echo "== the pod is rescheduled to another node: the agent loop carries on"
mkns resched
prog="\"start\" \"1\" kv!
\"TOOL http_request {\\\"method\\\":\\\"GET\\\",\\\"url\\\":\\\"http://127.0.0.1:$WEB/slow\\\",\\\"body\\\":\\\"\\\"}\" agent emit cr
\"finished on \" emit node emit"
python3 -c 'import json,sys; print(json.dumps({"apiVersion":"v1","kind":"Pod","metadata":{"name":"moving","annotations":{"model.ak.dev/tools":"http"}},"spec":{"program":sys.argv[1],"caps":["ask","http","kv"],"fuel":2000000,"agent":{"checkpoint":True}}}))' "$prog" >$OUT/pod.json
curl -sf -XPOST "http://$API/api/v1/namespaces/resched/pods" --data-binary @$OUT/pod.json >/dev/null || fail "create moving pod"
wait_for "the pod starts on sim-1" 20 has '"nodeName":"sim-1"' $A -n resched get pod moving -o json
start_node sim-2
wait_for "sim-2 joins" 15 has "sim-2 +Ready" $A nodes
wait_for "the model's tool call is running on sim-1" 30 has '^1$' curl -s "http://127.0.0.1:$WEB/slow-started"
kill "$PID_sim_1"
echo "  killed sim-1"
out=$(wait_pod resched moving)
expect "the loop finished on sim-2 with the tool's result" "done: http_request=slow-ok" "$out"
expect "the program itself resumed on sim-2" "finished on sim-2" "$out"
t=$(transcript resched moving)
expect "the old loop stopped when the pod moved" "the pod moved to another node" "$t"
expect "the loop resumed from the saved state" "continuing after 1 model step(s)" "$t"
n=$(curl -s "http://127.0.0.1:$WEB/slow-started")
[[ $n == 2 ]] && pass "the read-only call that was cut off ran again on the new node (GET started $n times)" || fail "slow started $n times"
start_node sim-1
wait_for "sim-1 joins again" 15 has "sim-1 +Ready" $A nodes

echo "== schedule hooks score nodes; a veto's output goes to the event stream"
mkns sched
hid() { grep -o '[0-9]\+' | head -1; }
for want in sim-1 sim-2; do
  h=$(printf '%s' "swap drop \"$want\" = if \"score 500\" else \"score 0\" then" | $A hook add schedule - --owner multi-test | hid)
  out=$(run_pod sched "on-$want" "" '"x" emit')
  node=$($A -n sched get pod "on-$want" -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["spec"]["nodeName"])')
  [[ $node == "$want" ]] && pass "the hook's score puts the pod on $want" || fail "pod on-$want went to $node"
  $A hook rm "$h" >/dev/null
done
h=$(printf '%s' 'drop drop "no room for agents here" emit 0' | $A hook add schedule - --owner multi-test | hid)
python3 -c 'import json; print(json.dumps({"apiVersion":"v1","kind":"Pod","metadata":{"name":"vetoed"},"spec":{"program":"1 .","caps":[],"fuel":1000}}))' >$OUT/pod.json
curl -sf -XPOST "http://$API/api/v1/namespaces/sched/pods" --data-binary @$OUT/pod.json >/dev/null || fail "create vetoed pod"
wait_for "the vetoed pod's reason names the hook" 15 has "denied by schedule hook #$h" $A -n sched get pod vetoed -o json
wait_for "the hook's output is in the event stream" 15 has "sched/vetoed on sim-[12]: no room for agents here" curl -s "http://$API/events?format=text"
$A hook rm "$h" >/dev/null
wait_for "without the hook the pod runs" 20 has '"phase":"Succeeded"' $A -n sched get pod vetoed -o json

echo "== incremental checkpoints: a big state, only the changed fields are sent; the pod resumes from the latest"
mkns inc
prog="\"\" 300 0 do \"abcdefghij\" cat loop -> big
0 -> k
6 0 do
  k 1 + -> k
  \"progress\" k kv!
  \"GET\" \"http://127.0.0.1:$WEB/fast\" \"\" http drop
loop
\"GET\" \"http://127.0.0.1:$WEB/slow\" \"\" http drop
\"finished \" emit \"progress\" kv@ emit \" big=\" emit big len . \"on \" emit node emit"
python3 -c 'import json,sys; print(json.dumps({"apiVersion":"v1","kind":"Pod","metadata":{"name":"big"},"spec":{"program":sys.argv[1],"caps":["http","kv"],"fuel":2000000,"agent":{"checkpoint":True}}}))' "$prog" >$OUT/pod.json
slow0=$(curl -s "http://127.0.0.1:$WEB/slow-started")
curl -sf -XPOST "http://$API/api/v1/namespaces/inc/pods" --data-binary @$OUT/pod.json >/dev/null || fail "create big pod"
wait_for "the pod reaches its slow call" 30 has "^$((slow0 + 1))\$" curl -s "http://127.0.0.1:$WEB/slow-started"
tid=$(curl -s "http://$API/tasks" | python3 -c 'import json,sys; print(next(t["id"] for t in json.load(sys.stdin) if t["name"]=="big" and t["namespace"]=="inc"))')
ck=$(curl -s "http://$API/checkpoints/$tid")
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert d["seq"]==12, d' "$ck" \
  && pass "the control plane rebuilt the latest checkpoint (call 12) from the increments" || fail "checkpoint: $ck"
# 控制面上也是增量地存：一份底（节点最近一次发的整份）加上其后的增量，持久化和复制只写新的那一块
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert d["base"]<d["seq"] and d["deltas"]==d["seq"]-d["base"]>=1, d' "$ck" \
  && pass "the control plane stores it incrementally: base $(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["base"])' "$ck") plus $(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["deltas"])' "$ck") delta(s)" || fail "checkpoint storage: $ck"
first=$($A -n inc get pod big -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["spec"]["nodeName"])')
pid_var="PID_${first//-/_}"
kill "${!pid_var}"
echo "  killed $first"
out=$(wait_pod inc big)
expect_re "the pod resumed on the other node with its big state" "finished 6 big=3000 on sim-[12]" "$out"
expect_not "and not on the killed node" "on $first" "$out"
[[ $(curl -s "http://127.0.0.1:$WEB/slow-started") == $((slow0 + 2)) ]] \
  && pass "only the call that was cut off ran again" || fail "slow started $(curl -s "http://127.0.0.1:$WEB/slow-started") times (from $slow0)"
start_node "$first"
wait_for "$first joins again" 15 has "$first +Ready" $A nodes

echo "== workload pods inherit the template's annotations (model configuration)"
mkns wl
prog='"k" "from-job" kv! "TOOL kv_get {\"key\":\"k\"}" agent .'
python3 -c 'import json,sys; print(json.dumps({"apiVersion":"batch/v1","kind":"Job","metadata":{"name":"agentjob"},"spec":{"template":{"metadata":{"labels":{"app":"aj"},"annotations":{"model.ak.dev/tools":"kv"}},"spec":{"program":sys.argv[1],"caps":["ask","kv"],"fuel":2000000}}}}))' "$prog" >$OUT/job.json
curl -sf -XPOST "http://$API/apis/batch/v1/namespaces/wl/jobs" --data-binary @$OUT/job.json >/dev/null || fail "create job"
wait_for "the job's pod finishes" 30 has '"phase":"Succeeded"' curl -s "http://$API/api/v1/namespaces/wl/pods"
jp=$(curl -s "http://$API/api/v1/namespaces/wl/pods" | python3 -c 'import json,sys; print(json.load(sys.stdin)["items"][0]["metadata"]["name"])')
expect "the job's pod used the tools named in the template's annotations" "kv_get=from-job" "$(curl -s "http://$API/api/v1/namespaces/wl/pods/$jp/log")"
expect "the pod shows the template's annotation" '"model.ak.dev/tools":"kv"' "$(curl -s "http://$API/api/v1/namespaces/wl/pods/$jp")"

echo "all $PASSED agent multi checks passed"
