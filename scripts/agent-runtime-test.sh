#!/usr/bin/env bash
# Agent 运行时的集成测试：控制面 + 两个模拟节点（不需要 QEMU）。
# 覆盖：AgentScript 的新值类型和异常；按 Pod 隔离的记忆、命名空间里共享的作用域、记忆在控制面重启后还在；
#       带身份和命名空间的 Hook、签名校验（只收签名的 Hook）、完整参数、admission Hook；
#       预算；人工批准（akctl 批准、kubectl create --raw 拒绝、超时）；审计记录；
#       检查点：任务跑到一半节点被杀掉，Pod 重新调度到另一个节点从检查点接着跑，
#       已经做过的有副作用的调用（POST）不重做。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:21180
HTTPS=127.0.0.1:21443
GW=127.0.0.1:21170
WEB=21190
D=$ROOT/target/agent-runtime
A=./target/release/akctl
export AK_SERVER=$API
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 "$D/akd.log" 2>/dev/null || true
  for n in sim-a sim-b; do echo "--- $n log"; tail -15 "$D/$n.log" 2>/dev/null || true; done
  exit 1
}
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>/dev/null) || true; grep -qE -- "$pat" <<<"$out"; }
phase() { $A get pod "$1" 2>/dev/null | grep -oE '"phase":"[A-Za-z]+"' | head -1 | cut -d'"' -f4; }
phase_ns() { $A -n "$1" get pod "$2" 2>/dev/null | grep -oE '"phase":"[A-Za-z]+"' | head -1 | cut -d'"' -f4; }

