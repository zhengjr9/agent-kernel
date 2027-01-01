#!/usr/bin/env bash
# Agent 运行时的集成测试：控制面 + 两个模拟节点（不需要 QEMU）。
# 覆盖：AgentScript 的新值类型和异常；按 Pod 隔离的记忆、命名空间里共享的作用域、记忆在控制面重启后还在；
#       按 Pod 的 memory.pressure（离 limits.memory 多远）和 PodMetrics 的内存；
#       Hook 的 kv 持久化在控制面（节点重启、控制面重启都接着用）、cluster/ 的键在节点之间共享；
#       共享作用域自己的记忆配额（ak-memory）；
#       批准通知的邮件经 STARTTLS / SMTPS（证书按测试时生成的 CA 校验，别的 CA 签的不认），投递记录持久化；
#       带身份和命名空间的 Hook、签名校验（只收签名的 Hook）、证书链签名（集群 CA、到期、CRL 吊销、CA 轮换、
#       和 OpenSSL 互通）、复制的信任配置、完整参数、admission Hook；
#       预算；人工批准（akctl 批准、kubectl create --raw 拒绝、超时）；审计记录；
#       检查点：任务跑到一半节点被杀掉，Pod 重新调度到另一个节点从检查点接着跑，
#       已经做过的有副作用的调用（POST）不重做；结果超过 256 KiB 的分块缓存、重放时也不重做；
#       工具配额的预支（一次批几次、没用完的还回来）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:21180
HTTPS=127.0.0.1:21443
GW=127.0.0.1:21170
WEB=21190
# 假的 SMTP 服务器（批准的邮件通知）：STARTTLS 的和隐式 TLS（SMTPS）的
SMTP=16352
SMTPS=16410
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
# dave 没有任何权限（RBAC 的拒绝用）
DAVE=dave-$(head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n%s,bob,system:masters\n%s,carol,system:masters\n%s,dave,\n' "$ADMIN" "$BOB" "$CAROL" "$DAVE" > "$D/tokens.csv"
export AK_TOKEN=$ADMIN
SECRET=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '# test signing key\nci hmac-sha256 %s\n' "$SECRET" > "$D/hook-keys"
scripts/gen-cert.sh "$D/tls" 127.0.0.1 >/dev/null
# 假的 SMTP 服务器的证书（测试时生成的 CA 签的），和一个不相干的 CA（校验要失败）
scripts/gen-cert.sh "$D/smtp-tls" 127.0.0.1 localhost >/dev/null
scripts/gen-cert.sh "$D/rogue-tls" 127.0.0.1 >/dev/null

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
        if self.path in ("/slack", "/slack-gone"):
            # Slack 的 incoming webhook：第一次回 503（测重试），之后 200 "ok"；/slack-gone 一直 404（永久的错误）
            with lock:
                counts[self.path] = counts.get(self.path, 0) + 1
                first = counts[self.path] == 1
            if self.path == "/slack-gone":
                self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers(); return
            if first:
                self.send_response(503); self.send_header("Content-Length", "0"); self.end_headers(); return
            with lock, open(sys.argv[2] + ".slack", "a") as f:
                f.write(body.decode() + "\n")
            return self.reply("ok")
        if self.path == "/approval-hook":
            # 批准的通知：记下请求体和签名
            with lock, open(sys.argv[2], "a") as f:
                f.write(json.dumps({"sig": self.headers.get("X-AK-Signature", ""), "event": self.headers.get("X-AK-Event", ""), "body": body.decode()}) + "\n")
            return self.reply("ok")
        with lock: counts[self.path] = counts.get(self.path, 0) + 1
        if self.path == "/big":
            # 180 KiB 的回答（幂等键的大结果分块缓存；模拟节点的 http 最多读 200 KiB）
            return self.reply("x" * 184320)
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
# 假的 SMTP 服务器：第一条连接回 421（测重试），EHLO 里提供 STARTTLS
python3 scripts/fake-smtp.py $SMTP "$D/mail.jsonl" --fail-first 1 \
  --tls-cert "$D/smtp-tls/server.crt" --tls-key "$D/smtp-tls/server.key" > "$D/smtp.log" 2>&1 &
PIDS+=($!)
# 隐式 TLS（SMTPS）的
python3 scripts/fake-smtp.py $SMTPS "$D/mail-smtps.jsonl" \
  --tls-cert "$D/smtp-tls/server.crt" --tls-key "$D/smtp-tls/server.key" --smtps > "$D/smtps.log" 2>&1 &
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
# 共享作用域自己的配额对象（ak-memory ConfigMap）：两个设置不一样的 Pod 写同一个共享作用域，都按它算
cat > "$D/memq.yaml" <<'YAML'
apiVersion: v1
kind: ConfigMap
metadata: {name: ak-memory}
data: {kb.maxKeys: "2", kb.maxBytes: 1Ki}
---
apiVersion: v1
kind: Pod
metadata: {name: kb-a}
spec:
  caps: [kv]
  program: |
    "@kb/a" "1" kv! "@kb/b" "2" kv! try "@kb/c" "3" kv! "c-ok" emit catch error-msg emit end
  agent: {memory: {shared: [kb], maxKeys: 100}}
YAML
$A apply -f "$D/memq.yaml" >/dev/null
wait_for "kb-a finishes" 20 has "Succeeded" phase kb-a
has "memory quota exceeded: 2 keys allowed" $A logs kb-a \
  && pass "the shared scope's own quota (ak-memory) applies, not the writing pod's maxKeys: 100" || fail "kb-a: $($A logs kb-a)"
has "ns/default/kb +2 +0 +[0-9]+ +2 +1024" $A memory ls && pass "akctl memory ls shows the shared scope's quota" || fail "memory ls: $($A memory ls)"
$A delete configmap ak-memory >/dev/null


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

echo "== hook signing certificates: a cluster CA, expiry, CRL revocation, CA rotation, OpenSSL interop"
PKI=$D/pki
$A hook ca create "$PKI/ca1" --cn "cluster hook CA" >/dev/null
SER1=$($A hook cert issue "$PKI/ca1" "ci signer" --out "$PKI/ci" | grep -oE 'serial [0-9a-f]+' | cut -d' ' -f2)
out=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/ci.pem:$PKI/ci.key" 2>&1 || true)
grep -q "no hook-signing CA is configured" <<<"$out" && pass "a certificate signature is refused before a CA is trusted" || fail "cert before CA: $out"
out=$(AK_TOKEN=$DAVE $A hook trust set --ca "$PKI/ca1/ca.pem" 2>&1 || true)
grep -q "HTTP 403" <<<"$out" && pass "only a user allowed to update hooktrust can change the trust configuration" || fail "dave trust: $out"
$A hook trust set --ca "$PKI/ca1/ca.pem" >/dev/null && has 'subject: cluster hook CA' $A hook trust \
  && pass "akctl hook trust set puts the CA into the replicated trust configuration" || fail "trust: $($A hook trust)"
C1=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/ci.pem:$PKI/ci.key" | grep -o '[0-9]\+' | head -1)
has "^ *$C1 .*cert:ci%20signer serial=$SER1" $A hook ls && pass "a hook signed with a CA-issued signer certificate is accepted (hook ls shows the certificate's CN and serial)" || fail "cert hook: $($A hook ls)"
wait_for "the certificate-signed hook is installed on sim-a" 10 has "^ *$C1 .*sim-a:ok" $A hook ls
printf '%s\n' '2' > "$D/ok2.ak"
out=$($A hook add heartbeat "$D/ok2.ak" --owner certy --sign-cert "$PKI/ci.pem:$PKI/ca1/ca.key" 2>&1 || true)
grep -q "bad signature" <<<"$out" && pass "a signature by another key than the certificate's is refused" || fail "wrong key: $out"
$A hook ca create "$PKI/rogue" --cn "rogue CA" >/dev/null
$A hook cert issue "$PKI/rogue" "mallory" --out "$PKI/mallory" >/dev/null
out=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/mallory.pem:$PKI/mallory.key" 2>&1 || true)
grep -q "not issued by a trusted CA" <<<"$out" && pass "a certificate from an untrusted CA is refused" || fail "rogue CA: $out"
# 有效期：一张 6 秒的证书，到期以后它签的 Hook 被卸载、也不能再签
$A hook cert issue "$PKI/ca1" "short lived" --secs 6 --out "$PKI/short" >/dev/null
C2=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/short.pem:$PKI/short.key" | grep -o '[0-9]\+' | head -1)
wait_for "the hook signed with an expired certificate is uninstalled" 20 bash -c "! $A hook ls | grep -q '^ *$C2 '"
has "hook.expired .*hook $C2: certificate" $A audit && pass "the expiry is audited (hook.expired)" || fail "audit: $($A audit | tail -3)"
out=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/short.pem:$PKI/short.key" 2>&1 || true)
grep -q "is not valid now" <<<"$out" && pass "an expired certificate cannot sign new hooks" || fail "expired cert: $out"
# 吊销：CA 签的 CRL 列出签名证书的序列号，控制面分发 CRL，用它签的 Hook 马上卸载（节点上也卸）
$A hook crl "$PKI/ca1" --revoke "$SER1" >/dev/null
$A hook trust set --crl "$PKI/ca1/crl.pem" >/dev/null || fail "trust set --crl"
has "^ *$C1 " $A hook ls && fail "the hook signed with the revoked certificate is still there" || pass "the hook signed with the revoked certificate is uninstalled"
has "hook.revoked .*hook $C1: certificate serial $SER1" $A audit && pass "the revocation by CRL is audited" || fail "audit: $($A audit | tail -3)"
out=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/ci.pem:$PKI/ci.key" 2>&1 || true)
grep -q "is revoked" <<<"$out" && pass "the revoked certificate cannot sign new hooks" || fail "revoked cert: $out"
curl -s -H "Authorization: Bearer $ADMIN" "http://$API/hooktrust/crl" | openssl crl -noout -text 2>/dev/null | grep -qi "serial number: *$SER1" \
  && pass "the control plane distributes the CRL (GET /hooktrust/crl, OpenSSL reads it and lists the serial)" || fail "crl: $(curl -s -H "Authorization: Bearer $ADMIN" "http://$API/hooktrust/crl" | head -3)"
has "^ *- \"?$SER1\"?$" $A hook trust && pass "akctl hook trust lists the revoked serial" || fail "trust: $($A hook trust)"
# CA 的轮换：新旧 CA 并存，两边签的都收；去掉旧 CA 以后旧 CA 签的证书不能再签新的 Hook，装上的照旧
$A hook ca create "$PKI/ca2" --cn "cluster hook CA 2" >/dev/null
$A hook cert issue "$PKI/ca2" "ci signer 2" --out "$PKI/ci2" >/dev/null
$A hook cert issue "$PKI/ca1" "ci signer 3" --out "$PKI/ci3" >/dev/null
cat "$PKI/ca1/ca.pem" "$PKI/ca2/ca.pem" > "$PKI/both.pem"
$A hook trust set --ca "$PKI/both.pem" >/dev/null
C3=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/ci2.pem:$PKI/ci2.key" | grep -o '[0-9]\+' | head -1)
C4=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$PKI/ci3.pem:$PKI/ci3.key" | grep -o '[0-9]\+' | head -1)
[[ -n $C3 && -n $C4 ]] && pass "while rotating, certificates from the old and the new CA both sign" || fail "rotation: $C3 $C4"
$A hook trust set --ca "$PKI/ca2/ca.pem" --crl /dev/null >/dev/null
out=$($A hook add heartbeat "$D/ok2.ak" --owner certy --sign-cert "$PKI/ci3.pem:$PKI/ci3.key" 2>&1 || true)
grep -q "not issued by a trusted CA" <<<"$out" && has "^ *$C4 " $A hook ls \
  && pass "after the old CA is removed its certificates cannot sign new hooks; installed ones stay" || fail "old CA removed: $out"
# OpenSSL 建的 CA 和签名证书（Ed25519）也能用；OpenSSL 也认 akctl 签的证书
if command -v openssl >/dev/null; then
  O=$PKI/openssl; mkdir -p "$O"
  openssl req -x509 -newkey ed25519 -nodes -keyout "$O/ca.key" -out "$O/ca.pem" -subj "/CN=openssl hook CA" -days 30 \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
  openssl req -newkey ed25519 -nodes -keyout "$O/s.key" -out "$O/s.csr" -subj "/CN=openssl signer" 2>/dev/null
  printf 'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=codeSigning\n' > "$O/ext"
  openssl x509 -req -in "$O/s.csr" -CA "$O/ca.pem" -CAkey "$O/ca.key" -CAcreateserial -days 5 -extfile "$O/ext" -out "$O/s.pem" 2>/dev/null
  cat "$PKI/ca2/ca.pem" "$O/ca.pem" > "$PKI/both2.pem"
  $A hook trust set --ca "$PKI/both2.pem" >/dev/null
  $A hook add heartbeat "$D/ok.ak" --owner certy --sign-cert "$O/s.pem:$O/s.key" >/dev/null \
    && pass "an OpenSSL-made CA and Ed25519 signer certificate work" || fail "openssl cert"
  openssl verify -CAfile "$PKI/ca2/ca.pem" "$PKI/ci2.pem" 2>&1 | grep -q ": OK" \
    && pass "OpenSSL verifies a signer certificate made by akctl hook cert issue" || fail "openssl verify: $(openssl verify -CAfile "$PKI/ca2/ca.pem" "$PKI/ci2.pem" 2>&1)"
else
  echo "  SKIP openssl is not installed"
fi
# 复制的密钥表：和 --hook-keys 同样的格式，同名的按复制的那份；按密钥名吊销照旧
S4=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf 'rk hmac-sha256 %s\n' "$S4" > "$D/rkeys"
$A hook trust set --keys "$D/rkeys" >/dev/null
RK=$($A hook add heartbeat "$D/ok.ak" --owner certy --sign "rk:$S4" | grep -o '[0-9]\+' | head -1)
$A hook add heartbeat "$D/ok2.ak" --owner certy --sign "ci:$SECRET" >/dev/null \
  && [[ -n $RK ]] && pass "keys from the replicated trust configuration and from --hook-keys both work" || fail "replicated keys"
printf 'rk hmac-sha256 %s revoked\n' "$S4" > "$D/rkeys"
$A hook trust set --keys "$D/rkeys" >/dev/null
has "^ *$RK " $A hook ls && fail "the hook signed with the revoked replicated key is still there" || pass "revoking a replicated key by name uninstalls its hooks"
$A hook trust set --keys /dev/null --ca /dev/null --crl /dev/null >/dev/null
for id in $($A hook ls | awk '$3 == "certy" {print $1}'); do $A hook rm "$id" >/dev/null; done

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

echo "== approval notifications by Slack (incoming webhook) and email (SMTP with STARTTLS), per policy, with retries"
cat > "$D/notif.yaml" <<EOF
apiVersion: v1
kind: Namespace
metadata: {name: notif}
---
apiVersion: v1
kind: Secret
metadata: {name: smtp-cred, namespace: notif}
stringData: {login: "akd:mail-pass-1"}
---
apiVersion: v1
kind: ConfigMap
metadata: {name: smtp-ca, namespace: notif}
data:
  ca.crt: |
$(sed 's/^/    /' "$D/smtp-tls/ca.crt")
---
apiVersion: v1
kind: ConfigMap
metadata: {name: ak-approval, namespace: notif}
data:
  notifySlack: http://127.0.0.1:$WEB/slack, http://127.0.0.1:$WEB/slack-gone
  notifyEmail: secops@example.com, oncall@example.com
  smtpServer: 127.0.0.1:$SMTP
  smtpCA: smtp-ca/ca.crt
  smtpFrom: akd@cluster.test
  smtpAuthSecret: smtp-cred/login
  notifyRetries: "3"
  notifyBackoffMs: "200"
  notifyEvents: requested, approved
---
apiVersion: v1
kind: Pod
metadata: {name: notified, namespace: notif}
spec:
  caps: [notify]
  program: |
    "page the on-call" notify "paged" emit
  agent: {approval: [notify]}
EOF
$A apply -f "$D/notif.yaml" >/dev/null
wait_for "the request waits" 20 bash -c "$A approval ls | grep -q notif/notified"
NID=$($A approval ls --all | awk '$3=="notif/notified"{print $1}' | head -1)
$A approval approve "$NID" --note "go" >/dev/null
wait_for "the approved call goes ahead" 20 has "^paged$" $A -n notif logs notified
wait_for "Slack got the requested and approved messages (after a 503 and a retry)" 20 bash -c "[[ \$(wc -l < '$D/hooks.jsonl.slack' 2>/dev/null) -ge 2 ]]"
python3 -c 'import json,sys
ms=[json.loads(l) for l in open(sys.argv[1])]
texts=sorted(m["text"] for m in ms)
n=sys.argv[2]
assert texts==["approval #%s approved: notify for pod notif/notified"%n, "approval #%s requested: notify for pod notif/notified"%n], texts
for m in ms:
    assert m["blocks"][0]["type"]=="header" and "*Tool:* notify" in m["blocks"][1]["text"]["text"], m' "$D/hooks.jsonl.slack" "$NID" \
  && pass "the Slack messages use the incoming-webhook format (text and blocks), only the events the policy asks for" || fail "slack: $(cat "$D/hooks.jsonl.slack")"
wait_for "two emails went through the SMTP server" 20 bash -c "[[ \$(wc -l < '$D/mail.jsonl' 2>/dev/null) -ge 2 ]]"
python3 -c 'import json,sys
ms=[json.loads(l) for l in open(sys.argv[1])]
n=sys.argv[2]
assert len(ms)==2, ms
ms.sort(key=lambda m: "X-AK-Event: approval.requested" not in m["data"])
for m,ev in zip(ms,["requested","approved"]):
    assert m["from"]=="akd@cluster.test" and m["to"]==["secops@example.com","oncall@example.com"] and m["auth"]=="akd", m
    assert m["tls"] and m["auth_tls"], ("AUTH and the message go inside STARTTLS", m)
    assert "Subject: [ak] approval #%s %s: notify for pod notif/notified"%(n,ev) in m["data"], m["data"]
    assert "X-AK-Event: approval.%s"%ev in m["data"] and "Tool: notify" in m["data"], m["data"]' "$D/mail.jsonl" "$NID" \
  && pass "the emails reached both recipients over STARTTLS (AUTH PLAIN inside TLS), the right subject and headers" || fail "mail: $(cat "$D/mail.jsonl")"
del=$(curl -s -H "Authorization: Bearer $ADMIN" "http://$API/approvals/notifications?approval=$NID")
python3 -c 'import json,sys
d=json.loads(sys.argv[1])
by=lambda ch,ev: [x for x in d if x["channel"]==ch and x["event"]=="approval."+ev]
s=[x for x in by("slack","requested") if x["ok"]]
assert s and s[0]["attempts"]==2 and s[0]["target"]=="slack:127.0.0.1", d
gone=[x for x in by("slack","requested") if not x["ok"]]
assert gone and gone[0]["attempts"]==1 and "404" in gone[0]["error"], d
e=by("email","requested")
assert e and e[0]["ok"] and e[0]["attempts"]==2, d
assert not [x for x in d if x["event"]=="approval.vote"], d' "$del" \
  && pass "deliveries are recorded: a 503 / an SMTP 421 were retried, a 404 was not, votes were filtered out" || fail "deliveries: $del"

echo "== approval emails over SMTPS (implicit TLS); a server certificate from another CA is refused"
cat > "$D/notif2.yaml" <<EOF
apiVersion: v1
kind: Namespace
metadata: {name: notif2}
---
apiVersion: v1
kind: Secret
metadata: {name: smtp-cred, namespace: notif2}
stringData: {login: "akd2:mail-pass-2"}
---
apiVersion: v1
kind: ConfigMap
metadata: {name: smtp-ca, namespace: notif2}
data:
  ca.crt: |
$(sed 's/^/    /' "$D/smtp-tls/ca.crt")
  rogue.crt: |
$(sed 's/^/    /' "$D/rogue-tls/ca.crt")
---
apiVersion: v1
kind: ConfigMap
metadata: {name: ak-approval, namespace: notif2}
data:
  notifyEmail: secops@example.com
  smtpServer: smtps://127.0.0.1:$SMTPS
  smtpServerName: localhost
  smtpCA: smtp-ca/ca.crt
  smtpFrom: akd@cluster.test
  smtpAuthSecret: smtp-cred/login
  notifyEvents: requested
---
apiVersion: v1
kind: Pod
metadata: {name: smtps-mail, namespace: notif2}
spec:
  caps: [notify]
  program: |
    "x" notify "sent" emit
  agent: {approval: [notify]}
EOF
$A apply -f "$D/notif2.yaml" >/dev/null
wait_for "the SMTPS request waits" 20 bash -c "$A approval ls | grep -q notif2/smtps-mail"
N2=$($A approval ls --all | awk '$3=="notif2/smtps-mail"{print $1}' | head -1)
wait_for "the email went through the SMTPS server" 20 bash -c "[[ \$(wc -l < '$D/mail-smtps.jsonl' 2>/dev/null) -ge 1 ]]"
python3 -c 'import json,sys
ms=[json.loads(l) for l in open(sys.argv[1])]
assert len(ms)==1 and ms[0]["tls"] and ms[0]["auth_tls"] and ms[0]["auth"]=="akd2", ms
assert "Subject: [ak] approval #%s requested"%sys.argv[2] in ms[0]["data"], ms' "$D/mail-smtps.jsonl" "$N2" \
  && pass "SMTPS: TLS from the first byte, the certificate checked against smtpCA for smtpServerName, AUTH inside TLS" || fail "smtps mail: $(cat "$D/mail-smtps.jsonl")"
$A approval deny "$N2" --note "test" >/dev/null
wait_for "smtps-mail finishes" 20 has "Succeeded|Failed" phase_ns notif2 smtps-mail
# 同一个命名空间换成一个不相干的 CA：证书校验不过，不重试，邮件没发出去
printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: ak-approval, namespace: notif2}\ndata:\n  notifyEmail: secops@example.com\n  smtpServer: 127.0.0.1:%s\n  smtpCA: smtp-ca/rogue.crt\n  smtpFrom: akd@cluster.test\n  smtpAuthSecret: smtp-cred/login\n  notifyEvents: requested\n  notifyRetries: "3"\n  notifyBackoffMs: "100"\n' "$SMTP" | $A apply -f - >/dev/null
sed -e 's/smtps-mail/rogue-mail/' "$D/notif2.yaml" | awk '/^kind: Pod/{p=1} p' | sed '1i apiVersion: v1' > "$D/notif3.yaml"
$A apply -f "$D/notif3.yaml" >/dev/null
wait_for "the request with the wrong CA waits" 20 bash -c "$A approval ls | grep -q notif2/rogue-mail"
N3=$($A approval ls --all | awk '$3=="notif2/rogue-mail"{print $1}' | head -1)
deliv() { curl -s -H "Authorization: Bearer $ADMIN" "http://$API/approvals/notifications?approval=$1"; }
wait_for "the delivery with the wrong CA is recorded" 20 has '"channel":"email"' deliv "$N3"
python3 -c 'import json,sys
d=json.loads(sys.argv[1])
assert len(d)==1 and not d[0]["ok"] and d[0]["attempts"]==1 and "certificate" in d[0]["error"], d' "$(deliv "$N3")" \
  && pass "a server certificate from another CA is refused, not retried, and recorded ($(deliv "$N3" | grep -oE '"error":"[^"]{0,60}'))" || fail "rogue CA: $(deliv "$N3")"
