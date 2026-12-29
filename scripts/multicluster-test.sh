#!/usr/bin/env bash
# 多集群联邦测试：一个联邦控制面（akd --federation）+ 3 个成员 akd 集群（每个 2 个模拟节点，不需要 QEMU）。
#  - 加入：akctl fed join（m3 的 API 走 HTTPS + CA），Cluster 的健康和容量，成员里装好 MCS CRD 和网关证书
#  - 分发：Deployment 按静态权重 2:1:1 分副本，ConfigMap 复制到每个集群，OverridePolicy 按 region 改标签、环境变量和程序
#  - 状态汇总：联邦里的 Deployment 显示全局 Ready 数，ResourceBinding 有每个集群的状态
#  - 冲突：成员里已有的、不归联邦管的对象不覆盖（报冲突），策略改成 Overwrite 后接管
#  - 故障转移：杀掉 m2 的 akd，过了容忍时间副本挪到 m1/m3（Return 策略的 m2 恢复后搬回来，
#    Stay 策略的不搬回来、m2 里的旧对象被清掉）
#  - 多集群服务：m1 导出 Service（ServiceExport），m2/m3 里出现 ServiceImport，clusterset.local 的 DNS 名字，
#    m3 的 Agent 用 call 和 http 跨集群访问；curl 带联邦签发的证书经网关访问，别的 CA 签的证书和不带证书的都被拒绝，
#    没导出的 Service 403；对方集群的 NetworkPolicy 按调用方 Pod 的标签放行 / 拒绝
#  - 配置同步：ClusterRole、RoleBinding、NetworkPolicy、AI Agent Hook 分发到所有集群，联邦里删掉 Hook 后成员里也删掉
#  - 退出：akctl fed unjoin 后成员里联邦建的东西都删掉，副本挪到剩下的集群
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
A=./target/release/akctl
mkdir -p target
D=$(mktemp -d "$ROOT/target/multicluster.XXXXXX")
echo "logs in $D"
PIDS=()
declare -A APID
cleanup() {
  for p in "${PIDS[@]}" "${APID[@]}"; do kill "$p" 2>/dev/null || true; done
}
trap cleanup EXIT
N=0
pass() { N=$((N + 1)); printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- federation: clusters and bindings"
  F fed clusters 2>&1 || true
  F fed bindings -A 2>&1 || true
  for i in 1 2 3; do echo "--- m$i pods"; M $i get pods 2>&1 | tail -15 || true; done
  for f in fed m1 m2 m3; do echo "--- $f"; tail -25 "$D/$f.log" 2>/dev/null || true; done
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
# JSON 里取值：json 'd["spec"]["replicas"]' < 文件
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

cargo build --release -q
rnd() { head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
TF=fed-$(rnd); T1=m1-$(rnd); T2=m2-$(rnd); T3=m3-$(rnd)
printf '%s,fed-admin,system:masters\n' "$TF" > "$D/fed-tokens.csv"
for i in 1 2 3; do v=T$i; printf '%s,cluster-admin,system:masters\n' "${!v}" > "$D/m$i-tokens.csv"; done
scripts/gen-cert.sh "$D/m3-tls" 127.0.0.1 >/dev/null
FED=127.0.0.1:26080
declare -A API=([1]=127.0.0.1:26110 [2]=127.0.0.1:26120 [3]=127.0.0.1:26130)
declare -A NODES=([1]=127.0.0.1:26111 [2]=127.0.0.1:26121 [3]=127.0.0.1:26131)
declare -A GWY=([1]=127.0.0.1:26112 [2]=127.0.0.1:26122 [3]=127.0.0.1:26132)
declare -A DNS=([1]=127.0.0.1:26113 [2]=127.0.0.1:26123 [3]=127.0.0.1:26133)
M3_HTTPS=127.0.0.1:26134

F() { $A --server $FED --token "$TF" "$@"; }
M() { local i=$1 v=T$1; shift; $A --server "${API[$i]}" --token "${!v}" "$@"; }
curl_m() { local i=$1 v=T$1; shift; curl -s --noproxy '*' -H "Authorization: Bearer ${!v}" "$@"; }

start_member() {
  local i=$1 extra=()
  [[ $i == 3 ]] && extra=(--https $M3_HTTPS --tls-cert "$D/m3-tls/server.crt" --tls-key "$D/m3-tls/server.key")
  ./target/release/akd --api "${API[$i]}" --nodes "${NODES[$i]}" --dns "${DNS[$i]}" --fed-gateway "${GWY[$i]}" \
    --pod-index-base $((i * 10)) --token-file "$D/m$i-tokens.csv" --data-dir "$D/m$i" "${extra[@]}" 2>>"$D/m$i.log" &
  APID[$i]=$!
}
for i in 1 2 3; do start_member $i; done
./target/release/akd --federation fed --api $FED --token-file "$D/fed-tokens.csv" --data-dir "$D/fed" 2>>"$D/fed.log" &
PIDS+=($!)
sleep 0.6
for i in 1 2 3; do
  for n in a b; do
    ./target/release/ak-node-sim --name "m$i-$n" --server "${NODES[$i]}" 2>>"$D/nodes.log" &
    PIDS+=($!)
  done
done

echo "== join"
out=$(F fed join m1 --cluster-server "http://${API[1]}" --cluster-token "$T1" --gateway "${GWY[1]}" --labels region=ap,zone=ap-a 2>&1) || fail "join m1: $out"
grep -q "cluster m1 is Ready (2/2" <<<"$out" && pass "akctl fed join m1 waits until the cluster is Ready" || fail "join m1: $out"
F fed join m2 --cluster-server "http://${API[2]}" --cluster-token "$T2" --gateway "${GWY[2]}" --labels region=ap,zone=ap-b >/dev/null
F fed join m3 --cluster-server "https://$M3_HTTPS" --cluster-ca "$D/m3-tls/ca.crt" --cluster-token "$T3" --gateway "${GWY[3]}" \
  --region eu --zone eu-a >/dev/null
wait_for "three member clusters are Ready (m3 over HTTPS with its CA)" 20 bash -c "[[ \$($A --server $FED --token $TF fed clusters | grep -c ' True ') -eq 3 ]]"
F fed clusters
has "m3 +True +2/2 +eu +eu-a" F fed clusters && pass "region / zone come from labels or spec" || fail "regions: $(F fed clusters)"
F get cluster m1 -o json > "$D/c1.json"
[[ $(json 'd["status"]["nodeSummary"]["readyNum"]' < "$D/c1.json") == 2 && $(json 'd["status"]["resourceSummary"]["allocatable"]["memory"]' < "$D/c1.json") =~ Mi$ ]] \
  && pass "Cluster.status has node and resource summaries" || fail "cluster status: $(cat "$D/c1.json")"
for i in 1 2 3; do
  wait_for "m$i holds a gateway certificate issued by the federation CA" 20 has '"tls.crt"' M $i get secret fed-gateway -n fed-system -o json
done
has_crds() { for i in 1 2 3; do curl_m $i -f "http://${API[$i]}/apis/apiextensions.k8s.io/v1/customresourcedefinitions/serviceimports.multicluster.x-k8s.io" >/dev/null || return 1; done; }
wait_for "the federation installed the MCS CRDs (ServiceExport / ServiceImport) in every member" 10 has_crds

echo "== propagation, divided replicas, overrides"
cat > "$D/web.yaml" <<'EOF'
apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
  labels: {app: web}
spec:
  replicas: 8
  template:
    metadata:
      labels: {app: web}
    spec:
      fuel: 20000
      env: [{name: GREETING, value: hello}]
      containers:
      - name: agent
        ports: [{containerPort: 8080}]
      program: |
        "GREETING" env@ emit " from " emit node emit
---
apiVersion: v1
kind: ConfigMap
metadata: {name: web-config, labels: {app: web}}
data: {mode: federated}
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: web}
spec:
  resourceSelectors:
  - {apiVersion: apps/v1, kind: Deployment, name: web}
  - {apiVersion: v1, kind: ConfigMap, labelSelector: {matchLabels: {app: web}}}
  placement:
    clusterAffinity: {clusterNames: [m1, m2, m3]}
    replicaScheduling:
      replicaSchedulingType: Divided
      replicaDivisionPreference: Weighted
      weightPreference:
        staticWeightList:
        - {targetCluster: {clusterNames: [m1]}, weight: 2}
        - {targetCluster: {labelSelector: {matchExpressions: [{key: zone, operator: In, values: [ap-b, eu-a]}]}}, weight: 1}
  failover: {tolerationSeconds: 4, purgeMode: Graciously, gracePeriodSeconds: 60, recovery: Return}
---
apiVersion: fed.ak.agent/v1alpha1
kind: OverridePolicy
metadata: {name: web-eu}
spec:
  resourceSelectors:
  - {apiVersion: apps/v1, kind: Deployment, name: web}
  overrideRules:
  - targetCluster: {labelSelector: {matchLabels: {region: eu}}}
    overriders:
      labelsOverrider: [{operator: add, value: {served-from: eu}}]
      envOverrider: [{operator: replace, value: [{name: GREETING, value: hallo}]}]
      programOverrider: {value: "\"GREETING\" env@ emit \" aus \" emit node emit"}
EOF
F apply -f "$D/web.yaml" >/dev/null
rep() { M "$1" get deployment "$2" -o json 2>/dev/null | json 'd["spec"]["replicas"]' 2>/dev/null || true; }
reps() { echo "$(rep 1 "$1")$(rep 2 "$1")$(rep 3 "$1")"; }
is_reps() { [[ $(reps "$1") == "$2" ]]; }
is_rep() { [[ $(rep "$1" "$2") == "$3" ]]; }
wait_for "web is divided 4/2/2 across m1/m2/m3 (static weights 2:1:1)" 20 is_reps web 422
for i in 1 2 3; do has '"mode": "federated"|"mode":"federated"' M $i get configmap web-config -o json || fail "configmap in m$i"; done
pass "the ConfigMap selected by label is in all three clusters"
M 3 get deployment web -o json > "$D/web-m3.json"
M 1 get deployment web -o json > "$D/web-m1.json"
[[ $(json 'd["metadata"]["labels"].get("served-from","")' < "$D/web-m3.json") == eu && $(json 'd["metadata"]["labels"].get("served-from","-")' < "$D/web-m1.json") == - ]] \
  && grep -q '"hallo"' "$D/web-m3.json" && grep -q ' aus ' "$D/web-m3.json" && ! grep -q '"hallo"' "$D/web-m1.json" \
  && pass "OverridePolicy changed labels, env and program only in the eu cluster" || fail "overrides: $(cat "$D/web-m3.json")"
[[ $(json 'd["metadata"]["labels"]["fed.ak.agent/managed-by"]' < "$D/web-m1.json") == fed && $(json 'd["metadata"]["annotations"]["fed.ak.agent/binding"]' < "$D/web-m1.json") == default/web-deployment ]] \
  && pass "member objects carry the managed-by label and the binding annotation" || fail "labels: $(cat "$D/web-m1.json")"
wait_for "the federation's Deployment shows the global ready count (8/8)" 30 has '^web +8/8' F get deployments
wait_for "ResourceBinding aggregates per-cluster status" 10 has "web-deployment +Deployment +web +web +m1:4,m2:2,m3:2 +8/8 +True" F fed bindings
F fed bindings
F get resourcebinding web-deployment -o json > "$D/rb.json"
[[ $(json '[ (a["clusterName"], a["status"]["readyReplicas"]) for a in d["status"]["aggregatedStatus"] ]' < "$D/rb.json") == "[('m1', 4), ('m2', 2), ('m3', 2)]" ]] \
  && pass "aggregatedStatus lists readyReplicas per cluster" || fail "aggregated: $(cat "$D/rb.json")"
F scale deployment web --replicas 4 >/dev/null
wait_for "scaling the template re-divides the replicas (2/1/1)" 20 is_reps web 211
F scale deployment web --replicas 8 >/dev/null
wait_for "and back to 4/2/2" 20 is_reps web 422
M 2 patch deployment web -p '{"spec":{"replicas":7}}' >/dev/null
wait_for "a hand edit in a member is put back (drift)" 10 is_rep 2 web 2
# 别的字段的漂移（env、标签）：内容哈希没变也改回来
M 2 patch deployment web -p '{"spec":{"template":{"spec":{"env":[{"name":"GREETING","value":"tampered"}]}}},"metadata":{"labels":{"app":"changed"}}}' >/dev/null
untampered() { local o; o=$(M 2 get deployment web -o json); grep -q '"hello"' <<<"$o" && ! grep -q tampered <<<"$o" && [[ $(json 'd["metadata"]["labels"]["app"]' <<<"$o") == web ]]; }
wait_for "hand edits of other fields (env, a label) are put back too (drift on all fields)" 10 untampered
grep -q "web drifted (" "$D/fed.log" && pass "the federation logged which fields drifted" || fail "no drift log"

echo "== ClusterOverridePolicy"
cat > "$D/cop.yaml" <<'EOF'
apiVersion: fed.ak.agent/v1alpha1
kind: ClusterOverridePolicy
metadata: {name: everywhere}
spec:
  resourceSelectors:
  - {apiVersion: apps/v1, kind: Deployment}
  overrideRules:
  - targetCluster: {labelSelector: {matchLabels: {region: eu}}}
    overriders:
      labelsOverrider: [{operator: add, value: {cop: applied}}]
      envOverrider: [{operator: replace, value: [{name: GREETING, value: from-cop}]}]
EOF
F apply -f "$D/cop.yaml" >/dev/null
cop_ok() { local o; o=$(M 3 get deployment web -o json); [[ $(json 'd["metadata"]["labels"].get("cop","")' <<<"$o") == applied ]] && grep -q '"hallo"' <<<"$o" && ! grep -q from-cop <<<"$o"; }
wait_for "a ClusterOverridePolicy adds a label in the eu cluster; the namespace's OverridePolicy, applied after it, wins on env" 20 cop_ok
[[ $(M 1 get deployment web -o json | json 'd["metadata"]["labels"].get("cop","-")') == - ]] && pass "and leaves the other clusters alone" || fail "cop in m1"
F delete clusteroverridepolicy everywhere >/dev/null
wait_for "deleting the ClusterOverridePolicy takes the label away again" 20 eval '[[ $(M 3 get deployment web -o json | json "d[\"metadata\"][\"labels\"].get(\"cop\",\"-\")") == - ]]'

echo "== dependencies (propagateDeps) and policy choice by selector"
cat > "$D/deps.yaml" <<'EOF'
apiVersion: v1
kind: ConfigMap
metadata: {name: app-settings}
data: {MODE: fast}
---
apiVersion: v1
kind: Secret
metadata: {name: app-creds}
stringData: {TOKEN: s3cret}
---
apiVersion: v1
kind: ConfigMap
metadata: {name: unrelated}
data: {X: "1"}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: withdeps, labels: {app: withdeps}}
spec:
  replicas: 1
  template:
    metadata: {labels: {app: withdeps}}
    spec:
      envFrom: [{configMapRef: {name: app-settings}}]
      env: [{name: TOKEN, valueFrom: {secretKeyRef: {name: app-creds, key: TOKEN}}}]
      program: '"MODE" env@ emit'
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: by-label}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, labelSelector: {matchLabels: {app: withdeps}}}]
  placement: {clusterAffinity: {clusterNames: [m1]}}
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: z-withdeps}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, name: withdeps}]
  propagateDeps: true
  placement: {clusterAffinity: {clusterNames: [m2]}}
