#!/usr/bin/env bash
# 工作负载、调度、网络和 kubectl 的补充功能测试（官方 kubectl 对 akd；端口 15200–15399）：
# exec / attach / cp / port-forward 的老 SPDY/3.1 升级方式、kubectl cp 二进制文件、
# 调度门（schedulingGates）、Pod overhead、StatefulSet 的 ordinals.start、Gateway API（GatewayClass、
# Gateway、HTTPRoute）、NetworkPolicy 的协议和 endPort、EndpointSlice 的拓扑提示。
# 没有 kubectl 时跳过。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
API=127.0.0.1:15243
PLAIN=127.0.0.1:15280
GW=127.0.0.1:15200
T=target/k8s-work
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
curlq() { curl -s --noproxy '*' -m 10 "$@"; }

cargo build --release -q
rm -rf $T
mkdir -p $T
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" > $T/tokens.csv
scripts/gen-cert.sh $T/tls 127.0.0.1 >/dev/null
./target/release/akd --api $PLAIN --nodes $GW --token-file $T/tokens.csv \
  --https $API --tls-cert $T/tls/server.crt --tls-key $T/tls/server.key \
  --gateway-address 127.0.152.1 \
  2>$T/akd.log &
PIDS+=($!)
sleep 0.5
for n in work-a work-b; do
  ./target/release/ak-node-sim --name $n --server $GW --disk $T/disk-$n 2>/dev/null &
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

echo "== exec / attach / cp / port-forward over the legacy SPDY/3.1 upgrade"
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: spdy-web}
spec:
  containers:
  - name: agent
    ports: [{containerPort: 8090}]
    volumeMounts: [{name: scratch, mountPath: /data}]
  volumes: [{name: scratch, emptyDir: {}}]
  env: [{name: GREETING, value: hello}]
  program: |
    "REQUEST_METHOD" env@ " " cat "REQUEST_PATH" env@ cat " body=" cat "REQUEST" env@ cat emit
POD
wait_for "the SPDY target pod is Running" 30 has "spdy-web +[0-9]+/[0-9]+ +Running" kubectl get pod spdy-web
export SPDY="env KUBECTL_REMOTE_COMMAND_WEBSOCKETS=false KUBECTL_PORT_FORWARD_WEBSOCKETS=false"
out=$($SPDY kubectl -v=8 exec spdy-web -- '"GREETING" env@ emit' 2>$T/spdy-exec.log) || true
[[ $out == hello* ]] && grep -qi "SPDY/3.1" $T/spdy-exec.log \
  && pass "kubectl exec over SPDY/3.1 runs the command and streams stdout" || fail "spdy exec: $out $(tail -5 $T/spdy-exec.log)"
has "^piped" bash -c "echo piped | $SPDY kubectl exec -i spdy-web -- '\"STDIN\" env@ emit'" \
  && pass "kubectl exec -i over SPDY passes stdin (FIN ends it)" || fail "spdy exec -i"
rc=0; $SPDY kubectl exec spdy-web -- 'nosuchword' >/dev/null 2>&1 || rc=$?
[[ $rc -eq 1 ]] && pass "a failing exec over SPDY exits non-zero (Status on the error stream)" || fail "spdy exit code $rc"
REPL='"ready" emit cr begin stdin@ dup len 0 = if drop 1 else "> " swap cat emit 0 then until "bye" emit'
out=$(python3 scripts/drive.py "$SPDY kubectl exec -i spdy-web -- '$REPL'" '?ready' '>alpha' '?> alpha' '>beta' '?> beta' '.' '?bye'); rc=$?
[[ $rc == 0 ]] && pass "kubectl exec -i over SPDY answers each line while the command runs" || fail "spdy repl: rc=$rc $out"
out=$(python3 scripts/drive.py --pty "$SPDY kubectl exec -it spdy-web -- '$REPL'" '?ready' '>hi\r' '?> hi' '>xy\x7fz\r' '?> xz' '.' '?bye'); rc=$?
[[ $rc == 0 ]] && pass "kubectl exec -it over SPDY: terminal echo, line editing, resize stream, Ctrl-D" || fail "spdy tty: rc=$rc $(printf '%q' "$out")"
rc=0; out=$(printf '"pi" "ped" cat emit\nexit 4\n' | $SPDY kubectl exec -i spdy-web -- sh 2>&1) || rc=$?
[[ $rc == 4 && $out == piped* ]] && pass "kubectl exec -i POD -- sh over SPDY with an exit code" || fail "spdy sh: rc=$rc $out"
mkdir -p $T/cp && echo "over spdy" > $T/cp/note.txt
$SPDY kubectl cp $T/cp/note.txt spdy-web:/data/note.txt && has "^over spdy" kubectl exec spdy-web -- '"/data/note.txt" file@ emit' \
  && $SPDY kubectl cp spdy-web:/data/note.txt $T/cp/back.txt >/dev/null 2>&1 && [[ $(cat $T/cp/back.txt) == "over spdy" ]] \
  && pass "kubectl cp both ways over SPDY" || fail "spdy cp: $(ls $T/cp)"