grep -q "approval #$N3 " "$D/mail.jsonl" && fail "the mail must not be sent to a server with an untrusted certificate" || pass "nothing was sent to the server with the untrusted certificate"
$A approval deny "$N3" --note "test" >/dev/null
wait_for "rogue-mail finishes" 20 has "Succeeded|Failed" phase_ns notif2 rogue-mail

echo "== memory.pressure per pod: how close each pod is to its limits.memory"
cat > "$D/memp.ak" <<'EOF'
drop drop event "scope" get "pod" = if
  "pod-pressure " emit event "pod" get emit " " emit event "percent" get . event "reason" get emit
  " limit=" emit event "limit" get .
then
EOF
cat > "$D/memp.yaml" <<'EOF'
apiVersion: v1
kind: Namespace
metadata: {name: memp}
---
apiVersion: v1
kind: Pod
metadata: {name: hog, namespace: memp}
spec:
  resources: {limits: {memory: 1Mi}}
  program: |
    "x" 15 0 do dup cat loop -> s
    [ 28 0 do s i cat loop ] -> big
    12000 sleep big len . "done" emit
---
apiVersion: v1
kind: Pod
metadata: {name: calm, namespace: memp}
spec:
  resources: {limits: {memory: 1Mi}}
  program: |
    "x" 10 0 do dup cat loop -> s
    12000 sleep "done" emit
