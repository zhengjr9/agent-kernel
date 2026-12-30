#!/usr/bin/env bash
# Kubernetes 扩展功能测试：用官方 kubectl 对 akd 测 HorizontalPodAutoscaler 和指标 API（kubectl top）、
# OIDC 认证、审计日志、Job 的新功能、探针和优雅终止、OpenAPI v2、NodePort 的会话亲和和
# externalTrafficPolicy、内置 shell 的参数展开和 test / printf（端口 14400–14599，节点端口开在 127.0.144.1）。
# 没有 kubectl 时跳过。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
API=127.0.0.1:14443
PLAIN=127.0.0.1:14480
GW=127.0.0.1:14400
T=target/k8s-ext
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -40 $T/akd.log || true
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

cargo build --release -q
rm -rf $T
mkdir -p $T
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" > $T/tokens.csv
scripts/gen-cert.sh $T/tls 127.0.0.1 >/dev/null
cat > $T/audit-policy.yaml <<'Y'
apiVersion: audit.k8s.io/v1
kind: Policy
omitStages: [RequestReceived]
rules:
- level: None
  nonResourceURLs: ["/healthz*", "/version", "/openapi*", "/api", "/apis", "/apis/*"]
- level: None
  users: ["system:serviceaccount:kube-system:horizontal-pod-autoscaler"]
- level: RequestResponse
  resources:
  - group: ""
    resources: [configmaps]
- level: Request
  verbs: [create, patch, update]
  resources:
  - group: ""
    resources: [secrets]
- level: Metadata
  omitStages: [RequestReceived]
Y
# 测试用的 OIDC 身份提供方（HTTPS，自己的 CA）
OIDC=https://127.0.0.1:14410
scripts/gen-cert.sh $T/oidc-tls 127.0.0.1 >/dev/null
openssl genrsa -out $T/oidc-sign.key 2048 2>/dev/null
openssl genrsa -out $T/rogue-sign.key 2048 2>/dev/null
python3 scripts/fake-oidc.py serve 14410 $OIDC $T/oidc-tls/server.crt $T/oidc-tls/server.key $T/oidc-sign.key k1 2>$T/oidc.log &
PIDS+=($!)
./target/release/akd --audit-policy-file $T/audit-policy.yaml --audit-log-path $T/audit.log \
  --oidc-issuer-url $OIDC --oidc-client-id akd --oidc-ca-file $T/oidc-tls/ca.crt \
  --oidc-username-claim email --oidc-groups-claim groups --oidc-groups-prefix oidc: --oidc-required-claim hd=example.com \
  --api $PLAIN --nodes $GW --token-file $T/tokens.csv \
  --https $API --tls-cert $T/tls/server.crt --tls-key $T/tls/server.key \
  --hpa-sync-period 2 --node-ports 127.0.144.1 \
  2>$T/akd.log &
PIDS+=($!)
sleep 0.5
for n in ext-a ext-b; do
  ./target/release/ak-node-sim --name $n --server $GW 2>/dev/null &
  PIDS+=($!)
done
export KUBECONFIG=$ROOT/$T/kubeconfig
cat > "$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters:
- name: ak
  cluster: {server: "https://$API", certificate-authority: "$ROOT/$T/tls/ca.crt"}