EOF
F apply -f "$D/deps.yaml" >/dev/null
wait_for "the policy that names the Deployment wins over the one that selects it by label (same priority)" 20 has "withdeps-deployment +Deployment +withdeps +z-withdeps +m2" F fed bindings
deps_in_m2() { M 2 get configmap app-settings >/dev/null 2>&1 && M 2 get secret app-creds >/dev/null 2>&1; }
wait_for "propagateDeps: the ConfigMap and the Secret it uses follow it to m2" 20 deps_in_m2
wlog() { local p; p=$(M 2 get pods -o json | json '[i["metadata"]["name"] for i in d["items"] if i["metadata"].get("labels",{}).get("app")=="withdeps"][0]') && M 2 logs "$p"; }
wait_for "and the pod in m2 sees the value" 30 has "fast" wlog
if M 2 get configmap unrelated >/dev/null 2>&1 || M 1 get configmap app-settings >/dev/null 2>&1; then fail "only the referenced objects go, only to m2"; fi
pass "objects it does not reference stay, and no other cluster gets them"
has '"requiredBy"' F get resourcebinding app-settings-configmap -o json && pass "the ConfigMap's binding says which workload required it" || fail "requiredBy: $(F get resourcebinding app-settings-configmap -o json)"
F delete deployment withdeps >/dev/null
wait_for "deleting the workload removes its dependencies from m2" 30 eval '! M 2 get configmap app-settings >/dev/null 2>&1'
F delete propagationpolicy by-label >/dev/null 2>&1 || true
F delete propagationpolicy z-withdeps >/dev/null 2>&1 || true