EOF
$A -n memp hook add memory.pressure "$D/memp.ak" --owner memwatch --sign "ci:$SECRET" >/dev/null
wait_for "the namespaced memory.pressure hook is installed on sim-a" 10 has "memory.pressure +memwatch .*sim-a:ok" $A -n memp hook ls
$A apply -f "$D/memp.yaml" >/dev/null
wait_for "the pod near its limit triggers memory.pressure with its own numbers" 30 has "pod-pressure hog (7[5-9]|8[0-9]|9[0-9]) limit limit=1048576" $A events
mq=$(curl -s -H "Authorization: Bearer $ADMIN" "http://$API/apis/metrics.k8s.io/v1beta1/namespaces/memp/pods/hog" || true)
python3 -c 'import json,sys
m=json.loads(sys.argv[1]); v=m["containers"][0]["usage"]["memory"]
assert v.endswith("Ki") and int(v[:-2])>700, v' "$mq" \
  && pass "PodMetrics shows the memory the node reported for the pod ($(grep -oE '"memory":"[0-9]+Ki"' <<<"$mq"))" || fail "pod metrics: $mq"
wait_for "hog finishes" 30 has "Succeeded" phase_ns memp hog
wait_for "calm (which ran after hog, far from its limit) finishes" 40 has "Succeeded" phase_ns memp calm
has "pod-pressure calm" $A events && fail "a pod far from its limit must not trigger memory.pressure" || pass "the pod far from its limit does not trigger it"
for id in $($A -n memp hook ls | awk '$3 == "memwatch" {print $1}'); do $A -n memp hook rm "$id" >/dev/null; done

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
# 预支：剩得多时一次批好几次，节点在本地扣；跑完把没用完的还回来，账本上正好是用了的次数
printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: ak-tools, namespace: ops}\ndata:\n  budgets: namespace/hourly/notify=3, pod/total/kv!=1, namespace/daily/kv@=400\n' | $A apply -f - >/dev/null
cat > "$D/q3.yaml" <<'YAML'
apiVersion: v1
kind: Pod
metadata: {name: q3, namespace: ops}
spec:
  caps: [kv]
  program: |
    21 0 do "k" kv@ drop loop "reads done" emit
