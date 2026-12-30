#!/usr/bin/env bash
# Agent harness（模型这一侧）的集成测试：akd + 两个模拟节点 + 本地的假模型服务器（scripts/fake-llm.py）。
# 不连任何真的模型 API。覆盖：模拟模型的 ask / chat、Anthropic 和 OpenAI 兼容的客户端（密钥从 Secret 来、
# 不进日志）、SSE 流式（文本进 Pod 的实时输出）、429 和超时重试、5xx 失败、预算、限速、上下文窗口的总结、
# 模型驱动的工具调用（内置工具、Pod 导出的词、MCP 服务器，并行的 MCP 调用）、节点上的权限和 tool.call Hook、
# MCP 的 NetworkPolicy 出站检查、HTTPS（--egress-ca）、执行记录 / 用量 / 指标的接口和 akctl，最后跑评测。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:19480
GW=127.0.0.1:19470
FAKE=19490
FAKE_TLS=19491
KEY=sk-fake-test-7d1e
OUT=target/harness-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; PASSED=$((PASSED + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -40 $OUT/akd.log || true
  exit 1
}
PASSED=0
expect() { # 说明 期望的片段 实际
  if grep -qF -- "$2" <<<"$3"; then pass "$1"; else fail "$1: expected '$2' in: $3"; fi
}
expect_re() {
  if grep -qE -- "$2" <<<"$3"; then pass "$1"; else fail "$1: expected /$2/ in: $3"; fi
}
expect_not() {
  if grep -qF -- "$2" <<<"$3"; then fail "$1: did not expect '$2' in: $3"; else pass "$1"; fi
}

cargo build --release -q
mkdir -p $OUT
: > $OUT/fake.log
scripts/gen-cert.sh $OUT/tls 127.0.0.1 >/dev/null
python3 scripts/fake-llm.py $FAKE --key $KEY --log $OUT/fake.log \
  --tls-port $FAKE_TLS --cert $OUT/tls/server.crt --key-file $OUT/tls/server.key &
PIDS+=($!)
./target/release/akd --api $API --nodes $GW --egress-ca $OUT/tls/ca.crt 2>$OUT/akd.log &
PIDS+=($!)
for _ in $(seq 1 50); do curl -s "http://$API/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
for n in sim-1 sim-2; do
  ./target/release/ak-node-sim --name $n --server $GW 2>$OUT/$n.log &
  PIDS+=($!)
done
A="./target/release/akctl --server $API"
for _ in $(seq 1 50); do [[ $($A nodes 2>/dev/null | grep -c Ready || true) -ge 2 ]] && break; sleep 0.2; done
for _ in $(seq 1 50); do curl -s "http://127.0.0.1:$FAKE/requests" >/dev/null 2>&1 && break; sleep 0.1; done

# 等 Pod 跑完，打印它的输出
run_pod() { # 命名空间 名字 caps(逗号分隔) 程序 [注解 JSON]
  local ns=$1 name=$2 caps=$3 prog=$4 ann=${5:-"{}"}
  local capj
  capj=$(python3 -c 'import json,sys; print(json.dumps([c for c in sys.argv[1].split(",") if c]))' "$caps")
  python3 -c 'import json,sys; print(json.dumps({"apiVersion":"v1","kind":"Pod","metadata":{"name":sys.argv[1],"annotations":json.loads(sys.argv[4])},"spec":{"program":sys.argv[2],"caps":json.loads(sys.argv[3]),"fuel":1000000}}))' \
    "$name" "$prog" "$capj" "$ann" >$OUT/pod.json
  curl -sf -XPOST "http://$API/api/v1/namespaces/$ns/pods" --data-binary @$OUT/pod.json >/dev/null \
    || fail "create pod $ns/$name"
  wait_pod "$ns" "$name"
}
wait_pod() {
  local ns=$1 name=$2 phase=""
  for _ in $(seq 1 300); do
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
secret() { # 命名空间 名字 键 值
  curl -sf -XPOST "http://$API/api/v1/namespaces/$1/secrets" \
    -d "{\"metadata\":{\"name\":\"$2\"},\"stringData\":{\"$3\":\"$4\"}}" >/dev/null || fail "create secret"
}
requests() { curl -s "http://127.0.0.1:$FAKE/requests"; }
metric() { curl -s "http://$API/metrics" | grep -F -- "$1" | awk '{print $NF}' | head -1; }

echo "== mock model (no configuration)"
out=$(run_pod default m-ask ask '"plan?" ask .')
expect "ask falls back to the mock model" "[Succeeded] [mock-llm] plan?" "$out"
out=$(run_pod default m-chat ask '"c" "My name is Ada" chat drop "c" "who am I?" chat . cr "c" chat-reset "c" "again" chat .')
expect "chat keeps the history per conversation" "who am I? (turn 2; first: My name is Ada)" "$out"
expect "chat-reset forgets it" "[mock-llm] again" "$out"
out=$(run_pod default m-denied "" '"q" chat .' )
expect "chat needs cap ask (compile-time check on the node)" "capability denied: 'chat' needs cap 'ask'" "$out"

echo "== Anthropic Messages API (fake server), key from a Secret"
mkns anth
secret anth llm apiKey "$KEY"
cm anth ak-model "{\"provider\":\"anthropic\",\"model\":\"fake-claude\",\"baseURL\":\"http://127.0.0.1:$FAKE\",\"apiKeySecret\":\"llm/apiKey\",\"systemPrompt\":\"You are terse.\",\"temperature\":\"0.3\",\"maxTokens\":\"300\",\"priceInputPerMTok\":\"3\",\"priceOutputPerMTok\":\"15\"}"
out=$(run_pod anth a-ask ask '"hello there" ask .')
expect "ask goes to the Anthropic endpoint" "echo: hello there [sys:You are terse.]" "$out"
r=$(requests)
expect "x-api-key and anthropic-version were sent" '"path": "/v1/messages", "model": "fake-claude", "auth_ok": true' "$r"
expect "temperature and max_tokens come from the ConfigMap" '"temperature": 0.3, "max_tokens": 300' "$r"
expect_re "requests carry a trace id" '"trace": "[0-9a-f]{16}"' "$r"
out=$(run_pod anth a-chat ask '"t" "first message" chat drop "t" "second" chat .')
expect "multi-turn chat over the Anthropic API" "echo: second (turn 2; first: first message)" "$out"
cm anth ak-model "{\"provider\":\"anthropic\",\"model\":\"fake-claude\",\"baseURL\":\"http://127.0.0.1:$FAKE\",\"apiKeySecret\":\"llm/nope\"}"
out=$(run_pod anth a-badref ask '"x" ask .')
expect "a missing Secret key is a clear error" 'secret anth/llm has no key "nope"' "$out"
secret anth wrong apiKey "sk-wrong"
cm anth ak-model "{\"provider\":\"anthropic\",\"model\":\"fake-claude\",\"baseURL\":\"http://127.0.0.1:$FAKE\",\"apiKeySecret\":\"wrong/apiKey\",\"retries\":\"3\"}"
out=$(run_pod anth a-401 ask '"x" ask .')
expect "401 is not retried and is reported" "model API returned HTTP 401: invalid api key" "$out"
expect_not "the error says nothing about retries" "attempts" "$out"

echo "== streaming (SSE) into the pod's live output"
cm anth ak-model "{\"provider\":\"anthropic\",\"model\":\"fake-claude\",\"baseURL\":\"http://127.0.0.1:$FAKE\",\"apiKeySecret\":\"llm/apiKey\",\"stream\":\"true\"}"
python3 -c 'import json; print(json.dumps({"metadata":{"name":"a-stream"},"spec":{"program":"\"a fairly long question to stream back\" ask drop \"finished\" .","caps":["ask"]}}))' >$OUT/pod.json
curl -sf -XPOST "http://$API/api/v1/namespaces/anth/pods" --data-binary @$OUT/pod.json >/dev/null
live=$(curl -s --max-time 30 "http://$API/api/v1/namespaces/anth/pods/a-stream/log?follow=true")
expect "streamed text shows up in logs -f while the pod runs" "echo: a fairly long question to stream back" "$live"
expect "the pod's own output follows" "finished" "$(wait_pod anth a-stream)"
expect "the fake server saw a streaming request" '"stream": true' "$(requests)"
out=$(run_pod anth a-stream-tools ask,kv '"TOOL kv_set {\"key\":\"s\",\"value\":\"streamed\"}" agent . cr "s" kv@ .' '{"model.ak.dev/tools":"kv"}')
expect "tool_use blocks are assembled from input_json_delta events" "done: kv_set=ok" "$out"
expect "the tool ran on the node" "streamed" "$out"

echo "== OpenAI-compatible API: agent loop with builtin, word and MCP tools"
mkns oai
secret oai llm apiKey "$KEY"
cm oai ak-model "{\"provider\":\"openai\",\"model\":\"fake-gpt\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"maxSteps\":\"4\",\"priceInputPerMTok\":\"1\",\"priceOutputPerMTok\":\"2\"}"
prog=': dbl ( n -- 2n ) num 2 * ;
"Do these.
TOOL kv_set {\"key\":\"a\",\"value\":\"42\"}
TOOL kv_get {\"key\":\"a\"}
TOOL word_dbl {\"n\":\"21\"}
TOOL mcp_calc_add {\"a\":2,\"b\":3}
TOOL mcp_calc_upper {\"text\":\"loud\"}" agent .'
ann='{"model.ak.dev/tools":"kv","model.ak.dev/words":"dbl(n): doubles n","model.ak.dev/mcp":"calc=http://127.0.0.1:'$FAKE'/mcp","model.ak.dev/log-steps":"true"}'
out=$(run_pod oai o-agent ask,kv,http "$prog" "$ann")
expect "model-driven tool calls run and feed back" "done: kv_set=ok; kv_get=42; word_dbl=42; mcp_calc_add=5; mcp_calc_upper=LOUD" "$out"
r=$(requests)
expect "OpenAI requests carry the bearer token" '"path": "/v1/chat/completions", "model": "fake-gpt", "auth_ok": true' "$r"
expect "tool definitions are sent as functions" '"tools": ["kv_get", "kv_set", "word_dbl", "mcp_calc_add", "mcp_calc_upper", "mcp_calc_sleep"]' "$r"
t=$($A transcript o-agent -n oai)
expect "transcript lists the MCP server's tools" "mcp            calc" "$t"
expect "transcript has the tool calls" "tool           mcp_calc_add" "$t"
expect_re "transcript has token counts and cost" "agent step 1 +fake-gpt +tokens=[0-9]+/[0-9]+ cost=\\$" "$t"
expect_re "every step carries the same trace id" "^#1 +[^ ]+ ([0-9a-f]{16}) " "$t"
j=$(curl -s "http://$API/transcripts/oai/o-agent")
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert d["pod"]=="o-agent" and any(s["kind"]=="tool" for s in d["steps"])' "$j" \
  && pass "transcript JSON endpoint" || fail "transcript JSON: $j"
out=$(run_pod oai o-parallel ask,http '"TOOL mcp_calc_sleep {}
TOOL mcp_calc_sleep {}
TOOL mcp_calc_sleep {}" agent .' '{"model.ak.dev/mcp":"calc=http://127.0.0.1:'$FAKE'/mcp"}')
expect "three MCP calls in one turn" "done: mcp_calc_sleep=slept 1s; mcp_calc_sleep=slept 1s; mcp_calc_sleep=slept 1s" "$out"
span=$(curl -s "http://127.0.0.1:$FAKE/requests" | python3 -c 'import json,sys; t=[r["t"] for r in json.load(sys.stdin) if r.get("tool")=="sleep"]; print("%.2f" % (max(t)-min(t)))')
python3 -c "import sys; sys.exit(0 if float('$span') < 0.9 else 1)" \
  && pass "MCP calls of one turn run in parallel (started ${span}s apart)" || fail "MCP calls were sequential (${span}s)"
# 节点上的工具也并发：三个各睡 1 秒的 http POST 在同一轮里，节点每个调用一条线
# （三个 URL 不一样：同一个 URL 的两个 POST 会互相影响，按顺序做，见下面）
u="http://127.0.0.1:$FAKE/tool/npar?sleep=1&i="
out=$(run_pod oai o-nodepar ask,http '"TOOL http_request {\"method\":\"POST\",\"url\":\"'${u}1'\"}
TOOL http_request {\"method\":\"POST\",\"url\":\"'${u}2'\"}
TOOL http_request {\"method\":\"POST\",\"url\":\"'${u}3'\"}" agent .' '{"model.ak.dev/tools":"http"}')
expect_re "three node tool calls in one turn, results in the model's order" "done: http_request=ok npar #[123]; http_request=ok npar #[123]; http_request=ok npar #[123]" "$out"
span=$(curl -s "http://127.0.0.1:$FAKE/requests" | python3 -c 'import json,sys; t=[r["t"] for r in json.load(sys.stdin) if r.get("tool")=="npar"]; print("%.2f %d" % (max(t)-min(t), len(t)))')
python3 -c "import sys; s,n='$span'.split(); sys.exit(0 if float(s) < 0.9 and n=='3' else 1)" \
  && pass "node tool calls of one turn run concurrently (started ${span% *}s apart, each once)" || fail "node tool calls were sequential ($span)"
t=$($A transcript o-nodepar -n oai)
expect_re "transcript records the three calls" "tool +http_request" "$t"
# 互相影响的调用（同一个键先写后读）按模型给的顺序一批批做，见上面 o-agent 的 kv_set / kv_get；
# 同一个 URL 的两个 POST 也是：第二个在第一个做完以后才开始
u="http://127.0.0.1:$FAKE/tool/nseq?sleep=1"
out=$(run_pod oai o-nodeseq ask,http '"TOOL http_request {\"method\":\"POST\",\"url\":\"'$u'\"}
TOOL http_request {\"method\":\"POST\",\"url\":\"'$u'\"}" agent .' '{"model.ak.dev/tools":"http"}')
expect "two POSTs to the same URL run in order" "done: http_request=ok nseq #1; http_request=ok nseq #2" "$out"
span=$(curl -s "http://127.0.0.1:$FAKE/requests" | python3 -c 'import json,sys; t=[r["t"] for r in json.load(sys.stdin) if r.get("tool")=="nseq"]; print("%.2f" % (max(t)-min(t)))')
python3 -c "import sys; sys.exit(0 if float('$span') >= 0.9 else 1)" \
  && pass "the second POST to the same URL starts after the first finished (${span}s)" || fail "same-URL POSTs overlapped (${span}s)"
out=$(run_pod oai o-maxsteps ask,kv '"TOOL kv_get {\"key\":\"x\"}" agent .' '{"model.ak.dev/tools":"kv","model.ak.dev/max-steps":"1"}')
expect "maxSteps stops the loop with a clear error" "agent stopped after 1 step(s) without a final answer" "$out"

echo "== the node still enforces caps, hooks and NetworkPolicy"
out=$(run_pod oai o-nocap ask '"TOOL http_request {\"method\":\"GET\",\"url\":\"http://127.0.0.1:1/\"}" agent .' '{"model.ak.dev/tools":"http"}')
expect "tools whose cap the pod lacks are not offered to the model" "echo: TOOL http_request" "$out"
expect "the transcript says why" 'tool http_request needs cap "http"' "$($A transcript o-nocap -n oai)"
hid=$(printf '%s' 'rot drop swap "kv!" = if "secret" = not else drop 1 then' | $A hook add tool.call - --owner harness-test | grep -o '[0-9]\+' | head -1)
sleep 1
out=$(run_pod oai o-hook ask,kv '"TOOL kv_set {\"key\":\"secret\",\"value\":\"x\"}
TOOL kv_set {\"key\":\"public\",\"value\":\"y\"}" agent .' '{"model.ak.dev/tools":"kv"}')
expect "tool.call hooks see model-driven calls" "kv_set=error: denied by hook #$hid" "$out"
expect "and let the others through" "kv_set=ok" "$out"
$A hook rm "$hid" >/dev/null
curl -sf -XPOST "http://$API/apis/networking.k8s.io/v1/namespaces/oai/networkpolicies" \
  -d '{"metadata":{"name":"no-egress"},"spec":{"podSelector":{"matchLabels":{"lock":"yes"}},"policyTypes":["Egress"],"egress":[]}}' >/dev/null \
  || fail "create networkpolicy"
python3 -c 'import json,sys; print(json.dumps({"metadata":{"name":"o-netpol","labels":{"lock":"yes"},"annotations":{"model.ak.dev/mcp":"calc=http://127.0.0.1:'$FAKE'/mcp"}},"spec":{"program":"\"TOOL mcp_calc_add {\\\"a\\\":1,\\\"b\\\":1}\" agent .","caps":["ask","http"]}}))' >$OUT/pod.json
curl -sf -XPOST "http://$API/api/v1/namespaces/oai/pods" --data-binary @$OUT/pod.json >/dev/null
out=$(wait_pod oai o-netpol)
expect "MCP tools are not offered when NetworkPolicy blocks the server" 'echo: TOOL mcp_calc_add' "$out"
expect "the transcript records the egress denial" "egress to 127.0.0.1:$FAKE denied by NetworkPolicy" "$($A transcript o-netpol -n oai)"

echo "== retries, timeouts and failures"
cm oai ak-model "{\"provider\":\"openai\",\"model\":\"flaky\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\"}"
out=$(run_pod oai o-flaky ask '"retry me" ask .')
expect "429 is retried with Retry-After" "[Succeeded] echo: retry me" "$out"
expect_re "the retry is counted" '^[1-9]' "$(metric 'ak_model_retries_total{provider="openai",kind="http_429"}')"
cm oai ak-model "{\"provider\":\"openai\",\"model\":\"slow\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"timeoutSeconds\":\"1\"}"
out=$(run_pod oai o-slow ask '"wait for me" ask .')
expect "a timed-out request is retried" "[Succeeded] echo: wait for me" "$out"
expect_re "the timeout is counted" '^[1-9]' "$(metric 'ak_model_retries_total{provider="openai",kind="timeout"}')"
cm oai ak-model "{\"provider\":\"openai\",\"model\":\"down\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"retries\":\"1\"}"
out=$(run_pod oai o-down ask '"anyone?" ask .')
expect "5xx after the retries fails the call" "model call failed: model API returned HTTP 503: service unavailable (after 2 attempts)" "$out"
expect_re "the error is counted" '^[1-9]' "$(metric 'ak_model_errors_total{namespace="oai",provider="openai",kind="http_5xx"}')"

echo "== budgets, rate limits, context window"
mkns lim
secret lim llm apiKey "$KEY"
cm lim ak-model "{\"provider\":\"openai\",\"model\":\"fake-gpt\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"podBudgetTokens\":\"40\"}"
out=$(run_pod lim l-budget ask '"one" ask . cr "two" ask . cr "three" ask .')
expect "the pod budget refuses calls once spent" "budget exhausted: pod lim/l-budget has used" "$out"
expect_re "budget refusals are counted" '^[1-9]' "$(metric 'ak_model_budget_refusals_total{namespace="lim"}')"
cm lim ak-model "{\"provider\":\"openai\",\"model\":\"fake-gpt\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"budgetUSD\":\"0.000001\",\"priceInputPerMTok\":\"10\"}"
out=$(run_pod lim l-nsbudget ask '"one" ask . cr "two" ask .')
expect "the namespace budget is shared by its pods" "budget exhausted: namespace lim has spent" "$out"
mkns rl
secret rl llm apiKey "$KEY"
cm rl ak-model "{\"provider\":\"openai\",\"model\":\"fake-gpt\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"rateLimitPerMinute\":\"2\",\"timeoutSeconds\":\"2\"}"
out=$(run_pod rl r-rate ask '"a" ask . "b" ask . "c" ask .')
expect "the first two calls of the minute go through" "echo: a echo: b" "$out"
expect "the namespace rate limit refuses the third call within a minute" "model rate limit: namespace rl is limited to 2 calls per minute" "$out"
cm lim ak-model "{\"provider\":\"openai\",\"model\":\"fake-gpt\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\",\"contextTokens\":\"300\",\"contextStrategy\":\"summarize\"}"
long=$(printf 'x%.0s' $(seq 1 400))
out=$(run_pod lim l-context ask "\"k\" \"turn one $long\" chat drop \"k\" \"turn two $long\" chat drop \"k\" \"turn three\" chat .")
expect "chat still answers after trimming" "echo: turn three" "$out"
t=$($A transcript l-context -n lim)
expect "the oldest turns were dropped" "dropped" "$t"
expect "and summarized" "summarize" "$t"
expect "the summary goes into the system prompt" "Summary of the earlier conversation" "$(requests)"

echo "== HTTPS to the provider (rustls, --egress-ca)"
cm anth ak-model "{\"provider\":\"anthropic\",\"model\":\"fake-claude\",\"baseURL\":\"https://127.0.0.1:$FAKE_TLS\",\"apiKeySecret\":\"llm/apiKey\"}"
out=$(run_pod anth a-tls ask '"over tls" ask .')
expect "ask over HTTPS" "[Succeeded] echo: over tls" "$out"

echo "== observability"
m=$(curl -s "http://$API/metrics")
expect "metrics: request counter" 'ak_model_requests_total{namespace="oai",provider="openai",model="fake-gpt",outcome="ok"}' "$m"
expect "metrics: token counter" 'ak_model_tokens_total{namespace="anth",provider="anthropic",model="fake-claude",direction="input"}' "$m"
expect "metrics: latency histogram" 'ak_model_request_duration_seconds_bucket{provider="anthropic",model="fake-claude",le="+Inf"}' "$m"
expect "metrics: tool calls" 'ak_agent_tool_calls_total{namespace="oai",tool="mcp_calc_add",outcome="ok"}' "$m"
expect_re "metrics: cost" 'ak_model_cost_usd_total\{namespace="oai",provider="openai",model="fake-gpt"\} 0\.[0-9]+' "$m"
u=$($A usage)
expect_re "akctl usage shows the namespaces" "^oai +\\* +[0-9]+" "$u"
expect "akctl transcripts lists pods" "o-agent" "$($A transcripts -A)"
if command -v kubectl >/dev/null; then
  expect "kubectl get --raw reads the transcript" "tool           kv_get" \
    "$(kubectl --server "http://$API" get --raw '/transcripts/oai/o-agent?format=text' 2>&1)"
fi
if grep -qF "$KEY" $OUT/akd.log; then fail "the API key leaked into the akd log"; else pass "the API key is not in the akd log"; fi
if grep -qF "$KEY" <<<"$(curl -s "http://$API/transcripts/oai/o-agent") $u $m"; then fail "the API key leaked into the API"; else pass "the API key is not in transcripts, usage or metrics"; fi

echo "== evaluation harness (akctl eval)"
out=$($A eval examples/evals/agent.eval --min-score 1)
echo "$out" | sed 's/^/    /'
expect "eval with the mock model" "score: 6/6 tasks passed (100%)" "$out"
cm oai ak-model "{\"provider\":\"openai\",\"model\":\"fake-gpt\",\"baseURL\":\"http://127.0.0.1:$FAKE/v1\",\"apiKeySecret\":\"llm/apiKey\"}"
out=$($A eval examples/evals/agent.eval -n oai --json)
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert d["passed"]==d["total"]==6, d; assert d["tokens"]>0' "$out" \
  && pass "eval against the fake OpenAI-compatible server (JSON report)" || fail "eval json: $out"

echo "all $PASSED checks passed"