echo "== Jobs divided by parallelism and completions, DaemonSets"
cat > "$D/batch.yaml" <<'EOF'
apiVersion: batch/v1
kind: Job
metadata: {name: batch}
spec:
  parallelism: 4
  completions: 8
  template:
    spec: {program: '"done" emit', restartPolicy: Never}
---
apiVersion: apps/v1
kind: DaemonSet
metadata: {name: probe-ds}
spec:
  template:
    metadata: {labels: {app: probe-ds}}
    spec:
      containers: [{name: agent, ports: [{containerPort: 8431}]}]
      program: '"ds" emit'
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: batch}
spec:
  resourceSelectors:
  - {apiVersion: batch/v1, kind: Job, name: batch}
  - {apiVersion: apps/v1, kind: DaemonSet, name: probe-ds}
  placement:
    clusterAffinity: {clusterNames: [m1, m2, m3]}
    replicaScheduling:
      replicaSchedulingType: Divided
      replicaDivisionPreference: Weighted
      weightPreference:
        staticWeightList:
        - {targetCluster: {clusterNames: [m1]}, weight: 2}
        - {targetCluster: {clusterNames: [m2, m3]}, weight: 1}
EOF
F apply -f "$D/batch.yaml" >/dev/null
jobsplit() { for i in 1 2 3; do M $i get job batch -o json 2>/dev/null | json 'str(d["spec"].get("parallelism"))+"/"+str(d["spec"].get("completions"))' 2>/dev/null || echo -; done | tr '\n' ' '; }
wait_for "the Job's parallelism 4 and completions 8 are divided 2:1:1 (2/4 1/2 1/2)" 20 eval '[[ "$(jobsplit)" == "2/4 1/2 1/2 " ]]'
wait_for "the Job's binding counts the succeeded completions of all clusters (8/8)" 60 has "batch-job +Job +batch +batch +m1:2,m2:1,m3:1 +8/8" F fed bindings
dsall() { for i in 1 2 3; do M $i get daemonset probe-ds -o json >/dev/null 2>&1 || return 1; done; }
wait_for "the DaemonSet is not divided: every selected cluster gets one" 20 dsall
wait_for "and its binding sums numberReady over the clusters (6/6, two nodes each)" 40 has "probe-ds-daemonset .* 6/6" F fed bindings