YAML
$A apply -f "$D/q3.yaml" >/dev/null
wait_for "q3 finishes" 30 has "Succeeded" phase_ns ops q3
has "namespace +daily +kv@ +400 +21 +379" $A -n ops toolquotas \
  && pass "21 quota-checked calls in 2 grants: the unused part of the second one went back (used = 21)" || fail "grants: $($A -n ops toolquotas)"
grep -q "quota grants: 2 request(s) for 21 call(s)" "$D/sim-a.log" "$D/sim-b.log" 2>/dev/null \
  && pass "the node asked the control plane twice for 21 calls" || fail "node log: $(grep 'quota grants' "$D"/sim-*.log)"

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

echo "== hook kv: persisted on the control plane, cluster/ keys shared between nodes"
start_node sim-a
wait_for "sim-a is back" 15 has "sim-a +Ready" $A nodes
cat > "$D/hkv.ak" <<'AK'
drop "beats" kv@ dup len 0 = if drop "0" then num 1 + dup "beats" swap kv!
"cluster/from-" node cat "1" kv!
"hkv " emit node emit " beats=" emit . "cluster=" emit "cluster/" kvs len .
AK
$A hook add heartbeat "$D/hkv.ak" --owner hkv --caps kv --sign "ci:$SECRET" >/dev/null
wait_for "each node sees the other's cluster/ key" 30 bash -c "$A events | grep -q 'hkv sim-a beats=[0-9]* cluster=2' && $A events | grep -q 'hkv sim-b beats=[0-9]* cluster=2'"
wait_for "sim-b counted three heartbeats, stored on the control plane" 30 has "^beats	([3-9]|[1-9][0-9])$" $A hook kv sim-b
has "cluster/from-sim-a	1" $A hook kv '*' && pass "akctl hook kv '*' shows the shared keys" || fail "shared: $($A hook kv '*')"
N=$($A hook kv sim-b | awk -F'\t' '$1 == "beats" {print $2}')
kill "$PID_sim_b"; wait "$PID_sim_b" 2>/dev/null || true
start_node sim-b
wait_for "sim-b restarts" 15 has "sim-b +Ready" $A nodes
wait_for "the restarted sim-b counts on from $N (its hook kv came back from the control plane)" 20 has "hkv sim-b beats=$((N + 1)) " $A events
[[ $($A events | grep -c "hkv sim-b beats=1 ") == 1 ]] && pass "the count did not start again from 1" || fail "restarted from 1: $($A events | grep 'hkv sim-b' | tail -5)"

