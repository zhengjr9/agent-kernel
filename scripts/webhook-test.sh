#!/usr/bin/env bash
# 准入 webhook 测试：官方 kubectl + akd（HTTPS）+ 一个模拟节点 + scripts/fake-webhook.py（HTTPS，测试用的 CA）。
# 修改型（JSONPatch、警告、reinvocationPolicy、子资源）、校验型（拒绝的消息、DELETE、先修改后校验）、
# rules / namespaceSelector / objectSelector / matchConditions、failurePolicy Ignore 和 Fail、超时、caBundle 校验、
# clientConfig.service（ExternalName）、dry run 和 sideEffects、自定义资源和它的 status 子资源、内置的准入照常工作。
# 没有 kubectl 时跳过。端口在 13800–13849。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
API=127.0.0.1:13801
GW=127.0.0.1:13802
WH=13810
DEAD=13811
D=target/webhook-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 $D/akd.log || true
  echo "--- webhook log"; tail -10 $D/wh.log || true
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
has() { local pat=$1 out; shift; out=$("$@" 2>&1) || true; grep -qE -- "$pat" <<<"$out"; }
# webhook 日志里符合条件的请求数：calls 路径 [jq 风格的 python 条件]
calls() {
  python3 - "$D/wh.log" "$1" "${2:-True}" <<'PY'
import json, sys
log, path, cond = sys.argv[1:]
n = 0
for line in open(log):
    r = json.loads(line)
    if r["path"] == path and eval(cond, {}, r):
        n += 1
print(n)
PY
}

cargo build --release -q
rm -rf $D
mkdir -p $D
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" > $D/tokens.csv
scripts/gen-cert.sh $D/tls 127.0.0.1 >/dev/null
# webhook 服务器的证书：IP（clientConfig.url）和 <服务>.<命名空间>.svc（clientConfig.service）
scripts/gen-cert.sh $D/wh 127.0.0.1 wh.webhook-test.svc >/dev/null
# 另一个 CA（caBundle 不对时握手失败）
scripts/gen-cert.sh $D/rogue 127.0.0.1 >/dev/null
CA=$(base64 -w0 $D/wh/ca.crt)
ROGUE=$(base64 -w0 $D/rogue/ca.crt)
: > $D/wh.log
python3 scripts/fake-webhook.py $WH --cert $D/wh/server.crt --key $D/wh/server.key --log $D/wh.log >/dev/null 2>&1 &
PIDS+=($!)
./target/release/akd --api 127.0.0.1:13800 --nodes $GW --token-file $D/tokens.csv \
  --https $API --tls-cert $D/tls/server.crt --tls-key $D/tls/server.key 2>$D/akd.log &
PIDS+=($!)
sleep 0.5
./target/release/ak-node-sim --name sim-a --server $GW 2>/dev/null &
PIDS+=($!)
export KUBECONFIG=$ROOT/$D/kubeconfig
cat > "$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters:
- name: ak
  cluster: {server: "https://$API", certificate-authority: "$ROOT/$D/tls/ca.crt"}