echo "== custom resources"
curl_f() { curl -s --noproxy '*' -H "Authorization: Bearer $TF" -H 'Content-Type: application/json' "$@"; }
curl_f -X POST "http://$FED/apis/apiextensions.k8s.io/v1/customresourcedefinitions" -d '{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition","metadata":{"name":"agenttasks.ak.example.com"},"spec":{"group":"ak.example.com","scope":"Namespaced","names":{"plural":"agenttasks","singular":"agenttask","kind":"AgentTask"},"versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":{"type":"object","properties":{"spec":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}}}]}}' >/dev/null
curl_f -X POST "http://$FED/apis/ak.example.com/v1/namespaces/default/agenttasks" -d '{"apiVersion":"ak.example.com/v1","kind":"AgentTask","metadata":{"name":"nightly"},"spec":{"goal":"summarize the logs","replicas":4}}' >/dev/null
cat > "$D/cr.yaml" <<'EOF'
apiVersion: fed.ak.agent/v1alpha1
kind: ClusterPropagationPolicy
metadata: {name: agenttask-crd}
spec:
  resourceSelectors: [{apiVersion: apiextensions.k8s.io/v1, kind: CustomResourceDefinition, name: agenttasks.ak.example.com}]
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: agenttasks}
spec:
  resourceSelectors: [{apiVersion: ak.example.com/v1, kind: AgentTask}]
  placement: {replicaScheduling: {replicaSchedulingType: Divided}}