( $SPDY kubectl port-forward pod/spdy-web 15290:8090 > $T/pf.log 2>&1 & echo $! > $T/pf.pid )
wait_for "kubectl port-forward over SPDY listens" 10 grep -q "Forwarding from 127.0.0.1:15290 -> 8090" $T/pf.log
has "^GET /hello body=$" curlq http://127.0.0.1:15290/hello && has "^POST /echo body=abc$" curlq -d abc http://127.0.0.1:15290/echo \
  && pass "kubectl port-forward over SPDY/3.1 carries HTTP requests" || fail "spdy pf: $(cat $T/pf.log)"
kill "$(cat $T/pf.pid)" 2>/dev/null || true
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: spdy-repl}
spec:
  containers: [{name: agent, stdin: true}]
  program: |
    "waiting" emit cr begin stdin@ dup len 0 = if drop 1 else "got " swap cat emit 0 then until "bye" emit
POD
wait_for "the attach target is Running" 30 has "spdy-repl +[0-9]+/[0-9]+ +Running" kubectl get pod spdy-repl
out=$(python3 scripts/drive.py "$SPDY kubectl attach -i spdy-repl" '>one' '?got one' '!'); rc=$?
[[ $rc == 0 ]] && pass "kubectl attach -i over SPDY feeds the pod's stdin and streams its output" || fail "spdy attach: rc=$rc $out"

echo "== Gateway API: GatewayClass, Gateway, HTTPRoute"
has "gatewayclasses +gc +gateway.networking.k8s.io/v1 +false +GatewayClass" kubectl api-resources \
  && has "httproutes +gateway.networking.k8s.io/v1 +true +HTTPRoute" kubectl api-resources \
  && pass "api-resources lists the Gateway API kinds" || fail "gateway discovery: $(kubectl api-resources 2>&1 | grep -i gateway)"
for app in a b canary; do
kubectl apply -f - >/dev/null <<Y
apiVersion: apps/v1
kind: Deployment
metadata: {name: gw-$app}
spec:
  replicas: 1
  selector: {matchLabels: {app: gw-$app}}
  template:
    metadata: {labels: {app: gw-$app}}
    spec:
      containers: [{name: agent, ports: [{containerPort: 8080}]}]
      program: |
        "$app " "REQUEST_METHOD" env@ cat " " cat "REQUEST_PATH" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: gw-$app}
spec:
  selector: {app: gw-$app}
  ports: [{name: http, port: 80, targetPort: 8080}]
Y
done
scripts/gen-cert.sh $T/gwtls gw.example.com >/dev/null
kubectl create secret tls gw-cert --cert=$T/gwtls/server.crt --key=$T/gwtls/server.key >/dev/null
kubectl apply -f - >/dev/null <<'Y'
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata: {name: akd}
spec: {controllerName: ak.agent/gateway-controller}
---
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata: {name: someone-else}
spec: {controllerName: example.com/other}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: web}
spec:
  gatewayClassName: akd
  listeners:
  - {name: http, port: 15300, protocol: HTTP}
  - name: https
    port: 15301
    protocol: HTTPS
    hostname: gw.example.com
    tls: {certificateRefs: [{name: gw-cert}]}
  - {name: other, port: 15302, protocol: HTTP, hostname: "*.other.test", allowedRoutes: {namespaces: {from: All}}}
  - {name: tcp, port: 15303, protocol: TCP}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: main}