users:
- name: alice
  user: {token: "$TOKEN"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
wait_for "akd is up and sim-a is Ready" 20 has " Ready" kubectl get nodes

# 一个 webhook 配置：hook 种类 配置名 webhook名 路径 规则(JSON) [额外的 YAML 行 ...]
hook() {
  local kind=$1 cfg=$2 name=$3 path=$4 rules=$5; shift 5
  {
    printf 'apiVersion: admissionregistration.k8s.io/v1\nkind: %s\nmetadata: {name: %s}\nwebhooks:\n' "$kind" "$cfg"
    printf -- '- name: %s\n  clientConfig: {url: "https://127.0.0.1:%s%s", caBundle: "%s"}\n' "$name" "${PORT:-$WH}" "$path" "${BUNDLE:-$CA}"
    printf '  rules: %s\n  sideEffects: %s\n  admissionReviewVersions: ["v1"]\n' "$rules" "${SIDE:-None}"
    for l in "$@"; do printf '  %s\n' "$l"; done
  } > $D/$cfg.yaml
  kubectl apply -f $D/$cfg.yaml 2>&1
}
CM='[{operations: ["CREATE","UPDATE","DELETE"], apiGroups: [""], apiVersions: ["v1"], resources: ["configmaps"]}]'

echo "== discovery and configuration"
has "mutatingwebhookconfigurations +admissionregistration.k8s.io/v1 +false +MutatingWebhookConfiguration" kubectl api-resources \
  && has "validatingwebhookconfigurations +admissionregistration.k8s.io/v1 +false +ValidatingWebhookConfiguration" kubectl api-resources \
  && pass "kubectl api-resources lists the webhook configurations" || fail "api-resources: $(kubectl api-resources 2>&1 | grep -i admission)"
out=$(SIDE=Bad hook ValidatingWebhookConfiguration broken short.name /validate "$CM" "timeoutSeconds: 31" || true)
grep -q "sideEffects: Unsupported value" <<<"$out" && grep -q "timeoutSeconds: Invalid value: 31" <<<"$out" && grep -q "should be a domain with at least three segments" <<<"$out" \
  && pass "invalid configurations are rejected with field errors" || fail "validation: $out"
out=$(kubectl create -f - -o yaml 2>&1 <<EOF
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingWebhookConfiguration
metadata: {name: defaults}
webhooks:
- name: defaults.fake.example.com
  clientConfig: {url: "https://127.0.0.1:$DEAD/x"}
  rules: [{operations: ["CREATE"], apiGroups: ["none.example.com"], apiVersions: ["v1"], resources: ["nothing"]}]
  sideEffects: None
  admissionReviewVersions: ["v1"]
EOF
) || true
grep -q "failurePolicy: Fail" <<<"$out" && grep -q "matchPolicy: Equivalent" <<<"$out" && grep -q "timeoutSeconds: 10" <<<"$out" && grep -q "scope: '\*'" <<<"$out" \
  && pass "defaults are filled in (failurePolicy, matchPolicy, timeoutSeconds, scope)" || fail "defaults: $out"
kubectl delete validatingwebhookconfiguration defaults >/dev/null

echo "== mutating and validating webhooks"
kubectl create namespace hooked >/dev/null
kubectl label namespace hooked webhook=on >/dev/null
kubectl create namespace plain >/dev/null
hook MutatingWebhookConfiguration a-mutate mutate.fake.example.com /mutate "$CM" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" \
  "objectSelector: {matchExpressions: [{key: skip-webhook, operator: DoesNotExist}]}" \
  "reinvocationPolicy: IfNeeded" >/dev/null || fail "apply mutating config"
hook ValidatingWebhookConfiguration a-validate validate.fake.example.com /validate "$CM" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply validating config"
hook ValidatingWebhookConfiguration b-require require.fake.example.com /require \
  '[{operations: ["CREATE"], apiGroups: [""], apiVersions: ["v1"], resources: ["configmaps"]}]' \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" \
  "objectSelector: {matchExpressions: [{key: skip-webhook, operator: DoesNotExist}]}" >/dev/null || fail "apply require config"
has "a-mutate +[0-9]+ +[0-9]+s" kubectl get mutatingwebhookconfigurations && pass "kubectl get mutatingwebhookconfigurations" || fail "get mwc"
out=$(kubectl -n hooked create configmap one --from-literal=a=1 2>&1) || fail "create one: $out"
grep -q "Warning: fake webhook mutated one" <<<"$out" && grep -q "Warning: validated by fake webhook" <<<"$out" \
  && pass "kubectl prints the webhooks' warnings" || fail "warnings: $out"
has '^mutated yes$' kubectl -n hooked get cm one -o jsonpath='{.metadata.labels.webhook} {.metadata.annotations.fake-webhook/seen}' \
  && pass "the mutating webhook's JSONPatch is stored" || fail "mutation: $(kubectl -n hooked get cm one -o yaml 2>&1)"
[[ $(calls /require 'name == "one" and labels.get("webhook") == "mutated"') == 1 ]] \
  && pass "validating webhooks see the mutated object (mutating runs first)" || fail "order: $(tail -5 $D/wh.log)"
[[ $(calls /mutate 'name == "one" and query == "timeout=10s" and user == "alice"') -ge 1 ]] \
  && pass "AdmissionReview carries the user and ?timeout=10s" || fail "request: $(tail -5 $D/wh.log)"
out=$(kubectl -n hooked create configmap bad-name 2>&1) && fail "bad-name was created"
grep -q 'admission webhook "validate.fake.example.com" denied the request: names starting with bad are not allowed (bad-name)' <<<"$out" \
  && grep -q "Warning: denied by fake webhook" <<<"$out" \
  && pass "a denial reaches kubectl with the webhook's message and warnings" || fail "denial: $out"
has "NotFound" kubectl -n hooked get cm bad-name && pass "the denied object is not stored" || fail "bad-name stored"
kubectl -n plain create configmap bad-plain >/dev/null 2>&1 && has '^$' kubectl -n plain get cm bad-plain -o jsonpath='{.metadata.labels.webhook}' \
  && pass "namespaceSelector: a namespace without the label is not sent to the webhooks" || fail "namespaceSelector"
kubectl -n hooked create configmap skipped >/dev/null 2>&1 || true
out=$(kubectl -n hooked apply -f - 2>&1 <<EOF
apiVersion: v1
kind: ConfigMap
metadata: {name: skipped2, labels: {skip-webhook: "1"}}
EOF
) || fail "skipped2: $out"
has '^1$' kubectl -n hooked get cm skipped2 -o jsonpath='{.metadata.labels.skip-webhook}{.metadata.labels.webhook}' \
  && [[ $(calls /mutate 'name == "skipped2"') == 0 ]] && [[ $(calls /validate 'name == "skipped2"') == 1 ]] \
  && pass "objectSelector: a labelled object skips only the webhooks that select on it" || fail "objectSelector: $(tail -3 $D/wh.log)"
kubectl -n hooked label cm one tier=x >/dev/null 2>&1 && [[ $(calls /mutate 'name == "one" and operation == "UPDATE" and oldLabels.get("webhook") == "mutated"') -ge 1 ]] \
  && pass "UPDATE (kubectl label) goes through the webhooks with oldObject" || fail "update: $(tail -3 $D/wh.log)"
kubectl -n hooked label cm one protected=yes >/dev/null 2>&1
out=$(kubectl -n hooked delete cm one 2>&1) && fail "protected cm deleted"
grep -q 'denied the request: object one is protected' <<<"$out" && has "one" kubectl -n hooked get cm one \
  && pass "a DELETE can be denied (oldObject is sent)" || fail "delete: $out"
kubectl -n hooked label cm one protected- >/dev/null 2>&1
has 'deleted' kubectl -n hooked delete cm one && pass "the DELETE goes through once the label is gone" || fail "delete after unlabel"

echo "== reinvocation, matchConditions, built-in admission"
hook MutatingWebhookConfiguration b-bump bump.fake.example.com /bump "$CM" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply bump"
kubectl -n hooked create configmap twice >/dev/null 2>&1 || fail "create twice"
[[ $(calls /mutate 'name == "twice"') == 2 ]] && has '^yes$' kubectl -n hooked get cm twice -o jsonpath='{.metadata.annotations.fake-webhook/bump}' \
  && pass "reinvocationPolicy IfNeeded calls a webhook again after a later one changed the object" || fail "reinvoke: $(grep twice $D/wh.log)"
kubectl delete mutatingwebhookconfiguration b-bump >/dev/null
hook ValidatingWebhookConfiguration c-cond cond.fake.example.com /validate "$CM" \
  "matchConditions: [{name: only-cond, expression: 'object.metadata.name.startsWith(\"cond\")'}]" >/dev/null || fail "apply matchConditions"
kubectl -n plain create configmap cond-1 >/dev/null 2>&1; kubectl -n plain create configmap other-1 >/dev/null 2>&1
[[ $(calls /validate 'name == "cond-1" and namespace == "plain"') == 1 && $(calls /validate 'name == "other-1"') == 0 ]] \
  && pass "matchConditions (CEL) choose which requests are sent" || fail "matchConditions: $(tail -3 $D/wh.log)"
kubectl delete validatingwebhookconfiguration c-cond >/dev/null
have=$(kubectl -n hooked get cm --no-headers 2>/dev/null | wc -l)
kubectl -n hooked create quota cms --hard=configmaps=$((have + 2)) >/dev/null
for i in 1 2; do kubectl -n hooked create configmap q$i >/dev/null 2>&1 || fail "q$i under quota"; done
out=$(kubectl -n hooked create configmap q3 2>&1) && fail "quota did not apply: $out"
grep -q "exceeded quota" <<<"$out" && pass "built-in admission (ResourceQuota) still runs with webhooks configured" || fail "quota: $out"
kubectl -n hooked delete quota cms >/dev/null

echo "== failurePolicy, timeouts, caBundle"
PORT=$DEAD hook ValidatingWebhookConfiguration d-down down.fake.example.com /validate "$CM" "failurePolicy: Ignore" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply down"
has "configmap/ign created" kubectl -n hooked create configmap ign && pass "failurePolicy Ignore: an unreachable webhook is skipped" || fail "Ignore"
PORT=$DEAD hook ValidatingWebhookConfiguration d-down down.fake.example.com /validate "$CM" "failurePolicy: Fail" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply down Fail"
out=$(kubectl -n hooked create configmap fail-1 2>&1) && fail "Fail let it through"
grep -q 'failed calling webhook "down.fake.example.com": failed to call webhook: Post "https://127.0.0.1:13811/validate?timeout=10s"' <<<"$out" \
  && grep -qi "connection refused" <<<"$out" && pass "failurePolicy Fail: an unreachable webhook rejects the request" || fail "Fail: $out"
kubectl delete validatingwebhookconfiguration d-down >/dev/null
hook ValidatingWebhookConfiguration e-slow slow.fake.example.com /slow "$CM" "timeoutSeconds: 1" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply slow"
t0=$(date +%s%N)
out=$(kubectl -n hooked create configmap slow-1 2>&1) && fail "slow webhook did not time out"
ms=$(( ($(date +%s%N) - t0) / 1000000 ))
grep -q "context deadline exceeded" <<<"$out" && (( ms < 2900 )) \
  && pass "timeoutSeconds 1: the call is cut off after a second (${ms} ms) and Fail rejects it" || fail "timeout ($ms ms): $out"
hook ValidatingWebhookConfiguration e-slow slow.fake.example.com /slow "$CM" "timeoutSeconds: 1" "failurePolicy: Ignore" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply slow Ignore"
has "created" kubectl -n hooked create configmap slow-2 && pass "a timed-out webhook with failurePolicy Ignore is skipped" || fail "slow Ignore"
kubectl delete validatingwebhookconfiguration e-slow >/dev/null
BUNDLE=$ROGUE hook ValidatingWebhookConfiguration f-rogue rogue.fake.example.com /validate "$CM" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply rogue"
out=$(kubectl -n hooked create configmap rogue-1 2>&1) && fail "a server with the wrong CA was trusted"
grep -qiE "certificate|UnknownIssuer" <<<"$out" && pass "caBundle: a server certificate from another CA is refused" || fail "caBundle: $out"
kubectl delete validatingwebhookconfiguration f-rogue >/dev/null
hook ValidatingWebhookConfiguration g-baduid baduid.fake.example.com /bad-uid "$CM" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply bad-uid"
out=$(kubectl -n hooked create configmap uid-1 2>&1) && fail "a response with the wrong uid was accepted"
grep -q 'expected response.uid=' <<<"$out" && pass "a response with the wrong uid is an error" || fail "uid: $out"
kubectl delete validatingwebhookconfiguration g-baduid >/dev/null

echo "== clientConfig.service"
kubectl create namespace webhook-test >/dev/null
kubectl -n webhook-test create service externalname wh --external-name localhost >/dev/null
cat > $D/svc.yaml <<EOF
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingWebhookConfiguration
metadata: {name: h-service}
webhooks:
- name: service.fake.example.com
  clientConfig:
    service: {namespace: webhook-test, name: wh, path: /validate, port: $WH}
    caBundle: "$CA"
  rules: [{operations: ["CREATE"], apiGroups: [""], apiVersions: ["v1"], resources: ["secrets"]}]
  sideEffects: None
  admissionReviewVersions: ["v1"]
EOF
kubectl apply -f $D/svc.yaml >/dev/null
out=$(kubectl -n plain create secret generic bad-secret --from-literal=a=b 2>&1) && fail "service webhook not called"
grep -q 'admission webhook "service.fake.example.com" denied the request' <<<"$out" \
  && has "created" kubectl -n plain create secret generic fine --from-literal=a=b \
  && pass "clientConfig.service reaches the server through the Service (certificate for wh.webhook-test.svc)" || fail "service: $out"
kubectl delete validatingwebhookconfiguration h-service >/dev/null

echo "== dry run and sideEffects"
n0=$(calls /mutate 'name == "dry-1"')
out=$(kubectl -n hooked create configmap dry-1 --dry-run=server -o jsonpath='{.metadata.labels.webhook}' 2>&1) || fail "dry run: $out"
grep -q "mutated" <<<"$out" && [[ $(calls /mutate 'name == "dry-1" and dryRun') -gt $n0 ]] && has NotFound kubectl -n hooked get cm dry-1 \
  && pass "dry run: sideEffects None webhooks run with dryRun true and nothing is stored" || fail "dry run: $out"
out=$(SIDE=Some hook ValidatingWebhookConfiguration i-effects effects.fake.example.com /validate "$CM" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}") || fail "apply sideEffects Some: $out"
grep -q "Warning: .*sideEffects" <<<"$out" && pass "sideEffects Some is accepted with a warning (v1beta1 compatibility)" || fail "Some: $out"
out=$(kubectl -n hooked create configmap dry-2 --dry-run=server 2>&1) && fail "dry run with side effects was allowed"
grep -q 'admission webhook "effects.fake.example.com" does not support dry run' <<<"$out" \
  && pass "a dry-run request is rejected when a matching webhook has side effects" || fail "dry run Some: $out"
has "created" kubectl -n hooked create configmap wet-2 && pass "the same webhook is called for a normal request" || fail "wet-2"
SIDE=NoneOnDryRun hook ValidatingWebhookConfiguration i-effects effects.fake.example.com /validate "$CM" \
  "namespaceSelector: {matchLabels: {webhook: \"on\"}}" >/dev/null || fail "apply NoneOnDryRun"
has "created \(server dry run\)" kubectl -n hooked create configmap dry-3 --dry-run=server && pass "sideEffects NoneOnDryRun allows dry run" || fail "NoneOnDryRun"
kubectl delete validatingwebhookconfiguration i-effects >/dev/null

echo "== pods, subresources and custom resources"
POD='[{operations: ["CREATE"], apiGroups: [""], apiVersions: ["v1"], resources: ["pods"]}]'
hook MutatingWebhookConfiguration j-pods pods.fake.example.com /mutate "$POD" >/dev/null || fail "apply pods"
has "pod/kubectl-hello created" kubectl apply -f examples/kubectl/pod.yaml && pass "a pod goes through a mutating webhook" || fail "pod"
wait_for "the mutated pod runs on the node" 20 has "^Succeeded mutated$" kubectl get pod kubectl-hello -o jsonpath='{.status.phase} {.metadata.labels.webhook}'
POD2='[{operations: ["CREATE","UPDATE"], apiGroups: [""], apiVersions: ["v1"], resources: ["pods"]}]'
hook MutatingWebhookConfiguration j-pods pods.fake.example.com /mutate "$POD2" >/dev/null || fail "apply pods update"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: web}
spec:
  containers: [{name: agent, ports: [{containerPort: 8091}]}]
  program: '"up" emit'