EOF
F apply -f "$D/cr.yaml" >/dev/null
cr_reps() { for i in 1 2 3; do curl_m $i "http://${API[$i]}/apis/ak.example.com/v1/namespaces/default/agenttasks/nightly" | json 'd["spec"]["replicas"]' 2>/dev/null || true; done | tr -d '\n'; }
wait_for "the CRD reaches every member and the custom resource's spec.replicas is divided 2/1/1" 30 eval '[[ $(cr_reps) == 211 ]]'

echo "== conflicts"
M 2 create configmap shared --from-literal owner=m2 >/dev/null
cat > "$D/shared.yaml" <<'EOF'
apiVersion: v1
kind: ConfigMap
metadata: {name: shared}
data: {owner: federation}
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: shared}
spec:
  resourceSelectors: [{apiVersion: v1, kind: ConfigMap, name: shared}]
  placement: {clusterAffinity: {clusterNames: [m1, m2]}}
EOF
F apply -f "$D/shared.yaml" >/dev/null
wait_for "an object the federation does not own is reported as a conflict" 15 has "shared-configmap .*m2: conflict: .*not managed by federation" F fed bindings
has '"owner": "m2"|"owner":"m2"' M 2 get configmap shared -o json && has '"owner": "federation"|"owner":"federation"' M 1 get configmap shared -o json \
  && pass "the conflicting object in m2 is left alone, m1 got the federation's copy" || fail "conflict content"
sed -i 's/^  placement: {clusterAffinity: {clusterNames: \[m1, m2\]}}/  conflictResolution: Overwrite\n  placement: {clusterAffinity: {clusterNames: [m1, m2]}}/' "$D/shared.yaml"
F apply -f "$D/shared.yaml" >/dev/null
wait_for "conflictResolution: Overwrite takes the object over" 15 has '"owner": "federation"|"owner":"federation"' M 2 get configmap shared -o json
# 策略改坏了（解析不了）：保留上一次的调度结果，不删成员里的对象
sed 's/^  conflictResolution: Overwrite/  conflictResolution: Sometimes/' "$D/shared.yaml" | F apply -f - >/dev/null
wait_for "an invalid policy keeps the last placement instead of deleting the objects" 15 has "shared-configmap .* m1,m2 .*PropagationPolicy shared is invalid; keeping the last placement" F fed bindings
has '"owner": "federation"|"owner":"federation"' M 1 get configmap shared -o json && has 'conflictResolution: Unsupported value' F get propagationpolicy shared -o json \
  && pass "the objects stay and the policy's status says what is wrong" || fail "invalid policy: $(F get propagationpolicy shared -o json)"
F apply -f "$D/shared.yaml" >/dev/null
wait_for "fixing the policy schedules again" 15 has "shared-configmap .* m1,m2 +2/2 +True *$" F fed bindings

echo "== failover and recovery"
cat > "$D/api.yaml" <<'EOF'
apiVersion: apps/v1
kind: Deployment
metadata: {name: api, labels: {app: api}}
spec:
  replicas: 3
  template:
    metadata: {labels: {app: api}}
    spec:
      fuel: 20000
      containers: [{name: agent, ports: [{containerPort: 8081}]}]
      program: |
        "api on " emit node emit
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: api}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, name: api}]
  placement:
    replicaScheduling: {replicaSchedulingType: Divided}
  failover: {tolerationSeconds: 4, purgeMode: Graciously, recovery: Stay}
EOF
F apply -f "$D/api.yaml" >/dev/null
wait_for "api is divided 1/1/1" 20 is_reps api 111
wait_for "all api replicas are ready" 20 has "api-deployment .* 3/3" F fed bindings
sleep 2 # m2 的状态快照每秒写一次：等它把 api 写进磁盘再杀
kill "${APID[2]}"; wait "${APID[2]}" 2>/dev/null || true
wait_for "the federation sees m2 as not Ready" 15 has "m2 +False .*unreachable" F fed clusters
has "m1:4,m2:2,m3:2" F fed bindings && pass "within tolerationSeconds the replicas stay where they are" || fail "toleration: $(F fed bindings)"
wait_for "after tolerationSeconds web moves m2's share: m1 5, m3 3" 20 is_reps web 53
wait_for "the moved replicas become ready (8/8 on m1 + m3)" 30 has "web-deployment .* m1:5,m3:3 +8/8" F fed bindings
F get resourcebinding web-deployment -o json > "$D/rb2.json"
[[ $(json 'd["status"]["gracefulEvictionTasks"][0]["fromCluster"]' < "$D/rb2.json") == m2 ]] \
  && pass "a graceful eviction task records m2's old share" || fail "eviction task: $(cat "$D/rb2.json")"