spec:
  parentRefs: [{name: web, sectionName: http}, {name: web, sectionName: https}]
  rules:
  - matches: [{path: {type: PathPrefix, value: /api}}]
    backendRefs: [{name: gw-a, port: 80, weight: 3}, {name: gw-b, port: 80, weight: 1}]
  - matches: [{path: {type: PathPrefix, value: /api}, headers: [{name: X-Canary, value: "yes"}]}]
    backendRefs: [{name: gw-canary, port: 80}]
  - matches: [{path: {type: Exact, value: /old}}]
    filters: [{type: RequestRedirect, requestRedirect: {path: {type: ReplaceFullPath, replaceFullPath: /new}, statusCode: 301}}]
  - matches: [{path: {type: PathPrefix, value: /v1}}]
    filters:
    - {type: URLRewrite, urlRewrite: {path: {type: ReplacePrefixMatch, replacePrefixMatch: /v2}}}
    - {type: ResponseHeaderModifier, responseHeaderModifier: {set: [{name: X-Served-By, value: akd-gateway}]}}
    backendRefs: [{name: gw-b, port: 80}]
  - matches: [{path: {type: RegularExpression, value: "/items/[0-9]+"}, method: DELETE}]
    backendRefs: [{name: gw-canary, port: 80}]
  - matches: [{path: {type: PathPrefix, value: /q}, queryParams: [{name: v, value: "2"}]}]
    backendRefs: [{name: gw-b, port: 80}]
  - matches: [{path: {type: PathPrefix, value: /missing}}]
    backendRefs: [{name: nope, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: wrong-host, namespace: team}
spec:
  parentRefs: [{name: web, namespace: default, sectionName: http}]
  rules: [{backendRefs: [{name: gw-a, port: 80}]}]
Y
wait_for "the gateway backends are Running" 40 bash -c '[[ $(kubectl get pods -l "app in (gw-a,gw-b,gw-canary)" --no-headers | grep -c Running) -eq 3 ]]'
wait_for "GatewayClass akd is Accepted, the other class is left alone" 10 bash -c \
  '[[ $(kubectl get gc akd -o jsonpath="{.status.conditions[?(@.type==\"Accepted\")].status}") == True && -z $(kubectl get gc someone-else -o jsonpath="{.status.conditions}") ]]'
wait_for "the Gateway is Accepted and gets its address" 10 bash -c \
  '[[ $(kubectl get gtw web -o jsonpath="{.status.addresses[0].value} {.status.conditions[?(@.type==\"Accepted\")].status}") == "127.0.152.1 True" ]]'
has 'UnsupportedProtocol' kubectl get gtw web -o jsonpath='{.status.listeners[3].conditions[?(@.type=="Accepted")].reason}' \
  && has '^False$' kubectl get gtw web -o jsonpath='{.status.conditions[?(@.type=="Programmed")].status}' \
  && has '^1 1 0$' kubectl get gtw web -o jsonpath='{.status.listeners[0].attachedRoutes} {.status.listeners[1].attachedRoutes} {.status.listeners[2].attachedRoutes}' \
  && pass "listener status: the TCP listener is UnsupportedProtocol, attachedRoutes per listener" || fail "listener status: $(kubectl get gtw web -o jsonpath='{.status}')"
has "^Accepted ResolvedRefs$" kubectl get httproute main -o jsonpath='{.status.parents[0].conditions[0].reason} {.status.parents[0].conditions[1].type}' \
  && has "^BackendNotFound$" kubectl get httproute main -o jsonpath='{.status.parents[0].conditions[?(@.type=="ResolvedRefs")].reason}' \
  && has "^NotAllowedByListeners$" kubectl -n team get httproute wrong-host -o jsonpath='{.status.parents[0].conditions[?(@.type=="Accepted")].reason}' \
  && pass "HTTPRoute parents: Accepted, BackendNotFound for a missing Service, NotAllowedByListeners across namespaces" \
  || fail "route status: $(kubectl get httproute main -o jsonpath='{.status}') $(kubectl -n team get httproute wrong-host -o jsonpath='{.status}')"
has "PathPrefix" kubectl get httproute main -o jsonpath='{.spec.rules[0].matches[0].path.type}' && has '^1$' kubectl get httproute main -o jsonpath='{.spec.rules[1].backendRefs[0].weight}' \
  && pass "HTTPRoute defaults (weight 1)" || fail "route defaults"
G=http://127.0.152.1:15300
out=$(for i in 1 2 3 4 5 6 7 8; do curlq $G/api/x; echo; done)
[[ $(grep -c '^a GET' <<<"$out") -eq 6 && $(grep -c '^b GET' <<<"$out") -eq 2 ]] \
  && pass "backendRefs weights 3:1 split eight requests 6/2" || fail "weights: $out"
has "^canary GET" curlq -H 'X-Canary: yes' $G/api/x && pass "a header match takes precedence over the plain prefix" || fail "canary: $(curlq -H 'X-Canary: yes' $G/api/x)"
has "^HTTP/1.1 301" curl -s --noproxy '*' -m 10 -i $G/old && has "Location: http://127.0.152.1:15300/new" curl -s --noproxy '*' -m 10 -i $G/old \
  && pass "RequestRedirect answers 301 with the rewritten Location" || fail "redirect: $(curl -s --noproxy '*' -i $G/old)"
out=$(curl -s --noproxy '*' -m 10 -i "$G/v1/users?id=7")
grep -q "X-Served-By: akd-gateway" <<<"$out" && grep -q "^b GET /v2/users?id=7" <<<"$out" \
  && pass "URLRewrite ReplacePrefixMatch and ResponseHeaderModifier" || fail "rewrite: $out"
has "^canary DELETE" curlq -X DELETE $G/items/42 && has "no matching HTTPRoute rule" curlq -X DELETE $G/items/x \
  && has "no matching HTTPRoute rule" curlq $G/items/42 \
  && pass "RegularExpression path plus method match" || fail "regex: $(curlq -X DELETE $G/items/42)"
has "^b GET" curlq "$G/q?v=2" && has "no matching" curlq "$G/q?v=3" && pass "queryParams match" || fail "query: $(curlq "$G/q?v=2")"
has "service default/nope not found" curl -s --noproxy '*' -m 10 -i $G/missing && has "^HTTP/1.1 500" curl -s --noproxy '*' -m 10 -i $G/missing \
  && pass "a backendRef to a missing Service answers 500" || fail "missing backend: $(curl -s --noproxy '*' -i $G/missing)"
has "^a GET" curl -s --noproxy '*' -m 10 --resolve gw.example.com:15301:127.0.152.1 --cacert $T/gwtls/ca.crt https://gw.example.com:15301/api/z \
  && pass "the HTTPS listener terminates TLS with the Secret's certificate (SNI gw.example.com)" \
  || fail "https listener: $(curl -sv --noproxy '*' -m 10 --resolve gw.example.com:15301:127.0.152.1 --cacert $T/gwtls/ca.crt https://gw.example.com:15301/api/z 2>&1 | tail -5)"
has "no matching HTTPRoute rule|no listener" curlq -H 'Host: a.other.test' http://127.0.152.1:15302/api/x && pass "a listener without attached routes answers 404" || fail "other listener"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: other, namespace: team}
spec:
  parentRefs: [{name: web, namespace: default, sectionName: other}]
  hostnames: ["x.other.test"]
  rules: [{backendRefs: [{name: gw-team, port: 80}]}]
---
apiVersion: v1
kind: Service
metadata: {name: gw-team, namespace: team}
spec:
  selector: {app: gw-team}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Pod
metadata: {name: gw-team, namespace: team, labels: {app: gw-team}}
spec:
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "team " "REQUEST_METHOD" env@ cat emit
Y
wait_for "the team backend is Running" 30 has "gw-team +[0-9]+/[0-9]+ +Running" kubectl -n team get pod gw-team
wait_for "a route from another namespace attaches to a listener with from: All" 10 bash -c \
  '[[ $(kubectl get gtw web -o jsonpath="{.status.listeners[2].attachedRoutes}") == 1 ]]'
has "^team GET" curlq -H 'Host: x.other.test' http://127.0.152.1:15302/ && has "no matching HTTPRoute rule" curlq -H 'Host: y.other.test' http://127.0.152.1:15302/ && pass "the route's hostnames restrict which hosts it serves" || fail "route hostnames"
kubectl delete gtw web >/dev/null
wait_for "deleting the Gateway closes its listeners" 10 bash -c '! curl -s --noproxy "*" -m 2 http://127.0.152.1:15300/api/x >/dev/null'

echo "== scheduling gates"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: gated}
spec:
  schedulingGates: [{name: example.com/quota}, {name: example.com/review}]
  program: |
    "ungated" emit