EOF
wait_for "a serving pod created through the webhook runs" 20 has "^Running$" kubectl get pod web -o jsonpath='{.status.phase}'
ok=1; for i in 1 2 3; do kubectl label pod web round=$i --overwrite >/dev/null 2>&1 || ok=0; done
[[ $ok == 1 ]] && has "^3 mutated$" kubectl get pod web -o jsonpath='{.metadata.labels.round} {.metadata.labels.webhook}' \
  && [[ $(calls /mutate 'resource == "pods" and operation == "UPDATE" and name == "web"') -ge 3 ]] \
  && pass "UPDATE of a running pod goes through the webhook (status changes in between are not a conflict)" || fail "pod update: $(kubectl label pod web round=x --overwrite 2>&1)"
kubectl delete pod web >/dev/null
SCALE='[{operations: ["UPDATE"], apiGroups: ["apps"], apiVersions: ["v1"], resources: ["deployments/scale"]}]'
hook MutatingWebhookConfiguration k-scale scale.fake.example.com /scale "$SCALE" >/dev/null || fail "apply scale"
kubectl apply -f examples/kubectl/deployment.yaml >/dev/null
out=$(kubectl scale deployment kubectl-loop --replicas=5 2>&1) || fail "scale: $out"
grep -q "Warning: replicas capped at 2" <<<"$out" && has '^2$' kubectl get deploy kubectl-loop -o jsonpath='{.spec.replicas}' \
  && [[ $(calls /scale 'kind == "Scale" and subResource == "scale" and resource == "deployments"') -ge 1 ]] \
  && pass "deployments/scale: the webhook gets an autoscaling/v1 Scale and can change replicas" || fail "scale: $out $(tail -2 $D/wh.log)"