wait_for "api (recovery: Stay) runs on m1 and m3 only" 20 has "api-deployment .* m1:2,m3:1|api-deployment .* m1:1,m3:2" F fed bindings
F fed bindings
start_member 2
wait_for "m2 is Ready again after its control plane restarts" 30 has "m2 +True +2/2" F fed clusters
wait_for "web (recovery: Return) moves back: 4/2/2" 30 is_reps web 422
gone() { ! M "$@" >/dev/null 2>&1; }
wait_for "api (recovery: Stay) stays away from m2 and its old copy there is purged" 30 gone 2 get deployment api
has "m2: deleted /apis/apps/v1/namespaces/default/deployments/api" cat "$D/fed.log" && pass "the federation deleted the evicted copy in m2" || fail "purge log"
has 'evictedClusters.*m2' F get resourcebinding api-deployment -o json && has "api-deployment .*m1:.,m3:. +3/3" F fed bindings \
  && pass "the api binding keeps m2 in evictedClusters" || fail "stay: $(F get resourcebinding api-deployment -o json)"
no_tasks() { [[ $(F get resourcebinding web-deployment -o json | json 'len(d["status"]["gracefulEvictionTasks"])') == 0 ]]; }
wait_for "the web eviction task is gone after recovery" 15 no_tasks
wait_for "web is 8/8 ready again across the three clusters" 30 has "web-deployment .* m1:4,m2:2,m3:2 +8/8" F fed bindings

echo "== multi-cluster services (ServiceExport / ServiceImport, clusterset.local, gateways)"
cat > "$D/greeter.yaml" <<'EOF'
apiVersion: apps/v1
kind: Deployment
metadata: {name: greeter, labels: {app: greeter}}
spec:
  replicas: 0
  template:
    metadata: {labels: {app: greeter}}
    spec:
      fuel: 20000
      program: |
        "REQUEST_METHOD" env@ " " cat "REQUEST_PATH" env@ cat " [" cat "REQUEST" env@ cat "] served by " cat node cat " for " cat "CALLER" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: greeter}
spec:
  selector: {app: greeter}
  ports: [{name: http, port: 80, targetPort: 8080}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: private, labels: {app: private}}
spec:
  replicas: 0
  template:
    metadata: {labels: {app: private}}
    spec: {program: "\"secret\" emit"}
---
apiVersion: v1
kind: Service
metadata: {name: private}
spec:
  selector: {app: private}
  ports: [{port: 80}]
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: greeter}
spec:
  resourceSelectors:
  - {apiVersion: apps/v1, kind: Deployment, name: greeter}
  - {apiVersion: v1, kind: Service, name: greeter}
  - {apiVersion: apps/v1, kind: Deployment, name: private}
  - {apiVersion: v1, kind: Service, name: private}
  placement: {clusterAffinity: {clusterNames: [m1]}}
EOF
F apply -f "$D/greeter.yaml" >/dev/null
wait_for "greeter's Service and Deployment are only in m1" 20 has "greeter" M 1 get services
has "greeter" M 3 get services && fail "greeter must not be in m3"
CIP=$(M 1 get service greeter -o json | json 'd["spec"]["clusterIP"]')
F patch service greeter -p '{"metadata":{"labels":{"tier":"edge"}}}' >/dev/null
wait_for "an update to the Service reaches m1" 15 has '"tier": "edge"|"tier":"edge"' M 1 get service greeter -o json
[[ $(M 1 get service greeter -o json | json 'd["spec"]["clusterIP"]') == "$CIP" ]] && pass "m1 keeps the ClusterIP it allocated ($CIP)" || fail "clusterIP changed"
printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: greeter}\n' | M 1 apply -f - >/dev/null
for i in 2 3; do
  wait_for "m$i got a ServiceImport for default/greeter exported by m1" 20 has '"cluster": "m1"|"cluster":"m1"' M $i get serviceimport greeter -o json
done
VIP=$(M 3 get serviceimport greeter -o json | json 'd["spec"]["ips"][0]')
[[ $VIP == 10.96.255.* && $(M 2 get serviceimport greeter -o json | json 'd["spec"]["ips"][0]') == "$VIP" ]] \
  && pass "the clusterset IP $VIP is the same in every member" || fail "vip $VIP"
wait_for "ServiceExport status says Exported" 10 has '"exported": "True"|"exported":"True"' M 1 get serviceexport greeter -o json
for i in 2 3; do
  has "^A $VIP" python3 scripts/dnsq.py "${DNS[$i]}" greeter.default.svc.clusterset.local A \
    && pass "m$i's cluster DNS answers greeter.default.svc.clusterset.local with $VIP" || fail "dns m$i: $(python3 scripts/dnsq.py "${DNS[$i]}" greeter.default.svc.clusterset.local A)"
done
has "NXDOMAIN" python3 scripts/dnsq.py "${DNS[3]}" nothing.default.svc.clusterset.local A && pass "unknown clusterset names are NXDOMAIN" || fail "nxdomain"
cat > "$D/client.yaml" <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: cs-client, labels: {role: client}}
spec:
  caps: [call, http]
  program: |
    "greeter.default.svc.clusterset.local" "hi from m3" call emit
    " | " emit
    "GET" "http://greeter.default.svc.clusterset.local/hello" "" http emit