Y
sleep 1
has "gated +0/1 +SchedulingGated " kubectl get pod gated \
  && has "^SchedulingGated$" kubectl get pod gated -o jsonpath='{.status.conditions[?(@.type=="PodScheduled")].reason}' \
  && pass "a pod with scheduling gates is not scheduled (SchedulingGated)" || fail "gated: $(kubectl get pod gated -o yaml)"
out=$(kubectl patch pod gated --type=json -p '[{"op":"add","path":"/spec/schedulingGates/-","value":{"name":"new"}}]' 2>&1) \
  && fail "adding a gate was accepted" || { grep -q "only deletion is allowed" <<<"$out" && pass "adding a scheduling gate is refused" || fail "add gate: $out"; }
kubectl patch pod gated --type=json -p '[{"op":"remove","path":"/spec/schedulingGates/0"}]' >/dev/null
sleep 1
has "^example.com/review$" kubectl get pod gated -o jsonpath='{.spec.schedulingGates[*].name}' && has "SchedulingGated" kubectl get pod gated \
  && pass "removing one gate leaves the other in place" || fail "one gate: $(kubectl get pod gated -o jsonpath='{.spec}')"
kubectl patch pod gated --type=json -p '[{"op":"remove","path":"/spec/schedulingGates"}]' >/dev/null
wait_for "removing the last gate lets the scheduler place the pod" 20 has "^Succeeded$" kubectl get pod gated -o jsonpath='{.status.phase}'
out=$(kubectl apply -f - 2>&1 <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: gated-bad}
spec:
  nodeName: work-a
  schedulingGates: [{name: x}]
  program: "1 emit"
Y
) && fail "nodeName with gates accepted" || { grep -q "cannot be set until all schedulingGates have been cleared" <<<"$out" && pass "nodeName together with gates is refused" || fail "gated nodeName: $out"; }

echo "== RuntimeClass and pod overhead"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata: {name: heavy}
handler: runc
overhead: {podFixed: {cpu: 300m, memory: 8Mi}}
scheduling:
  nodeSelector: {kubernetes.io/hostname: work-a}
  tolerations: [{key: sandbox, operator: Exists, effect: NoSchedule}]