[[ $(calls /mutate 'resource == "deployments"') == 0 ]] && pass "a deployments/scale rule does not match the deployment itself" || fail "scale rule matched the main resource"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata: {name: widgets.example.com}
spec:
  group: example.com
  scope: Namespaced
  names: {plural: widgets, singular: widget, kind: Widget}
  versions:
  - name: v1
    served: true
    storage: true
    subresources: {status: {}}
    schema:
      openAPIV3Schema:
        type: object
        properties:
          spec: {type: object, properties: {size: {type: integer, maximum: 10}}}
          status: {type: object, properties: {phase: {type: string}}}
EOF
wait_for "the Widget CRD is served" 10 has "widgets" kubectl api-resources --api-group=example.com
WR='[{operations: ["CREATE","UPDATE"], apiGroups: ["example.com"], apiVersions: ["*"], resources: ["widgets"]}]'
hook MutatingWebhookConfiguration l-widgets widgets.fake.example.com /mutate "$WR" >/dev/null || fail "apply widgets"
hook ValidatingWebhookConfiguration l-widgets widgets-v.fake.example.com /validate "$WR" >/dev/null || fail "apply widgets validate"
WS='[{operations: ["UPDATE"], apiGroups: ["example.com"], apiVersions: ["v1"], resources: ["widgets/status"]}]'
hook MutatingWebhookConfiguration m-status widget-status.fake.example.com /status "$WS" >/dev/null || fail "apply widgets/status"
cat > $D/w.yaml <<'EOF'
apiVersion: example.com/v1
kind: Widget
metadata: {name: w1, namespace: plain}
spec: {size: 3}
EOF
has "widget.example.com/w1 created" kubectl apply -f $D/w.yaml && has '^mutated$' kubectl -n plain get widget w1 -o jsonpath='{.metadata.labels.webhook}' \
  && pass "a custom resource is mutated by a webhook" || fail "widget: $(kubectl -n plain get widget w1 -o yaml 2>&1)"