EOF
M 3 apply -f "$D/client.yaml" >/dev/null
wait_for "an agent in m3 calls greeter in m1 by its clusterset name (call)" 40 has "\[hi from m3\] served by m1-[ab] for m3:m3-[ab]/task-" M 3 logs cs-client
has "GET /hello \[\] served by m1-[ab]" M 3 logs cs-client && pass "and over http to the clusterset IP" || fail "http: $(M 3 logs cs-client)"
M 3 logs cs-client; echo
has "clusterset.route.*default/greeter -> cluster m1 via its federation gateway" M 3 describe pod cs-client && pass "m3 routed through m1's federation gateway" || fail "route event: $(M 3 describe pod cs-client)"
# 网关：用联邦给 m2 签的证书直接访问 m1 的网关
M 2 get secret fed-gateway -n fed-system -o json > "$D/gw2.json"
for k in tls.crt ca.crt; do json "__import__('base64').b64decode(d['data']['$k']).decode()" < "$D/gw2.json" > "$D/gw2-$k"; done
# 私钥是 m2 自己生成的（联邦只签 CSR），在 m2 的 fed-system/fed-gateway-key 里
M 2 get secret fed-gateway-key -n fed-system -o json | json "__import__('base64').b64decode(d['data']['tls.key']).decode()" > "$D/gw2-tls.key"
GW1="m1.gateway.fed.ak.agent:${GWY[1]##*:}"
gcurl() { curl -s --noproxy '*' --max-time 30 --resolve "$GW1:127.0.0.1" --cacert "$D/gw2-ca.crt" "$@"; }
out=$(gcurl --cert "$D/gw2-tls.crt" --key "$D/gw2-tls.key" "https://$GW1/v1/http/default/greeter/through-the-gateway") || true
grep -q "GET /through-the-gateway \[\] served by m1-" <<<"$out" && pass "HTTP through m1's gateway with m2's federation certificate" || fail "gateway http: $out"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 -subj "/CN=m2" \
  -keyout "$D/rogue.key" -out "$D/rogue.crt" 2>/dev/null
if gcurl --cert "$D/rogue.crt" --key "$D/rogue.key" -o /dev/null "https://$GW1/healthz"; then fail "a certificate from another CA must be refused"; fi
pass "a client certificate from another CA is refused by the gateway"
if gcurl -o /dev/null "https://$GW1/healthz"; then fail "a client without a certificate must be refused"; fi
pass "a client without a certificate is refused"
has "refused a connection" cat "$D/m1.log" && pass "the gateway logs the refused handshakes" || fail "gateway log"
if curl -s --noproxy '*' --max-time 10 --cacert "$D/m3-tls/ca.crt" --cert "$D/gw2-tls.crt" --key "$D/gw2-tls.key" --resolve "m3.gateway.fed.ak.agent:${GWY[1]##*:}:127.0.0.1" "https://m3.gateway.fed.ak.agent:${GWY[1]##*:}/healthz" >/dev/null; then
  fail "m1's gateway must not pass as m3"
fi
out=$(curl -s --noproxy '*' --max-time 10 --cacert "$D/gw2-ca.crt" --cert "$D/gw2-tls.crt" --key "$D/gw2-tls.key" --resolve "m3.gateway.fed.ak.agent:${GWY[1]##*:}:127.0.0.1" "https://m3.gateway.fed.ak.agent:${GWY[1]##*:}/healthz" 2>&1) && fail "m1's certificate must not verify as m3: $out"
pass "m1's gateway certificate does not verify under m3's name"
out=$(gcurl --cert "$D/gw2-tls.crt" --key "$D/gw2-tls.key" -w ' %{http_code}' "https://$GW1/v1/http/default/private/") || true
[[ $out == *"not exported"*403 ]] && pass "a Service that is not exported is 403 at the gateway" || fail "private: $out"
# NetworkPolicy in m1：只放行 role=client 的调用方（跨集群时按调用方 Pod 的标签和同名命名空间）
cat > "$D/np.yaml" <<'EOF'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: greeter-clients}
spec:
  podSelector: {matchLabels: {app: greeter}}
  policyTypes: [Ingress]
  ingress:
  - from: [{podSelector: {matchLabels: {role: client}}}]
EOF
M 1 apply -f "$D/np.yaml" >/dev/null
sed 's/name: cs-client, labels: {role: client}/name: cs-client2, labels: {role: client}/' "$D/client.yaml" | M 3 apply -f - >/dev/null
sed 's/name: cs-client, labels: {role: client}/name: cs-stranger, labels: {role: other}/' "$D/client.yaml" | M 3 apply -f - >/dev/null
wait_for "a role=client pod in m3 is allowed by m1's NetworkPolicy" 40 has "\[hi from m3\] served by m1-" M 3 logs cs-client2
wait_for "a pod without role=client is denied by m1's NetworkPolicy" 40 has "denied by NetworkPolicy" M 3 describe pod cs-stranger
has "m3/default/cs-stranger -> default/greeter: service default/greeter: ingress on port 8080 denied by NetworkPolicy" M 1 events \
  && pass "m1 recorded the denial with the caller's cluster, namespace and pod" || fail "deny event: $(M 1 events | grep clusterset | tail -3)"