cargo build --release -q
rm -rf "$D" && mkdir -p "$D/data"
ADMIN=adm-$(head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n')
BOB=bob-$(head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n')
CAROL=carol-$(head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n%s,bob,system:masters\n%s,carol,system:masters\n' "$ADMIN" "$BOB" "$CAROL" > "$D/tokens.csv"
export AK_TOKEN=$ADMIN
SECRET=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '# test signing key\nci hmac-sha256 %s\n' "$SECRET" > "$D/hook-keys"
scripts/gen-cert.sh "$D/tls" 127.0.0.1 >/dev/null

# 一个记账的 HTTP 服务：POST /step/N 记次数，GET /slow 慢慢回，GET /stats 返回计数，
# GET /slow-started 返回开始过几次 /slow，GET /slowpar 也慢慢回（不计数，par 的检查用）
python3 - "$WEB" "$D/hooks.jsonl" > "$D/web.log" 2>&1 <<'PY' &
import http.server, json, sys, time, threading
counts = {}
slow = [0]
lock = threading.Lock()
class H(http.server.BaseHTTPRequestHandler):
    def reply(self, b):
        b = b.encode()
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0); body = self.rfile.read(n)
        if self.path == "/approval-hook":
            # 批准的通知：记下请求体和签名
            with lock, open(sys.argv[2], "a") as f:
                f.write(json.dumps({"sig": self.headers.get("X-AK-Signature", ""), "event": self.headers.get("X-AK-Event", ""), "body": body.decode()}) + "\n")
            return self.reply("ok")
        with lock: counts[self.path] = counts.get(self.path, 0) + 1
        self.reply("posted " + self.path)
    def do_GET(self):
        if self.path == "/slow":
            with lock: slow[0] += 1
            time.sleep(2.5); return self.reply("slow")
        if self.path == "/slowpar":
            time.sleep(2.5); return self.reply("slow")
        if self.path == "/slow-started":
            with lock: return self.reply(str(slow[0]))
        with lock: self.reply(json.dumps(counts, sort_keys=True))
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
PIDS+=($!)

start_akd() {
  ./target/release/akd --api $API --nodes $GW --data-dir "$D/data" --token-file "$D/tokens.csv" \
    --https $HTTPS --tls-cert "$D/tls/server.crt" --tls-key "$D/tls/server.key" \
    --hook-keys "$D/hook-keys" --require-signed-hooks 2>>"$D/akd.log" &
  AKD=$!
  PIDS+=($AKD)
  wait_for "control plane is up" 10 curl -sf "http://$API/healthz"
}
start_node() {
  ./target/release/ak-node-sim --name "$1" --server $GW 2>>"$D/$1.log" &
  eval "PID_${1//-/_}=$!"
  PIDS+=($!)
}
start_akd
start_node sim-a
wait_for "sim-a joins" 15 has "sim-a +Ready" $A nodes

echo "== AgentScript: floats, lists, maps, JSON, strings, exceptions"
cat > "$D/lang.ak" <<'EOF'
{ "name" "agent" "scores" [ 3 1.5 2 ] } -> doc
doc "scores" get sort >json emit " " emit
doc "scores" get sum .
doc >json json> "name" get upper emit " " emit
"a,b,c" "," split "-" join emit " " emit
"order #1234 shipped" "#(\\d+)" match 1 get emit " " emit
EOF
out=$($A run "$D/lang.ak" --wait 2>&1 || true)
grep -q '\[1.5,2,3\] 6.5 AGENT a-b-c 1234' <<<"$out" && pass "values, JSON and string words work on a node" || fail "lang: $out"
out=$(printf '%s\n' 'try "GET" "http://127.0.0.1:1/x" "" http emit catch dup "tool" get emit ": " emit error-msg emit end' | $A run - --caps http --wait 2>&1 || true)
grep -q "Succeeded" <<<"$out" && grep -q "http: " <<<"$out" && pass "a failing tool call is caught with try/catch and the task succeeds" || fail "try/catch: $out"

echo "== memory: per pod by default, shared scopes on request"
cat > "$D/mem.yaml" <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: mem-writer}
spec:
  caps: [kv]
  program: |
    "secret" "only-mine" kv!
    "ns" "team-value" "@team/k" swap kv!
    "chat" "user" "hello" hist+ "chat" "assistant" "hi there" hist+
    "chat" 0 hist@ len . "written" emit
  agent: {memory: {shared: [team]}}
---
apiVersion: v1
kind: Pod
metadata: {name: mem-reader}
spec:
  caps: [kv]
  program: |
    "[" emit "secret" kv@ emit "] " emit "k" kv@ emit
  agent: {memory: {scope: team}}
EOF
$A apply -f "$D/mem.yaml" >/dev/null
wait_for "the writer finishes" 20 has "^2 written$" $A logs mem-writer
wait_for "the reader finishes" 20 has "Succeeded" phase mem-reader
out=$($A logs mem-reader)
[[ "$out" == "[] team-value" ]] && pass "another pod cannot read a pod's keys; the shared team scope is visible" || fail "reader: $out"
has "pod/default/mem-writer" $A memory ls && has "ns/default/team" $A memory ls && pass "akctl memory ls shows both scopes" || fail "memory ls: $($A memory ls)"
has "assistant: hi there" $A memory history pod/default/mem-writer chat && pass "conversation history is stored" || fail "history"

echo "== hooks: signatures, identity, namespaces, full arguments"
cat > "$D/no-evil.ak" <<'EOF'
\ 完整参数：URL 是第二个参数
event "args" get 1 get "evil" contains? if "no evil hosts" emit 0 else 1 then
EOF
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ADMIN" -X POST --data-binary @"$D/no-evil.ak" "http://$API/hooks?point=tool.call&owner=policy")
[[ $code == 403 ]] && pass "an unsigned hook is refused (--require-signed-hooks)" || fail "unsigned hook: HTTP $code"
out=$($A hook add tool.call "$D/no-evil.ak" --owner policy --sign "ci:00$SECRET" 2>&1 || true)
grep -q "signature rejected" <<<"$out" && pass "a hook signed with the wrong key is refused" || fail "bad signature: $out"
$A -n team-a hook add tool.call "$D/no-evil.ak" --owner policy --sign "ci:$SECRET" >/dev/null
printf '%s\n' 'event "caps" get "udp" contains? if "udp is not allowed" emit 0 else 1 then' > "$D/admission.ak"
$A hook add admission "$D/admission.ak" --owner gate --sign "ci:$SECRET" >/dev/null
out=$($A hook ls)
grep -qE "tool.call +policy +alice +team-a +ci" <<<"$out" && grep -qE "admission +gate +alice" <<<"$out" \
  && pass "hooks show who registered them, their namespace and signer" || fail "hook ls: $out"
wait_for "the hook is installed on sim-a" 10 has "sim-a:ok" $A hook ls
cat > "$D/evil.yaml" <<'EOF'
apiVersion: v1
kind: Namespace
metadata: {name: team-a}
---
apiVersion: v1
kind: Pod
metadata: {name: evil-a, namespace: team-a}
spec:
  caps: [http]
  program: |
    try "GET" "http://evil.example/" "" http emit catch error-msg emit end
---
apiVersion: v1
kind: Pod
metadata: {name: evil-b}
spec:
  caps: [http]
  program: |
    try "GET" "http://evil.example/" "" http emit catch error-msg emit end
EOF
$A apply -f "$D/evil.yaml" >/dev/null
wait_for "team-a's pod is denied by the namespaced hook" 20 has "denied by hook" $A -n team-a logs evil-a
wait_for "the default namespace's pod finishes" 20 has "Succeeded" phase evil-b
has "denied by hook" $A logs evil-b && fail "the team-a hook must not see the default namespace" || pass "a namespaced hook does not see other namespaces"
out=$(printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: wants-udp}\nspec:\n  caps: [udp]\n  program: "1 ."\n' | $A apply -f - 2>&1 || true)
grep -q "denied by admission hook" <<<"$out" && grep -q "udp is not allowed" <<<"$out" && pass "the admission hook on the control plane rejects a pod" || fail "admission: $out"

echo "== hook signing keys: identity-bound signatures, rotation and revocation"
S2=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
S3=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s\n' '1' > "$D/ok.ak"
out=$($A hook add heartbeat "$D/ok.ak" --owner rot --sign "new:$S2" 2>&1 || true)
grep -q 'unknown signing key .*new' <<<"$out" && pass "a key that is not in the file yet is refused" || fail "new key before rotation: $out"
printf 'ci hmac-sha256 %s\nnew hmac-sha256 %s\nold hmac-sha256 %s\nid hmac-sha256 %s identity\n' "$SECRET" "$S2" "$S3" "$S2" > "$D/hook-keys"
wait_for "akd reloads the key file" 10 has "reloaded .*hook-keys: 4 key\(s\), 0 revoked" $A events
$A hook add heartbeat "$D/ok.ak" --owner rot --sign "new:$S2" >/dev/null && pass "the new key works without a restart" || fail "rotated key"
OLD_ID=$($A hook add heartbeat "$D/ok.ak" --owner old --sign "old:$S3" | grep -o '[0-9]\+' | head -1)
out=$($A hook add heartbeat "$D/ok.ak" --owner idk --sign "id:$S2" 2>&1 || true)
grep -q "only accepts signatures that cover the registering user" <<<"$out" && pass "an identity key refuses a signature without the user" || fail "identity key v1: $out"
$A hook add heartbeat "$D/ok.ak" --owner idk --sign "id:$S2" --sign-identity alice >/dev/null && pass "a signature that covers the registering user (alice) is accepted" || fail "identity v2"
has "heartbeat +idk +alice .*id as alice" $A hook ls && pass "hook ls shows the identity the signature covers" || fail "hook ls: $($A hook ls)"
out=$(AK_TOKEN=$BOB $A hook add heartbeat "$D/ok.ak" --owner idk --sign "id:$S2" --sign-identity alice 2>&1 || true)
grep -q "signature rejected" <<<"$out" && pass "bob cannot register with a signature made for alice" || fail "identity replay: $out"
printf 'ci hmac-sha256 %s\nnew hmac-sha256 %s\nold hmac-sha256 %s revoked\nid hmac-sha256 %s identity\n' "$SECRET" "$S2" "$S3" "$S2" > "$D/hook-keys"
wait_for "akd reloads the key file with a revoked key" 10 has "4 key\(s\), 1 revoked; 1 hook\(s\) uninstalled" $A events
has "^ *$OLD_ID " $A hook ls && fail "the hook signed with the revoked key is still there" || pass "the hook signed with the revoked key is uninstalled"
has "hook.revoked" $A audit && pass "the revocation is audited" || fail "audit: $($A audit | tail -3)"
out=$($A hook add heartbeat "$D/ok.ak" --owner old --sign "old:$S3" 2>&1 || true)
grep -q 'signing key .*old.* is revoked' <<<"$out" && pass "the revoked key cannot sign new hooks" || fail "revoked key: $out"
printf 'not a key file\n' > "$D/hook-keys"
wait_for "a broken key file keeps the previous keys" 10 has "keeping the previous keys" $A events
$A hook add heartbeat "$D/ok.ak" --owner rot2 --sign "new:$S2" >/dev/null && pass "the previous keys still work" || fail "keys after a broken file"
printf '# test signing key\nci hmac-sha256 %s\n' "$SECRET" > "$D/hook-keys"
for o in rot rot2 idk; do
  for id in $($A hook ls | awk -v o=$o '$3 == o {print $1}'); do $A hook rm "$id" >/dev/null; done
done

echo "== budgets"
printf '%s\n' '4 0 do try "k" kv@ drop "." emit catch error-msg emit cr end loop' > "$D/budget.ak"
out=$($A run "$D/budget.ak" --caps kv --budget kv@=2 --wait)
[[ $(grep -c "budget exceeded: 2 kv@ allowed" <<<"$out") == 2 ]] && pass "per-pod budget: the third and fourth kv@ fail" || fail "budget: $out"

echo "== human approval"
cat > "$D/approve.yaml" <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: needs-ok}
spec:
  caps: [notify]
  program: |
    "deploying to prod" notify "notified" emit
  agent: {approval: [notify]}
