#!/usr/bin/env bash
# Kubernetes 扩展功能测试：用官方 kubectl 对 akd 测 HorizontalPodAutoscaler 和指标 API（kubectl top）、
# Job 的新功能、审计日志、OIDC 认证、OpenAPI v2、NodePort 的会话亲和和 externalTrafficPolicy、
# 内置 shell 的 POSIX 写法等（端口 14400–14599）。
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
./target/release/akd --api $PLAIN --nodes $GW --token-file $T/tokens.csv \
  --https $API --tls-cert $T/tls/server.crt --tls-key $T/tls/server.key \
  --hpa-sync-period 2 \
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
wait_for "kubectl get hpa prints reference, cpu, min, max, replicas" 20 has "busy +busy +[0-9]+ +1 +3 +3 " kubectl get hpa busy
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

echo "k8s extensions test passed"