M 1 delete networkpolicy greeter-clients >/dev/null
# 导出方没了：ServiceImport 跟着删掉
M 1 delete serviceexport greeter >/dev/null
wait_for "removing the ServiceExport removes the ServiceImports" 20 gone 3 get serviceimport greeter
printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: greeter}\n' | M 1 apply -f - >/dev/null
wait_for "re-exporting brings it back" 20 has "$VIP" M 3 get serviceimport greeter -o json

echo "== RBAC, NetworkPolicy and AI agent Hook propagation"
cat > "$D/platform.yaml" <<'EOF'
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata: {name: agent-reader}
rules:
- {apiGroups: [""], resources: [pods, services], verbs: [get, list]}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: {name: agent-readers, namespace: default}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: agent-reader}
subjects: [{kind: ServiceAccount, name: default, namespace: default}]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: audit-only, namespace: default}
spec:
  podSelector: {matchLabels: {app: audit}}
  policyTypes: [Ingress]
---
apiVersion: fed.ak.agent/v1alpha1
kind: ClusterPropagationPolicy
metadata: {name: platform}
spec:
  resourceSelectors:
  - {apiVersion: rbac.authorization.k8s.io/v1, kind: ClusterRole, name: agent-reader}
  - {apiVersion: rbac.authorization.k8s.io/v1, kind: RoleBinding, namespace: default, name: agent-readers}
  - {apiVersion: networking.k8s.io/v1, kind: NetworkPolicy, name: audit-only}
  - {apiVersion: ak.agent/v1, kind: Hook, name: audit}
EOF
F apply -f "$D/platform.yaml" >/dev/null
platform_in() { M "$1" get clusterrole agent-reader >/dev/null 2>&1 && M "$1" get rolebinding agent-readers >/dev/null 2>&1 && M "$1" get networkpolicy audit-only >/dev/null 2>&1; }
hook_in() { curl_m "$1" "http://${API[$1]}/hooks" | grep -q "fed\.fed\.$HOOK\.audit"; }
HOOK=$(printf '"exit " emit "TASK" env@ emit' | F hook add task.exit - --owner audit | grep -o '[0-9]\+' | head -1)
for i in 1 2 3; do
  wait_for "m$i got the ClusterRole, RoleBinding and NetworkPolicy" 20 platform_in $i
  wait_for "m$i installed the federation's task.exit Hook on its nodes" 20 has "fed\.fed\.$HOOK\.audit" curl_m $i "http://${API[$i]}/hooks"
done
has '"status":"ok"' curl_m 1 "http://${API[1]}/hooks" && pass "the propagated Hook reports ok from the nodes" || fail "hook install: $(curl_m 1 "http://${API[1]}/hooks")"
has "hook-$HOOK +Hook +audit +platform +m1,m2,m3 +3/3 +True" F fed bindings -A && pass "the Hook's ClusterResourceBinding is applied in 3 clusters" || fail "hook binding: $(F fed bindings -A)"
F get clusterresourcebindings -o json > "$D/crb.json"
[[ $(json 'sorted(i["spec"]["resource"]["kind"] for i in d["items"])' < "$D/crb.json") == "['ClusterRole', 'CustomResourceDefinition', 'Hook']" \
  && $(F get resourcebindings -n fed-system -o json | json 'len(d["items"])') == 0 ]] \
  && pass "cluster-scoped resources and Hooks get ClusterResourceBindings (none left in fed-system)" || fail "crb: $(cat "$D/crb.json")"
F hook rm "$HOOK" >/dev/null
for i in 1 2 3; do
  wait_for "removing the Hook in the federation removes it from m$i" 20 eval "! hook_in $i"
done

echo "== unjoin"
out=$(F fed unjoin m3 2>&1) || fail "unjoin: $out"
grep -q "cluster m3 left" <<<"$out" && pass "akctl fed unjoin m3 waits until the cluster is gone" || fail "unjoin: $out"
has "m3" F fed clusters && fail "m3 still listed: $(F fed clusters)"
pass "m3 is no longer a member"
left=$(curl_m 3 "http://${API[3]}/apis/apps/v1/deployments?labelSelector=fed.ak.agent%2Fmanaged-by%3Dfed" | json 'len(d["items"])')
left2=$(curl_m 3 "http://${API[3]}/api/v1/configmaps?labelSelector=fed.ak.agent%2Fmanaged-by%3Dfed" | json 'len(d["items"])')
[[ $left == 0 && $left2 == 0 ]] && pass "m3 has no objects managed by the federation any more" || fail "leftovers in m3: $left deployments, $left2 configmaps"
has "fed.fed" curl_m 3 "http://${API[3]}/hooks" && fail "hook left in m3"
M 3 get serviceimport greeter >/dev/null 2>&1 && fail "ServiceImport left in m3"
M 3 get secret fed-gateway -n fed-system >/dev/null 2>&1 && fail "gateway certificate left in m3"
pass "m3's ServiceImports, Hooks and gateway certificate are gone"
wait_for "web runs on m1 and m2 only: 5/3 (weights 2:1)" 20 has "web-deployment .* m1:5,m2:3 " F fed bindings
F fed bindings
F fed clusters
echo "ALL $N CHECKS PASSED"