---
apiVersion: v1
kind: Pod
metadata: {name: gets-no}
spec:
  caps: [notify]
  program: |
    try "rm -rf" notify catch error-msg emit end
  agent: {approval: [notify]}
---
apiVersion: v1
kind: Pod
metadata: {name: times-out}
spec:
  caps: [notify]
  program: |
    try "late" notify catch error-msg emit end
  agent: {approval: [notify], approvalTimeoutSeconds: 2}
EOF
$A apply -f "$D/approve.yaml" >/dev/null
# 节点一次跑一个任务：三个 Pod 依次停在批准上
id_of() { $A approval ls --all | awk -v p="default/$1" '$3==p{print $1}' | head -1; }
wait_for "needs-ok's tool call waits for approval" 20 bash -c "$A approval ls | grep -q default/needs-ok"
sleep 1
[[ $(phase needs-ok) == Running ]] && pass "the pod waits (Running) until someone decides" || fail "needs-ok: $(phase needs-ok)"
OK_ID=$(id_of needs-ok)
AK_TOKEN=$BOB $A approval approve "$OK_ID" --note "looks fine" >/dev/null
wait_for "an approved call goes ahead" 20 has "^notified$" $A logs needs-ok
wait_for "gets-no waits for approval" 20 bash -c "$A approval ls | grep -q default/gets-no"
NO_ID=$(id_of gets-no)
if command -v kubectl >/dev/null || [[ -x /tmp/kbin/kubectl ]]; then
  K=$(command -v kubectl || echo /tmp/kbin/kubectl)
  printf '{"note":"not on a Friday"}' > "$D/deny.json"
  "$K" --server "https://$HTTPS" --certificate-authority "$D/tls/ca.crt" --token "$BOB" \
    create --raw "/approvals/$NO_ID/deny" -f "$D/deny.json" >/dev/null
  has "\"status\":\"denied\"" "$K" --server "https://$HTTPS" --certificate-authority "$D/tls/ca.crt" --token "$ADMIN" \
    get --raw "/approvals/$NO_ID" || fail "kubectl get --raw /approvals"
  pass "kubectl create --raw denies an approval, kubectl get --raw shows it"