# pad（256 KiB）加上结果，第一次调用以后的检查点太大、不存：重新调度以后从头跑，重放到做过的 POST
echo "== a side-effecting call's big result is cached in chunks and not repeated after a reschedule"
cat > "$D/big.yaml" <<YAML
apiVersion: v1
kind: Pod
metadata: {name: big-job}
spec:
  caps: [http]
  program: |
    "x" 18 0 do dup cat loop -> pad
    "POST" "http://127.0.0.1:$WEB/big" "" http -> b
    "big " emit b len . cr
    "GET" "http://127.0.0.1:$WEB/slow" "" http drop
    "done on " emit node emit
  agent: {checkpoint: true, maxString: 1048576}
YAML
SLOW0=$(curl -s "http://127.0.0.1:$WEB/slow-started")
$A apply -f "$D/big.yaml" >/dev/null
wait_for "big-job posted once and is inside the slow GET" 30 has "^$((SLOW0 + 1))$" curl -s "http://127.0.0.1:$WEB/slow-started"
BN=$($A get pod big-job -o json | grep -oE '"nodeName":"sim-[ab]"' | head -1 | cut -d'"' -f4)
[[ -n $BN ]] || fail "big-job's node"
eval "kill \$PID_${BN//-/_}"
echo "  killed $BN"
wait_for "big-job is rescheduled and finishes" 60 has "Succeeded" phase big-job
out=$($A logs big-job)
grep -q "^big 184320 $" <<<"$out" && grep -q "^done on sim-" <<<"$out" && ! grep -q "done on $BN" <<<"$out" \
  && pass "the rerun on the other node got the 180 KiB result from the control plane" || fail "big-job: $out"