Y
has "heavy +runc" kubectl get runtimeclass && pass "RuntimeClass objects (node.k8s.io/v1) with the Handler column" || fail "runtimeclass: $(kubectl get runtimeclass 2>&1)"
out=$(kubectl patch runtimeclass heavy --type=merge -p '{"handler":"other"}' 2>&1) && fail "handler change accepted" \
  || { grep -q "immutable" <<<"$out" && pass "RuntimeClass handler is immutable" || fail "handler: $out"; }
kubectl taint node work-a sandbox=yes:NoSchedule >/dev/null
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: rc-pod}
spec:
  runtimeClassName: heavy
  resources: {requests: {cpu: 500m, memory: 16Mi}}
  program: |
    "rc" emit
Y
wait_for "the RuntimeClass pod runs on the class's node despite its taint" 20 has "^Succeeded work-a$" kubectl get pod rc-pod -o jsonpath='{.status.phase} {.spec.nodeName}'
has '^\{"cpu":"300m","memory":"8Mi"\}$' kubectl get pod rc-pod -o jsonpath='{.spec.overhead}' \
  && has "sandbox" kubectl get pod rc-pod -o jsonpath='{.spec.tolerations}' \
  && pass "admission writes spec.overhead and the class's tolerations into the pod" || fail "overhead: $(kubectl get pod rc-pod -o jsonpath='{.spec}')"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: rc-big}
spec:
  runtimeClassName: heavy
  resources: {requests: {cpu: 800m}}
  program: |
    "big" emit
Y
wait_for "requests plus overhead over the node's CPU leave the pod Pending (Insufficient cpu)" 10 has "Insufficient cpu" kubectl get pod rc-big -o jsonpath='{.status.reason}'
kubectl delete pod rc-big --wait=false >/dev/null
out=$(kubectl apply -f - 2>&1 <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: rc-missing}
spec:
  runtimeClassName: nosuch
  program: "1 emit"
Y
) && fail "unknown RuntimeClass accepted" || { grep -q 'RuntimeClass "nosuch" not found' <<<"$out" && pass "a pod naming an unknown RuntimeClass is refused" || fail "missing rc: $out"; }
out=$(kubectl apply -f - 2>&1 <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: rc-mine}
spec:
  overhead: {cpu: 1}
  program: "1 emit"
Y
) && fail "overhead without class accepted" || { grep -q "Pod Overhead set without corresponding RuntimeClass" <<<"$out" && pass "overhead without a RuntimeClass is refused" || fail "own overhead: $out"; }
kubectl create namespace rcq >/dev/null
kubectl -n rcq create quota q --hard=requests.cpu=1,requests.memory=64Mi >/dev/null
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: rc-q, namespace: rcq}
spec:
  runtimeClassName: heavy
  resources: {requests: {cpu: 100m, memory: 1Mi}}
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "q" emit
Y
wait_for "ResourceQuota counts the overhead in requests" 10 has "requests.memory +9Mi +64Mi" kubectl -n rcq describe quota q
has "requests.cpu +400m +1" kubectl -n rcq describe quota q && pass "overhead in requests.cpu too" || fail "quota cpu: $(kubectl -n rcq describe quota q)"
kubectl taint node work-a sandbox- >/dev/null

echo "== StatefulSet ordinals.start"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: apps/v1
kind: StatefulSet
metadata: {name: ord}
spec:
  replicas: 2
  ordinals: {start: 5}
  podManagementPolicy: Parallel
  selector: {matchLabels: {app: ord}}
  template:
    metadata: {labels: {app: ord}}
    spec:
      containers: [{name: agent, ports: [{containerPort: 8080}]}]
      program: |
        "POD_ORDINAL" env@ emit
Y
wait_for "ordinals.start: 5 names the pods ord-5 and ord-6" 30 bash -c '[[ $(kubectl get pods -l app=ord -o jsonpath="{.items[*].metadata.name}" | tr " " "\n" | sort | tr "\n" " ") == "ord-5 ord-6 " ]]'
has "^6$" kubectl get pod ord-6 -o jsonpath='{.metadata.labels.apps\.kubernetes\.io/pod-index}' && has '"start":5' kubectl get sts ord -o jsonpath='{.spec.ordinals}' \
  && pass "pod-index label and spec.ordinals are kept" || fail "ordinals: $(kubectl get sts ord -o jsonpath='{.spec}')"
kubectl patch sts ord --type=merge -p '{"spec":{"ordinals":{"start":6}}}' >/dev/null
wait_for "moving ordinals.start to 6 replaces ord-5 with ord-7" 30 bash -c '[[ $(kubectl get pods -l app=ord -o jsonpath="{.items[*].metadata.name}" | tr " " "\n" | sort | tr "\n" " ") == "ord-6 ord-7 " ]]'
out=$(kubectl patch sts ord --type=merge -p '{"spec":{"ordinals":{"start":-1}}}' 2>&1) && fail "negative start accepted" \
  || { grep -q "greater than or equal to 0" <<<"$out" && pass "a negative ordinals.start is refused" || fail "negative: $out"; }