else
  AK_TOKEN=$BOB $A approval deny "$NO_ID" --note "not on a Friday" >/dev/null
fi
wait_for "a denied call fails and the program catches it" 20 has "not approved: denied by bob: not on a Friday" $A logs gets-no
wait_for "an approval that nobody answers times out" 30 has "timed out" $A logs times-out
out=$($A approval ls --all)
grep -qE "approved +default/needs-ok +notify +policy +bob" <<<"$out" && grep -q expired <<<"$out" \
  && pass "akctl approval ls shows the decisions and who made them" || fail "approval ls: $out"

echo "== par: lanes of one task run concurrently; approvals and budgets apply per call"
cat > "$D/par.yaml" <<EOF
apiVersion: v1
kind: Pod
metadata: {name: par-http}
spec:
  caps: [http]
  program: |
    ms -> t0
    [ [: "GET" "http://127.0.0.1:$WEB/slowpar" "" http ;] [: "GET" "http://127.0.0.1:$WEB/slowpar" "" http ;] [: "POST" "http://127.0.0.1:$WEB/par/1" "" http ;] ] par >json emit
    ms t0 - 4500 < if " concurrent" else " sequential" then emit
---
apiVersion: v1
kind: Pod
metadata: {name: par-approve}
spec:
  caps: [notify]
  program: |
    [ [: "lane a" notify "a" ;] [: "lane b" notify "b" ;] ] par >json emit
  agent: {approval: [notify]}
