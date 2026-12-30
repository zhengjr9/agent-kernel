#!/usr/bin/env bash
# Kubernetes API 机制测试：官方 kubectl + akd（HTTPS）+ 一个模拟节点 + scripts/fake-ext.py（HTTPS，测试用的 CA）。
# ValidatingAdmissionPolicy（绑定、参数、Deny / Warn / Audit、auditAnnotations、failurePolicy）、
# CRD 的 conversion webhook（存储版本、storedVersions、各版本的 get / list / patch / scale / watch）、
# 内置类型嵌套字段的 fieldValidation（Strict / Warn / Ignore）、CBOR、API Priority and Fairness、聚合的 API 服务器（APIService）。
# 没有 kubectl 时跳过。端口在 15000–15199。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
API=127.0.0.1:15001
GW=127.0.0.1:15002
EXT=15010
D=target/k8s-api-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
N=0
pass() { N=$((N + 1)); printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 $D/akd.log || true
  echo "--- ext log"; tail -10 $D/ext.log || true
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
# 扩展服务器日志里符合条件的请求数：calls [python 条件]
calls() {
  python3 - "$D/ext.log" "${1:-True}" <<'PY'
import json, sys
log, cond = sys.argv[1:]
print(sum(1 for line in open(log) if eval(cond, {}, {"r": json.loads(line)})))
PY
}

cargo build --release -q
rm -rf $D
mkdir -p $D
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
BOB=bob-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n%s,bob,dev\n' "$TOKEN" "$BOB" > $D/tokens.csv
scripts/gen-cert.sh $D/tls 127.0.0.1 >/dev/null
scripts/gen-cert.sh $D/ext 127.0.0.1 ext.k8s-api-test.svc >/dev/null
scripts/gen-cert.sh $D/rogue 127.0.0.1 >/dev/null
CA=$(base64 -w0 $D/ext/ca.crt)
ROGUE=$(base64 -w0 $D/rogue/ca.crt)
cat > $D/audit-policy.yaml <<'Y'
apiVersion: audit.k8s.io/v1
kind: Policy
rules:
- level: Metadata
  resources: [{group: "", resources: [configmaps]}]
- level: None
Y
: > $D/ext.log
python3 scripts/fake-ext.py $EXT --cert $D/ext/server.crt --key $D/ext/server.key --log $D/ext.log >/dev/null 2>&1 &
PIDS+=($!)
start_akd() {
  ./target/release/akd --api 127.0.0.1:15000 --nodes $GW --token-file $D/tokens.csv \
    --audit-policy-file $D/audit-policy.yaml --audit-log-path $D/audit.log --data-dir $D/data \
    --https $API --tls-cert $D/tls/server.crt --tls-key $D/tls/server.key \
    --max-requests-inflight 2 --max-mutating-requests-inflight 1 "$@" 2>>$D/akd.log &
  AKD=$!
  PIDS+=($AKD)
}
start_akd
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
- name: bob
  user: {token: "$BOB"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
- name: bob
  context: {cluster: ak, user: bob, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
wait_for "akd is up and sim-a is Ready" 20 has " Ready" kubectl get nodes

echo "== ValidatingAdmissionPolicy"
has "validatingadmissionpolicies +admissionregistration.k8s.io/v1 +false +ValidatingAdmissionPolicy" kubectl api-resources \
  && has "validatingadmissionpolicybindings +admissionregistration.k8s.io/v1 +false +ValidatingAdmissionPolicyBinding" kubectl api-resources \
  && pass "kubectl api-resources lists the policy kinds" || fail "api-resources: $(kubectl api-resources 2>&1 | grep -i admission)"
kubectl create namespace vap >/dev/null
kubectl label namespace vap policy=on >/dev/null
kubectl -n vap create configmap limits --from-literal=maxKeys=2 >/dev/null
cat > $D/vap.yaml <<'Y'
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicy
metadata: {name: max-keys}
spec:
  failurePolicy: Fail
  paramKind: {apiVersion: v1, kind: ConfigMap}
  matchConstraints:
    resourceRules:
    - {apiGroups: [""], apiVersions: [v1], operations: [CREATE, UPDATE], resources: [configmaps]}
  matchConditions:
  - {name: not-params, expression: "object.metadata.name != 'limits'"}
  variables:
  - {name: count, expression: "has(object.data) ? size(object.data) : 0"}
  - {name: limit, expression: "int(params.data.maxKeys)"}
  validations:
  - expression: "variables.count <= variables.limit"
    messageExpression: "'too many keys: ' + string(variables.count) + ' > ' + string(variables.limit)"
    reason: Forbidden
  - expression: "!object.metadata.name.startsWith('tmp-') || request.userInfo.username != 'bob'"
    message: "bob may not create tmp- configmaps"
  auditAnnotations:
  - {key: keys, valueExpression: "string(variables.count)"}
---
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicyBinding
metadata: {name: max-keys-vap}
spec:
  policyName: max-keys
  validationActions: [Deny, Audit]
  paramRef: {name: limits, parameterNotFoundAction: Deny}
  matchResources:
    namespaceSelector: {matchLabels: {policy: "on"}}
Y
has "validatingadmissionpolicy.admissionregistration.k8s.io/max-keys created" kubectl apply -f $D/vap.yaml \
  && pass "kubectl apply creates the policy and its binding" || fail "apply: $(kubectl apply -f $D/vap.yaml 2>&1)"
has "max-keys-vap +max-keys +limits" kubectl get validatingadmissionpolicybindings \
  && pass "kubectl get shows the binding's policy and paramRef" || fail "get binding: $(kubectl get validatingadmissionpolicybindings 2>&1)"
has "ok created" bash -c "kubectl -n vap create configmap ok --from-literal=a=1 --from-literal=b=2 2>&1 && echo ok created" \
  && pass "an object within the parameter's limit is admitted" || fail "within limit"
out=$(kubectl -n vap create configmap big --from-literal=a=1 --from-literal=b=2 --from-literal=c=3 2>&1 || true)
grep -q "configmaps \"big\" is forbidden: ValidatingAdmissionPolicy 'max-keys' with binding 'max-keys-vap' denied request: too many keys: 3 > 2" <<<"$out" \
  && pass "Deny rejects with the messageExpression and reason Forbidden" || fail "deny: $out"
grep -q 'validation.policy.admission.k8s.io/validation_failure' $D/audit.log && grep -q '"max-keys/keys":"3"' $D/audit.log \
  && pass "Audit and auditAnnotations land in the audit event" || fail "audit: $(grep max-keys $D/audit.log | tail -2)"
kubectl create namespace novap >/dev/null
has "configmap/big created" kubectl -n novap create configmap big --from-literal=a=1 --from-literal=b=2 --from-literal=c=3 \
  && pass "the binding's namespaceSelector leaves other namespaces alone" || fail "novap"
kubectl create rolebinding bob-edit --clusterrole=edit --user=bob -n vap >/dev/null
has "bob may not create tmp- configmaps" kubectl --context bob -n vap create configmap tmp-x --from-literal=a=1 \
  && has "configmap/tmp-y created" kubectl -n vap create configmap tmp-y --from-literal=a=1 \
  && pass "request.userInfo is visible to the policy" || fail "userInfo: $(kubectl --context bob -n vap create configmap tmp-z --from-literal=a=1 2>&1)"
kubectl patch validatingadmissionpolicybinding max-keys-vap --type=merge -p '{"spec":{"validationActions":["Warn"]}}' >/dev/null
out=$(kubectl -n vap create configmap warned --from-literal=a=1 --from-literal=b=2 --from-literal=c=3 2>&1)
grep -q "Warning: Validation failed for ValidatingAdmissionPolicy 'max-keys' with binding 'max-keys-vap': too many keys: 3 > 2" <<<"$out" && grep -q "configmap/warned created" <<<"$out" \
  && pass "Warn admits the object and returns a warning" || fail "warn: $out"
kubectl patch validatingadmissionpolicybinding max-keys-vap --type=merge -p '{"spec":{"validationActions":["Deny"],"paramRef":{"name":"missing"}}}' >/dev/null
has "no params found for policy binding with .Deny. parameterNotFoundAction" kubectl -n vap create configmap p1 --from-literal=a=1 \
  && pass "parameterNotFoundAction Deny rejects when the param is missing" || fail "param missing: $(kubectl -n vap create configmap p1 --from-literal=a=1 2>&1)"
out=$(kubectl apply -f - 2>&1 <<'Y' || true
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicy
metadata: {name: broken}
spec:
  matchConstraints: {resourceRules: [{apiGroups: [""], apiVersions: [v1], operations: [CREATE], resources: [pods]}]}
  validations: [{expression: "object.spec.containers.all(c, "}]
Y
)
grep -q "spec.validations\[0\].expression: Invalid value" <<<"$out" && grep -q "compilation failed" <<<"$out" \
  && pass "a policy whose expression does not compile is rejected" || fail "compile: $out"
kubectl delete validatingadmissionpolicybinding max-keys-vap >/dev/null
has "configmap/p2 created" kubectl -n vap create configmap p2 --from-literal=a=1 --from-literal=b=2 --from-literal=c=3 \
  && pass "deleting the binding stops enforcement" || fail "binding deleted"

echo "== CRD conversion webhook"
crd() {
  local storage1=$1 storage2=$2 bundle=${3:-$CA}
  cat <<Y
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata: {name: crontabs.conv.example.com}
spec:
  group: conv.example.com
  scope: Namespaced
  names: {plural: crontabs, singular: crontab, kind: CronTab, shortNames: [ct]}
  conversion:
    strategy: Webhook
    webhook:
      conversionReviewVersions: [v1]
      clientConfig: {url: "https://127.0.0.1:$EXT/convert", caBundle: "$bundle"}
  versions:
  - name: v1
    served: true
    storage: $storage1
    schema: {openAPIV3Schema: {type: object, properties: {spec: {type: object, properties: {cronSpec: {type: string}, replicas: {type: integer}}}, status: {type: object, properties: {replicas: {type: integer}}}}}}
    subresources: {status: {}, scale: {specReplicasPath: .spec.replicas, statusReplicasPath: .status.replicas}}
    additionalPrinterColumns: [{name: Spec, type: string, jsonPath: .spec.cronSpec}]
  - name: v2
    served: true
    storage: $storage2
    schema: {openAPIV3Schema: {type: object, properties: {spec: {type: object, properties: {schedule: {type: string}, replicas: {type: integer}}}, status: {type: object, properties: {replicas: {type: integer}}}}}}
    subresources: {status: {}, scale: {specReplicasPath: .spec.replicas, statusReplicasPath: .status.replicas}}
    additionalPrinterColumns: [{name: Schedule, type: string, jsonPath: .spec.schedule}]
Y
}
out=$(kubectl apply -f - 2>&1 <<'Y' || true
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata: {name: bad.conv.example.com}
spec:
  group: conv.example.com
  scope: Namespaced
  names: {plural: bad, kind: Bad}
  conversion: {strategy: Webhook}
  versions: [{name: v1, served: true, storage: true, schema: {openAPIV3Schema: {type: object}}}]
Y
)
grep -q "spec.conversion.webhook: Required value: required when strategy is set to Webhook" <<<"$out" \
  && pass "strategy Webhook without a webhook is rejected" || fail "conv validation: $out"
crd true false | kubectl apply -f - >/dev/null
wait_for "the CRD is established" 10 has "crontabs" kubectl api-resources --api-group=conv.example.com
cat <<'Y' | kubectl apply -f - >/dev/null
apiVersion: conv.example.com/v2
kind: CronTab
metadata: {name: nightly}
spec: {schedule: "0 3 * * *", replicas: 1}
Y
has '^0 3 \* \* \*$' kubectl get crontabs.v1.conv.example.com nightly -o jsonpath='{.spec.cronSpec}' \
  && has '^0 3 \* \* \*$' kubectl get crontabs.v2.conv.example.com nightly -o jsonpath='{.spec.schedule}' \
  && pass "an object written as v2 reads back as v1 (cronSpec) and v2 (schedule)" || fail "convert get: $(kubectl get crontabs.v1.conv.example.com nightly -o json 2>&1)"
[[ $(calls 'r["path"].startswith("/convert") and r["desired"] == "conv.example.com/v1"') -ge 1 ]] \
  && pass "the v2 write was converted to the storage version v1 by the webhook" || fail "storage conversion: $(cat $D/ext.log)"
has "nightly +0 3 \* \* \*" kubectl get crontabs.v2.conv.example.com \
  && has "nightly +0 3 \* \* \*" kubectl get crontabs.v1.conv.example.com \
  && pass "kubectl get tables use each version's printer columns on converted objects" || fail "tables: $(kubectl get crontabs.v2.conv.example.com 2>&1)"
kubectl patch crontabs.v2.conv.example.com nightly --type=merge -p '{"spec":{"schedule":"30 4 * * *"}}' >/dev/null
has '^30 4 \* \* \*$' kubectl get crontabs.v1.conv.example.com nightly -o jsonpath='{.spec.cronSpec}' \
  && pass "a merge patch in v2 is applied on the v2 view and stored as v1" || fail "patch v2"
kubectl scale crontabs.v2.conv.example.com nightly --replicas=3 >/dev/null
has '^3$' kubectl get crontabs.v1.conv.example.com nightly -o jsonpath='{.spec.replicas}' \
  && pass "kubectl scale through the v2 scale subresource" || fail "scale: $(kubectl get crontabs.v1.conv.example.com nightly -o json 2>&1)"
kubectl get crontabs.v2.conv.example.com nightly -o json > $D/ct.json
python3 - $D/ct.json <<'PY'
import json, sys
o = json.load(open(sys.argv[1])); o["spec"]["schedule"] = "1 1 * * *"; json.dump(o, open(sys.argv[1], "w"))
PY
has "replaced" kubectl replace -f $D/ct.json && has '^1 1 \* \* \*$' kubectl get crontabs.v1.conv.example.com nightly -o jsonpath='{.spec.cronSpec}' \
  && has "the object has been modified" kubectl replace -f $D/ct.json \
  && pass "kubectl replace in v2 checks the resourceVersion across versions" || fail "replace: $(kubectl replace -f $D/ct.json 2>&1)"
kubectl get crontabs.v2.conv.example.com -w --output-watch-events > $D/watch.txt 2>&1 &
WP=$!
sleep 1
kubectl patch crontabs.v1.conv.example.com nightly --type=merge -p '{"spec":{"cronSpec":"9 9 * * *"}}' >/dev/null
for _ in $(seq 1 25); do grep -q "9 9" $D/watch.txt && break; sleep 0.2; done
kill $WP 2>/dev/null || true
grep -q "MODIFIED *nightly *9 9" $D/watch.txt && pass "a watch on v2 sees the v1 write converted" || fail "watch: $(cat $D/watch.txt)"
# server-side apply in v2：managedFields 记 v2，字段集合是 v2 的样子（webhook 转换的）
ssa_ct() { # 管理者 版本 字段 值 [kubectl 的其他参数]
  local m=$1 v=$2 f=$3 val=$4; shift 4
  printf 'apiVersion: conv.example.com/%s\nkind: CronTab\nmetadata: {name: ssa-ct}\nspec: {%s: "%s"}\n' "$v" "$f" "$val" \
    | kubectl apply --server-side --field-manager="$m" "$@" -f - 2>&1
}
mf() { kubectl get "crontabs.$1.conv.example.com" ssa-ct -o jsonpath='{range .metadata.managedFields[*]}{.manager} {.apiVersion} {.fieldsV1}{"\n"}{end}'; }
has "serverside-applied" ssa_ct sched-v2 v2 schedule "5 5 * * *" \
  && has 'sched-v2 conv.example.com/v2 .*"f:schedule"' mf v1 && ! has 'cronSpec' mf v1 && has '"f:schedule"' mf v2 \
  && pass "server-side apply in v2 records apiVersion v2 and the v2 field names (the same when read as v1)" || fail "ssa v2: $(mf v1 2>&1)"
has 'conflict with "sched-v2": .spec.cronSpec' ssa_ct sched-v1 v1 cronSpec "6 6 * * *" \
  && pass "a v1 apply conflicts with the v2 manager's field across versions" || fail "ssa conflict: $(ssa_ct sched-v1 v1 cronSpec '6 6 * * *')"
has "serverside-applied" ssa_ct sched-v1 v1 cronSpec "6 6 * * *" --force-conflicts \
  && has 'sched-v1 conv.example.com/v1 .*"f:cronSpec"' mf v2 && ! has 'sched-v2' mf v2 \
  && has '^6 6 \* \* \*$' kubectl get crontabs.v2.conv.example.com ssa-ct -o jsonpath='{.spec.schedule}' \
  && pass "--force-conflicts in v1 takes the field from the v2 manager" || fail "ssa force: $(mf v2 2>&1)"
kubectl delete crontabs.v1.conv.example.com ssa-ct >/dev/null
out=$(kubectl apply -f - 2>&1 <<'Y' || true
apiVersion: conv.example.com/v2
kind: CronTab
metadata: {name: broken, labels: {break: "yes"}}
spec: {schedule: "x"}
Y
)
grep -q "conversion webhook for conv.example.com/v1, Kind=CronTab failed: cannot convert broken things" <<<"$out" \
  && pass "a failing conversion is reported as an error" || fail "conv failure: $out"
has '^\["v1"\]$' kubectl get crd crontabs.conv.example.com -o jsonpath='{.status.storedVersions}' \
  && pass "status.storedVersions is the storage version" || fail "storedVersions: $(kubectl get crd crontabs.conv.example.com -o jsonpath='{.status.storedVersions}' 2>&1)"
crd false true | kubectl apply -f - >/dev/null
cat <<'Y' | kubectl apply -f - >/dev/null
apiVersion: conv.example.com/v1
kind: CronTab
metadata: {name: hourly}
spec: {cronSpec: "0 * * * *"}
Y
has 'v1.*v2' kubectl get crd crontabs.conv.example.com -o jsonpath='{.status.storedVersions}' \
  && has "hourly +0 \* \* \* \*" kubectl get crontabs.v1.conv.example.com \
  && has "nightly +9 9 \* \* \*" kubectl get crontabs.v1.conv.example.com \
  && pass "after switching the storage version to v2, storedVersions has both and old objects still read" || fail "storage switch: $(kubectl get crd crontabs.conv.example.com -o jsonpath='{.status}' 2>&1)"
crd false true "$ROGUE" | kubectl apply -f - >/dev/null
has "conversion webhook for conv.example.com/v1, Kind=CronTab failed" kubectl get crontabs.v1.conv.example.com hourly \
  && pass "a caBundle that does not match the server certificate fails the conversion" || fail "rogue CA: $(kubectl get crontabs.v1.conv.example.com hourly 2>&1)"
crd false true | kubectl apply -f - >/dev/null

echo "== aggregated API servers (APIService)"
kubectl create namespace k8s-api-test >/dev/null
kubectl -n k8s-api-test create service externalname ext --external-name 127.0.0.1 >/dev/null
apisvc() {
  local name=$1 group=$2 version=$3 svc=$4 bundle=$5
  cat <<Y
apiVersion: apiregistration.k8s.io/v1
kind: APIService
metadata: {name: $name}
spec:
  group: $group
  version: $version
  groupPriorityMinimum: 1000
  versionPriority: 15
  service: {namespace: k8s-api-test, name: $svc, port: $EXT}
  caBundle: "$bundle"
Y
}
has "apiservices +apiregistration.k8s.io/v1 +false +APIService" kubectl api-resources \
  && pass "kubectl api-resources lists apiservices" || fail "apiservices resource"
has "metadata.name: Invalid value" bash -c "$(declare -f apisvc); EXT=$EXT apisvc v1.wrong.example.com wardle.example.com v1alpha1 ext '$CA' | kubectl apply -f - 2>&1" \
  && pass "an APIService whose name is not <version>.<group> is rejected" || fail "name check"
apisvc v1alpha1.wardle.example.com wardle.example.com v1alpha1 ext "$CA" | kubectl apply -f - >/dev/null
wait_for "the APIService becomes Available" 20 has "v1alpha1.wardle.example.com +k8s-api-test/ext +True" kubectl get apiservices
has '^Passed all checks passed$' kubectl get apiservice v1alpha1.wardle.example.com -o jsonpath='{.status.conditions[0].reason} {.status.conditions[0].message}' \
  && pass "the Available condition says Passed" || fail "condition: $(kubectl get apiservice v1alpha1.wardle.example.com -o jsonpath='{.status}')"
wait_for "kubectl api-resources shows the extension server's flunders (discovery merge)" 15 has "flunders +fl +wardle.example.com/v1alpha1 +true +Flunder" kubectl api-resources
has '"groupVersion": ?"wardle.example.com/v1alpha1"' kubectl get --raw /apis/wardle.example.com/v1alpha1 \
  && has '"name":"wardle.example.com"' kubectl get --raw /apis \
  && pass "/apis lists the group and /apis/<group>/<version> comes from the extension server" || fail "raw discovery"
cat <<'Y' | kubectl apply -f - >/dev/null 2>$D/flunder.err || true
apiVersion: wardle.example.com/v1alpha1
kind: Flunder
metadata: {name: my-flunder}
spec: {reference: other-flunder}
Y
has '^alice$' kubectl get flunders my-flunder -o jsonpath='{.metadata.annotations.wardle\.example\.com/created-by}' \
  && pass "kubectl apply creates a flunder on the extension server with X-Remote-User" || fail "create flunder: $(cat $D/flunder.err) $(kubectl get flunders my-flunder -o json 2>&1)"
has "my-flunder +other-flunder" kubectl get fl \
  && pass "kubectl get uses the extension server's table" || fail "table: $(kubectl get fl 2>&1)"
[[ $(calls 'r["path"].startswith("/apis/wardle.example.com/v1alpha1/namespaces/default/flunders") and r["user"] == "alice" and "system:masters" in r["groups"]') -ge 1 ]] \
  && pass "requests carry X-Remote-User and X-Remote-Group" || fail "front proxy headers: $(tail -3 $D/ext.log)"
has "Forbidden" kubectl --context bob get flunders \
  && [[ $(calls 'r["user"] == "bob"') == 0 ]] \
  && pass "RBAC is checked by akd before proxying" || fail "rbac: $(kubectl --context bob get flunders 2>&1)"
apisvc v1.gone.example.com gone.example.com v1 missing "$CA" | kubectl apply -f - >/dev/null
apisvc v1.rogue.example.com rogue.example.com v1 ext "$ROGUE" | kubectl apply -f - >/dev/null
wait_for "an APIService for a missing Service is ServiceNotFound" 15 has "False ServiceNotFound" kubectl get apiservice v1.gone.example.com -o jsonpath='{.status.conditions[0].status} {.status.conditions[0].reason}'
wait_for "a caBundle that does not match is FailedDiscoveryCheck" 15 has "False FailedDiscoveryCheck .*failing or missing response from https://ext.k8s-api-test.svc:$EXT/apis/rogue.example.com/v1" kubectl get apiservice v1.rogue.example.com -o jsonpath='{.status.conditions[0].status} {.status.conditions[0].reason} {.status.conditions[0].message}'
has "service unavailable|ServiceUnavailable|503" kubectl get --raw /apis/rogue.example.com/v1 \
  && pass "requests to an unavailable APIService get 503" || fail "503: $(kubectl get --raw /apis/rogue.example.com/v1 2>&1)"
kubectl delete apiservice v1.gone.example.com v1.rogue.example.com >/dev/null

echo "== API Priority and Fairness"
has "flowschemas +flowcontrol.apiserver.k8s.io/v1 +false +FlowSchema" kubectl api-resources \
  && has "prioritylevelconfigurations +flowcontrol.apiserver.k8s.io/v1 +false +PriorityLevelConfiguration" kubectl api-resources \
  && pass "kubectl api-resources lists the flow control kinds" || fail "flowcontrol resources"
wait_for "the mandatory exempt and catch-all objects exist" 10 has "catch-all +catch-all +10000 +ByUser" kubectl get flowschemas
has "exempt +exempt +1 " kubectl get flowschemas && has "catch-all +Limited +5" kubectl get prioritylevelconfigurations \
  && pass "kubectl get shows the flow schema and priority level columns" || fail "columns: $(kubectl get flowschemas,prioritylevelconfigurations 2>&1)"
kubectl delete flowschema catch-all >/dev/null
wait_for "a deleted mandatory FlowSchema is recreated" 10 has "catch-all +catch-all" kubectl get flowschemas
cat <<'Y' | kubectl apply -f - >/dev/null
apiVersion: flowcontrol.apiserver.k8s.io/v1
kind: PriorityLevelConfiguration
metadata: {name: tight}
spec:
  type: Limited
  limited:
    nominalConcurrencyShares: 1
    limitResponse: {type: Queue, queuing: {queues: 4, handSize: 2, queueLengthLimit: 1}}
---
apiVersion: flowcontrol.apiserver.k8s.io/v1
kind: FlowSchema
metadata: {name: dev}
spec:
  priorityLevelConfiguration: {name: tight}
  matchingPrecedence: 500
  distinguisherMethod: {type: ByUser}
  rules:
  - subjects: [{kind: Group, group: {name: dev}}]
    resourceRules: [{verbs: ["*"], apiGroups: ["*"], resources: ["*"], clusterScope: true, namespaces: ["*"]}]
    nonResourceRules: [{verbs: ["*"], nonResourceURLs: ["*"]}]
---
apiVersion: flowcontrol.apiserver.k8s.io/v1
kind: FlowSchema
metadata: {name: lost}
spec:
  priorityLevelConfiguration: {name: nowhere}
  matchingPrecedence: 600
  rules: [{subjects: [{kind: User, user: {name: nobody}}], nonResourceRules: [{verbs: ["*"], nonResourceURLs: ["*"]}]}]
Y
has "tight +Limited +1 +4 +2 +1" kubectl get prioritylevelconfigurations \
  && pass "a Queue priority level is created" || fail "pl: $(kubectl get prioritylevelconfigurations 2>&1)"
wait_for "a FlowSchema whose priority level does not exist is Dangling" 10 has "lost +nowhere +600 .*True" kubectl get flowschemas
has "handSize: Invalid value: 9" bash -c "kubectl patch prioritylevelconfiguration tight --type=merge -p '{\"spec\":{\"limited\":{\"limitResponse\":{\"queuing\":{\"handSize\":9}}}}}' 2>&1" \
  && pass "handSize larger than queues is rejected" || fail "handSize validation"
kubectl create role flunder-reader --verb=get,list --resource=flunders.wardle.example.com >/dev/null
kubectl create rolebinding bob-flunders --role=flunder-reader --user=bob >/dev/null
BURL=https://$API/apis/wardle.example.com/v1alpha1/namespaces/default/flunders
bcurl() { curl -s --cacert $D/tls/ca.crt -H "Authorization: Bearer $BOB" "$@"; }
FSUID=$(kubectl get flowschema dev -o jsonpath='{.metadata.uid}')
PLUID=$(kubectl get prioritylevelconfiguration tight -o jsonpath='{.metadata.uid}')
hdr=$(bcurl -D - -o /dev/null $BURL/my-flunder)
grep -qi "^X-Kubernetes-PF-FlowSchema-UID: $FSUID" <<<"$hdr" && grep -qi "^X-Kubernetes-PF-PriorityLevel-UID: $PLUID" <<<"$hdr" \
  && pass "responses carry the X-Kubernetes-PF-* headers of bob's flow schema and priority level" || fail "pf headers: $hdr"
has "X-Kubernetes-PF-FlowSchema-UID: $(kubectl get flowschema exempt -o jsonpath='{.metadata.uid}')" curl -s -D - -o /dev/null --cacert $D/tls/ca.crt -H "Authorization: Bearer $TOKEN" https://$API/api/v1/namespaces \
  && pass "system:masters is classified as exempt" || fail "exempt header"
CP=()
for i in 1 2 3 4; do
  ( t0=$(date +%s.%N); c=$(bcurl -o /dev/null -w '%{http_code}' $BURL/slow$i); echo "$i $c $(python3 -c "print(round($(date +%s.%N)-$t0,1))")" >> $D/apf.txt ) &
  CP+=($!)
  sleep 0.4
done
wait "${CP[@]}"
sort $D/apf.txt > $D/apf.sorted
r() { awk -v i=$1 '$1==i {print $2" "$3}' $D/apf.sorted; }
read c1 t1 <<<"$(r 1)"; read c2 t2 <<<"$(r 2)"; read c3 t3 <<<"$(r 3)"; read c4 t4 <<<"$(r 4)"
[[ $c1 == 200 && $c2 == 200 && $c3 == 200 ]] && python3 -c "import sys; sys.exit(0 if $t2 > 4.5 and $t3 > 7 else 1)" \
  && pass "with one seat, the 2nd and 3rd requests wait in two queues of bob's hand and run one after another" || fail "queuing: $(cat $D/apf.sorted)"
[[ $c4 == 429 ]] && python3 -c "import sys; sys.exit(0 if $t4 < 1.5 else 1)" \
  && pass "the 4th request finds both queues of its hand full and gets 429 at once" || fail "reject: $(cat $D/apf.sorted)"
has "^tight +, 0, true, false, 0, 0, [0-9]+, [1-9]" kubectl get --raw /debug/api_priority_and_fairness/dump_priority_levels \
  && pass "dump_priority_levels counts the rejected request" || fail "dump: $(kubectl get --raw /debug/api_priority_and_fairness/dump_priority_levels 2>&1)"
kubectl patch prioritylevelconfiguration tight --type=merge -p '{"spec":{"limited":{"limitResponse":{"type":"Reject","queuing":null}}}}' >/dev/null
bcurl -o /dev/null $BURL/slowy &
SP=$!
sleep 0.5
out=$(bcurl -D - $BURL/my-flunder)
wait $SP
grep -q "429" <<<"$out" && grep -qi "^Retry-After: 1" <<<"$out" && grep -q '"reason":"TooManyRequests"' <<<"$out" \
  && pass "limitResponse Reject answers 429 with Retry-After while the seat is taken" || fail "reject type: $out"
kubectl delete flowschema dev lost >/dev/null

echo "== fieldValidation on nested fields of built-in kinds"
svc() {
  cat <<'Y'
apiVersion: v1
kind: Service
metadata: {name: typo-svc}
spec:
  selector: {app: x}
  ports: [{port: 80, targetport: 8080}]
  sessionAffinityConfig: {clientIP: {timeoutSecond: 10}}
Y
}
out=$(svc | kubectl apply -f - 2>&1 || true)
grep -q 'strict decoding error: .*unknown field "spec.ports\[0\].targetport"' <<<"$out" && grep -q 'unknown field "spec.sessionAffinityConfig.clientIP.timeoutSecond"' <<<"$out" \
  && pass "Strict rejects unknown nested Service fields and lists all of them" || fail "strict svc: $out"
out=$(svc | kubectl apply --validate=warn -f - 2>&1)
grep -q 'Warning: unknown field "spec.ports\[0\].targetport"' <<<"$out" && grep -q "service/typo-svc created" <<<"$out" \
  && pass "Warn creates the object and warns about each unknown field" || fail "warn svc: $out"
out=$(svc | kubectl apply --validate=false -f - 2>&1)
! grep -q "unknown field" <<<"$out" && pass "Ignore does not check" || fail "ignore: $out"
out=$(kubectl apply -f - 2>&1 <<'Y' || true
apiVersion: v1
kind: Pod
metadata: {name: typo-pod}
spec:
  containers:
  - name: agent
    livenessProbe: {httpGet: {path: /, port: 80, schem: HTTP}}
    env: [{name: X, valueFrom: {secretKeyRef: {nam: s, key: k}}}]
  program: '"x" emit'
Y
)
grep -q 'unknown field "spec.containers\[0\].livenessProbe.httpGet.schem"' <<<"$out" && grep -q 'unknown field "spec.containers\[0\].env\[0\].valueFrom.secretKeyRef.nam"' <<<"$out" \
  && pass "probes and env sources are checked too" || fail "strict pod: $out"
out=$(kubectl create rolebinding typo --role=x --user=y --dry-run=client -o json | python3 -c "import json,sys; o=json.load(sys.stdin); o['subjects'][0]['nmespace']='z'; print(json.dumps(o))" | kubectl apply -f - 2>&1 || true)
grep -q 'unknown field "subjects\[0\].nmespace"' <<<"$out" && pass "RBAC subjects are checked" || fail "strict rb: $out"

echo "== CBOR"
python3 - "$API" "$TOKEN" "$D/tls/ca.crt" > $D/cbor.txt 2>&1 <<'PY' || true
import json, ssl, struct, sys, urllib.request
api, token, ca = sys.argv[1:]
ctx = ssl.create_default_context(cafile=ca)
ctx.verify_flags &= ~ssl.VERIFY_X509_STRICT
def enc(v):
    def head(m, n):
        if n < 24: return bytes([m << 5 | n])
        for ai, fmt in ((24, ">B"), (25, ">H"), (26, ">I"), (27, ">Q")):
            if n < 1 << (8 * struct.calcsize(fmt)): return bytes([m << 5 | ai]) + struct.pack(fmt, n)
    if v is None: return b"\xf6"
    if v is True: return b"\xf5"
    if v is False: return b"\xf4"
    if isinstance(v, int): return head(0, v) if v >= 0 else head(1, -1 - v)
    if isinstance(v, str): b = v.encode(); return head(3, len(b)) + b
    if isinstance(v, list): return head(4, len(v)) + b"".join(enc(x) for x in v)
    if isinstance(v, dict): return head(5, len(v)) + b"".join(enc(k) + enc(x) for k, x in v.items())
def dec(b, i=0):
    h = b[i]; m, ai = h >> 5, h & 31; i += 1
    if ai < 24: n = ai
    elif ai in (24, 25, 26, 27):
        sz = {24: 1, 25: 2, 26: 4, 27: 8}[ai]
        if m == 7 and ai == 27: return struct.unpack(">d", b[i:i+8])[0], i + 8
        n = int.from_bytes(b[i:i+sz], "big"); i += sz
    if m == 0: return n, i
    if m == 1: return -1 - n, i
    if m == 3: return b[i:i+n].decode(), i + n
    if m == 4:
        out = []
        for _ in range(n): x, i = dec(b, i); out.append(x)
        return out, i
    if m == 5:
        out = {}
        for _ in range(n): k, i = dec(b, i); out[k], i = dec(b, i)
        return out, i
    if m == 6: return dec(b, i)
    if m == 7: return {20: False, 21: True, 22: None}[ai], i
def req(method, path, body=None, ctype="application/cbor", accept="application/cbor"):
    r = urllib.request.Request("https://" + api + path, data=body, method=method,
        headers={"Authorization": "Bearer " + token, "Content-Type": ctype, "Accept": accept})
    try:
        with urllib.request.urlopen(r, context=ctx) as f: return f.status, f.headers.get("Content-Type"), f.read()
    except urllib.error.HTTPError as e: return e.code, e.headers.get("Content-Type"), e.read()
cm = {"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cbor-cm", "labels": {"enc": "cbor"}}, "data": {"k": "v", "n": "1"}}
code, ct, body = req("POST", "/api/v1/namespaces/default/configmaps", enc(cm))
print("create", code, ct, body[:3].hex())
obj, _ = dec(body)
print("created-data", json.dumps(obj.get("data"), sort_keys=True))
code, ct, body = req("GET", "/api/v1/namespaces/default/configmaps/cbor-cm", accept="application/cbor, application/json")
obj, _ = dec(body)
print("get", code, ct, obj["metadata"]["labels"]["enc"])
code, ct, body = req("GET", "/api/v1/namespaces/default/configmaps?labelSelector=enc%3Dcbor")
obj, _ = dec(body)
print("list", code, obj["kind"], len(obj["items"]))
code, ct, body = req("GET", "/api/v1/namespaces/default/configmaps/cbor-cm", accept="application/json, application/cbor")
print("json-first", code, ct)
code, ct, body = req("PATCH", "/api/v1/namespaces/default/configmaps/cbor-cm?fieldManager=cbor-test&force=true", enc({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cbor-cm"}, "data": {"k": "applied"}}), ctype="application/apply-patch+cbor")
obj, _ = dec(body)
print("apply", code, obj["data"]["k"])
code, ct, body = req("POST", "/api/v1/namespaces/default/configmaps", b"\xa1\x61")
print("bad", code, json.loads(body)["message"])
PY
grep -q "^create 201 application/cbor d9d9f7$" $D/cbor.txt && grep -q '^created-data {"k": "v", "n": "1"}$' $D/cbor.txt \
  && pass "a CBOR request body creates the object and the answer is self-described CBOR" || fail "cbor create: $(cat $D/cbor.txt)"
grep -q "^get 200 application/cbor cbor$" $D/cbor.txt && grep -q "^list 200 ConfigMapList 1$" $D/cbor.txt \
  && pass "get and list answer in CBOR when it is preferred" || fail "cbor get: $(cat $D/cbor.txt)"
grep -q "^json-first 200 application/json$" $D/cbor.txt && pass "JSON first in Accept still gets JSON" || fail "accept order: $(cat $D/cbor.txt)"
grep -q "^apply 200 applied$" $D/cbor.txt && pass "server-side apply with application/apply-patch+cbor" || fail "cbor apply: $(cat $D/cbor.txt)"
grep -q "^bad 400 invalid CBOR request body: unexpected end of CBOR data$" $D/cbor.txt && pass "a broken CBOR body is a 400" || fail "cbor bad: $(cat $D/cbor.txt)"

echo "k8s-api-test: all $N checks passed"