echo "== NetworkPolicy protocols (TCP / UDP / SCTP) and endPort"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: proto-srv, labels: {app: proto-srv}}
spec:
  containers: [{name: agent, ports: [{containerPort: 8080}, {containerPort: 5300, protocol: UDP}]}]
  program: |
    "srv:" "REQUEST_METHOD" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: proto-srv}
spec:
  selector: {app: proto-srv}
  ports: [{name: http, port: 80, targetPort: 8080}, {name: dns, port: 53, targetPort: 5300, protocol: UDP}]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: udp-only}
spec:
  podSelector: {matchLabels: {app: proto-srv}}
  ingress: [{ports: [{protocol: UDP, port: 5000, endPort: 5400}]}]
Y
wait_for "the TCP+UDP serving pod runs" 20 has "^Running$" kubectl get pod proto-srv -o jsonpath='{.status.phase}'
client() { # client <名字> <程序>
  kubectl delete pod "$1" --ignore-not-found >/dev/null
  printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n  caps: [http, udp]\n  program: %s\n' "$1" "'$2'" | kubectl apply -f - >/dev/null
}
client pc-udp '"proto-srv:53" "q" udp emit'
client pc-tcp '"GET" "http://proto-srv/" "" http emit'
wait_for "a UDP rule with endPort lets UDP datagrams through" 20 has "srv:" kubectl logs pc-udp
wait_for "the same UDP rule does not let TCP (HTTP) through" 20 has "denied by NetworkPolicy" kubectl logs pc-tcp
kubectl replace -f - >/dev/null <<'Y'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: udp-only}
spec:
  podSelector: {matchLabels: {app: proto-srv}}
  ingress: [{ports: [{port: 8080}, {protocol: SCTP, port: 5300}]}]
Y
client pc-udp2 '"proto-srv:53" "q" udp emit'
client pc-tcp2 '"GET" "http://proto-srv/" "" http emit'
wait_for "TCP 8080 (protocol left out) lets HTTP through" 20 has "srv:GET" kubectl logs pc-tcp2
wait_for "SCTP 5300 does not let UDP 5300 through" 20 has "5300/UDP denied by NetworkPolicy|denied by NetworkPolicy" kubectl logs pc-udp2
has '"protocol":"SCTP"' kubectl get netpol udp-only -o jsonpath='{.spec.ingress[0].ports[1]}' && pass "the policy keeps the SCTP port as written" || fail "sctp kept"
out=$(kubectl apply -f - 2>&1 <<'Y'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: bad-end}
spec:
  podSelector: {}
  ingress: [{ports: [{port: 9000, endPort: 8000}]}]
Y
) && fail "endPort < port accepted" || { grep -q "must be greater than or equal to" <<<"$out" && pass "endPort below port is refused" || fail "bad endPort: $out"; }
out=$(kubectl apply -f - 2>&1 <<'Y'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: bad-proto}
spec:
  podSelector: {}
  ingress: [{ports: [{protocol: ICMP}]}]
Y
) && fail "ICMP accepted" || { grep -q 'supported values: "SCTP", "TCP", "UDP"' <<<"$out" && pass "an unknown protocol is refused" || fail "bad proto: $out"; }
kubectl delete netpol udp-only >/dev/null

echo "== EndpointSlice topology hints and trafficDistribution"
kubectl delete pod spdy-repl --ignore-not-found >/dev/null # 让出 work-b 的任务槽
kubectl label node work-a topology.kubernetes.io/zone=zone-a --overwrite >/dev/null
kubectl label node work-b topology.kubernetes.io/zone=zone-b --overwrite >/dev/null
for n in a b; do
kubectl apply -f - >/dev/null <<Y
apiVersion: v1
kind: Pod
metadata: {name: zh-$n, labels: {app: zh}}
spec:
  nodeName: work-$n
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "from:" node cat emit
Y
done
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Service
metadata: {name: zh, annotations: {service.kubernetes.io/topology-mode: Auto}}
spec:
  selector: {app: zh}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: zh-node}
spec:
  trafficDistribution: PreferSameNode
  selector: {app: zh}
  ports: [{port: 80, targetPort: 8080}]
Y
wait_for "both zoned endpoints are Running" 20 bash -c '[[ $(kubectl get pods -l app=zh --no-headers | grep -c Running) -eq 2 ]]'
has "^zone-a zone-b$" kubectl get endpointslice zh-ak -o jsonpath='{.endpoints[*].zone}' \
  && has '"forZones":\[\{"name":"zone-a"\}\]' kubectl get endpointslice zh-ak -o jsonpath='{.endpoints[?(@.zone=="zone-a")].hints}' \
  && pass "EndpointSlice endpoints carry their zone and hints.forZones (topology-mode: Auto)" \
  || fail "hints: $(kubectl get endpointslice zh-ak -o jsonpath='{.endpoints}')"