---
apiVersion: v1
kind: Pod
metadata: {name: par-budget}
spec:
  caps: [http]
  program: |
    try [ [: "POST" "http://127.0.0.1:$WEB/par/b" "" http ;] [: "POST" "http://127.0.0.1:$WEB/par/b" "" http ;] ] par drop "both" emit catch error-msg emit end
  agent: {budgets: {http: 1}}
EOF
$A apply -f "$D/par.yaml" >/dev/null
wait_for "par-http finishes" 30 has "Succeeded" phase par-http
out=$($A logs par-http)
grep -q '\["slow","slow","posted /par/1"\] concurrent' <<<"$out" \
  && pass "par runs two slow GETs and a POST at once, results in lane order" || fail "par-http: $out"
# 两条线各要一次批准：两条批准请求，分别批准，回答回到各自的线
wait_for "both lanes of par-approve wait for approval" 20 bash -c "[[ \$($A approval ls | grep -c default/par-approve) == 2 ]]"
for id in $($A approval ls | awk '$3=="default/par-approve"{print $1}'); do
  AK_TOKEN=$BOB $A approval approve "$id" >/dev/null
done
wait_for "par-approve finishes after both approvals" 20 has "Succeeded" phase par-approve
[[ $($A logs par-approve) == '["a","b"]' ]] && pass "each lane got its own approval answer" || fail "par-approve: $($A logs par-approve)"
wait_for "par-budget finishes" 20 has "Succeeded" phase par-budget
out=$($A logs par-budget)
grep -q "budget exceeded: 1 http allowed" <<<"$out" && pass "the budget counts the calls of all lanes together" || fail "par-budget: $out"
[[ $(curl -s "http://127.0.0.1:$WEB/stats" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("/par/b", 0))') == 1 ]] \
  && pass "only one lane's POST went out" || fail "par-budget posts: $(curl -s "http://127.0.0.1:$WEB/stats")"

echo "== multi-level approvals with several approvers, webhook notifications and the Approval resource"
cat > "$D/ops.yaml" <<EOF
apiVersion: v1
kind: Namespace
metadata: {name: ops}
---
apiVersion: v1
kind: Secret
metadata: {name: approval-hook, namespace: ops}
stringData: {key: hook-secret-1}
---
apiVersion: v1
kind: ConfigMap
metadata: {name: ak-approval, namespace: ops}
data:
  levels: security, owners
  security.approvers: bob
  security.required: "1"
  owners.approvers: alice, carol
  owners.required: "2"
  notifyURLs: http://127.0.0.1:$WEB/approval-hook
  notifySecret: approval-hook/key
---
apiVersion: v1
kind: Pod
metadata: {name: two-level, namespace: ops}
spec:
  caps: [notify]
  program: |
    "rotate the prod keys" notify "rotated" emit
  agent: {approval: [notify]}
EOF
$A apply -f "$D/ops.yaml" >/dev/null
wait_for "the two-level request waits" 20 bash -c "$A approval ls | grep -q ops/two-level"
ML_ID=$($A approval ls --all | awk '$3=="ops/two-level"{print $1}' | head -1)
out=$($A approval approve "$ML_ID" 2>&1 || true)
grep -q "alice may not decide level security" <<<"$out" && pass "an approver of a later level cannot decide the first level" || fail "level check: $out"
AK_TOKEN=$BOB $A approval approve "$ML_ID" --note "security ok" >/dev/null
wait_for "the request moves on to the owners level" 10 has "level security approved by bob; now waiting for level owners" $A events
out=$(AK_TOKEN=$BOB $A approval approve "$ML_ID" 2>&1 || true)
grep -q "bob may not decide level owners" <<<"$out" && pass "the same person cannot sign two levels" || fail "bob twice: $out"
if [[ -x /tmp/kbin/kubectl ]] || command -v kubectl >/dev/null; then
  K=$(command -v kubectl || echo /tmp/kbin/kubectl)
  KO=("$K" --server "https://$HTTPS" --certificate-authority "$D/tls/ca.crt")
  has "approval-$ML_ID" "${KO[@]}" --token "$ADMIN" -n ops get approvals && pass "kubectl get approvals lists the request" \
    || fail "kubectl get approvals: $("${KO[@]}" --token "$ADMIN" -n ops get approvals 2>&1)"
  "${KO[@]}" --token "$ADMIN" -n ops patch approval "approval-$ML_ID" --type merge -p '{"spec":{"decision":"approve","note":"owner 1"}}' >/dev/null \
    && pass "kubectl patch records alice's vote" || fail "kubectl patch"
else
  $A approval approve "$ML_ID" --note "owner 1" >/dev/null
fi
sleep 1
[[ $(phase_ns ops two-level) == Running ]] && pass "one of two owners is not enough" || fail "two-level: $(phase_ns ops two-level)"
AK_TOKEN=$CAROL $A approval approve "$ML_ID" --note "owner 2" >/dev/null
wait_for "with the second owner the call goes ahead" 20 has "^rotated$" $A -n ops logs two-level
out=$($A approval get "$ML_ID")
grep -q 'approved' <<<"$out" && grep -q 'bob' <<<"$out" && grep -q 'carol' <<<"$out" \
  && pass "the approval records every vote" || fail "approval: $out"
wait_for "the webhook got requested, vote and approved notifications" 15 bash -c "grep -q approval.requested '$D/hooks.jsonl' && grep -q approval.vote '$D/hooks.jsonl' && grep -q approval.approved '$D/hooks.jsonl'"
python3 -c 'import json,sys,hmac,hashlib
for l in open(sys.argv[1]):
    r=json.loads(l)
    want="sha256="+hmac.new(b"hook-secret-1", r["body"].encode(), hashlib.sha256).hexdigest()
    assert r["sig"]==want, r
    assert json.loads(r["body"])["type"]==r["event"], r' "$D/hooks.jsonl" \
  && pass "every notification is signed with the namespace's secret (X-AK-Signature)" || fail "signatures: $(cat "$D/hooks.jsonl")"

echo "== tool quotas across pods and time windows (ak-tools)"
printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: ak-tools, namespace: ops}\ndata:\n  budgets: namespace/hourly/notify=3, pod/total/kv!=1\n' | $A apply -f - >/dev/null
for p in q1 q2; do
  cat > "$D/$p.yaml" <<EOF
apiVersion: v1
kind: Pod
metadata: {name: $p, namespace: ops}
spec:
  caps: [notify, kv]
  program: |
    2 0 do try "q" notify "sent" emit cr catch error-msg emit cr end loop
    try "a" "1" kv! "kv-ok" emit cr catch error-msg emit cr end
    try "b" "2" kv! "kv-ok" emit cr catch error-msg emit cr end
EOF
  $A apply -f "$D/$p.yaml" >/dev/null
  wait_for "$p finishes" 30 has "Succeeded" phase_ns ops "$p"
done
q=$($A -n ops logs q1; $A -n ops logs q2)
[[ $(grep -c "^sent$" <<<"$q") == 3 && $(grep -c "tool quota exhausted: .*notify" <<<"$q") == 1 ]] \
  && pass "the namespace's 3 notifies an hour are shared by both pods; the fourth call fails" || fail "quota: $q"
[[ $(grep -c "^kv-ok$" <<<"$q") == 2 && $(grep -c "tool quota exhausted: .*kv!" <<<"$q") == 2 ]] \
  && pass "each pod gets one kv! in total" || fail "kv quota: $q"
has "namespace +rolling-1h +notify +3 +3" $A -n ops toolquotas && pass "akctl toolquotas shows what was used" || fail "toolquotas: $($A -n ops toolquotas)"

echo "== audit"
out=$($A audit)
for k in hook.add hook.deny admission.deny budget approval.requested approval.approved approval.denied approval.expired; do
  grep -q " $k " <<<"$out" || fail "audit has no $k: $out"
done
pass "decisions are in the audit log (hook.deny, admission.deny, budget, approvals)"

echo "== checkpoint: node killed mid-run, the pod resumes on another node"
cat > "$D/ckpt.yaml" <<EOF
apiVersion: v1
kind: Pod
metadata: {name: long-job}
spec:
  caps: [http, kv]
  fuel: 1000000
  program: |
    0 -> k
    5 0 do
      k 1 + -> k
      "POST" "http://127.0.0.1:$WEB/step/" k cat "" http drop
      "progress" k kv!
      "GET" "http://127.0.0.1:$WEB/slow" "" http drop
      "step " emit k . "done on " emit node emit cr
    loop
    "finished, progress=" emit "progress" kv@ emit
  agent: {checkpoint: true}
EOF
$A apply -f "$D/ckpt.yaml" >/dev/null
wait_for "long-job runs on sim-a" 20 has '"nodeName":"sim-a"' $A get pod long-job -o json
start_node sim-b
wait_for "sim-b joins" 15 has "sim-b +Ready" $A nodes
wait_for "two steps are posted before the node dies" 30 has '"/step/2": 1' curl -s "http://127.0.0.1:$WEB/stats"
# 等第二步的 kv! 也做完、节点进了慢 GET 再杀：杀在有副作用的调用中途是“结果未知”（另有单元测试），
# 这里要测的是恢复后不重做已经做完的调用
wait_for "the node is inside step 2's slow GET" 30 has '^2$' curl -s "http://127.0.0.1:$WEB/slow-started"
has "^[0-9]+ +1 +[0-9]+ +sim-a" $A checkpoints && pass "akctl checkpoints shows the latest checkpoint from sim-a" || fail "checkpoints: $($A checkpoints)"
kill "$PID_sim_a"
echo "  killed sim-a"
wait_for "the pod is rescheduled to sim-b and finishes" 60 has "Succeeded" phase long-job
out=$($A logs long-job)
echo "$out" | sed 's/^/    /'
grep -q "finished, progress=5" <<<"$out" && [[ $(grep -c "^step " <<<"$out") == 5 ]] \
  && pass "every step appears exactly once" || fail "output: $out"
grep -q "step 1 done on sim-a" <<<"$out" && grep -q "step 5 done on sim-b" <<<"$out" \
  && pass "early steps ran on sim-a and the rest on sim-b (resumed, not restarted)" || fail "where: $out"
stats=$(curl -s "http://127.0.0.1:$WEB/stats")
stats=$(python3 -c 'import json,sys; print(json.dumps({k: v for k, v in json.loads(sys.argv[1]).items() if k.startswith("/step/")}, sort_keys=True))' "$stats")
[[ "$stats" == '{"/step/1": 1, "/step/2": 1, "/step/3": 1, "/step/4": 1, "/step/5": 1}' ]] \
  && pass "no side-effecting call was repeated after the resume ($stats)" || fail "posts: $stats"
# 任务编号：从原生的 /tasks 列表里按名字找（metadata.uid 是 UUID，不带编号）
TID=$(curl -s -H "Authorization: Bearer $ADMIN" "http://$API/tasks" \
  | python3 -c 'import json, sys; print(next(t["id"] for t in json.load(sys.stdin) if t["name"] == "long-job" and t["namespace"] == "default"))')
has '"attempts":2' curl -s -H "Authorization: Bearer $ADMIN" "http://$API/tasks/$TID" \
  && pass "the pod ran twice (attempts=2)" || fail "attempts"
grep -q "task .*: start" "$D/sim-b.log" && pass "sim-b's agent started the resumed task" || fail "sim-b log"

echo "== the control plane restarts: memory, approvals and audit are persisted"
kill "$AKD"; wait "$AKD" 2>/dev/null || true
start_akd
has "pod/default/mem-writer" $A memory ls && pass "memory survives a control-plane restart" || fail "memory after restart: $($A memory ls)"
has "approval.approved" $A audit && pass "audit records survive a restart" || fail "audit after restart"
has "approved" $A approval ls --all && pass "approvals survive a restart" || fail "approvals after restart"
$A delete pod mem-writer >/dev/null
has "pod/default/mem-writer" $A memory ls && fail "a deleted pod's memory must go" || pass "deleting a pod deletes its own memory scope"

echo "all agent runtime checks passed"