users:
- name: alice
  user: {token: "$TOKEN"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
wait_for "both nodes Ready" 20 bash -c "[[ \$(kubectl get nodes | grep -c ' Ready') -eq 2 ]]"

echo "== HorizontalPodAutoscaler and the metrics API"
has "horizontalpodautoscalers +hpa +autoscaling/v2 +true +HorizontalPodAutoscaler" kubectl api-resources \
  && has "metrics.k8s.io/v1beta1" kubectl api-versions \
  && pass "api-resources lists hpa; api-versions lists metrics.k8s.io" || fail "discovery: $(kubectl api-resources 2>&1 | grep -i auto)"
cat > $T/busy.yaml <<'Y'
apiVersion: apps/v1
kind: Deployment
metadata: {name: busy}
spec:
  replicas: 1
  selector: {matchLabels: {app: busy}}
  template:
    metadata:
      labels: {app: busy}
    spec:
      fuel: 200000
      containers:
      - name: agent
        ports: [{containerPort: 8080}]
        resources: {requests: {cpu: 1m}}
      program: |
        0 3000 0 do i + loop drop "ok" emit
---
apiVersion: v1
kind: Service
metadata: {name: busy}
spec:
  selector: {app: busy}
  ports: [{port: 80, targetPort: 8080}]
Y
kubectl apply -f $T/busy.yaml >/dev/null
wait_for "busy deployment serves" 20 has "^ok$" kubectl get --raw /api/v1/namespaces/default/services/busy/proxy/
wait_for "kubectl top node shows node usage" 20 has "ext-[ab] +[0-9]+m +[0-9]+% +[0-9]+Mi" kubectl top node
# 负载：每秒几个请求，每个请求几千条指令（requests.cpu 1m = 每秒 1000 条）
( while :; do kubectl get --raw /api/v1/namespaces/default/services/busy/proxy/ >/dev/null 2>&1 || true; done ) &
LOAD=$!
PIDS+=($LOAD)
wait_for "kubectl top pod shows the busy pod's cpu" 30 has "busy-[0-9a-z-]+ +[1-9][0-9]*m" kubectl top pod -l app=busy
has 'horizontalpodautoscaler.autoscaling/busy autoscaled' kubectl autoscale deployment busy --min=1 --max=3 --cpu=50% \
  && pass "kubectl autoscale (protobuf HorizontalPodAutoscaler) creates an HPA" || fail "autoscale: $(kubectl autoscale deployment busy --min=1 --max=3 --cpu=50% 2>&1)"
wait_for "the HPA scales the deployment up to maxReplicas" 60 has "^3$" kubectl get deployment busy -o jsonpath='{.spec.replicas}'
has "SuccessfulRescale +[Hh]orizontal[Pp]od[Aa]utoscaler/busy +New size: [23]; reason: cpu resource utilization \(percentage of request\) above target" kubectl events --for hpa/busy \
  && pass "SuccessfulRescale events name the reason" || fail "events: $(kubectl get events 2>&1 | grep -i rescale)"
wait_for "status shows currentReplicas, the cpu metric and ScalingLimited=TooManyReplicas" 30 has "TooManyReplicas" kubectl get hpa busy -o jsonpath='{.status.currentReplicas} {.status.currentMetrics[0].resource.current.averageUtilization} {.status.conditions[?(@.type=="ScalingLimited")].reason}'
wait_for "kubectl get hpa prints the Kubernetes columns (reference, targets, min, max, replicas)" 20 has "busy +Deployment/busy +cpu: [0-9]+%/50% +1 +3 +3 " kubectl get hpa busy
has "Metrics:.*resource cpu on pods" bash -c "kubectl describe hpa busy | tr '\n' ' '" && pass "kubectl describe hpa" || fail "describe hpa: $(kubectl describe hpa busy 2>&1)"
kill $LOAD; wait $LOAD 2>/dev/null || true
kubectl patch hpa busy --type=merge -p '{"spec":{"behavior":{"scaleDown":{"stabilizationWindowSeconds":0,"policies":[{"type":"Pods","value":1,"periodSeconds":5}]}}}}' >/dev/null
wait_for "without load the HPA scales down to minReplicas (one pod per period)" 90 has "^1$" kubectl get deployment busy -o jsonpath='{.spec.replicas}'
has "scaleUp" kubectl get hpa busy -o jsonpath='{.spec.behavior}' && pass "behavior defaults are filled in" || fail "behavior defaults"
has "maxReplicas: Invalid value: 1: must be greater than or equal to .minReplicas." bash -c "printf 'apiVersion: autoscaling/v2\nkind: HorizontalPodAutoscaler\nmetadata: {name: bad}\nspec:\n  scaleTargetRef: {apiVersion: apps/v1, kind: Deployment, name: busy}\n  minReplicas: 2\n  maxReplicas: 1\n' | kubectl apply -f - 2>&1" \
  && pass "HPA validation (maxReplicas >= minReplicas)" || fail "hpa validation"
cat > $T/hpa-rps.yaml <<'Y'
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
metadata: {name: rps}
spec:
  scaleTargetRef: {apiVersion: apps/v1, kind: Deployment, name: nosuch}
  maxReplicas: 4
  metrics:
  - type: Pods
    pods:
      metric: {name: requests_per_second}
      target: {type: AverageValue, averageValue: "2"}
Y
kubectl apply -f $T/hpa-rps.yaml >/dev/null
wait_for "a missing target gives AbleToScale=False FailedGetScale" 20 has "FailedGetScale" kubectl get hpa rps -o jsonpath='{.status.conditions[0].reason}'
has '"kind":"MetricValueList"' kubectl get --raw '/apis/custom.metrics.k8s.io/v1beta2/namespaces/default/pods/*/requests_per_second' \
  && pass "custom.metrics.k8s.io serves requests_per_second for pods" || fail "custom metrics: $(kubectl get --raw '/apis/custom.metrics.k8s.io/v1beta2/namespaces/default/pods/*/requests_per_second' 2>&1)"
kubectl delete hpa busy rps >/dev/null

echo "== OIDC authentication"
mint() { python3 scripts/fake-oidc.py mint "$@"; }
JANE=$(mint $T/oidc-sign.key k1 '{"iss":"'$OIDC'","aud":["akd"],"sub":"1001","email":"jane@example.com","email_verified":true,"groups":["devs","qa"],"hd":"example.com","exp":"+600","iat":"+0"}')
has "jane@example.com" bash -c "kubectl --token=$JANE auth whoami" && has "oidc:devs" bash -c "kubectl --token=$JANE auth whoami -o jsonpath='{.status.userInfo.groups}'" \
  && pass "an ID token from the issuer authenticates (email claim, prefixed groups)" || fail "oidc whoami: $(kubectl --token=$JANE auth whoami 2>&1); $(tail -3 $T/akd.log)"
has "Forbidden" bash -c "kubectl --token=$JANE get pods 2>&1" && pass "RBAC applies to OIDC users (no binding yet)" || fail "oidc rbac deny"
kubectl create rolebinding oidc-devs --clusterrole=view --group=oidc:devs >/dev/null
has "No resources found|NAME" bash -c "kubectl --token=$JANE get pods 2>&1" && pass "a RoleBinding to the prefixed group grants access" || fail "oidc rbac allow: $(kubectl --token=$JANE get pods 2>&1)"
for bad in \
  "expired:$(mint $T/oidc-sign.key k1 '{"iss":"'$OIDC'","aud":"akd","email":"jane@example.com","hd":"example.com","exp":"-60"}')" \
  "audience:$(mint $T/oidc-sign.key k1 '{"iss":"'$OIDC'","aud":"other","email":"jane@example.com","hd":"example.com","exp":"+600"}')" \
  "required claim:$(mint $T/oidc-sign.key k1 '{"iss":"'$OIDC'","aud":"akd","email":"jane@example.com","exp":"+600"}')" \
  "unverified email:$(mint $T/oidc-sign.key k1 '{"iss":"'$OIDC'","aud":"akd","email":"jane@example.com","email_verified":false,"hd":"example.com","exp":"+600"}')" \
  "foreign key:$(mint $T/rogue-sign.key k1 '{"iss":"'$OIDC'","aud":"akd","email":"jane@example.com","hd":"example.com","exp":"+600"}')"; do
  what=${bad%%:*}; tok=${bad#*:}
  has "Unauthorized|must be logged in" bash -c "kubectl --token=$tok get pods 2>&1" && pass "rejected: $what" || fail "oidc accepted a token with a bad $what"
done
grep -q "GET /keys" $T/oidc.log && pass "akd fetched the issuer's JWKS through its discovery document" || fail "jwks fetch"

echo "== audit log (audit.k8s.io/v1)"
kubectl create configmap audited --from-literal=k=v >/dev/null
kubectl create secret generic audited-s --from-literal=p=q >/dev/null
kubectl --as=bob get pods >/dev/null 2>&1 || true
curl -sk --noproxy '*' -o /dev/null https://$API/api/v1/pods
kubectl get pods -w --request-timeout=2s >/dev/null 2>&1 || true
# 服务端在 timeoutSeconds 到了以后结束 watch，再记 ResponseComplete
sleep 3
ev() { python3 - "$T/audit.log" "$@" <<'PY'
import json, sys
log, want = sys.argv[1], sys.argv[2]
evs = [json.loads(l) for l in open(log)]
def first(f):
    for e in evs:
        if f(e): return e
    return None
if want == "configmap":
    e = first(lambda e: e.get("objectRef", {}).get("resource") == "configmaps" and e["verb"] == "create")
    ok = e and e["level"] == "RequestResponse" and e["requestObject"]["data"] == {"k": "v"} \
        and e["responseObject"]["metadata"]["name"] == "audited" and e["objectRef"]["name"] == "audited" \
        and e["responseStatus"]["code"] == 201 and e["user"]["username"] == "alice" \
        and e["annotations"]["authorization.k8s.io/decision"] == "allow" and e["sourceIPs"] == ["127.0.0.1"]
elif want == "secret":
    e = first(lambda e: e.get("objectRef", {}).get("resource") == "secrets" and e["verb"] == "create")
    ok = e and e["level"] == "Request" and "requestObject" in e and "responseObject" not in e
elif want == "impersonation":
    e = first(lambda e: e.get("impersonatedUser", {}).get("username") == "bob")
    ok = e and e["user"]["username"] == "alice" and e["responseStatus"]["code"] == 403 \
        and e["annotations"]["authorization.k8s.io/decision"] == "forbid"
elif want == "anonymous":
    e = first(lambda e: e["responseStatus"]["code"] == 401)
    ok = e and e["user"] == {} and e["responseStatus"]["reason"] == "Unauthorized"
elif want == "watch":
    st = [e for e in evs if e["verb"] == "watch" and e["objectRef"]["resource"] == "pods"]
    ok = {e["stage"] for e in st} >= {"ResponseStarted", "ResponseComplete"} and len({e["auditID"] for e in st}) >= 1
elif want == "omitted":
    ok = not any(e["stage"] == "RequestReceived" for e in evs) and not any(e["requestURI"].startswith("/version") for e in evs) \
        and not any("horizontal-pod-autoscaler" in e["user"].get("username", "") for e in evs)
sys.exit(0 if ok else 1)
PY
}
ev configmap && pass "RequestResponse: configmap create has requestObject, responseObject, objectRef name, decision" || fail "audit configmap: $(grep configmaps $T/audit.log | head -2)"
ev secret && pass "Request level: secret create has requestObject but no responseObject" || fail "audit secret"
ev impersonation && pass "kubectl --as: user is the real user, impersonatedUser bob, 403 forbid" || fail "audit impersonation"
ev anonymous && pass "an unauthenticated request is logged with an empty user and 401" || fail "audit 401"
ev watch && pass "a watch has ResponseStarted and ResponseComplete stages" || fail "audit watch: $(grep '"watch"' $T/audit.log | head -2)"
ev omitted && pass "omitStages, level None rules (users, nonResourceURLs) are honoured" || fail "audit omitted"

echo "== Job: Indexed, backoffLimitPerIndex, podFailurePolicy, successPolicy, suspend, activeDeadlineSeconds, TTL"
jp() { kubectl get "$1" -o jsonpath="$2" 2>&1; }
cat > $T/jobs.yaml <<'Y'
apiVersion: batch/v1
kind: Job
metadata: {name: idx}
spec:
  completions: 3
  parallelism: 3
  completionMode: Indexed
  template:
    spec:
      program: '"idx=" "JOB_COMPLETION_INDEX" env@ cat emit'
---
apiVersion: batch/v1
kind: Job
metadata: {name: perindex}
spec:
  completions: 3
  parallelism: 3
  completionMode: Indexed
  backoffLimitPerIndex: 1
  template:
    spec:
      program: '"JOB_COMPLETION_INDEX" env@ "1" = if "index one fails" throw then "ok" emit'
---
apiVersion: batch/v1
kind: Job
metadata: {name: failjob}
spec:
  backoffLimit: 6
  podFailurePolicy:
    rules:
    - action: FailJob
      onExitCodes: {operator: In, values: [1]}
  template:
    spec:
      program: '"always fails" throw'
---
apiVersion: batch/v1
kind: Job
metadata: {name: paused}
spec:
  suspend: true
  template:
    spec:
      program: '"resumed" emit'
---
apiVersion: batch/v1
kind: Job
metadata: {name: deadline}
spec:
  activeDeadlineSeconds: 2
  template:
    spec:
      program: '60000 sleep "late" emit'
---
apiVersion: batch/v1
kind: Job
metadata: {name: ttl}
spec:
  ttlSecondsAfterFinished: 2
  template:
    spec:
      program: '"bye" emit'
---
apiVersion: batch/v1
kind: Job
metadata: {name: leader}
spec:
  completions: 3
  parallelism: 3
  completionMode: Indexed
  successPolicy:
    rules:
    - {succeededIndexes: "0"}
  template:
    spec:
      program: '"JOB_COMPLETION_INDEX" env@ "0" = if "leader done" emit else 60000 sleep then'
Y
kubectl apply -f $T/jobs.yaml >/dev/null
kubectl wait --for=condition=complete job/idx --timeout=60s >/dev/null 2>&1 && pass "kubectl wait --for=condition=complete works for an Indexed job" || fail "idx: $(kubectl get job idx -o yaml 2>&1 | tail -30)"
has "^0-2 3 Indexed$" jp job/idx '{.status.completedIndexes} {.status.succeeded} {.spec.completionMode}' \
  && pass "status.completedIndexes 0-2" || fail "completedIndexes: $(jp job/idx '{.status}')"
has "^0 1 2 $" bash -c "kubectl get pods -l job-name=idx -o jsonpath='{range .items[*]}{.metadata.labels.batch\.kubernetes\.io/job-completion-index} {end}' | tr ' ' '\n' | sort | tr '\n' ' '" \
  && pass "each pod carries its job-completion-index label" || fail "index labels: $(kubectl get pods -l job-name=idx --show-labels 2>&1)"
P1=$(kubectl get pods -l job-name=idx,batch.kubernetes.io/job-completion-index=1 -o name | head -1)
has "^idx=1$" kubectl logs "$P1" && pass "JOB_COMPLETION_INDEX reaches the program" || fail "index env: $(kubectl logs "$P1" 2>&1)"
wait_for "backoffLimitPerIndex: index 1 fails twice, the job fails with FailedIndexes" 60 has "^Failed FailedIndexes 1 0,2 2$" \
  jp job/perindex '{.status.conditions[?(@.type=="Failed")].type} {.status.conditions[?(@.type=="Failed")].reason} {.status.failedIndexes} {.status.completedIndexes} {.status.failed}'
wait_for "podFailurePolicy FailJob on exit code 1 fails the job at the first failure" 60 has "^PodFailurePolicy 1 .*matching FailJob rule at index 0" \
  jp job/failjob '{.status.conditions[?(@.type=="Failed")].reason} {.status.failed} {.status.conditions[?(@.type=="Failed")].message}'
has "^True JobSuspended 0 $" jp job/paused '{.status.conditions[?(@.type=="Suspended")].status} {.status.conditions[?(@.type=="Suspended")].reason} {.status.active} {.status.startTime}' \
  && [[ -z $(kubectl get pods -l job-name=paused -o name) ]] && pass "a suspended job starts no pods, Suspended=True" || fail "suspend: $(jp job/paused '{.status}')"
has "paused .*Suspended" kubectl get jobs && pass "kubectl get jobs shows Suspended" || fail "suspended column: $(kubectl get jobs 2>&1)"
kubectl patch job paused --type=merge -p '{"spec":{"suspend":false}}' >/dev/null
kubectl wait --for=condition=complete job/paused --timeout=60s >/dev/null 2>&1 \
  && has "^False JobResumed" jp job/paused '{.status.conditions[?(@.type=="Suspended")].status} {.status.conditions[?(@.type=="Suspended")].reason}' \
  && pass "resuming (suspend: false) runs it to completion, Suspended=False JobResumed" || fail "resume: $(jp job/paused '{.status}')"
wait_for "activeDeadlineSeconds: DeadlineExceeded, the running pod is deleted" 30 has "^DeadlineExceeded 0$" jp job/deadline '{.status.conditions[?(@.type=="Failed")].reason} {.status.active}'
[[ -z $(kubectl get pods -l job-name=deadline --field-selector=status.phase=Running -o name) ]] && pass "no deadline pod left running" || fail "deadline pods: $(kubectl get pods -l job-name=deadline 2>&1)"
wait_for "ttlSecondsAfterFinished deletes the finished job and its pods" 30 bash -c "! kubectl get job ttl >/dev/null 2>&1 && [[ -z \$(kubectl get pods -l job-name=ttl -o name) ]]"
wait_for "successPolicy: index 0 succeeding completes the job (SuccessPolicy), the other pods are deleted" 60 has "^True SuccessPolicy 0$" \
  jp job/leader '{.status.conditions[?(@.type=="SuccessCriteriaMet")].status} {.status.conditions[?(@.type=="Complete")].reason} {.status.active}'
has "Matched rules at index 0" jp job/leader '{.status.conditions[?(@.type=="Complete")].message}' && pass "the Complete message names the matched rule" || fail "success msg"
has "MaxFailedIndexesExceeded|FailedIndexes|PodFailurePolicy|DeadlineExceeded" kubectl get events --field-selector type=Warning \
  && pass "job failures are Warning events" || fail "job events: $(kubectl get events 2>&1 | grep -i job | tail -5)"
# DisruptionTarget：被驱逐的 Pod 按规则 Ignore（不算进 backoffLimit），或者没有匹配的规则时算一次失败
cat > $T/disrupt.yaml <<'Y'
apiVersion: batch/v1
kind: Job
metadata: {name: tolerant}
spec:
  backoffLimit: 0
  podFailurePolicy:
    rules:
    - action: Ignore
      onPodConditions: [{type: DisruptionTarget}]
  template:
    spec:
      program: '4000 sleep "survived" emit'
---
apiVersion: batch/v1
kind: Job
metadata: {name: strict}
spec:
  backoffLimit: 0
  podFailurePolicy:
    rules:
    - action: FailJob
      onExitCodes: {operator: In, values: [42]}
  template:
    spec:
      program: '60000 sleep'
Y
kubectl apply -f $T/disrupt.yaml >/dev/null
evict() { printf '{"apiVersion":"policy/v1","kind":"Eviction","metadata":{"name":"%s","namespace":"default"}}' "$1" > $T/evict.json; kubectl create --raw /api/v1/namespaces/default/pods/$1/eviction -f $T/evict.json >/dev/null; }
wait_for "the tolerant and strict job pods run" 30 bash -c "kubectl get pods -l job-name=tolerant --field-selector=status.phase=Running -o name | grep -q . && kubectl get pods -l job-name=strict --field-selector=status.phase=Running -o name | grep -q ."
evict "$(kubectl get pods -l job-name=tolerant -o jsonpath='{.items[0].metadata.name}')"
evict "$(kubectl get pods -l job-name=strict -o jsonpath='{.items[0].metadata.name}')"
kubectl wait --for=condition=complete job/tolerant --timeout=60s >/dev/null 2>&1 && has "^0 1$" jp job/tolerant '{.status.failed} {.status.succeeded}' \
  && pass "an evicted pod matching an Ignore DisruptionTarget rule is replaced and not counted" || fail "tolerant: $(jp job/tolerant '{.status}')"
wait_for "an evicted pod with no matching rule counts against backoffLimit 0" 30 has "^BackoffLimitExceeded 1$" jp job/strict '{.status.conditions[?(@.type=="Failed")].reason} {.status.failed}'
for bad in 'completionMode: Indexed@completions: Required value' 'backoffLimitPerIndex: 1@requires indexed completion mode' \
  'podFailurePolicy: {rules: [{action: FailIndex, onExitCodes: {operator: In, values: [1]}}]}@requires the backoffLimitPerIndex'; do
  f=${bad%%@*}; want=${bad#*@}
  has "$want" bash -c "printf 'apiVersion: batch/v1\nkind: Job\nmetadata: {name: badjob}\nspec:\n  $f\n  template: {spec: {program: x}}\n' | kubectl apply -f - 2>&1" \
    && pass "validation: $want" || fail "job validation $f: $(printf 'apiVersion: batch/v1\nkind: Job\nmetadata: {name: badjob}\nspec:\n  %s\n  template: {spec: {program: x}}\n' "$f" | kubectl apply -f - 2>&1)"
done
has "spec.completionMode: Invalid value: field is immutable" bash -c "kubectl patch job idx --type=merge -p '{\"spec\":{\"completionMode\":\"NonIndexed\"}}' 2>&1" \
  && pass "completionMode is immutable" || fail "immutable completionMode"
cat > $T/cron-idx.yaml <<'Y'
apiVersion: batch/v1
kind: CronJob
metadata: {name: cidx}
spec:
  schedule: "@every 2s"
  jobTemplate:
    spec:
      completions: 2
      parallelism: 2
      completionMode: Indexed
      ttlSecondsAfterFinished: 600
      template:
        spec:
          program: '"JOB_COMPLETION_INDEX" env@ emit'
Y
kubectl apply -f $T/cron-idx.yaml >/dev/null
wait_for "CronJob: Indexed jobTemplate runs, status.lastSuccessfulTime is set" 40 has "^Indexed 600 20[0-9-]+T" \
  jp cronjob/cidx '{.spec.jobTemplate.spec.completionMode} {.spec.jobTemplate.spec.ttlSecondsAfterFinished} {.status.lastSuccessfulTime}'
has "0-1" bash -c "kubectl get jobs -o jsonpath='{range .items[*]}{.metadata.name}={.status.completedIndexes} {end}' | tr ' ' '\n' | grep '^cidx-'" \
  && pass "the CronJob's jobs are Indexed" || fail "cron indexed jobs: $(kubectl get jobs 2>&1)"
kubectl delete cronjob cidx >/dev/null
kubectl delete job idx perindex failjob paused deadline leader tolerant strict >/dev/null

echo "== probes, preStop and graceful termination"
cat > $T/probes.yaml <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: probed, labels: {app: probed}}
spec:
  volumes: [{name: d, emptyDir: {}}]
  containers:
  - name: agent
    ports: [{name: web, containerPort: 8080}]
    volumeMounts: [{name: d, mountPath: /data}]
    readinessProbe: {httpGet: {path: /ready, port: web}, periodSeconds: 1, failureThreshold: 1}
  program: |
    "REQUEST_PATH" env@ "/ready" = if "/data/ready" file@ drop "ready" emit else "hello" emit then
---
apiVersion: v1
kind: Service
metadata: {name: probed}
spec:
  selector: {app: probed}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Pod
metadata: {name: unlive}
spec:
  containers:
  - name: agent
    ports: [{containerPort: 8080}]
    livenessProbe: {httpGet: {path: /live, port: 8080}, periodSeconds: 1, failureThreshold: 2}
  program: '"not alive" throw'
---
apiVersion: v1
kind: Pod
metadata: {name: slowstart}
spec:
  containers:
  - name: agent
    ports: [{containerPort: 8080}]
    startupProbe: {tcpSocket: {port: 8080}, periodSeconds: 1}
    readinessProbe: {tcpSocket: {port: 8080}, periodSeconds: 1}
  program: '"up" emit'
Y
kubectl apply -f $T/probes.yaml >/dev/null
wait_for "a failing readinessProbe keeps the pod Running but not Ready" 30 has "^Running False false$" \
  jp pod/probed '{.status.phase} {.status.conditions[?(@.type=="Ready")].status} {.status.containerStatuses[0].ready}'
wait_for "Unhealthy Warning event: Readiness probe failed" 20 has "Warning +Unhealthy .*Readiness probe failed: HTTP probe failed with statuscode: 5" kubectl events --for pod/probed
[[ -z $(kubectl get endpoints probed -o jsonpath='{.subsets[*].addresses[*].ip}') ]] && pass "a not-ready pod is not an endpoint" || fail "endpoints: $(kubectl get endpoints probed -o yaml)"
kubectl exec probed -- '"/data/ready" "ok" file!' >/dev/null
wait_for "after the probe passes the pod is Ready and an endpoint" 30 bash -c "[[ \$(kubectl get pod probed -o jsonpath='{.status.conditions[?(@.type==\"Ready\")].status}') == True && -n \$(kubectl get endpoints probed -o jsonpath='{.subsets[*].addresses[*].ip}') ]]"
has "^hello$" kubectl get --raw /api/v1/namespaces/default/services/probed/proxy/ && pass "the Service reaches the ready pod" || fail "probed service"
has '"port":8080' kubectl get pod probed -o jsonpath='{.spec.containers[0].readinessProbe}' && pass "the probe is in the pod spec (named port resolved)" || fail "probe spec: $(kubectl get pod probed -o jsonpath='{.spec.containers[0]}')"
wait_for "a failing livenessProbe restarts the container" 40 has "^[1-9]" jp pod/unlive '{.status.containerStatuses[0].restartCount}'
has "Container agent failed liveness probe, will be restarted" kubectl events --for pod/unlive && pass "Killing event names the liveness probe" || fail "liveness events: $(kubectl events --for pod/unlive 2>&1 | tail -5)"
wait_for "startupProbe then readinessProbe (tcpSocket) make the pod Ready" 30 has "^True true$" \
  jp pod/slowstart '{.status.conditions[?(@.type=="Ready")].status} {.status.containerStatuses[0].started}'
has "must specify exactly one handler type" bash -c "printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: badprobe}\nspec:\n  program: x\n  containers: [{name: agent, readinessProbe: {periodSeconds: 1}}]\n' | kubectl apply -f - 2>&1" \
  && pass "a probe without a handler is rejected" || fail "probe validation"
kubectl delete pod unlive slowstart --wait=false >/dev/null
cat > $T/graceful.yaml <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: graceful, labels: {app: graceful}}
spec:
  terminationGracePeriodSeconds: 20
  containers:
  - name: agent
    ports: [{containerPort: 8080}]
    lifecycle: {preStop: {sleep: {seconds: 4}}}
  program: '"x" emit'
---
apiVersion: v1
kind: Service
metadata: {name: graceful}
spec:
  selector: {app: graceful}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Pod
metadata: {name: worker}
spec:
  terminationGracePeriodSeconds: 3
  program: '60000 sleep "done" emit'
---
apiVersion: v1
kind: Pod
metadata: {name: forced}
spec:
  terminationGracePeriodSeconds: 600
  program: '60000 sleep'
Y
kubectl apply -f $T/graceful.yaml >/dev/null
wait_for "graceful, worker and forced pods run" 30 bash -c "[[ \$(kubectl get pods graceful worker forced -o jsonpath='{.items[*].status.phase}') == 'Running Running Running' && -n \$(kubectl get endpoints graceful -o jsonpath='{.subsets[*].addresses[*].ip}') ]]"
T0=$(date +%s)
kubectl delete pod graceful worker --wait=false >/dev/null
has "graceful +[0-9]+/[0-9]+ +Terminating" kubectl get pod graceful && pass "kubectl get shows Terminating during preStop" || fail "terminating: $(kubectl get pod graceful 2>&1)"
has "^20 20[0-9-]+T" jp pod/graceful '{.metadata.deletionGracePeriodSeconds} {.metadata.deletionTimestamp}' \
  && pass "deletionTimestamp and deletionGracePeriodSeconds are set" || fail "deletion fields: $(kubectl get pod graceful -o jsonpath='{.metadata}')"
[[ -z $(kubectl get endpoints graceful -o jsonpath='{.subsets[*].addresses[*].ip}') ]] && pass "a terminating pod leaves the endpoints at once" || fail "terminating endpoints"
kubectl wait --for=delete pod/graceful --timeout=30s >/dev/null 2>&1
D=$(( $(date +%s) - T0 ))
(( D >= 3 && D <= 12 )) && pass "the service pod stops after the 4s preStop sleep (${D}s)" || fail "preStop timing: ${D}s"
kubectl wait --for=delete pod/worker --timeout=30s >/dev/null 2>&1
D=$(( $(date +%s) - T0 ))
(( D >= 2 && D <= 12 )) && has "grace period of 3s expired" kubectl get events --field-selector involvedObject.name=worker \
  && pass "a running AgentScript pod keeps running until terminationGracePeriodSeconds (3s), then is killed (${D}s)" || fail "worker grace: ${D}s $(kubectl get events 2>&1 | grep worker | tail -3)"
T0=$(date +%s)
kubectl delete pod forced --grace-period=0 --force >/dev/null 2>&1
(( $(date +%s) - T0 <= 3 )) && ! kubectl get pod forced >/dev/null 2>&1 && pass "--grace-period=0 --force deletes at once" || fail "forced delete"
kubectl delete pod probed --wait=false >/dev/null
kubectl delete service probed graceful >/dev/null

echo "== sessionAffinity: ClientIP and NodePort externalTrafficPolicy"
cat > $T/sticky.yaml <<'Y'
apiVersion: apps/v1
kind: Deployment
metadata: {name: sticky}
spec:
  replicas: 3
  selector: {matchLabels: {app: sticky}}
  template:
    metadata: {labels: {app: sticky}}
    spec:
      containers: [{name: agent, ports: [{containerPort: 8080}]}]
      program: '"POD_NAME" env@ emit'
---
apiVersion: v1
kind: Service
metadata: {name: sticky}
spec:
  type: NodePort
  selector: {app: sticky}
  sessionAffinity: ClientIP
  sessionAffinityConfig: {clientIP: {timeoutSeconds: 600}}
  ports: [{port: 80, targetPort: 8080, nodePort: 31455}]
---
apiVersion: v1
kind: Service
metadata: {name: rr}
spec:
  type: NodePort
  selector: {app: sticky}
  externalTrafficPolicy: Local
  ports: [{port: 80, targetPort: 8080, nodePort: 31456}]
---
apiVersion: v1
kind: Service
metadata: {name: nolocal}
spec:
  type: NodePort
  selector: {app: nothing-here}
  externalTrafficPolicy: Local
  ports: [{port: 80, targetPort: 8080, nodePort: 31457}]
Y
kubectl apply -f $T/sticky.yaml >/dev/null
wait_for "three sticky endpoints" 30 bash -c "[[ \$(kubectl get endpoints sticky -o jsonpath='{.subsets[0].addresses[*].ip}' | wc -w) -eq 3 ]]"
NPC() { curl -s --noproxy '*' --max-time 10 "$@"; }
distinct() { local src=$1 port=$2; for _ in 1 2 3 4 5 6; do NPC --interface "$src" "http://127.0.144.1:$port/"; echo; done | sort -u | grep -c .; }
[[ $(distinct 127.0.144.2 31455) == 1 && $(distinct 127.0.144.3 31455) == 1 ]] \
  && pass "sessionAffinity: ClientIP sends each client address to one pod" || fail "affinity: $(for _ in 1 2 3; do NPC --interface 127.0.144.2 http://127.0.144.1:31455/; echo; done)"
[[ $(distinct 127.0.144.2 31456) -ge 2 ]] && pass "without affinity the node port spreads requests" || fail "round robin"
has "^ClientIP 600 Local Cluster$" bash -c "echo \$(kubectl get svc sticky -o jsonpath='{.spec.sessionAffinity} {.spec.sessionAffinityConfig.clientIP.timeoutSeconds}') \$(kubectl get svc rr -o jsonpath='{.spec.externalTrafficPolicy}') \$(kubectl get svc sticky -o jsonpath='{.spec.externalTrafficPolicy}')" \
  && pass "sessionAffinity, sessionAffinityConfig and externalTrafficPolicy are kept" || fail "svc fields: $(kubectl get svc sticky rr -o yaml | grep -iE 'affinity|traffic|timeout')"
has "no local endpoints \(externalTrafficPolicy: Local\)" NPC http://127.0.144.1:31457/ \
  && pass "externalTrafficPolicy: Local without local endpoints rejects the node port connection" || fail "nolocal: $(NPC -i http://127.0.144.1:31457/)"
has "Unsupported value: \"Sticky\"" bash -c "kubectl patch svc sticky --type=merge -p '{\"spec\":{\"sessionAffinity\":\"Sticky\"}}' 2>&1" \
  && pass "sessionAffinity is validated" || fail "affinity validation"
kubectl delete deployment sticky >/dev/null; kubectl delete svc sticky rr nolocal >/dev/null

echo "== OpenAPI v2"
cat > $T/crd.yaml <<'Y'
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
    schema:
      openAPIV3Schema:
        type: object
        properties:
          spec:
            type: object
            properties:
              size: {type: integer, minimum: 1}
              port: {x-kubernetes-int-or-string: true, anyOf: [{type: integer}, {type: string}]}
Y
kubectl apply -f $T/crd.yaml >/dev/null
wait_for "the CRD is established" 20 kubectl get --raw /apis/example.com/v1
kubectl get --raw /openapi/v2 > $T/v2.json
python3 - $T/v2.json <<'PY' && pass "/openapi/v2: swagger 2.0 with definitions for built-in kinds and CRDs, body parameters, no v3 constructs" || fail "openapi v2: $(head -c 400 $T/v2.json)"
import json, sys
d = json.load(open(sys.argv[1]))
defs = d["definitions"]
assert d["swagger"] == "2.0"
assert any(k.endswith(".Deployment") for k in defs), "Deployment"
w = [k for k in defs if k.endswith(".Widget")]
assert w, "Widget"
port = defs[w[0]]["properties"]["spec"]["properties"]["port"]
assert "anyOf" not in port and port.get("x-kubernetes-int-or-string") is True
t = json.dumps(d)
assert "#/components/schemas/" not in t and "requestBody" not in t
p = d["paths"]["/apis/apps/v1/namespaces/{namespace}/deployments/{name}"]["patch"]
assert any(x["in"] == "body" for x in p["parameters"])
assert "application/strategic-merge-patch+json" in p["consumes"]
assert any("widgets" in k for k in d["paths"])
PY
has "^406$" curl -sk --noproxy '*' -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" -H 'Accept: application/com.github.proto-openapi.spec.v2@v1.0+protobuf' https://$API/openapi/v2 \
  && pass "a protobuf-only request for /openapi/v2 gets 406" || fail "v2 protobuf"
kubectl delete crd widgets.example.com >/dev/null

echo "== built-in shell: parameter and arithmetic expansion, test, printf"
printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: shellpod}\nspec:\n  containers: [{name: agent, ports: [{containerPort: 8080}]}]\n  program: x emit\n' | kubectl apply -f - >/dev/null
wait_for "shellpod runs" 30 has "^Running$" jp pod/shellpod '{.status.phase}'
cat > $T/script.sh <<'SH'
F=backup.tar.gz
echo "${F%%.*} ${F##*.} ${#F} ${MISSING:-default} $((6 * 7))" ~
N=3
[ $N -lt 5 ] && printf '%s:%03d\n' small $N
test "$F" = x || echo "not x"
echo ${MISSING:?must be set}
SH
out=$(kubectl exec -i shellpod -- sh < $T/script.sh 2>&1) || true
[[ $out == *"backup gz 13 default 42 /root"*"small:003"*"not x"*"MISSING: must be set"* ]] \
  && pass "sh: \${X%%pat} \${X##pat} \${#X} \${X:-d} \$((…)) ~ [ ] test printf \${X:?}" || fail "shell expansions: $out"
kubectl delete pod shellpod --wait=false >/dev/null

echo "k8s extensions test passed"