has '"forNodes":\[\{"name":"work-b"\}\]' kubectl get endpointslice zh-node-ak -o jsonpath='{.endpoints[?(@.nodeName=="work-b")].hints}' \
  && has '^PreferSameNode$' kubectl get svc zh-node -o jsonpath='{.spec.trafficDistribution}' \
  && pass "trafficDistribution: PreferSameNode writes hints.forNodes" || fail "forNodes: $(kubectl get endpointslice zh-node-ak -o jsonpath='{.endpoints}')"
zclient() { # zclient <名字> <节点> <Service>
  kubectl delete pod "$1" --ignore-not-found >/dev/null
  printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n  nodeName: %s\n  caps: [http]\n  program: |\n%s\n' "$1" "$2" \
    "$(for i in 1 2 3 4 5 6; do printf '    "GET" "http://%s/" "" http emit " " emit\n' "$3"; done)" | kubectl apply -f - >/dev/null
}
zclient zc-a work-a zh
zclient zc-b work-b zh-node
wait_for "a client in zone-a only reaches the zone-a endpoint" 20 bash -c '[[ $(kubectl logs zc-a | grep -o "from:work-a" | wc -l) -eq 6 ]]'
wait_for "PreferSameNode keeps a client on work-b on its own node" 20 bash -c '[[ $(kubectl logs zc-b | grep -o "from:work-b" | wc -l) -eq 6 ]]'
kubectl label node work-b topology.kubernetes.io/zone- >/dev/null
wait_for "an endpoint without a zone turns the hints off (safeguard)" 10 bash -c '[[ -z $(kubectl get endpointslice zh-ak -o jsonpath="{.endpoints[*].hints}") ]]'
zclient zc-a2 work-a zh
wait_for "without hints the client is spread over both endpoints" 20 bash -c 'l=$(kubectl logs zc-a2); grep -q from:work-a <<<"$l" && grep -q from:work-b <<<"$l"'
out=$(kubectl apply -f - 2>&1 <<'Y'
apiVersion: v1
kind: Service
metadata: {name: zh-bad}
spec:
  trafficDistribution: Anywhere
  selector: {app: zh}
  ports: [{port: 80}]
Y
) && fail "bad trafficDistribution accepted" || { grep -q "spec.trafficDistribution: Unsupported value" <<<"$out" && pass "an unknown trafficDistribution is refused" || fail "bad td: $out"; }
kubectl label node work-a topology.kubernetes.io/zone- >/dev/null

echo "== kubectl cp: binary files, node-local volumes, file64@ / file64!"
python3 -c 'import os,sys; sys.stdout.buffer.write(bytes(range(256))*12 + os.urandom(1000))' > $T/cp/blob.bin
kubectl cp $T/cp/blob.bin spdy-web:/data/blob.bin && kubectl cp spdy-web:/data/blob.bin $T/cp/blob.back >/dev/null 2>&1 \
  && cmp -s $T/cp/blob.bin $T/cp/blob.back && pass "kubectl cp round-trips a binary file through an emptyDir (bytes intact)" \
  || fail "binary cp: $(ls -l $T/cp)"
[[ $(kubectl exec spdy-web -- '"/data/blob.bin" file64@ emit' | tr -d '\n') == $(base64 -w0 $T/cp/blob.bin) ]] \
  && pass "file64@ reads the binary file as base64" || fail "file64@"
kubectl exec spdy-web -- '"/data/hi.bin" "AAEC/w==" file64!' >/dev/null && kubectl cp spdy-web:/data/hi.bin $T/cp/hi.bin >/dev/null 2>&1 \
  && [[ $(od -An -tx1 $T/cp/hi.bin | tr -d ' \n') == 000102ff ]] && pass "file64! writes the decoded bytes" || fail "file64!: $(od -An -tx1 $T/cp/hi.bin)"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: hp-pod}
spec:
  nodeName: work-a
  containers:
  - name: agent
    ports: [{containerPort: 8091}]
    volumeMounts: [{name: host, mountPath: /host}]
  volumes: [{name: host, hostPath: {path: /hp}}]
  program: |
    "ok" emit
Y
wait_for "the hostPath pod is Running" 30 has "hp-pod +[0-9]+/[0-9]+ +Running" kubectl get pod hp-pod
mkdir -p $T/cp/tree/sub && echo "node text" > $T/cp/tree/a.txt && head -c 2000 $T/cp/blob.bin > $T/cp/tree/sub/b.bin
kubectl cp $T/cp/tree hp-pod:/host/tree >/dev/null 2>&1 \
  && has "^node text" kubectl exec hp-pod -- '"/host/tree/a.txt" file@ emit' \
  && cmp -s $T/cp/tree/sub/b.bin $T/disk-work-a/hp/tree/sub/b.bin \
  && pass "kubectl cp into a hostPath volume writes the files on the node's disk (binary intact)" || fail "cp to node: $(find $T/disk-work-a | head)"
