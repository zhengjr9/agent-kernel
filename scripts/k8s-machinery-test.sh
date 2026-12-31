#!/usr/bin/env bash
# Kubernetes API 机制的测试（官方 kubectl + curl）：
# - protobuf：kubectl 的 typed 客户端（describe、create、events -w）收发 application/vnd.kubernetes.protobuf，
#   回答、列表、错误和 watch 事件流都是 protobuf；自定义资源和 kube-apiserver 一样只有 JSON（protobuf 在前时
#   406，回答是 protobuf 的 Status）；pb.rs 没有手写解码的类型（PriorityClass）的 protobuf 请求体也能建；
#   scripts/k8s-pb-probe（真正的 client-go）：CRD、APIService 的 protobuf，protobuf 的 Table 不能用，
#   metadata 客户端的 PartialObjectMetadata
# - 表格：kubectl get 的列和 kube-apiserver 一样，akd 自己的列在 -o wide 里
# - 字段选择器：每种资源只认 Kubernetes 注册的字段，别的回 400；默认值（spec.restartPolicy=Always）照样匹配；
#   自定义资源只认 CRD 的 selectableFields
# - watch 缓存：akd 重启（--data-dir）以后，重启前拿到的 resourceVersion 接着 watch，看到重启前后的删除和修改，
#   太老的回 410；sendInitialEvents 的结束书签；高可用换主副本以后旧主副本给的 resourceVersion 在新主副本上接着有效
# 只用 16000–16199 的端口。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
D=$ROOT/target/machinery
rm -rf "$D" && mkdir -p "$D"
API=127.0.0.1:16080
GW=127.0.0.1:16070
PIDS=()
AKD=
cleanup() { for p in "${PIDS[@]}" $AKD; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -20 "$D/akd.log" 2>/dev/null || true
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
C=(curl -s --noproxy 127.0.0.1 --max-time 20)

cargo build --release -q
start_akd() {
  ./target/release/akd --api $API --nodes $GW --dns 127.0.0.1:16053 --data-dir "$D/data" 2>>"$D/akd.log" &
  AKD=$!
  wait_for "akd answers" 10 "${C[@]}" -f "http://$API/healthz"
}
mkdir -p "$D/data"
start_akd
./target/release/ak-node-sim --name sim-m --server $GW 2>/dev/null &
PIDS+=($!)
export KUBECONFIG=$D/kubeconfig
cat > "$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters: [{name: ak, cluster: {server: "http://$API"}}]
users: [{name: u, user: {}}]
contexts: [{name: ak, context: {cluster: ak, user: u}}]
current-context: ak
KC
wait_for "the node is Ready" 15 has "sim-m +Ready" kubectl get nodes

echo "== protobuf"
kubectl create deployment web --image=registry.local/web:1 >/dev/null
kubectl create configmap conf --from-literal=a=1 >/dev/null
out=$(kubectl -v=8 describe deployment web 2>&1)
grep -q "Content-Type: application/vnd.kubernetes.protobuf" <<<"$out" && grep -q "Replicas: *1 desired" <<<"$out" \
  && pass "kubectl describe reads protobuf responses (client-go typed client)" || fail "describe: $(tail -20 <<<"$out")"
"${C[@]}" -D "$D/h" -o "$D/pod.pb" -H 'Accept: application/vnd.kubernetes.protobuf, */*' "http://$API/api/v1/namespaces/default/configmaps/conf" >/dev/null
grep -qi "content-type: application/vnd.kubernetes.protobuf" "$D/h" && [[ $(head -c 4 "$D/pod.pb" | od -An -c | tr -d ' ') == 'k8s\0' ]] \
  && pass "a GET with Accept protobuf answers k8s\\0 + runtime.Unknown" || fail "pb get: $(cat "$D/h")"
"${C[@]}" -D "$D/h" -o /dev/null -H 'Accept: application/vnd.kubernetes.protobuf' "http://$API/api/v1/namespaces/default/configmaps/missing"
grep -qi "^HTTP/1.1 404" "$D/h" && grep -qi "content-type: application/vnd.kubernetes.protobuf" "$D/h" \
  && pass "errors are a protobuf meta.v1.Status" || fail "pb status: $(cat "$D/h")"
"${C[@]}" -D "$D/h" -o /dev/null -H 'Accept: application/vnd.kubernetes.protobuf, application/json' "http://$API/api/v1/namespaces/default/configmaps"
grep -qi "content-type: application/vnd.kubernetes.protobuf" "$D/h" && pass "lists are protobuf too" || fail "pb list: $(cat "$D/h")"
has "priorityclass.scheduling.k8s.io/batch-high created" kubectl create priorityclass batch-high --value=5000 --description=test \
  && has "^batch-high +5000 +false" kubectl get priorityclass batch-high \
  && pass "a protobuf request body for a kind without a hand-written decoder (PriorityClass) is decoded" || fail "pc: $(kubectl create priorityclass batch-high2 --value=1 2>&1)"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata: {name: widgets.ex.test}
spec:
  group: ex.test
  scope: Namespaced
  names: {plural: widgets, singular: widget, kind: Widget}
  versions:
  - name: v1
    served: true
    storage: true
    selectableFields: [{jsonPath: .spec.color}]
    schema: {openAPIV3Schema: {type: object, properties: {spec: {type: object, properties: {color: {type: string}, size: {type: integer}}}}}}
EOF
sleep 1
"${C[@]}" -D "$D/h" -o /dev/null -H 'Accept: application/vnd.kubernetes.protobuf' "http://$API/apis/ex.test/v1/namespaces/default/widgets"
grep -qi "^HTTP/1.1 406" "$D/h" && pass "a custom resource accepted only as protobuf answers 406" || fail "406: $(cat "$D/h")"
"${C[@]}" -D "$D/h" -o /dev/null -H 'Accept: application/vnd.kubernetes.protobuf, */*' "http://$API/apis/ex.test/v1/namespaces/default/widgets"
grep -qi "^HTTP/1.1 406" "$D/h" && grep -qi "content-type: application/vnd.kubernetes.protobuf" "$D/h" \
  && pass "protobuf before */* is still 406 for a custom resource, as a protobuf Status (kube-apiserver negotiates protobuf first)" || fail "cr pb */*: $(cat "$D/h")"
"${C[@]}" -D "$D/h" -o /dev/null -H 'Accept: application/json, application/vnd.kubernetes.protobuf' "http://$API/apis/ex.test/v1/namespaces/default/widgets"
grep -qi "content-type: application/json" "$D/h" && pass "with JSON first the custom resource is JSON" || fail "cr json: $(cat "$D/h")"
# 真正的 client-go（v0.35.0）：apiextensions / apiregistration 的 protobuf、自定义资源的 406 和 400、
# protobuf 的 Table 不能用、metadata 客户端（PartialObjectMetadata）
if command -v go >/dev/null; then
  (cd scripts/k8s-pb-probe && go build -o "$D/k8s-pb-probe" .) || fail "build scripts/k8s-pb-probe"
  "$D/k8s-pb-probe" "http://$API" || fail "client-go protobuf probe"
else
  echo "  SKIP client-go protobuf probe (no Go toolchain)"
fi
(kubectl -v=8 events -w --request-timeout=6s >"$D/ev.out" 2>"$D/ev.err" || true) &
sleep 1.5
kubectl scale deployment web --replicas=2 >/dev/null
sleep 5
grep -q "Content-Type: application/vnd.kubernetes.protobuf;stream=watch" "$D/ev.err" && grep -q "web-2" "$D/ev.out" \
  && pass "kubectl events -w gets a protobuf watch stream" || fail "pb watch: $(tail -5 "$D/ev.err"; cat "$D/ev.out")"

echo "== tables"
has "^NAME +READY +UP-TO-DATE +AVAILABLE +AGE$" kubectl get deployments && pass "kubectl get deployments has the Kubernetes columns" || fail "deploy cols: $(kubectl get deploy 2>&1)"
has "^NAME +READY +UP-TO-DATE +AVAILABLE +AGE +CONTAINERS +IMAGES +SELECTOR +REVISION " kubectl get deployments -o wide \
  && pass "-o wide adds the Kubernetes wide columns and then akd's own" || fail "deploy wide: $(kubectl get deploy -o wide 2>&1)"
has "^NAME +STATUS +ROLES +AGE +VERSION$" kubectl get nodes && has "^conf +1 +" kubectl get cm conf \
  && has "^NAME +SCHEDULE +TIMEZONE +SUSPEND +ACTIVE +LAST SCHEDULE +AGE" bash -c "kubectl create cronjob cj --image=x --schedule='*/5 * * * *' >/dev/null; kubectl get cronjobs" \
  && pass "nodes, configmaps and cronjobs have the Kubernetes columns" || fail "cols: $(kubectl get nodes 2>&1; kubectl get cronjobs 2>&1)"

echo "== field selectors"
has "field label not supported: data.a" kubectl get cm --field-selector data.a=1 && pass "an unsupported field is a 400 like Kubernetes" || fail "unsupported field"
has "^web-" kubectl get pods --field-selector spec.restartPolicy=Always,status.phase!=Succeeded \
  && pass "spec.restartPolicy matches its default (Always)" || fail "restartPolicy: $(kubectl get pods --field-selector spec.restartPolicy=Always 2>&1)"
kubectl create secret generic s1 --from-literal=k=v >/dev/null
has "^s1 +Opaque" kubectl get secrets --field-selector type=Opaque && ! has "^s1" kubectl get secrets --field-selector type=kubernetes.io/tls \
  && pass "secrets select on type" || fail "secret type"

for c in red blue; do
  printf 'apiVersion: ex.test/v1\nkind: Widget\nmetadata: {name: w-%s}\nspec: {color: %s, size: 1}\n' $c $c | kubectl apply -f - >/dev/null
done
has "^w-red " kubectl get widgets --field-selector spec.color=red && ! has "w-blue" kubectl get widgets --field-selector spec.color=red \
  && has "field label not supported: spec.size" kubectl get widgets --field-selector spec.size=1 \
  && pass "custom resources select on the CRD's selectableFields and nothing else" || fail "selectableFields: $(kubectl get widgets --field-selector spec.color=red 2>&1)"
out=$(printf 'apiVersion: apiextensions.k8s.io/v1\nkind: CustomResourceDefinition\nmetadata: {name: bads.ex.test}\nspec:\n  group: ex.test\n  scope: Namespaced\n  names: {plural: bads, kind: Bad}\n  versions: [{name: v1, served: true, storage: true, selectableFields: [{jsonPath: .spec.obj}], schema: {openAPIV3Schema: {type: object, properties: {spec: {type: object, properties: {obj: {type: object}}}}}}}]\n' | kubectl apply -f - 2>&1 || true)
grep -q "selectable fields must be of type string, integer or boolean" <<<"$out" && pass "a selectableField that is not a scalar is rejected" || fail "selectable check: $out"

echo "== watch cache across an akd restart"
kubectl create configmap keep --from-literal=v=1 >/dev/null
kubectl create configmap gone --from-literal=v=1 >/dev/null
RV=$("${C[@]}" "http://$API/api/v1/namespaces/default/configmaps" | python3 -c 'import json,sys; print(json.load(sys.stdin)["metadata"]["resourceVersion"])')
kubectl delete configmap gone >/dev/null
kubectl patch configmap keep -p '{"data":{"v":"2"}}' >/dev/null
kubectl get cm >/dev/null
sleep 2.5
kill -9 $AKD; wait $AKD 2>/dev/null || true
start_akd
kubectl create configmap after --from-literal=v=1 >/dev/null
out=$("${C[@]}" "http://$API/api/v1/namespaces/default/configmaps?watch=true&resourceVersion=$RV&timeoutSeconds=2")
grep -q '"type":"DELETED","object":{"kind":"ConfigMap"[^}]*"metadata":{"name":"gone"' <<<"$out" \
  && grep -q '"type":"MODIFIED".*"name":"keep"' <<<"$out" && grep -q '"type":"ADDED".*"name":"after"' <<<"$out" \
  && ! grep -q '"name":"conf"' <<<"$out" \
  && pass "a resourceVersion from before the restart resumes: DELETED, MODIFIED, ADDED and nothing else" || fail "resume: $out"
OLD=$((RV - 100000))
has '"code":410' "${C[@]}" "http://$API/api/v1/namespaces/default/configmaps?watch=true&resourceVersion=$OLD&timeoutSeconds=1" \
  && pass "a version older than the cache is 410 Expired" || fail "410"
has 'k8s.io/initial-events-end' "${C[@]}" "http://$API/api/v1/namespaces/default/configmaps?watch=true&sendInitialEvents=true&resourceVersionMatch=NotOlderThan&allowWatchBookmarks=true&timeoutSeconds=1" \
  && pass "sendInitialEvents ends the initial events with a bookmark" || fail "watch-list"
kill $AKD; wait $AKD 2>/dev/null || true
AKD=

echo "== watch cache across an HA failover"
export AK_HA_TOKEN=ha-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
export AKD_HA_CHECK=1
HAPI=(x 127.0.0.1:16181 127.0.0.1:16182 127.0.0.1:16183)
HGW=(x 127.0.0.1:16171 127.0.0.1:16172 127.0.0.1:16173)
PEERS="1=${HAPI[1]}@127.0.0.1:16191,2=${HAPI[2]}@127.0.0.1:16192,3=${HAPI[3]}@127.0.0.1:16193"
declare -A RP
for i in 1 2 3; do
  mkdir -p "$D/r$i"
  ./target/release/akd --id "$i" --peers "$PEERS" --api "${HAPI[$i]}" --nodes "${HGW[$i]}" --data-dir "$D/r$i" 2>>"$D/r$i.log" &
  RP[$i]=$!
  PIDS+=($!)
done
leader() {
  for i in 1 2 3; do
    [[ -n "${RP[$i]:-}" ]] || continue
    if "${C[@]}" "http://${HAPI[$i]}/ha/status" 2>/dev/null | grep -q '"role":"leader"'; then echo "$i"; return; fi
  done
  return 1
}
wait_for "the replicas elect a leader" 20 leader
L=$(leader)
H="http://${HAPI[$L]}"
"${C[@]}" -X POST -H 'Content-Type: application/json' "$H/api/v1/namespaces/default/configmaps" -d '{"metadata":{"name":"ha-a"},"data":{"v":"1"}}' >/dev/null
"${C[@]}" -X POST -H 'Content-Type: application/json' "$H/api/v1/namespaces/default/configmaps" -d '{"metadata":{"name":"ha-b"},"data":{"v":"1"}}' >/dev/null
RV=$("${C[@]}" "$H/api/v1/namespaces/default/configmaps" | python3 -c 'import json,sys; print(json.load(sys.stdin)["metadata"]["resourceVersion"])')
sleep 1
kill -9 "${RP[$L]}"; unset "RP[$L]"
wait_for "a new leader is elected" 20 leader
N=$(leader)
H="http://${HAPI[$N]}"
"${C[@]}" -X DELETE "$H/api/v1/namespaces/default/configmaps/ha-a" >/dev/null
"${C[@]}" -X POST -H 'Content-Type: application/json' "$H/api/v1/namespaces/default/configmaps" -d '{"metadata":{"name":"ha-c"},"data":{"v":"1"}}' >/dev/null
out=$("${C[@]}" "$H/api/v1/namespaces/default/configmaps?watch=true&resourceVersion=$RV&timeoutSeconds=2")
grep -q '"type":"DELETED".*"name":"ha-a"' <<<"$out" && grep -q '"type":"ADDED".*"name":"ha-c"' <<<"$out" && ! grep -q '"name":"ha-b"' <<<"$out" \
  && pass "the old leader's resourceVersion resumes on the new leader (DELETED ha-a, ADDED ha-c, ha-b unchanged)" || fail "ha resume: $out"
for i in "${!RP[@]}"; do
  st=$("${C[@]}" "http://${HAPI[$i]}/ha/status")
  grep -q '"leaderMismatches":0,"followerMismatches":0' <<<"$st" \
    && pass "replica $i: the incremental and full-restore cross-checks agree" || fail "check $i: $st"
done
echo "ALL PASS"