has '"/big": 1' curl -s "http://127.0.0.1:$WEB/stats" && pass "the POST was not repeated" || fail "POST /big: $(curl -s "http://127.0.0.1:$WEB/stats")"
grep -q "call #1 (http) already done before the restart" "$D"/sim-*.log && pass "the node used the cached result (call #1 already done)" || fail "node logs"
start_node "$BN"
wait_for "$BN is back" 15 has "$BN +Ready" $A nodes

echo "== the control plane restarts: memory, approvals, audit and hook kv are persisted"
kill "$AKD"; wait "$AKD" 2>/dev/null || true
start_akd
has "pod/default/mem-writer" $A memory ls && pass "memory survives a control-plane restart" || fail "memory after restart: $($A memory ls)"
has "approval.approved" $A audit && pass "audit records survive a restart" || fail "audit after restart"
has "approved" $A approval ls --all && pass "approvals survive a restart" || fail "approvals after restart"
del=$(curl -s -H "Authorization: Bearer $ADMIN" "http://$API/approvals/notifications?approval=$NID")
python3 -c 'import json,sys
d=json.loads(sys.argv[1])
assert [x for x in d if x["channel"]=="email" and x["ok"]] and [x for x in d if x["channel"]=="slack"], d' "$del" \
  && pass "the notification delivery log survives a restart" || fail "deliveries after restart: $del"
has "^beats	[0-9]+$" $A hook kv sim-b && pass "the hook kv survives a restart" || fail "hook kv after restart: $($A hook kv)"
# 节点没重启、手里有表：重新注册时交上来的为准，接着数
B1=$($A hook kv sim-b | awk -F'\t' '$1 == "beats" {print $2}')
beats_after() { $A events | grep -oE "hkv sim-b beats=[0-9]+" | cut -d= -f2 | awk -v b="$1" '$1 > b {f=1} END {exit !f}'; }
wait_for "sim-b keeps counting after akd's restart (past $B1, not from 1)" 20 beats_after "$B1"
$A events | grep -q "hkv sim-b beats=1 " && fail "sim-b's count started again after akd's restart" || pass "the node's own table won over the control plane's copy"
$A delete pod mem-writer >/dev/null
has "pod/default/mem-writer" $A memory ls && fail "a deleted pod's memory must go" || pass "deleting a pod deletes its own memory scope"

echo "all agent runtime checks passed"