rm -rf $T/cp/tree-back
kubectl cp hp-pod:/host/tree $T/cp/tree-back >/dev/null 2>&1 && diff -r $T/cp/tree $T/cp/tree-back >/dev/null \
  && pass "kubectl cp out of a hostPath volume copies the directory tree back" || fail "cp from node: $(find $T/cp/tree-back 2>&1 | head)"
kubectl delete pod hp-pod --wait=false >/dev/null

echo "== kubectl debug: ephemeral containers"
rc=0; out=$(python3 scripts/drive.py --pty "kubectl debug -it spdy-web --image=busybox --container=dbg" '?$ ' \
  '>"GREETING" env@ emit\r' '~hello' '~$ ' '>exit 0\r') || rc=$?
[[ $rc == 0 && $out == *"agent-kernel shell"* ]] && pass "kubectl debug -it opens the built-in shell in the pod (its env and volumes)" \
  || fail "debug shell: rc=$rc $(printf '%q' "${out: -600}")"
has '^dbg busybox$' kubectl get pod spdy-web -o jsonpath='{.spec.ephemeralContainers[0].name} {.spec.ephemeralContainers[0].image}' \
  && pass "spec.ephemeralContainers lists the debug container" || fail "eph spec: $(kubectl get pod spdy-web -o jsonpath='{.spec.ephemeralContainers}')"
wait_for "the shell container is terminated after the session" 10 has '^0$' kubectl get pod spdy-web -o jsonpath='{.status.ephemeralContainerStatuses[?(@.name=="dbg")].state.terminated.exitCode}'
kubectl debug spdy-web --image=tools --container=dbg2 -- '"/data/blob.bin" file64@ len emit' >/dev/null 2>&1
wait_for "a command ephemeral container runs AgentScript next to the pod and completes" 20 has '^Completed$' \
  kubectl get pod spdy-web -o jsonpath='{.status.ephemeralContainerStatuses[?(@.name=="dbg2")].state.terminated.reason}'
out=$(kubectl patch pod spdy-web --subresource=ephemeralcontainers --type=json -p '[{"op":"replace","path":"/spec/ephemeralContainers/0/image","value":"other"}]' 2>&1) \
  && fail "changing an ephemeral container was accepted" || { grep -q "may not be changed" <<<"$out" && pass "existing ephemeral containers can't be changed" || fail "eph change: $out"; }
out=$(kubectl patch pod spdy-web --subresource=ephemeralcontainers --type=strategic -p '{"spec":{"ephemeralContainers":[{"name":"agent","image":"x"}]}}' 2>&1) \
  && fail "duplicate name accepted" || { grep -q "Duplicate value" <<<"$out" && pass "an ephemeral container can't reuse a container name" || fail "eph dup: $out"; }

echo "== preemption for inter-pod anti-affinity"
kubectl apply -f - >/dev/null <<'Y'
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata: {name: aff-high}
value: 1000
---
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata: {name: aff-top}
value: 5000
---
apiVersion: v1
kind: Pod
metadata: {name: lp-a, labels: {app: lp}}
spec:
  nodeName: work-a
  containers: [{name: agent, ports: [{containerPort: 8092}]}]
  program: |
    "lp" emit
---
apiVersion: v1
kind: Pod
metadata: {name: lp-b, labels: {app: lp}}
spec:
  nodeName: work-b
  priorityClassName: aff-top
  containers: [{name: agent, ports: [{containerPort: 8092}]}]
  program: |
    "lp" emit
Y
wait_for "two app=lp pods run, one per node" 20 bash -c '[[ $(kubectl get pods -l app=lp --no-headers | grep -c Running) -eq 2 ]]'
kubectl apply -f - >/dev/null <<'Y'
apiVersion: v1
kind: Pod
metadata: {name: hp-anti}
spec:
  priorityClassName: aff-high
  affinity:
    podAntiAffinity:
      requiredDuringSchedulingIgnoredDuringExecution:
      - labelSelector: {matchLabels: {app: lp}}
        topologyKey: kubernetes.io/hostname
  containers: [{name: agent, ports: [{containerPort: 8093}]}]
  program: |
    "hp" emit
Y
wait_for "the high-priority pod preempts the lower-priority pod that its anti-affinity is against" 20 has "^Running work-a$" kubectl get pod hp-anti -o jsonpath='{.status.phase} {.spec.nodeName}'
! kubectl get pod lp-a >/dev/null 2>&1 && has "lp-b +[0-9]+/[0-9]+ +Running" kubectl get pod lp-b \
  && has "Preempted by pod default/hp-anti on node work-a" kubectl get events \
  && pass "only the lower-priority pod on the chosen node is preempted (the higher-priority one stays)" || fail "anti preemption: $(kubectl get pods -l app=lp) $(kubectl get events | grep -i preempt)"
kubectl delete pod hp-anti lp-b --wait=false >/dev/null

echo "ALL PASS"