out=$(kubectl -n plain apply -f - 2>&1 <<'EOF'
apiVersion: example.com/v1
kind: Widget
metadata: {name: bad-widget}
spec: {size: 3}
EOF
) && fail "bad-widget created"
grep -q 'denied the request: names starting with bad' <<<"$out" && pass "a custom resource is denied by a validating webhook" || fail "bad widget: $out"
out=$(kubectl -n plain apply -f - 2>&1 <<'EOF'
apiVersion: example.com/v1
kind: Widget
metadata: {name: big}
spec: {size: 30}
EOF
) && fail "schema validation skipped"
grep -q "spec.size" <<<"$out" && pass "the CRD schema still validates objects with webhooks configured" || fail "schema: $out"
kubectl -n plain patch widget w1 --subresource=status --type=merge -p '{"status":{"phase":"Set"}}' >/dev/null 2>&1 || fail "patch status"
has '^Mutated$' kubectl -n plain get widget w1 -o jsonpath='{.status.phase}' && [[ $(calls /status 'subResource == "status" and resource == "widgets"') -ge 1 ]] \
  && pass "widgets/status: a status subresource webhook mutates the status" || fail "status: $(kubectl -n plain get widget w1 -o yaml 2>&1)"
[[ $(calls /mutate 'resource == "widgets" and subResource == "status"') == 0 ]] && pass "a rule for widgets does not match widgets/status" || fail "subresource matching"

echo "== webhook configurations are not themselves sent to webhooks"
ALL='[{operations: ["*"], apiGroups: ["*"], apiVersions: ["*"], resources: ["*/*"]}]'
PORT=$DEAD hook ValidatingWebhookConfiguration z-all all.fake.example.com /validate "$ALL" >/dev/null || fail "apply catch-all"
out=$(kubectl -n plain create configmap blocked 2>&1) && fail "catch-all down webhook did not block"
has "deleted" kubectl delete validatingwebhookconfiguration z-all \
  && pass "a broken catch-all webhook blocks writes but can still be deleted" || fail "delete catch-all"
has "created" kubectl -n plain create configmap unblocked && pass "writes work again after deleting it" || fail "unblocked"
echo "webhook-test: all passed"
