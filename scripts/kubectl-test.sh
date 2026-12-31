#!/usr/bin/env bash
# kubectl 兼容性测试：用官方 kubectl 直接操作 akd（发现文档、表格输出、apply/get/logs/label/scale/delete、auth can-i）。
# 没有 kubectl 时跳过（GitHub Actions 的 ubuntu 镜像自带 kubectl）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
API=127.0.0.1:38443
GW=127.0.0.1:37000
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 target/kubectl-akd.log || true
  echo "--- kubectl -v=8 get nodes (tokens are masked by kubectl)"; kubectl -v=8 get nodes 2>&1 | tail -40 || true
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
mkdir -p target
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" > target/kubectl-tokens.csv
# kubectl 只在 HTTPS 上发送令牌：生成自签名 CA + 证书，akd 同时开 HTTPS
scripts/gen-cert.sh target/kubectl-tls 127.0.0.1 >/dev/null
# 客户端证书用的另一个 CA（akd --client-ca），和一个不受信任的 CA
CC=target/kubectl-tls/client
mkdir -p $CC
for ca in ca rogue; do
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
    -subj "/CN=ak-$ca" -keyout $CC/$ca.key -out $CC/$ca.crt 2>/dev/null
done
mkcert() { # 名字 subject 签发的CA
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "$2" -keyout $CC/$1.key -out $CC/$1.csr 2>/dev/null
  printf 'extendedKeyUsage=clientAuth\n' > $CC/ext.cnf
  openssl x509 -req -in $CC/$1.csr -CA $CC/$3.crt -CAkey $CC/$3.key -CAcreateserial -days 30 -extfile $CC/ext.cnf -out $CC/$1.crt 2>/dev/null
}
mkcert jane "/O=devs/O=qa/CN=jane" ca
mkcert mallory "/O=system:masters/CN=mallory" rogue
./target/release/akd --api 127.0.0.1:38080 --nodes $GW --token-file target/kubectl-tokens.csv --dns 127.0.0.1:38053 --node-ports 127.0.0.1 \
  --https $API --tls-cert target/kubectl-tls/server.crt --tls-key target/kubectl-tls/server.key --client-ca $CC/ca.crt --client-ca-key $CC/ca.key \
  --ingress 127.0.0.1:38081 --ingress-https 127.0.0.1:38444 \
  2>target/kubectl-akd.log &
PIDS+=($!)
sleep 0.5
for n in sim-a sim-b; do
  DISK=(); [[ $n == sim-a ]] && { rm -rf target/kubectl-disk-a; DISK=(--disk target/kubectl-disk-a); }
  ./target/release/ak-node-sim --name $n --server $GW "${DISK[@]}" 2>/dev/null &
  PIDS+=($!)
done
export KUBECONFIG=$ROOT/target/kubeconfig
cat > "$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters:
- name: ak
  cluster: {server: "https://$API", certificate-authority: "$ROOT/target/kubectl-tls/ca.crt"}
users:
- name: alice
  user: {token: "$TOKEN"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
kubectl version --client 2>/dev/null | sed -n 1p

echo "== discovery"
has "Server Version: v1.30.0-agent-kernel" kubectl version && pass "kubectl version reads /version" || fail "version: $(kubectl version 2>&1)"
has "statefulsets +sts +apps/v1 +true +StatefulSet" kubectl api-resources && pass "api-resources lists the apps group" || fail "api-resources: $(kubectl api-resources 2>&1)"
has "cronjobs +cj +batch/v1" kubectl api-resources && pass "api-resources lists cronjobs" || fail "cronjobs missing"
dlog=$(kubectl --cache-dir="$(mktemp -d)" api-resources -v=6 2>&1)
grep -q 'url="https://[^"]*/apis?timeout' <<<"$dlog" && ! grep -q 'url="https://[^"]*/apis/apps/v1?timeout' <<<"$dlog" \
  && has "^application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList" curl -sk --noproxy '*' -o /dev/null -w '%{content_type}' -H "Authorization: Bearer $TOKEN" -H 'Accept: application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList,application/json' https://$API/apis \
  && pass "kubectl uses the aggregated discovery document (no per-group requests)" || fail "aggregated discovery: $(grep -o 'url="[^"]*"' <<<"$dlog" | head)"

echo "== get / apply / logs"
wait_for "kubectl get nodes shows both nodes Ready" 20 bash -c "[[ \$(kubectl get nodes | grep -c ' Ready') -eq 2 ]]"
kubectl get nodes
out=$(kubectl apply -f examples/kubectl/pod.yaml 2>&1) || fail "apply: $out"
grep -q "pod/kubectl-hello created" <<<"$out" && pass "kubectl apply creates the pod" || fail "apply output: $out"
wait_for "pod reaches Succeeded" 20 has "^Succeeded$" kubectl get pod kubectl-hello -o jsonpath='{.status.phase}'
has "hello from sim-" kubectl logs kubectl-hello && pass "kubectl logs returns the agent output" || fail "logs: $(kubectl logs kubectl-hello 2>&1)"
has "pod/kubectl-hello unchanged" kubectl apply -f examples/kubectl/pod.yaml && pass "re-apply is unchanged (last-applied annotation kept)" || fail "re-apply: $(kubectl apply -f examples/kubectl/pod.yaml 2>&1)"
has "kubectl-hello +0/1 +Completed +0 " kubectl get pods && pass "kubectl get pods renders the server-side table (Kubernetes columns)" || fail "table: $(kubectl get pods 2>&1)"
has "kubectl-hello .* +Succeeded " kubectl get pods -o wide && pass "kubectl get -o wide adds akd's own columns (PHASE)" || fail "wide table: $(kubectl get pods -o wide 2>&1)"
has "pod/kubectl-hello labeled" kubectl label pod kubectl-hello tier=demo && pass "kubectl label (strategic merge patch)" || fail "label"
has "kubectl-hello" kubectl get pods -l tier=demo && pass "label selector through kubectl" || fail "label selector"
has '"name": "kubectl-hello"' kubectl get pod kubectl-hello -o json && pass "kubectl get -o json" || fail "-o json"

echo "== workloads"
has "deployment.apps/kubectl-loop created" kubectl apply -f examples/kubectl/deployment.yaml && pass "kubectl apply creates a deployment" || fail "deploy apply"
wait_for "deployment pods run" 20 bash -c "kubectl get pods -l app=kubectl-loop | grep -q ' Completed '"
has "deployment.apps/kubectl-loop scaled" kubectl scale deployment kubectl-loop --replicas=1 && pass "kubectl scale uses the scale subresource" || fail "scale: $(kubectl scale deployment kubectl-loop --replicas=1 2>&1)"
has '"replicas": 1' kubectl get deployment kubectl-loop -o json && pass "scaled replicas visible" || fail "replicas"
has "No resources found|NAME" kubectl get statefulsets && pass "kubectl get statefulsets" || fail "sts"
has "No resources found|NAME" kubectl get cronjobs && pass "kubectl get cronjobs" || fail "cj"

has "ReplicaSet" kubectl api-resources && has "kubectl-loop-[0-9a-f]{10} +[0-9]+ +[0-9]+" kubectl get rs && pass "kubectl get rs lists the deployment's ReplicaSet" || fail "rs: $(kubectl get rs 2>&1)"
has "NewReplicaSet: +kubectl-loop-[0-9a-f]{10}" kubectl describe deployment kubectl-loop && pass "kubectl describe deployment names its NewReplicaSet" || fail "describe deploy: $(kubectl describe deployment kubectl-loop 2>&1)"
has "^1 " kubectl rollout history deployment/kubectl-loop && pass "kubectl rollout history reads ReplicaSet revisions" || fail "rollout history: $(kubectl rollout history deployment/kubectl-loop 2>&1)"
has "replicaset.apps/kubectl-rs created" kubectl apply -f examples/kubectl/replicaset.yaml && pass "kubectl apply creates a standalone ReplicaSet" || fail "rs apply"
wait_for "standalone ReplicaSet runs its pods" 20 bash -c "kubectl get pods -l app=kubectl-rs | grep -q ' Completed '"
has "replicaset.apps/kubectl-rs scaled" kubectl scale rs kubectl-rs --replicas=1 && pass "kubectl scale rs" || fail "scale rs: $(kubectl scale rs kubectl-rs --replicas=1 2>&1)"
has 'replicaset.apps "kubectl-rs" deleted' kubectl delete rs kubectl-rs && pass "kubectl delete rs" || fail "delete rs"

echo "== OpenAPI, resources, Service, Lease"
has "Tool capabilities" kubectl explain pod.spec.caps && pass "kubectl explain reads the OpenAPI v3 schema" || fail "explain: $(kubectl explain pod.spec.caps 2>&1)"
has 'strict decoding error: unknown field "bogus"' bash -c "printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: bad}\nspec: {program: \"1 .\"}\nbogus: 1\n' | kubectl apply -f -" \
  && pass "kubectl apply validates fields on the server (fieldValidation=Strict)" || fail "strict validation"
# 两个字段都要报出来（按请求体里的顺序，kubectl 发的 JSON 键是排好序的，所以 ports 在 portz 前面）
has 'unknown field "spec.template.spec.containers\[0\].ports\[0\].protcol", unknown field "spec.template.spec.containers\[0\].portz"' bash -c "printf 'apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: typo}\nspec:\n  replicas: 0\n  selector: {matchLabels: {app: typo}}\n  template:\n    metadata: {labels: {app: typo}}\n    spec:\n      program: x\n      containers: [{name: agent, portz: [], ports: [{containerPort: 1, protcol: TCP}]}]\n' | kubectl apply -f - 2>&1" \
  && pass "misspelled fields deep in a pod template are rejected" || fail "nested strict: $(printf 'apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: typo}\nspec:\n  template:\n    spec:\n      containers: [{name: agent, portz: []}]\n' | kubectl apply -f - 2>&1)"
has "pod/k8s-fields created" bash -c "printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: k8s-fields}\nspec:\n  program: x\n  terminationGracePeriodSeconds: 5\n  securityContext: {runAsNonRoot: true}\n  containers: [{name: agent, image: busybox, imagePullPolicy: IfNotPresent, livenessProbe: {exec: {command: [\"true\"]}}}]\n' | kubectl apply -f - 2>&1" \
  && pass "Kubernetes fields that akd does not use are still accepted" || fail "k8s fields: $(printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: k8s-fields}\nspec:\n  program: x\n  terminationGracePeriodSeconds: 5\n' | kubectl apply -f - 2>&1)"
kubectl delete pod k8s-fields --wait=false >/dev/null 2>&1
has "pod/kubectl-oom created" kubectl apply -f examples/kubectl/resources.yaml && pass "kubectl apply pods with requests and limits" || fail "resources apply"
wait_for "memory limit kills the agent (OOMKilled)" 20 has "^OOMKilled$" kubectl get pod kubectl-oom -o jsonpath='{.status.containerStatuses[0].state.terminated.reason}'
has "^Guaranteed$" kubectl get pod kubectl-oom -o jsonpath='{.status.qosClass}' && pass "QoS class Guaranteed when requests equal limits" || fail "qos"
wait_for "an oversized request stays Pending: Insufficient cpu" 10 has "Insufficient cpu" kubectl describe pod kubectl-too-big
has "service/kubectl-svc created" kubectl create service clusterip kubectl-svc --tcp=80:8080 && pass "kubectl create service clusterip (protobuf body)" || fail "create svc: $(kubectl create service clusterip kubectl-svc --tcp=80:8080 2>&1)"
has "kubectl-svc +ClusterIP +10\.96\.[0-9]+\.[0-9]+ +<none> +80/TCP" kubectl get svc && pass "the Service got a ClusterIP" || fail "svc: $(kubectl get svc 2>&1)"
has "Lease:" kubectl describe node sim-a && has "HolderIdentity: +sim-a" kubectl describe node sim-a && pass "kubectl describe node shows the node Lease" || fail "node lease: $(kubectl describe node sim-a 2>&1 | grep -A3 Lease)"
has "lease.coordination.k8s.io/kubectl-lock created" bash -c "printf 'apiVersion: coordination.k8s.io/v1\nkind: Lease\nmetadata: {name: kubectl-lock}\nspec: {holderIdentity: me, leaseDurationSeconds: 15}\n' | kubectl apply -f -" \
  && has "kubectl-lock +me" kubectl get leases && pass "user Leases can be created and listed" || fail "lease: $(kubectl get leases -A 2>&1)"

envdep() { printf 'apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: kubectl-env}\nspec:\n  replicas: 0\n  template:\n    metadata: {labels: {app: kubectl-env}}\n    spec:\n      program: "1 ."\n      caps: [%s]\n      env:\n%b' "$1" "$2"; }
envdep kv "      - {name: A, value: \"1\"}\n      - {name: B, value: \"2\"}\n" | kubectl apply -f - >/dev/null
out=$(envdep "kv,ask" "      - {name: B, value: \"3\"}\n" | kubectl apply -f - 2>&1)
envj=$(kubectl get deploy kubectl-env -o jsonpath='{.spec.template.spec.env[*].name}={.spec.template.spec.env[*].value} {.spec.template.spec.caps}')
[[ "$out" == *configured* && "$envj" == 'B=3 ["kv","ask"]' ]] && pass "second kubectl apply replaces the env and caps lists" || fail "re-apply lists: $out / $envj"
kubectl delete deploy kubectl-env >/dev/null

echo "== cluster DNS and services/proxy"
has "service/greeter created" kubectl apply -f examples/manifests/cluster-net.yaml && pass "kubectl apply a Service with ports and its backend" || fail "cluster-net apply"
wait_for "agent on a sim node reaches the Service by name (DNS over UDP to akd)" 40 has "POST /greet: hi \(from sim-[ab]\)" kubectl logs greet-client
has "GET /hello: +\(from sim-[ab]\)" kubectl get --raw /api/v1/namespaces/default/services/greeter/proxy/hello \
  && pass "kubectl get --raw .../services/greeter/proxy/hello reaches the backend" || fail "proxy: $(kubectl get --raw /api/v1/namespaces/default/services/greeter/proxy/hello 2>&1)"
has "greeter +ClusterIP +10\.96\.[0-9.]+ +<none> +80/TCP" kubectl get svc greeter && pass "kubectl get svc shows the ClusterIP and port" || fail "svc greeter"
GIP=$(kubectl get svc greeter -o jsonpath='{.spec.clusterIP}')
has "^A $GIP$" python3 scripts/dnsq.py 127.0.0.1:38053 greeter.default.svc.cluster.local A tcp \
  && pass "cluster DNS answers over TCP on the same port" || fail "dns tcp: $(python3 scripts/dnsq.py 127.0.0.1:38053 greeter.default.svc.cluster.local A tcp 2>&1)"
has "^SRV 0 100 80 greeter\.default\.svc\.cluster\.local$" python3 scripts/dnsq.py 127.0.0.1:38053 _http._tcp.greeter.default.svc.cluster.local SRV \
  && pass "cluster DNS answers SRV for a named Service port" || fail "srv: $(python3 scripts/dnsq.py 127.0.0.1:38053 _http._tcp.greeter.default.svc.cluster.local SRV 2>&1)"
REV=$(awk -F. '{print $4"."$3"."$2"."$1}' <<<"$GIP")
has "^PTR greeter\.default\.svc\.cluster\.local$" python3 scripts/dnsq.py 127.0.0.1:38053 "$REV.in-addr.arpa" PTR \
  && pass "cluster DNS answers PTR for a ClusterIP" || fail "ptr: $(python3 scripts/dnsq.py 127.0.0.1:38053 "$REV.in-addr.arpa" PTR 2>&1)"
has "^NOERROR-EMPTY$" python3 scripts/dnsq.py 127.0.0.1:38053 greeter.default.svc.cluster.local AAAA \
  && pass "cluster DNS answers AAAA with an empty NOERROR" || fail "aaaa"
kubectl create service externalname greeter-alias --external-name greeter.default.svc.cluster.local >/dev/null
has "greeter-alias +ExternalName +<none> .*greeter\.default\.svc\.cluster\.local" kubectl get svc greeter-alias \
  && pass "kubectl create service externalname; get svc shows the target" || fail "extname: $(kubectl get svc greeter-alias 2>&1)"
ext=$(python3 scripts/dnsq.py 127.0.0.1:38053 greeter-alias.default.svc.cluster.local A | tr '\n' ' ')
[[ "$ext" == "CNAME greeter.default.svc.cluster.local A $GIP " ]] && pass "ExternalName answers a CNAME plus the target's address" || fail "extname dns: $ext"
has "ExternalName service" kubectl get --raw /api/v1/namespaces/default/services/greeter-alias/proxy/ \
  && pass "ExternalName services are not proxied" || fail "extname proxy: $(kubectl get --raw /api/v1/namespaces/default/services/greeter-alias/proxy/ 2>&1)"
kubectl delete svc greeter-alias >/dev/null
# NodePort：akd --node-ports 127.0.0.1 在宿主机上开节点端口，转给 Service（这里是按请求起 Pod 的 greeter）
kubectl create service nodeport greeter-np --tcp=80:8080 --node-port=30080 >/dev/null
kubectl patch svc greeter-np --type=merge -p '{"spec":{"selector":{"app":"greeter"}}}' >/dev/null
has "greeter-np +NodePort +10\.96\.[0-9.]+ +<none> +80:30080/TCP" kubectl get svc greeter-np \
  && pass "kubectl create service nodeport; get svc shows PORT(S) 80:30080/TCP" || fail "np get: $(kubectl get svc greeter-np 2>&1)"
wait_for "curl to 127.0.0.1:30080 reaches the Service's backend agent" 20 has "GET /hi: +\(from sim-[ab]\)" curl -s --noproxy '*' --max-time 10 http://127.0.0.1:30080/hi
has "provided port is already allocated" bash -c "kubectl create service nodeport np2 --tcp=81 --node-port=30080 2>&1" \
  && has "not in the valid range" bash -c "kubectl create service nodeport np3 --tcp=82 --node-port=8080 2>&1" \
  && has "may not be used when .type. is 'ClusterIP'" bash -c "printf 'apiVersion: v1\nkind: Service\nmetadata: {name: np4}\nspec:\n  selector: {a: b}\n  ports: [{port: 1, nodePort: 30099}]\n' | kubectl apply -f - 2>&1" \
  && pass "node ports must be free, in 30000-32767 and only on NodePort services" || fail "np validation"
NP=$(kubectl create service nodeport np-auto --tcp=83 -o jsonpath='{.spec.ports[0].nodePort}' 2>/dev/null)
kubectl apply -f - >/dev/null 2>&1 <<'Q'
apiVersion: v1
kind: Service
metadata: {name: np-auto}
spec:
  type: NodePort
  selector: {app: np-auto}
  ports: [{name: tcp-83, port: 83, protocol: TCP, targetPort: 83}]
Q
[[ $NP -ge 30000 && $NP -le 32767 && $(kubectl get svc np-auto -o jsonpath='{.spec.ports[0].nodePort}') == "$NP" ]] \
  && pass "an omitted nodePort is allocated and kept across kubectl apply" || fail "np auto: $NP $(kubectl get svc np-auto -o jsonpath='{.spec.ports}')"
kubectl delete svc greeter-np np-auto >/dev/null
wait_for "deleting the Service closes its node port" 10 bash -c "! curl -s --noproxy '*' --max-time 2 http://127.0.0.1:30080/ >/dev/null 2>&1"

echo "== port-forward"
cat > target/kubectl-pf.yaml <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-pf}
spec:
  containers:
  - name: agent
    ports: [{containerPort: 8090}]
  program: |
    "REQUEST_METHOD" env@ " " cat "REQUEST_PATH" env@ cat " body=" cat "REQUEST" env@ cat emit
POD
kubectl apply -f target/kubectl-pf.yaml >/dev/null
wait_for "the port-forward target pod is running" 30 has "^Running$" kubectl get pod kubectl-pf -o jsonpath='{.status.phase}'
( kubectl port-forward pod/kubectl-pf 38190:8090 > target/kubectl-pf.log 2>&1 & echo $! > target/kubectl-pf.pid )
wait_for "kubectl port-forward listens" 10 grep -q "Forwarding from 127.0.0.1:38190 -> 8090" target/kubectl-pf.log
has "^GET /hello body=$" curl -s --noproxy '*' -m 10 http://127.0.0.1:38190/hello \
  && has "^POST /echo body=abc$" curl -s --noproxy '*' -m 10 -d abc http://127.0.0.1:38190/echo \
  && pass "kubectl port-forward carries HTTP requests to the serving pod (SPDY over WebSocket)" || fail "port-forward: $(cat target/kubectl-pf.log)"
timeout 3 bash -c 'exec 3<>/dev/tcp/127.0.0.1/38190; printf "SSH-2.0-x\r\n" >&3; sleep 1' >/dev/null 2>&1 || true
wait_for "non-HTTP traffic is refused with a clear error" 10 grep -q "AgentScript serving pods only take HTTP/1.1 requests" target/kubectl-pf.log
kill "$(cat target/kubectl-pf.pid)" 2>/dev/null || true
has "does not serve port 9999" bash -c '( kubectl port-forward pod/kubectl-pf 38191:9999 2>&1 & p=$!; sleep 2; curl -s --noproxy "*" -m 5 http://127.0.0.1:38191/ >/dev/null; sleep 1; kill $p ) 2>&1' \
  && pass "port-forward to a port the pod does not serve is refused" || fail "pf bad port"
kubectl delete pod kubectl-pf >/dev/null
# 原始 TCP 的端口：本地连接关掉写的一半时，收到的字节整段交给 Pod，输出原样写回
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-pf-raw}
spec:
  containers: [{name: agent, ports: [{name: tcp-raw, containerPort: 8091}]}]
  program: |
    "raw<" "REQUEST" env@ cat ">" cat emit
POD
wait_for "the raw port-forward target pod is running" 30 has "^Running$" kubectl get pod kubectl-pf-raw -o jsonpath='{.status.phase}'
( kubectl port-forward pod/kubectl-pf-raw 38192:8091 > target/kubectl-pf-raw.log 2>&1 & echo $! > target/kubectl-pf-raw.pid )
wait_for "kubectl port-forward listens on the raw port" 10 grep -q "Forwarding from 127.0.0.1:38192 -> 8091" target/kubectl-pf-raw.log
pfraw() { python3 -c '
import socket, sys
s = socket.create_connection(("127.0.0.1", 38192), timeout=20)
s.sendall(sys.argv[1].encode()); s.shutdown(socket.SHUT_WR)
out = b""
while True:
    b = s.recv(4096)
    if not b: break
    out += b
print(out.decode(), end="")' "$1"; }
[[ $(pfraw "SSH-2.0-x") == "raw<SSH-2.0-x>" && $(pfraw "second") == "raw<second>" ]] \
  && pass "kubectl port-forward carries raw TCP to a tcp-named port, one connection after another" || fail "pf raw: $(pfraw x 2>&1) $(cat target/kubectl-pf-raw.log)"
kill "$(cat target/kubectl-pf-raw.pid)" 2>/dev/null || true
kubectl delete pod kubectl-pf-raw >/dev/null

echo "== Ingress"
scripts/gen-cert.sh target/kubectl-ing greeter.example.com >/dev/null
kubectl create secret tls greeter-tls --cert=target/kubectl-ing/server.crt --key=target/kubectl-ing/server.key >/dev/null
has "ingress.networking.k8s.io/greeter created" kubectl apply -f examples/manifests/ingress.yaml && pass "kubectl apply an Ingress" || fail "ingress apply: $(kubectl apply -f examples/manifests/ingress.yaml 2>&1)"
has "^greeter +akd +greeter\.example\.com +127\.0\.0\.1 +80, 443" kubectl get ingress && has "^akd +ak.agent/akd" kubectl get ingressclass \
  && pass "kubectl get ingress / ingressclass show the class, host and address" || fail "get ingress: $(kubectl get ingress 2>&1)"
ING=(curl -s --noproxy '*' --max-time 60)
has "^GET /hello: +\(from sim-[ab]\)" "${ING[@]}" -H 'Host: greeter.example.com' http://127.0.0.1:38081/hello \
  && pass "the ingress routes by Host header to the Service" || fail "ingress http: $("${ING[@]}" -H 'Host: greeter.example.com' http://127.0.0.1:38081/hello)"
has "default backend - 404" "${ING[@]}" -H 'Host: other.example.com' http://127.0.0.1:38081/hello \
  && pass "a host with no rule gets the default 404" || fail "ingress 404"
has "^POST /greet: body \(from sim-[ab]\)" "${ING[@]}" --resolve greeter.example.com:38444:127.0.0.1 --cacert target/kubectl-ing/ca.crt -d body https://greeter.example.com:38444/greet \
  && pass "the HTTPS ingress serves the certificate from the Ingress tls Secret (SNI)" || fail "ingress https: $("${ING[@]}" -v --resolve greeter.example.com:38444:127.0.0.1 --cacert target/kubectl-ing/ca.crt https://greeter.example.com:38444/greet 2>&1 | tail -5)"
has "ingress.networking.k8s.io/kubectl-ing created" kubectl create ingress kubectl-ing --rule="a.example.com/x*=greeter:http" \
  && has "^GET /x/y: " "${ING[@]}" -H 'Host: a.example.com' http://127.0.0.1:38081/x/y \
  && has "default backend - 404" "${ING[@]}" -H 'Host: a.example.com' http://127.0.0.1:38081/xy \
  && pass "kubectl create ingress (protobuf body) with a Prefix rule by port name" || fail "create ingress: $(kubectl get ingress kubectl-ing -o jsonpath='{.spec}' 2>&1)"
kubectl delete ingress greeter kubectl-ing >/dev/null && kubectl delete secret greeter-tls >/dev/null

echo "== serving pods, Endpoints, NetworkPolicy"
has "networkpolicy.networking.k8s.io/counter-clients created" kubectl apply -f examples/manifests/pod-net.yaml \
  && pass "kubectl apply a Deployment with containerPort, a Service and a NetworkPolicy" || fail "pod-net apply: $(kubectl apply -f examples/manifests/pod-net.yaml 2>&1)"
wait_for "kubectl get endpoints lists the serving pod on the sim's pod network" 30 has "counter +127\.10\.[0-9.]+:8080" kubectl get endpoints
has "^counter-ak +IPv4 +8080 +127\.10\." kubectl get endpointslices -l kubernetes.io/service-name=counter \
  && pass "kubectl get endpointslices (discovery.k8s.io/v1) mirrors the Endpoints" || fail "endpointslices: $(kubectl get endpointslices 2>&1)"
has "counter-clients +app=counter" kubectl get netpol && pass "kubectl get netpol" || fail "get netpol: $(kubectl get netpol 2>&1)"
has '^Ingress counter client$' kubectl get networkpolicy counter-clients -o jsonpath='{.spec.policyTypes[0]} {.spec.podSelector.matchLabels.app} {.spec.ingress[0].from[0].podSelector.matchLabels.role}' \
  && pass "kubectl get networkpolicy -o jsonpath reads the spec back" || fail "netpol jsonpath: $(kubectl get networkpolicy counter-clients -o json 2>&1)"
kubectl apply -f examples/manifests/pod-net-clients.yaml >/dev/null
wait_for "an allowed client pod reaches the serving pod twice" 30 has "hit [0-9]+ on sim-[ab] from default/allowed-client \| hit" kubectl logs allowed-client
wait_for "a client the policy does not select is denied" 30 has "denied by NetworkPolicy" kubectl logs blocked-client
has "denied by NetworkPolicy" kubectl get --raw /api/v1/namespaces/default/services/counter/proxy/ 2>&1 \
  || { kubectl get --raw /api/v1/namespaces/default/services/counter/proxy/ 2>&1 | grep -q "Forbidden\|403"; } \
  && pass "services/proxy from outside the cluster is denied by the ingress rule" || fail "proxy with policy: $(kubectl get --raw /api/v1/namespaces/default/services/counter/proxy/ 2>&1)"
has "networkpolicy.networking.k8s.io \"counter-clients\" deleted" kubectl delete netpol counter-clients && pass "kubectl delete netpol" || fail "delete netpol"
wait_for "without the policy, services/proxy reaches the serving pod" 10 has "hit [0-9]+ on sim-" kubectl get --raw /api/v1/namespaces/default/services/counter/proxy/
echo "== namespaces"
has "namespace/prod-ns created" kubectl create namespace prod-ns && pass "kubectl create namespace" || fail "create ns: $(kubectl create namespace prod-ns 2>&1)"
kubectl create namespace dev-ns >/dev/null
has "namespace/prod-ns labeled" kubectl label namespace prod-ns env=prod && pass "kubectl label namespace" || fail "label ns"
has "^prod-ns +Active" kubectl get ns && has '"env":"prod"' kubectl get ns prod-ns -o jsonpath='{.metadata.labels}' \
  && pass "kubectl get ns shows it Active with its labels" || fail "get ns: $(kubectl get ns 2>&1)"
kubectl apply -f - >/dev/null <<'NP'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: from-prod}
spec:
  podSelector: {matchLabels: {app: counter}}
  policyTypes: [Ingress]
  ingress:
  - from:
    - namespaceSelector: {matchLabels: {env: prod}}
NP
for n in prod-ns dev-ns; do
kubectl apply -n $n -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: ns-client}
spec:
  caps: [http]
  program: '"GET" "http://counter.default/" "" http emit'
POD
done
wait_for "namespaceSelector on a namespace label lets the prod namespace in" 30 has "hit [0-9]+ on sim-[ab] from prod-ns/ns-client" kubectl logs -n prod-ns ns-client
wait_for "and keeps the dev namespace out" 30 has "denied by NetworkPolicy" kubectl logs -n dev-ns ns-client
kubectl create configmap leftover -n dev-ns --from-literal=a=b >/dev/null
has 'namespace "dev-ns" deleted' kubectl delete namespace dev-ns && pass "kubectl delete namespace" || fail "delete ns"
has "No resources found" kubectl get pods,configmaps -n dev-ns && ! has "^dev-ns " kubectl get ns \
  && pass "deleting a namespace deletes everything in it" || fail "ns leftovers: $(kubectl get pods,configmaps -n dev-ns 2>&1)"
has "may not be deleted" kubectl delete namespace default && pass "the default namespace cannot be deleted" || fail "delete default"
kubectl delete netpol from-prod >/dev/null; kubectl delete namespace prod-ns >/dev/null
echo "== rolling updates of serving pods"
cat > target/kubectl-roll.yaml <<'DEP'
apiVersion: apps/v1
kind: Deployment
metadata: {name: kubectl-roll}
spec:
  replicas: 2
  strategy: {type: RollingUpdate, rollingUpdate: {maxSurge: 1, maxUnavailable: 0}}
  template:
    metadata: {labels: {app: kubectl-roll}}
    spec:
      containers: [{name: agent, ports: [{containerPort: 8310}]}]
      env: [{name: V, value: one}]
      program: '"V" env@ emit'
DEP
kubectl apply -f target/kubectl-roll.yaml >/dev/null
has "successfully rolled out" kubectl rollout status deployment/kubectl-roll --timeout=60s && pass "kubectl rollout status waits for the serving pods" || fail "rollout status 1"
has '"maxSurge":1,"maxUnavailable":0' kubectl get deployment kubectl-roll -o jsonpath='{.spec.strategy.rollingUpdate}' && pass "the RollingUpdate strategy round-trips" || fail "strategy: $(kubectl get deployment kubectl-roll -o jsonpath='{.spec.strategy}')"
sed -i 's/value: one/value: two/' target/kubectl-roll.yaml
kubectl apply -f target/kubectl-roll.yaml >/dev/null
has "successfully rolled out" kubectl rollout status deployment/kubectl-roll --timeout=60s && pass "changing the template rolls the serving pods" || fail "rollout status 2"
P=$(kubectl get pods -l app=kubectl-roll -o name | sed -n 1p)
[[ $(kubectl get pods -l app=kubectl-roll -o name | wc -l) -eq 2 ]] && has "^two" kubectl exec "${P#pod/}" -- '"V" env@ emit' \
  && pass "after the rollout both pods run the new template and the old ones are gone" || fail "rolled pods: $(kubectl get pods -l app=kubectl-roll 2>&1)"
kubectl patch deployment kubectl-roll -p '{"spec":{"strategy":{"type":"Recreate","rollingUpdate":null}}}' >/dev/null
sed -i 's/value: two/value: three/;/rollingUpdate/d;s/strategy: .*/strategy: {type: Recreate}/' target/kubectl-roll.yaml
kubectl apply -f target/kubectl-roll.yaml >/dev/null
has "successfully rolled out" kubectl rollout status deployment/kubectl-roll --timeout=60s && has '^Recreate$' kubectl get deployment kubectl-roll -o jsonpath='{.spec.strategy.type}' \
  && pass "the Recreate strategy replaces all serving pods" || fail "recreate: $(kubectl get deployment kubectl-roll -o yaml 2>&1 | grep -A3 strategy)"
kubectl rollout pause deployment/kubectl-roll >/dev/null
sed -i 's/value: three/value: four/' target/kubectl-roll.yaml
kubectl apply -f target/kubectl-roll.yaml >/dev/null
sleep 2
P=$(kubectl get pods -l app=kubectl-roll -o name | sed -n 1p)
has "^three" kubectl exec "${P#pod/}" -- '"V" env@ emit' && has "^true four$" kubectl get deployment kubectl-roll -o jsonpath='{.spec.paused} {.spec.template.spec.env[0].value}' \
  && pass "kubectl rollout pause holds a template change" || fail "pause: $(kubectl get deployment kubectl-roll -o jsonpath='{.spec}')"
kubectl rollout resume deployment/kubectl-roll >/dev/null
has "successfully rolled out" kubectl rollout status deployment/kubectl-roll --timeout=60s && P=$(kubectl get pods -l app=kubectl-roll -o name | sed -n 1p) && has "^four" kubectl exec "${P#pod/}" -- '"V" env@ emit' \
  && pass "kubectl rollout resume rolls it out" || fail "resume"
kubectl delete deployment kubectl-roll >/dev/null
cat > target/kubectl-pd.yaml <<'DEP'
apiVersion: apps/v1
kind: Deployment
metadata: {name: kubectl-pd}
spec:
  replicas: 1
  minReadySeconds: 2
  progressDeadlineSeconds: 6
  template:
    metadata: {labels: {app: kubectl-pd}}
    spec:
      containers: [{name: agent, ports: [{containerPort: 8441}]}]
      program: '"x" emit'
DEP
kubectl apply -f target/kubectl-pd.yaml >/dev/null
wait_for "minReadySeconds: a serving Pod counts as available only after it has run that long" 30 has "^1$" kubectl get deploy kubectl-pd -o jsonpath='{.status.availableReplicas}'
kubectl patch deploy kubectl-pd --type=merge -p '{"spec":{"template":{"spec":{"nodeSelector":{"disk":"none"}}}}}' >/dev/null
has "exceeded its progress deadline" kubectl rollout status deploy/kubectl-pd --timeout=40s \
  && pass "progressDeadlineSeconds: a stuck rollout reports ProgressDeadlineExceeded" || fail "deadline: $(kubectl get deploy kubectl-pd -o jsonpath='{.status.conditions}')"
kubectl delete deployment kubectl-pd >/dev/null
echo "== server-side apply"
cat > target/kubectl-ssa.yaml <<'DEP'
apiVersion: apps/v1
kind: Deployment
metadata: {name: kubectl-ssa, labels: {team: a, tier: x}}
spec:
  replicas: 1
  template:
    metadata: {labels: {app: kubectl-ssa}}
    spec:
      env: [{name: A, value: "1"}]
      program: '"A" env@ emit'
DEP
has "deployment.apps/kubectl-ssa serverside-applied" kubectl apply --server-side -f target/kubectl-ssa.yaml \
  && has "^kubectl/Apply $" kubectl get deploy kubectl-ssa -o jsonpath='{range .metadata.managedFields[*]}{.manager}/{.operation} {end}' \
  && pass "kubectl apply --server-side creates the object and records managedFields" || fail "ssa create: $(kubectl get deploy kubectl-ssa -o yaml --show-managed-fields 2>&1 | head -30)"
kubectl scale deploy kubectl-ssa --replicas=3 >/dev/null
sed -i 's/replicas: 1/replicas: 2/' target/kubectl-ssa.yaml
has 'Apply failed with 1 conflict: conflict with "kubectl" with subresource "scale": \.spec\.replicas' kubectl apply --server-side -f target/kubectl-ssa.yaml \
  && has "^3$" kubectl get deploy kubectl-ssa -o jsonpath='{.spec.replicas}' \
  && pass "a field changed through the scale subresource conflicts with the next apply" || fail "ssa conflict: $(kubectl apply --server-side -f target/kubectl-ssa.yaml 2>&1)"
has "serverside-applied" kubectl apply --server-side --force-conflicts -f target/kubectl-ssa.yaml \
  && has "^2 kubectl/Apply/ $" kubectl get deploy kubectl-ssa -o jsonpath='{.spec.replicas} {range .metadata.managedFields[*]}{.manager}/{.operation}/{.subresource} {end}' \
  && pass "--force-conflicts takes the field over" || fail "ssa force: $(kubectl get deploy kubectl-ssa -o yaml --show-managed-fields 2>&1 | head -30)"
kubectl label deploy kubectl-ssa extra=1 >/dev/null
sed -i 's/labels: {team: a, tier: x}/labels: {team: a}/' target/kubectl-ssa.yaml
kubectl apply --server-side -f target/kubectl-ssa.yaml >/dev/null
has '^\{"extra":"1","team":"a"\}$|^\{"team":"a","extra":"1"\}$' kubectl get deploy kubectl-ssa -o jsonpath='{.metadata.labels}' \
  && pass "a field dropped from the applied config is removed; fields owned by others stay" || fail "ssa prune: $(kubectl get deploy kubectl-ssa -o jsonpath='{.metadata.labels}')"
sed -i 's/value: "1"/value: "2"/' target/kubectl-ssa.yaml
kubectl apply --server-side -f target/kubectl-ssa.yaml >/dev/null
has "successfully rolled out" kubectl rollout status deployment/kubectl-ssa --timeout=60s \
  && has '^2$' kubectl get deploy kubectl-ssa -o jsonpath='{.spec.template.spec.env[0].value}' \
  && pass "server-side apply of a template change rolls the Deployment" || fail "ssa rollout"
kubectl delete deploy kubectl-ssa >/dev/null
echo "== strategic merge patch"
cat > target/kubectl-smp.yaml <<'DEP'
apiVersion: apps/v1
kind: Deployment
metadata: {name: kubectl-smp}
spec:
  replicas: 1
  template:
    metadata: {labels: {app: kubectl-smp}}
    spec:
      env: [{name: A, value: "1"}, {name: B, value: "2"}]
      program: '"B" env@ emit'
DEP
kubectl apply -f target/kubectl-smp.yaml >/dev/null
kubectl patch deployment kubectl-smp --type strategic -p '{"spec":{"template":{"spec":{"env":[{"name":"Z","value":"zz"}]}}}}' >/dev/null
has '^\[{"name":"A","value":"1"},{"name":"B","value":"2"},{"name":"Z","value":"zz"}\]$' kubectl get deployment kubectl-smp -o jsonpath='{.spec.template.spec.env}' \
  && pass "kubectl patch --type strategic merges env by name" || fail "smp patch: $(kubectl get deployment kubectl-smp -o jsonpath='{.spec.template.spec.env}')"
sed -i 's/{name: A, value: "1"}, //;s/value: "2"}]/value: "22"}, {name: C, value: "3"}]/' target/kubectl-smp.yaml
kubectl apply -f target/kubectl-smp.yaml >/dev/null
has '^\[{"name":"B","value":"22"},{"name":"C","value":"3"},{"name":"Z","value":"zz"}\]$' kubectl get deployment kubectl-smp -o jsonpath='{.spec.template.spec.env}' \
  && pass "kubectl apply removes, changes and adds env entries and keeps ones set elsewhere" || fail "smp apply: $(kubectl get deployment kubectl-smp -o jsonpath='{.spec.template.spec.env}')"
kubectl set env deployment/kubectl-smp X=9 >/dev/null && kubectl set env deployment/kubectl-smp Z- >/dev/null
has '^B=22$' kubectl set env deployment/kubectl-smp --list && has '^X=9$' kubectl set env deployment/kubectl-smp --list && ! kubectl set env deployment/kubectl-smp --list | grep -q '^Z=' \
  && pass "kubectl set env adds and removes variables" || fail "set env: $(kubectl set env deployment/kubectl-smp --list)"
kubectl delete deployment kubectl-smp >/dev/null
echo "== StatefulSet and DaemonSet rollouts (ControllerRevision)"
stsy() { printf 'apiVersion: apps/v1\nkind: StatefulSet\nmetadata: {name: kubectl-sts}\nspec:\n  replicas: 2\n  podManagementPolicy: Parallel\n  persistentVolumeClaimRetentionPolicy: {whenScaled: Delete, whenDeleted: Delete}\n  template:\n    metadata: {labels: {app: kubectl-sts}}\n    spec:\n      containers: [{name: agent, ports: [{containerPort: 8420}], volumeMounts: [{name: data, mountPath: /data}]}]\n      env: [{name: V, value: %s}]\n      program: %s\n  volumeClaimTemplates:\n  - metadata: {name: data}\n    spec: {accessModes: [ReadWriteOnce], resources: {requests: {storage: 1Mi}}}\n' "$1" "'\"V\" env@ emit'"; }
stsy one | kubectl apply -f - >/dev/null
has "roll out complete: 2 new pods" kubectl rollout status sts/kubectl-sts --timeout=60s && pass "kubectl rollout status sts (Parallel pods start together)" || fail "sts status: $(kubectl get sts kubectl-sts -o jsonpath='{.status}')"
stsy two | kubectl apply -f - >/dev/null
has "roll out complete: 2 new pods" kubectl rollout status sts/kubectl-sts --timeout=60s && has "^two$" kubectl exec kubectl-sts-0 -- '"V" env@ emit' && has "^two$" kubectl exec kubectl-sts-1 -- '"V" env@ emit' \
  && pass "a template change replaces the serving StatefulSet pods one by one" || fail "sts roll: $(kubectl exec kubectl-sts-0 -- '"V" env@ emit' 2>&1)"
has "^2 +<none>" kubectl rollout history sts/kubectl-sts && has "kubectl-sts-[0-9a-f]+ +statefulset.apps/kubectl-sts +2" kubectl get controllerrevisions \
  && pass "kubectl rollout history sts reads ControllerRevisions" || fail "sts history: $(kubectl rollout history sts/kubectl-sts 2>&1)"
kubectl rollout undo sts/kubectl-sts >/dev/null 2>&1
has "roll out complete" kubectl rollout status sts/kubectl-sts --timeout=60s && has "^one$" kubectl exec kubectl-sts-0 -- '"V" env@ emit' \
  && pass "kubectl rollout undo sts goes back to the previous template" || fail "sts undo"
kubectl scale sts kubectl-sts --replicas=1 >/dev/null
wait_for "scaling down with whenScaled: Delete removes the extra PVC" 15 bash -c "kubectl get pvc --no-headers | grep -q '^data-kubectl-sts-0' && ! kubectl get pvc --no-headers | grep -q '^data-kubectl-sts-1'"
kubectl delete sts kubectl-sts >/dev/null
wait_for "deleting with whenDeleted: Delete removes the PVCs and the revisions" 10 bash -c "! kubectl get pvc --no-headers 2>&1 | grep -q kubectl-sts && ! kubectl get controllerrevisions --no-headers 2>&1 | grep -q kubectl-sts"
dsy() { printf 'apiVersion: apps/v1\nkind: DaemonSet\nmetadata: {name: kubectl-ds}\nspec:\n  template:\n    metadata: {labels: {app: kubectl-ds}}\n    spec:\n      containers: [{name: agent, ports: [{containerPort: 8430}]}]\n      env: [{name: V, value: %s}]\n      program: %s\n' "$1" "'\"V\" env@ emit'"; }
dsy one | kubectl apply -f - >/dev/null
has "successfully rolled out" kubectl rollout status ds/kubectl-ds --timeout=60s && pass "kubectl rollout status ds" || fail "ds status: $(kubectl get ds kubectl-ds -o jsonpath='{.status}')"
dsy two | kubectl apply -f - >/dev/null
has "successfully rolled out" kubectl rollout status ds/kubectl-ds --timeout=60s \
  && [[ "$(for p in $(kubectl get pods -l app=kubectl-ds -o name); do kubectl exec ${p#pod/} -- '"V" env@ emit'; done | sort -u)" == two ]] \
  && pass "a DaemonSet template change replaces its serving pods" || fail "ds roll"
kubectl rollout undo ds/kubectl-ds --to-revision=1 >/dev/null 2>&1
has "successfully rolled out" kubectl rollout status ds/kubectl-ds --timeout=60s \
  && [[ "$(for p in $(kubectl get pods -l app=kubectl-ds -o name); do kubectl exec ${p#pod/} -- '"V" env@ emit'; done | sort -u)" == one ]] \
  && pass "kubectl rollout undo ds --to-revision=1" || fail "ds undo"
has "may not be 0 when maxSurge is 0" kubectl patch ds kubectl-ds --type=merge -p '{"spec":{"updateStrategy":{"rollingUpdate":{"maxUnavailable":0}}}}' \
  && kubectl patch ds kubectl-ds --type=merge -p '{"spec":{"updateStrategy":{"rollingUpdate":{"maxUnavailable":"100%"}}}}' >/dev/null \
  && has '"maxUnavailable":"100%"' kubectl get ds kubectl-ds -o jsonpath='{.spec.updateStrategy}' \
  && pass "DaemonSet maxUnavailable is kept; both 0 is refused" || fail "ds strategy: $(kubectl get ds kubectl-ds -o jsonpath='{.spec.updateStrategy}')"
# maxSurge: 1、maxUnavailable: 0：每个节点先起新 Pod（和旧 Pod 同一个端口，各有各的 IP），新的跑起来再删旧的
kubectl patch ds kubectl-ds --type=merge -p '{"spec":{"updateStrategy":{"rollingUpdate":{"maxSurge":1,"maxUnavailable":0}}}}' >/dev/null
OLD=$(kubectl get pods -l app=kubectl-ds -o jsonpath='{.items[*].metadata.name}')
kubectl get pods -l app=kubectl-ds -w --output-watch-events -o custom-columns=E:.type,N:.object.metadata.name,P:.object.status.phase --no-headers > target/ds-surge.watch 2>&1 &
WPID=$!; sleep 1
dsy three | kubectl apply -f - >/dev/null
kubectl rollout status ds/kubectl-ds --timeout=60s >/dev/null 2>&1 || true; sleep 1; kill $WPID 2>/dev/null || true; wait $WPID 2>/dev/null || true
# 每个旧 Pod 被删之前，都已经有一个新 Pod 跑起来了
surge_ok=$(python3 - "$OLD" target/ds-surge.watch <<'PY'
import sys
old=set(sys.argv[1].split()); ev=[l.split() for l in open(sys.argv[2]) if l.strip()]
run=0; ok=True; dels=0
for e in ev:
    if len(e) < 2: continue
    kind, name = e[0], e[1]
    if name not in old and kind == "MODIFIED" and e[-1] == "Running": run += 1
    if name in old and kind == "DELETED":
        dels += 1
        if run < dels: ok = False
print("yes" if ok and dels == len(old) else "no %s" % ev)
PY
)
[[ "$(for p in $(kubectl get pods -l app=kubectl-ds -o name); do kubectl exec ${p#pod/} -- '"V" env@ emit'; done | sort -u)" == three ]] \
  && [[ "$surge_ok" == yes ]] \
  && pass "DaemonSet maxSurge starts each new serving pod beside the old one before deleting it" || fail "ds surge: $surge_ok"
kubectl delete ds kubectl-ds >/dev/null
# StatefulSet maxUnavailable: 2 换掉两个 Pod 时不按序号一个个等
sed 's/podManagementPolicy: Parallel/updateStrategy: {rollingUpdate: {maxUnavailable: 2}}/' <<<"$(stsy a)" | kubectl apply -f - >/dev/null
kubectl rollout status sts/kubectl-sts --timeout=60s >/dev/null 2>&1 || true
U0=$(kubectl get pod kubectl-sts-0 -o jsonpath='{.metadata.uid}'); U1=$(kubectl get pod kubectl-sts-1 -o jsonpath='{.metadata.uid}')
sed 's/podManagementPolicy: Parallel/updateStrategy: {rollingUpdate: {maxUnavailable: 2}}/' <<<"$(stsy b)" | kubectl apply -f - >/dev/null
has "roll out complete: 2 new pods" kubectl rollout status sts/kubectl-sts --timeout=60s \
  && [[ "$(kubectl get pod kubectl-sts-0 -o jsonpath='{.metadata.uid}')" != "$U0" && "$(kubectl get pod kubectl-sts-1 -o jsonpath='{.metadata.uid}')" != "$U1" ]] \
  && has '"maxUnavailable":2' kubectl get sts kubectl-sts -o jsonpath='{.spec.updateStrategy}' \
  && pass "StatefulSet maxUnavailable: 2 replaces both serving pods" || fail "sts maxUnavailable: $(kubectl get sts kubectl-sts -o jsonpath='{.spec.updateStrategy} {.status}')"
kubectl delete sts kubectl-sts >/dev/null

echo "== CustomResourceDefinition"
has "customresourcedefinition.apiextensions.k8s.io/agenttasks.ak.example.com created" kubectl apply -f examples/manifests/crd.yaml \
  && pass "kubectl apply a CRD" || fail "crd apply: $(kubectl apply -f examples/manifests/crd.yaml 2>&1)"
wait_for "the new resource shows up in discovery (kubectl api-resources)" 10 has "^agenttasks +at +ak.example.com/v1 +true +AgentTask" kubectl api-resources --api-group=ak.example.com
has "agenttask.ak.example.com/nightly created" kubectl apply -f examples/manifests/crd-object.yaml && pass "kubectl apply a custom resource" || fail "cr apply: $(kubectl apply -f examples/manifests/crd-object.yaml 2>&1)"
has "^nightly +summarize the logs +1 +<none> +[0-9]+s" kubectl get at && pass "kubectl get by short name shows the printer columns" || fail "get at: $(kubectl get at 2>&1)"
has "^small 1$" kubectl get agenttask nightly -o jsonpath='{.spec.model} {.spec.replicas}' && pass "schema defaults are filled in" || fail "defaults: $(kubectl get agenttask nightly -o yaml 2>&1)"
has 'unknown field "spec.bogus"' bash -c "printf 'apiVersion: ak.example.com/v1\nkind: AgentTask\nmetadata: {name: bad}\nspec: {goal: x, bogus: 1}\n' | kubectl apply -f - 2>&1" \
  && pass "unknown fields are rejected (fieldValidation=Strict)" || fail "strict cr"
has "spec.replicas: Invalid value: 99.*less than or equal to 10" bash -c "printf 'apiVersion: ak.example.com/v1\nkind: AgentTask\nmetadata: {name: bad}\nspec: {goal: x, replicas: 99}\n' | kubectl apply -f - 2>&1" \
  && pass "the openAPIV3Schema is enforced (maximum)" || fail "schema max"
has "spec.goal: Required value" bash -c "printf 'apiVersion: ak.example.com/v1\nkind: AgentTask\nmetadata: {name: bad}\nspec: {replicas: 2}\n' | kubectl apply -f - 2>&1" \
  && pass "required fields are enforced" || fail "schema required"
cr() { printf 'apiVersion: ak.example.com/v1\nkind: AgentTask\nmetadata: {name: bad}\nspec: {goal: x, %s}\n' "$1" | kubectl apply -f - 2>&1; }
has "spec.owner in body should match '\^\[a-z\]" cr 'owner: Bad_Name' \
  && has "spec.deadline in body must be of type date-time" cr 'deadline: tomorrow' \
  && has "spec.batch in body should be a multiple of 5" cr 'batch: 7' \
  && has 'spec.tools\[1\]: Duplicate value: "kv"' cr 'tools: [kv, kv]' \
  && has "agenttask.ak.example.com/bad created" cr 'owner: team-a, deadline: "2027-01-02T03:04:05Z", batch: 10, tools: [kv, http]' \
  && pass "schema pattern, format, multipleOf and list-type set are enforced" || fail "schema extras: $(cr 'owner: Bad_Name'; cr 'deadline: tomorrow'; cr 'batch: 7'; cr 'tools: [kv, kv]')"
has "spec: Invalid value: \"object\": more than 5 replicas needs the large model" cr 'replicas: 7' \
  && has "agenttask.ak.example.com/bad configured" cr 'replicas: 7, model: large, owner: team-a, deadline: "2027-01-02T03:04:05Z", batch: 10, tools: [kv, http]' \
  && has "spec: Invalid value: \"object\": unknown tool" cr 'replicas: 7, model: large, owner: team-a, tools: [kv, shell]' \
  && has "spec.owner: Invalid value: \"string\": owner is immutable" cr 'replicas: 7, model: large, owner: team-b' \
  && pass "x-kubernetes-validations (CEL) rules, including a transition rule with oldSelf" || fail "cel: $(cr 'replicas: 7'; cr 'replicas: 7, model: large, owner: team-b')"
kubectl delete at bad >/dev/null 2>&1 || true
has "compilation failed" bash -c "printf 'apiVersion: apiextensions.k8s.io/v1\nkind: CustomResourceDefinition\nmetadata: {name: others.x.example.com}\nspec:\n  group: x.example.com\n  scope: Namespaced\n  names: {plural: others, singular: other, kind: Other}\n  versions:\n  - name: v1\n    served: true\n    storage: true\n    schema:\n      openAPIV3Schema:\n        type: object\n        x-kubernetes-validations: [{rule: \\\"self.spec.a >\\\"}]\n' | kubectl apply -f - 2>&1" \
  && pass "a CRD whose CEL rule does not compile is refused" || fail "crd cel compile"
has "uniqueItems cannot be set to true" bash -c "printf 'apiVersion: apiextensions.k8s.io/v1\nkind: CustomResourceDefinition\nmetadata: {name: things.x.example.com}\nspec:\n  group: x.example.com\n  scope: Namespaced\n  names: {plural: things, singular: thing, kind: Thing}\n  versions:\n  - name: v1\n    served: true\n    storage: true\n    schema:\n      openAPIV3Schema:\n        type: object\n        properties:\n          spec: {type: object, properties: {a: {type: array, uniqueItems: true, items: {type: string}}, b: {type: string, pattern: \\\"[a-\\\"}}}\n' | kubectl apply -f - 2>&1" \
  && pass "a CRD with uniqueItems: true is refused" || fail "crd uniqueItems"
has "scaled" kubectl scale agenttask nightly --replicas=3 && has "^3$" kubectl get at nightly -o jsonpath='{.spec.replicas}' \
  && pass "kubectl scale uses the scale subresource" || fail "scale cr"
kubectl patch at nightly --subresource=status --type=merge -p '{"status":{"phase":"Running"}}' >/dev/null
kubectl patch at nightly --type=merge -p '{"status":{"phase":"Hacked"},"spec":{"goal":"new goal"}}' >/dev/null
has "^new goal Running$" kubectl get at nightly -o jsonpath='{.spec.goal} {.status.phase}' \
  && pass "status is only written through the status subresource" || fail "status sub: $(kubectl get at nightly -o jsonpath='{.spec.goal} {.status.phase}')"
cat > target/kubectl-ssa-cr.yaml <<'CR'
apiVersion: ak.example.com/v1
kind: AgentTask
metadata: {name: ssa-cr}
spec: {goal: one, tools: [kv], replicas: 1}
CR
has "serverside-applied" kubectl apply --server-side -f target/kubectl-ssa-cr.yaml && kubectl scale at ssa-cr --replicas=4 >/dev/null \
  && sed -i 's/replicas: 1/replicas: 2/' target/kubectl-ssa-cr.yaml \
  && has 'conflict with "kubectl" with subresource "scale": \.spec\.replicas' kubectl apply --server-side -f target/kubectl-ssa-cr.yaml \
  && has "serverside-applied" kubectl apply --server-side --force-conflicts -f target/kubectl-ssa-cr.yaml \
  && has "^2$" kubectl get at ssa-cr -o jsonpath='{.spec.replicas}' \
  && pass "server-side apply on a custom resource: conflict with the scale subresource, --force-conflicts takes it" || fail "ssa cr: $(kubectl get at ssa-cr -o yaml --show-managed-fields 2>&1 | head -30)"
printf 'apiVersion: ak.example.com/v1\nkind: AgentTask\nmetadata: {name: ssa-cr}\nspec: {tools: [http]}\n' | kubectl apply --server-side --field-manager=other -f - >/dev/null
has "^\[\"kv\",\"http\"\]$" kubectl get at ssa-cr -o jsonpath='{.spec.tools}' \
  && printf 'apiVersion: ak.example.com/v1\nkind: AgentTask\nmetadata: {name: ssa-cr}\nspec: {goal: one, replicas: 2}\n' | kubectl apply --server-side --force-conflicts -f - >/dev/null \
  && has "^\[\"http\"\]$" kubectl get at ssa-cr -o jsonpath='{.spec.tools}' \
  && pass "server-side apply merges a list-type set from two managers and drops only this manager's value" || fail "ssa set: $(kubectl get at ssa-cr -o jsonpath='{.spec.tools}' 2>&1)"
kubectl delete at ssa-cr >/dev/null
has "FIELD: goal <string>" kubectl explain agenttask.spec.goal && pass "kubectl explain reads the CRD schema" || fail "explain cr: $(kubectl explain agenttask.spec.goal 2>&1)"
( kubectl get at --watch-only -o name --request-timeout=6s > target/kubectl-crwatch.txt 2>&1 & )
sleep 1.5; kubectl patch at nightly --type=merge -p '{"spec":{"goal":"watched"}}' >/dev/null
wait_for "kubectl get -w sees changes to custom resources" 8 grep -q "agenttask.ak.example.com/nightly" target/kubectl-crwatch.txt
kubectl create namespace crd-ns >/dev/null && kubectl apply -n crd-ns -f examples/manifests/crd-object.yaml >/dev/null
kubectl delete namespace crd-ns >/dev/null
has "^default +nightly " kubectl get at -A && ! kubectl get at -A | grep -q crd-ns \
  && pass "deleting a namespace deletes its custom resources" || fail "ns delete crs: $(kubectl get at -A 2>&1)"
has 'deleted' kubectl delete crd agenttasks.ak.example.com && has "the server doesn't have a resource type|could not find the requested resource" kubectl get at \
  && pass "deleting the CRD removes the resource and its objects" || fail "crd delete: $(kubectl get at 2>&1)"
echo "== event aggregation"
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-stuck}
spec: {program: '1 emit', nodeSelector: {disk: ssd}}
POD
wait_for "an unschedulable pod gets a repeated FailedScheduling event" 25 has "x[2-9] over .*FailedScheduling +Pod/kubectl-stuck +0/2 nodes are available: 2 node\(s\) didn't match" kubectl events --for pod/kubectl-stuck
has "FailedScheduling +pod/kubectl-stuck .* [2-9] +kubectl-stuck\." kubectl get events --field-selector involvedObject.name=kubectl-stuck -o wide \
  && pass "kubectl get events -o wide shows the Kubernetes columns (object, count, name)" || fail "events wide: $(kubectl get events --field-selector involvedObject.name=kubectl-stuck -o wide 2>&1)"
has "FailedScheduling" kubectl describe pod kubectl-stuck && pass "kubectl describe shows the scheduling failure" || fail "describe stuck"
has "^kubectl-stuck FailedScheduling [2-9]$" kubectl get events.events.k8s.io -o jsonpath='{range .items[?(@.series)]}{.regarding.name} {.reason} {.series.count}{"\n"}{end}' \
  && pass "events.k8s.io/v1 lists the event with its series count" || fail "events v1: $(kubectl get events.events.k8s.io -o json 2>&1 | tail -5)"
kubectl delete pod kubectl-stuck >/dev/null
echo "== cancelling running pods"
python3 - <<'PY' >/dev/null 2>&1 &
import http.server, time
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(20); b=b"late"
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", 38097), H).serve_forever()
PY
PIDS+=($!)
sleep 0.5
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-slow}
spec:
  nodeName: sim-a
  caps: [http]
  program: '"GET" "http://127.0.0.1:38097/" "" http emit'
POD
wait_for "the slow pod is running on sim-a" 10 has "^sim-a .* kubectl-slow|^sim-a .*[0-9]+ *$" kubectl get nodes -o wide
kubectl delete pod kubectl-slow --wait=false >/dev/null
wait_for "deleting a running pod cancels it on the node right away" 5 has "^sim-a .* - *$" kubectl get nodes -o wide
grep -q "cancelled by the control plane\|task [0-9]* on sim-a: err" target/kubectl-akd.log && pass "the node reports the task as cancelled" || fail "cancel log: $(tail -5 target/kubectl-akd.log)"
echo "== client certificates"
kubectl config set-credentials jane --client-certificate=$ROOT/$CC/jane.crt --client-key=$ROOT/$CC/jane.key >/dev/null
kubectl config set-credentials mallory --client-certificate=$ROOT/$CC/mallory.crt --client-key=$ROOT/$CC/mallory.key >/dev/null
out=$(kubectl --user=jane auth whoami 2>&1)
[[ $out == *jane* && $out == *devs* && $out == *qa* ]] && pass "a client certificate signed by --client-ca authenticates as its CN with O as groups" || fail "whoami cert: $out"
has 'User "jane" cannot list resource "pods"' kubectl --user=jane get pods && pass "the certificate user has no rights until bound" || fail "cert forbidden: $(kubectl --user=jane get pods 2>&1)"
kubectl create rolebinding devs-view --clusterrole=view --group=devs >/dev/null
wait_for "a rolebinding to the certificate's O group lets jane list pods" 5 has "^NAME" kubectl --user=jane get pods
has "certificate|tls|bad certificate|unknown authority" kubectl --user=mallory get pods \
  && pass "a certificate from another CA is refused in the handshake" || fail "rogue cert: $(kubectl --user=mallory get pods 2>&1)"
kubectl delete rolebinding devs-view >/dev/null

echo "== CertificateSigningRequest"
csr() { # 名字 subject 用途 [文件]
  [[ -n ${4:-} ]] || openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "$2" -keyout $CC/$1.key -out $CC/$1.csr 2>/dev/null
  printf 'apiVersion: certificates.k8s.io/v1\nkind: CertificateSigningRequest\nmetadata: {name: %s}\nspec:\n  request: %s\n  signerName: kubernetes.io/kube-apiserver-client\n  expirationSeconds: 86400\n  usages: [%s]\n' "$1" "$(base64 -w0 < ${4:-$CC/$1.csr})" "$3" | kubectl apply -f - 2>&1
}
csr kim "/O=devs/CN=kim" "client auth" >/dev/null
has "^kim +[0-9]+s +kubernetes.io/kube-apiserver-client +alice +24h +Pending" kubectl get csr \
  && pass "kubectl get csr shows the signer, the requestor and Pending" || fail "csr table: $(kubectl get csr 2>&1)"
has "certificatesigningrequest.certificates.k8s.io/kim approved" kubectl certificate approve kim \
  && has "Approved,Issued" kubectl get csr kim && pass "kubectl certificate approve issues the certificate" || fail "approve: $(kubectl get csr kim -o json 2>&1 | tail -20)"
kubectl get csr kim -o jsonpath='{.status.certificate}' | base64 -d > $CC/kim.crt
openssl verify -CAfile $CC/ca.crt $CC/kim.crt >/dev/null 2>&1 && has "CN ?= ?kim" openssl x509 -in $CC/kim.crt -noout -subject \
  && pass "the issued certificate is signed by --client-ca and keeps the request's subject" || fail "issued cert: $(openssl x509 -in $CC/kim.crt -noout -text 2>&1 | head -20)"
kubectl config set-credentials kim --client-certificate=$ROOT/$CC/kim.crt --client-key=$ROOT/$CC/kim.key >/dev/null
out=$(kubectl --user=kim auth whoami 2>&1)
[[ $out == *kim* && $out == *devs* ]] && pass "the issued certificate logs in as kim in group devs" || fail "kim whoami: $out"
csr srv "/CN=srv" "server auth" >/dev/null
kubectl certificate approve srv >/dev/null
has "Approved,Failed" kubectl get csr srv && pass "the client signer refuses a request for server auth" || fail "srv: $(kubectl get csr srv 2>&1)"
csr nope "/CN=nope" "client auth" >/dev/null
has "denied" kubectl certificate deny nope && has "Denied" kubectl get csr nope && ! has "." kubectl get csr nope -o jsonpath='{.status.certificate}' \
  && pass "kubectl certificate deny records Denied and issues nothing" || fail "deny: $(kubectl get csr nope -o json 2>&1 | tail)"
openssl req -in $CC/kim.csr -outform DER 2>/dev/null | python3 -c 'import sys,base64; d=bytearray(sys.stdin.buffer.read()); d[-3]^=1; print("-----BEGIN CERTIFICATE REQUEST-----\n"+base64.encodebytes(bytes(d)).decode()+"-----END CERTIFICATE REQUEST-----")' > $CC/bad.csr
has "signature does not verify" csr badsig "" "client auth" $CC/bad.csr && pass "a request whose signature does not verify is rejected" || fail "bad sig: $(csr badsig '' 'client auth' $CC/bad.csr)"
kubectl delete csr kim srv nope >/dev/null

echo "== kubectl attach"
python3 - <<'PY' >/dev/null 2>&1 &
import http.server, time
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(3); b=b"slow-ok"
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", 38098), H).serve_forever()
PY
PIDS+=($!)
sleep 0.5
printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: kubectl-attach}\nspec:\n  caps: [http]\n  program: %s\n' "'\"GET\" \"http://127.0.0.1:38098/\" \"\" http emit'" | kubectl apply -f - >/dev/null
wait_for "the pod to attach to is running" 10 has "^Running$" kubectl get pod kubectl-attach -o jsonpath='{.status.phase}'
out=$(timeout 30 kubectl attach kubectl-attach 2>/dev/null); rc=$?
[[ $rc == 0 && $out == *slow-ok* ]] && pass "kubectl attach waits for the running pod and prints its output" || fail "attach: rc=$rc $out"
has "cannot attach a container in a completed pod" timeout 10 kubectl attach kubectl-attach \
  && pass "kubectl attach to a completed pod is refused" || fail "attach completed: $(timeout 10 kubectl attach kubectl-attach 2>&1)"
has "^no$" kubectl auth can-i create pods/attach --as=system:serviceaccount:default:nobody \
  && pass "pods/attach is authorized as its own subresource" || fail "attach rbac"
kubectl delete pod kubectl-attach >/dev/null
kubectl apply -f - >/dev/null <<'SA'
apiVersion: v1
kind: ServiceAccount
metadata: {name: no-token}
automountServiceAccountToken: false
---
apiVersion: v1
kind: Pod
metadata: {name: kubectl-notoken}
spec:
  serviceAccountName: no-token
  program: '"/var/run/secrets/kubernetes.io/serviceaccount/token" file@ emit'
SA
wait_for "a ServiceAccount with automountServiceAccountToken: false gives its pods no token" 20 has "no volume is mounted" kubectl logs kubectl-notoken
kubectl delete pod kubectl-notoken >/dev/null; kubectl delete sa no-token >/dev/null
echo "== ResourceQuota and LimitRange"
kubectl create namespace quota-ns >/dev/null
has "resourcequota/small created" kubectl create quota small -n quota-ns --hard=pods=2,requests.cpu=1,configmaps=1 \
  && pass "kubectl create quota" || fail "create quota: $(kubectl create quota small -n quota-ns --hard=pods=2 2>&1)"
qpod() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n  containers: [{name: agent, ports: [{containerPort: %s}]}]\n  program: %s\n' "$1" "$2" "'\"q\" emit'" | kubectl apply -n quota-ns -f - 2>&1; }
has "must specify requests.cpu" qpod q0 8100 && pass "a quota on requests.cpu rejects pods without cpu requests" || fail "quota requests"
kubectl apply -n quota-ns -f - >/dev/null <<'LR'
apiVersion: v1
kind: LimitRange
metadata: {name: defaults}
spec:
  limits:
  - type: Container
    default: {cpu: 500m, memory: 64Mi}
    defaultRequest: {cpu: 400m, memory: 32Mi}
    max: {cpu: "1"}
LR
has "pod/q1 created" qpod q1 8101 && has '"requests":\{"cpu":"400m","memory":"32Mi"\}' kubectl get pod q1 -n quota-ns -o jsonpath='{.spec.containers[0].resources}' \
  && pass "LimitRange fills in default requests and limits" || fail "limitrange defaults: $(kubectl get pod q1 -n quota-ns -o jsonpath='{.spec.containers[0].resources}' 2>&1)"
has "pod/q2 created" qpod q2 8102 && pass "a second pod fits the quota (800m of 1 cpu)" || fail "q2"
has "exceeded quota: small" qpod q3 8103 && pass "a third pod is rejected: exceeded quota" || fail "q3: $(qpod q3 8103)"
has "^2$" kubectl get quota small -n quota-ns -o jsonpath='{.status.used.pods}' \
  && has "requests.cpu +800m +1" kubectl describe quota small -n quota-ns && pass "kubectl describe quota shows used against hard" || fail "describe quota: $(kubectl describe quota small -n quota-ns 2>&1)"
kubectl create configmap one -n quota-ns --from-literal=a=b >/dev/null
has "exceeded quota: small, requested: configmaps=1" kubectl create configmap two -n quota-ns --from-literal=a=b && pass "object-count quota (configmaps)" || fail "cm quota"
has "Container +cpu +- +1 +400m +500m" kubectl describe limits defaults -n quota-ns && pass "kubectl describe limitrange" || fail "describe limits: $(kubectl describe limits -n quota-ns 2>&1)"
kubectl delete namespace quota-ns >/dev/null
kubectl delete deployment counter >/dev/null; kubectl delete service counter >/dev/null; kubectl delete pod allowed-client blocked-client >/dev/null

echo "== taints, tolerations, node affinity, cordon"
apod() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n%s\n  program: %s\n' "$1" "$2" "'\"ok\" emit'" | kubectl apply -f - 2>&1; }
has "node/sim-a labeled" kubectl label node sim-a kubectl-zone=east && has "^sim-a$" kubectl get nodes -l kubectl-zone=east -o name --no-headers -o jsonpath='{.items[*].metadata.name}' \
  && pass "kubectl label node; label selectors see the new node label" || fail "label node: $(kubectl get nodes --show-labels 2>&1)"
apod aff-east '  affinity: {nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchExpressions: [{key: kubectl-zone, operator: In, values: [east]}]}]}}}' >/dev/null
apod aff-west '  affinity: {nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchExpressions: [{key: kubectl-zone, operator: In, values: [west]}]}]}}}' >/dev/null
wait_for "required nodeAffinity puts the pod on the matching node" 20 has "^Succeeded sim-a$" kubectl get pod aff-east -o jsonpath='{.status.phase} {.spec.nodeName}'
wait_for "a pod whose nodeAffinity matches no node stays Pending with the reason" 10 has "2 node\(s\) didn't match Pod's node affinity/selector" kubectl get pod aff-west -o jsonpath='{.status.reason}' 
has "node/sim-b tainted" kubectl taint node sim-b kubectl-dedicated=gpu:NoSchedule \
  && has '"key":"kubectl-dedicated"' kubectl get node sim-b -o jsonpath='{.spec.taints}' && pass "kubectl taint node" || fail "taint"
onb='  affinity: {nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchFields: [{key: metadata.name, operator: In, values: [sim-b]}]}]}}}'
apod taint-no "$onb" >/dev/null
apod taint-yes "$onb
  tolerations: [{key: kubectl-dedicated, operator: Equal, value: gpu, effect: NoSchedule}]" >/dev/null
wait_for "a pod that tolerates the taint runs on the tainted node" 20 has "^Succeeded sim-b$" kubectl get pod taint-yes -o jsonpath='{.status.phase} {.spec.nodeName}'
wait_for "a pod without the toleration is kept off the tainted node" 10 has "untolerated taint \{kubectl-dedicated: gpu\}" kubectl get pod taint-no -o jsonpath='{.status.reason}' 
has "node/sim-a cordoned" kubectl cordon sim-a && has "sim-a +Ready,SchedulingDisabled" kubectl get nodes \
  && apod cordon-east '  nodeSelector: {kubectl-zone: east}' >/dev/null && sleep 1.5 \
  && has "were unschedulable" kubectl get pod cordon-east -o jsonpath='{.status.reason}' \
  && pass "kubectl cordon keeps new pods off the node" || fail "cordon: $(kubectl get pod cordon-east -o jsonpath='{.status.reason}' 2>&1)"
kubectl uncordon sim-a >/dev/null
wait_for "kubectl uncordon lets the waiting pod run" 20 has "^Succeeded$" kubectl get pod cordon-east -o jsonpath='{.status.phase}'
apod evict-me "$onb
  tolerations: [{key: kubectl-dedicated, operator: Exists}]
  containers: [{name: agent, ports: [{containerPort: 8660}]}]" >/dev/null
wait_for "a serving pod runs on the tainted node" 20 has "^Running$" kubectl get pod evict-me -o jsonpath='{.status.phase}'
kubectl taint node sim-b kubectl-drain=now:NoExecute >/dev/null
wait_for "a NoExecute taint evicts running pods that do not tolerate it" 15 bash -c '! kubectl get pod evict-me >/dev/null 2>&1'
has "TaintManagerEviction" kubectl get events && pass "the eviction is recorded as TaintManagerEviction" || fail "eviction event"
kubectl taint node sim-b kubectl-dedicated- kubectl-drain- >/dev/null; kubectl label node sim-a kubectl-zone- >/dev/null
has "^$" kubectl get node sim-b -o jsonpath='{.spec.taints}' && pass "kubectl taint ... - removes taints" || fail "untaint: $(kubectl get node sim-b -o jsonpath='{.spec.taints}')"
kubectl delete pod aff-east aff-west taint-no taint-yes cordon-east --ignore-not-found >/dev/null
printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: drain-me, labels: {kubectl-drain: "yes"}}\nspec:\n  nodeName: sim-a\n  containers: [{name: agent, ports: [{containerPort: 8661}]}]\n  program: x\n' | kubectl apply -f - >/dev/null
wait_for "a pod runs on sim-a before the drain" 20 has "^Running$" kubectl get pod drain-me -o jsonpath='{.status.phase}'
# 只驱逐带标签的 Pod（节点上还有后面要 describe 的 Pod）
has "node/sim-a drained" kubectl drain sim-a --ignore-daemonsets --force --timeout=30s --pod-selector=kubectl-drain=yes \
  && ! kubectl get pod drain-me >/dev/null 2>&1 && has "sim-a +Ready,SchedulingDisabled" kubectl get nodes \
  && pass "kubectl drain cordons the node and deletes its pods" || fail "drain: $(kubectl drain sim-a --ignore-daemonsets --force 2>&1 | tail -3)"
kubectl uncordon sim-a >/dev/null

echo "== PodDisruptionBudget and eviction"
printf 'apiVersion: apps/v1\nkind: Deployment\nmetadata: {name: pdb-web}\nspec:\n  replicas: 2\n  selector: {matchLabels: {app: pdb-web}}\n  template:\n    metadata: {labels: {app: pdb-web}}\n    spec:\n      containers: [{name: agent, ports: [{containerPort: 8670}]}]\n      program: x\n' | kubectl apply -f - >/dev/null
kubectl create poddisruptionbudget pdb-web --selector=app=pdb-web --min-available=2 >/dev/null 2>&1
wait_for "a PDB counts the deployment's two healthy pods" 30 has "^2 2 0$" kubectl get pdb pdb-web -o jsonpath='{.status.currentHealthy} {.status.expectedPods} {.status.disruptionsAllowed}'
has "pdb-web +2 +N/A +0" kubectl get pdb && pass "kubectl get pdb shows MIN AVAILABLE and ALLOWED DISRUPTIONS" || fail "pdb table: $(kubectl get pdb 2>&1)"
has "cannot be both set" kubectl apply -f - <<<'{"apiVersion":"policy/v1","kind":"PodDisruptionBudget","metadata":{"name":"bad-pdb"},"spec":{"minAvailable":1,"maxUnavailable":1,"selector":{}}}' \
  && pass "a PDB with both minAvailable and maxUnavailable is rejected" || fail "pdb validation"
victim=$(kubectl get pods -l app=pdb-web -o jsonpath='{.items[0].metadata.name}')
code=$(curl -sk --noproxy '*' -o /tmp/evict.out -w '%{http_code}' -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -X POST "https://$API/api/v1/namespaces/default/pods/$victim/eviction" -d "{\"apiVersion\":\"policy/v1\",\"kind\":\"Eviction\",\"metadata\":{\"name\":\"$victim\"}}")
[[ $code == 429 ]] && grep -q "disruption budget" /tmp/evict.out && kubectl get pod "$victim" >/dev/null 2>&1 \
  && pass "eviction that would break the budget gets 429 and the pod stays" || fail "blocked eviction: $code $(cat /tmp/evict.out)"
node=$(kubectl get pod "$victim" -o jsonpath='{.spec.nodeName}')
has "error when evicting|Cannot evict pod" timeout 8 kubectl drain "$node" --pod-selector=app=pdb-web --timeout=4s \
  && kubectl get pod "$victim" >/dev/null 2>&1 && pass "kubectl drain stops at the PDB and keeps the pod" || fail "drain vs pdb: $(timeout 8 kubectl drain "$node" --pod-selector=app=pdb-web --timeout=4s 2>&1 | tail -3)"
kubectl uncordon "$node" >/dev/null
kubectl patch pdb pdb-web --type=merge -p '{"spec":{"minAvailable":"50%"}}' >/dev/null
wait_for "with minAvailable 50% one disruption is allowed" 20 has "^1$" kubectl get pdb pdb-web -o jsonpath='{.status.disruptionsAllowed}'
has "evicted" kubectl drain "$node" --pod-selector=app=pdb-web --timeout=30s \
  && ! kubectl get pod "$victim" >/dev/null 2>&1 && has "Evicted" kubectl get events --field-selector reason=Evicted \
  && pass "kubectl drain evicts through the eviction API when the budget allows" || fail "drain evict: $(kubectl get pods -l app=pdb-web 2>&1)"
kubectl uncordon "$node" >/dev/null
kubectl delete pdb pdb-web >/dev/null && kubectl delete deployment pdb-web >/dev/null

echo "== extended resources"
has "node/sim-b patched" kubectl patch node sim-b --subresource=status --type=json -p '[{"op":"add","path":"/status/capacity/example.com~1gpu","value":"1"}]' \
  && has "^1$" kubectl get node sim-b -o jsonpath='{.status.allocatable.example\.com/gpu}' \
  && pass "kubectl patch node --subresource=status adds an extended resource" || fail "ext patch: $(kubectl get node sim-b -o jsonpath='{.status}')"
gp() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n  containers: [{name: agent, ports: [{containerPort: %s}], resources: {limits: {example.com/gpu: 1}}}]\n  program: x\n' "$1" "$2" | kubectl apply -f - 2>&1; }
gp gpu-1 8701 >/dev/null
wait_for "a pod that asks for example.com/gpu lands on the node that has one" 20 has "^Running sim-b$" kubectl get pod gpu-1 -o jsonpath='{.status.phase} {.spec.nodeName}'
gp gpu-2 8702 >/dev/null
wait_for "a second gpu pod waits with Insufficient example.com/gpu" 10 has "2 Insufficient example\.com/gpu" kubectl get pod gpu-2 -o jsonpath='{.status.reason}'
kubectl delete pod gpu-1 >/dev/null
wait_for "the second gpu pod runs once the first one is gone" 20 has "^Running sim-b$" kubectl get pod gpu-2 -o jsonpath='{.status.phase} {.spec.nodeName}'
has "Limit must be set for non overcommitable resources" kubectl apply -f - <<<'{"apiVersion":"v1","kind":"Pod","metadata":{"name":"gpu-bad"},"spec":{"resources":{"requests":{"example.com/gpu":1}},"program":"x"}}' \
  && pass "an extended resource in requests without limits is rejected" || fail "ext requests only"
kubectl create quota gpu-quota --hard=requests.example.com/gpu=1 >/dev/null
has "exceeded quota: gpu-quota, requested: requests.example.com/gpu=1, used: requests.example.com/gpu=1, limited: requests.example.com/gpu=1" gp gpu-3 8703 \
  && has "requests.example.com/gpu +1 +1" kubectl describe quota gpu-quota \
  && pass "a ResourceQuota on requests.example.com/gpu counts the running gpu pod and rejects another" || fail "ext quota: $(gp gpu-3 8703; kubectl describe quota gpu-quota)"
kubectl delete quota gpu-quota >/dev/null
kubectl delete pod gpu-2 >/dev/null
kubectl patch node sim-b --subresource=status --type=json -p '[{"op":"remove","path":"/status/capacity/example.com~1gpu"}]' >/dev/null
has "^$" kubectl get node sim-b -o jsonpath='{.status.capacity.example\.com/gpu}' && pass "removing the capacity takes the extended resource away" || fail "ext remove"

echo "== pod affinity, anti-affinity and topology spread"
tpod() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s, labels: {app: %s}}\nspec:\n  containers: [{name: agent, ports: [{containerPort: %s}]}]\n%s\n  program: x\n' "$1" "$2" "$3" "$4" | kubectl apply -f - 2>&1; }
onb='  affinity: {nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchFields: [{key: metadata.name, operator: In, values: [sim-b]}]}]}}}'
ona='  affinity: {nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchFields: [{key: metadata.name, operator: In, values: [sim-a]}]}]}}}'
pa() { printf '  affinity: {%s: {requiredDuringSchedulingIgnoredDuringExecution: [{labelSelector: {matchLabels: {app: %s}}, topologyKey: %s}]}}' "$1" "$2" "$3"; }
tpod kdb-1 kdb 8681 "$onb" >/dev/null
wait_for "a database pod lands on sim-b" 20 has "^Running sim-b$" kubectl get pod kdb-1 -o jsonpath='{.status.phase} {.spec.nodeName}'
tpod with-db kcache 8682 "$(pa podAffinity kdb kubernetes.io/hostname)" >/dev/null
tpod away-db kaway 8683 "$(pa podAntiAffinity kdb kubernetes.io/hostname)" >/dev/null
wait_for "required podAffinity puts the pod next to the database" 20 has "^Running sim-b$" kubectl get pod with-db -o jsonpath='{.status.phase} {.spec.nodeName}'
wait_for "required podAntiAffinity keeps the pod away from the database" 20 has "^Running sim-a$" kubectl get pod away-db -o jsonpath='{.status.phase} {.spec.nodeName}'
has "^kubernetes.io/hostname$" kubectl get pod with-db -o jsonpath='{.spec.affinity.podAffinity.requiredDuringSchedulingIgnoredDuringExecution[0].topologyKey}' \
  && pass "podAffinity reads back from the API" || fail "podAffinity readback: $(kubectl get pod with-db -o jsonpath='{.spec.affinity}')"
kubectl label node sim-a sim-b kubectl-region=r1 >/dev/null
tpod anti-region kanti 8684 "$(pa podAntiAffinity kdb kubectl-region)" >/dev/null
tpod need-x kneed 8685 "$(pa podAffinity knobody kubernetes.io/hostname)" >/dev/null
wait_for "anti-affinity on a shared region leaves the pod Pending with the reason" 10 has "2 node\(s\) didn't match pod anti-affinity rules" kubectl get pod anti-region -o jsonpath='{.status.reason}'
wait_for "affinity to pods that don't exist leaves the pod Pending with the reason" 10 has "2 node\(s\) didn't match pod affinity rules" kubectl get pod need-x -o jsonpath='{.status.reason}'
printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: loner, labels: {app: klonely}}\nspec:\n  containers: [{name: agent, ports: [{containerPort: 8687}]}]\n  affinity:\n    nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchFields: [{key: metadata.name, operator: In, values: [sim-a]}]}]}}\n    podAntiAffinity: {requiredDuringSchedulingIgnoredDuringExecution: [{labelSelector: {matchLabels: {app: kloner}}, topologyKey: kubernetes.io/hostname}]}\n  program: x\n' | kubectl apply -f - >/dev/null
wait_for "a pod with anti-affinity runs on sim-a" 20 has "^Running sim-a$" kubectl get pod loner -o jsonpath='{.status.phase} {.spec.nodeName}'
tpod friend kloner 8686 "$ona" >/dev/null
wait_for "an existing pod's anti-affinity keeps a matching pod off its node" 10 has "didn't satisfy existing pods anti-affinity rules" kubectl get pod friend -o jsonpath='{.status.reason}'
kubectl delete pod kdb-1 with-db away-db anti-region need-x friend loner --wait=false >/dev/null
spod() { tpod "$1" kspread "$2" '  affinity: {nodeAffinity: {preferredDuringSchedulingIgnoredDuringExecution: [{weight: 100, preference: {matchFields: [{key: metadata.name, operator: In, values: [sim-a]}]}}]}}
  topologySpreadConstraints: [{maxSkew: 1, topologyKey: kubernetes.io/hostname, whenUnsatisfiable: DoNotSchedule, labelSelector: {matchLabels: {app: kspread}}}]'; }
for i in 1 2 3 4; do spod spread-$i 869$i >/dev/null; done
wait_for "topologySpreadConstraints spread four pods 2 and 2 although they prefer sim-a" 30 bash -c '[[ $(kubectl get pods -l app=kspread -o jsonpath="{range .items[*]}{.status.phase} {.spec.nodeName}{\"\n\"}{end}" | sort | tr "\n" " ") == "Running sim-a Running sim-a Running sim-b Running sim-b " ]]'
tpod spread-rack krack 8695 '  topologySpreadConstraints: [{maxSkew: 1, topologyKey: kubectl-rack, whenUnsatisfiable: DoNotSchedule, labelSelector: {matchLabels: {app: krack}}}]' >/dev/null
wait_for "a spread constraint on a label no node has leaves the pod Pending" 10 has "2 node\(s\) didn't match pod topology spread constraints \(missing required label\)" kubectl get pod spread-rack -o jsonpath='{.status.reason}'
has "maxSkew: Invalid value: 0" tpod bad-spread kbad 8696 '  topologySpreadConstraints: [{maxSkew: 0, topologyKey: zone, whenUnsatisfiable: DoNotSchedule}]' \
  && pass "maxSkew 0 is rejected" || fail "maxSkew 0: $(tpod bad-spread kbad 8696 '  topologySpreadConstraints: [{maxSkew: 0, topologyKey: zone, whenUnsatisfiable: DoNotSchedule}]')"
kubectl delete pod spread-1 spread-2 spread-3 spread-4 spread-rack --wait=false >/dev/null
kubectl label node sim-a sim-b kubectl-region- >/dev/null

echo "== topology spread: matchLabelKeys and node policies"
kpod() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s, labels: {app: %s, ver: "%s"}}\nspec:\n  containers: [{name: agent, ports: [{containerPort: %s}]}]\n%s\n  program: x\n' "$1" "$2" "$3" "$4" "$5" | kubectl apply -f - 2>&1; }
pin_a='  affinity: {nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchFields: [{key: metadata.name, operator: In, values: [sim-a]}]}]}}}'
pref_a='  affinity: {nodeAffinity: {preferredDuringSchedulingIgnoredDuringExecution: [{weight: 100, preference: {matchFields: [{key: metadata.name, operator: In, values: [sim-a]}]}}]}}'
kpod mk-old1 kmk v1 8721 "$pin_a" >/dev/null; kpod mk-old2 kmk v1 8722 "$pin_a" >/dev/null
wait_for "two old-version pods run on sim-a" 20 bash -c '[[ $(kubectl get pods mk-old1 mk-old2 -o jsonpath="{.items[*].spec.nodeName}") == "sim-a sim-a" ]]'
kpod mk-new kmk v2 8723 "$pref_a
  topologySpreadConstraints: [{maxSkew: 1, topologyKey: kubernetes.io/hostname, whenUnsatisfiable: DoNotSchedule, labelSelector: {matchLabels: {app: kmk}}, matchLabelKeys: [ver]}]" >/dev/null
kpod mk-all kmk v3 8724 "$pref_a
  topologySpreadConstraints: [{maxSkew: 1, topologyKey: kubernetes.io/hostname, whenUnsatisfiable: DoNotSchedule, labelSelector: {matchLabels: {app: kmk}}}]" >/dev/null
wait_for "matchLabelKeys counts only the new version, so the new pod may go to sim-a" 20 has "^Running sim-a$" kubectl get pod mk-new -o jsonpath='{.status.phase} {.spec.nodeName}'
wait_for "without matchLabelKeys the old pods count and the pod goes to sim-b" 20 has "^Running sim-b$" kubectl get pod mk-all -o jsonpath='{.status.phase} {.spec.nodeName}'
kubectl delete pod mk-old1 mk-old2 mk-new mk-all --wait=false >/dev/null
kubectl taint node sim-b kubectl-tp=x:NoSchedule >/dev/null
tspread="  topologySpreadConstraints: [{maxSkew: 1, topologyKey: kubernetes.io/hostname, whenUnsatisfiable: DoNotSchedule, labelSelector: {matchLabels: {app: ktp}}, nodeTaintsPolicy: POLICY}]"
kpod tp-1 ktp a 8731 "$pref_a
${tspread/POLICY/Honor}" >/dev/null
wait_for "the first spread pod runs on sim-a" 20 has "^Running sim-a$" kubectl get pod tp-1 -o jsonpath='{.status.phase} {.spec.nodeName}'
kpod tp-ignore ktp a 8732 "$pref_a
${tspread/POLICY/Ignore}" >/dev/null
kpod tp-honor ktp a 8733 "$pref_a
${tspread/POLICY/Honor}" >/dev/null
wait_for "nodeTaintsPolicy: Honor leaves the tainted node out of the domains" 20 has "^Running sim-a$" kubectl get pod tp-honor -o jsonpath='{.status.phase} {.spec.nodeName}'
wait_for "nodeTaintsPolicy: Ignore counts the tainted node, so the pod cannot be placed" 10 has "didn't match pod topology spread constraints" kubectl get pod tp-ignore -o jsonpath='{.status.reason}'
kubectl delete pod tp-1 tp-ignore tp-honor --wait=false >/dev/null
kubectl taint node sim-b kubectl-tp- >/dev/null

echo "== PriorityClass and preemption"
kubectl apply -f - >/dev/null <<'PC'
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata: {name: kubectl-high}
value: 1000
---
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata: {name: kubectl-low}
value: 10
---
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata: {name: kubectl-queue}
value: 1000
preemptionPolicy: Never
PC
has "kubectl-high +1000 +false" kubectl get pc && has "system-node-critical +2000001000" kubectl get priorityclasses \
  && pass "kubectl get priorityclasses (with the built-in system classes)" || fail "pc: $(kubectl get pc 2>&1)"
# 稀缺的东西是扩展资源 example.com/slot：每个节点一个
for n in sim-a sim-b; do kubectl patch node $n --subresource=status --type=json -p '[{"op":"add","path":"/status/capacity/example.com~1slot","value":"1"}]' >/dev/null; done
ppod() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n  priorityClassName: %s\n  containers: [{name: agent, ports: [{containerPort: 8650}], resources: {limits: {example.com/slot: 1}}}]\n  program: x\n' "$1" "$2" | kubectl apply ${3:+-n $3} -f - 2>&1; }
ppod prio-lo1 kubectl-low >/dev/null; ppod prio-lo2 kubectl-low >/dev/null
wait_for "two low-priority serving pods hold the one example.com/slot of each node" 20 bash -c '[[ $(kubectl get pods prio-lo1 prio-lo2 -o jsonpath="{.items[*].status.phase}") == "Running Running" ]]'
has "^kubectl-low 10$" kubectl get pod prio-lo1 -o jsonpath='{.spec.priorityClassName} {.spec.priority}' \
  && pass "admission fills spec.priority from the PriorityClass" || fail "priority: $(kubectl get pod prio-lo1 -o jsonpath='{.spec}')"
ppod prio-queue kubectl-queue >/dev/null; sleep 2
[[ $(kubectl get pods prio-queue prio-lo1 prio-lo2 -o jsonpath='{.items[*].status.phase}') == "Pending Running Running" ]] \
  && pass "preemptionPolicy: Never waits instead of preempting" || fail "never: $(kubectl get pods 2>&1)"
kubectl delete pod prio-queue >/dev/null
ppod prio-hi kubectl-high >/dev/null
wait_for "a high-priority pod preempts a low-priority one and runs" 20 has "^Running$" kubectl get pod prio-hi -o jsonpath='{.status.phase}'
has "Preempted by pod default/prio-hi on node sim-[ab]" kubectl get events --field-selector reason=Preempted \
  && [[ $(kubectl get pods prio-lo1 prio-lo2 --no-headers 2>/dev/null | wc -l) -eq 1 ]] \
  && pass "the victim got a Preempted event and was removed" || fail "preempted: $(kubectl get events 2>&1 | tail -5)"
has "no PriorityClass with name nope was found" ppod prio-bad nope && pass "an unknown priorityClassName is refused" || fail "unknown pc"
has "the system priority class cannot be deleted" kubectl delete pc system-node-critical \
  && has "value: Forbidden: may not be changed" kubectl patch pc kubectl-high --type=merge -p '{"value":5}' \
  && pass "system classes cannot be deleted and value is immutable" || fail "pc guards"
kubectl delete pod prio-hi prio-lo1 prio-lo2 --ignore-not-found >/dev/null
# 抢占尽量不违反 PDB：两个节点上各一个低优先级 Pod，sim-a 上那个有预算保护，抢占应选 sim-b
lpod() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s, labels: {kpdb: "%s"}}\nspec:\n  priorityClassName: kubectl-low\n  affinity: {nodeAffinity: {requiredDuringSchedulingIgnoredDuringExecution: {nodeSelectorTerms: [{matchFields: [{key: metadata.name, operator: In, values: [%s]}]}]}}}\n  containers: [{name: agent, ports: [{containerPort: 8651}], resources: {limits: {example.com/slot: 1}}}]\n  program: x\n' "$1" "$2" "$3" | kubectl apply -f - >/dev/null; }
lpod guarded yes sim-a; lpod plain no sim-b
kubectl create pdb guard-pdb --selector=kpdb=yes --min-available=1 >/dev/null
wait_for "two low-priority pods run, the one on sim-a under a PDB" 20 bash -c '[[ $(kubectl get pods guarded plain -o jsonpath="{.items[*].status.phase}") == "Running Running" ]]'
printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: prio-pdb}\nspec:\n  priorityClassName: kubectl-high\n  containers: [{name: agent, ports: [{containerPort: 8651}], resources: {limits: {example.com/slot: 1}}}]\n  program: x\n' | kubectl apply -f - >/dev/null
wait_for "preemption picks the node whose victim no PDB protects" 20 bash -c '[[ $(kubectl get pod prio-pdb -o jsonpath="{.status.phase} {.spec.nodeName}") == "Running sim-b" ]] && kubectl get pod guarded >/dev/null 2>&1'
kubectl delete pod prio-pdb guarded plain --ignore-not-found >/dev/null; kubectl delete pdb guard-pdb >/dev/null
for n in sim-a sim-b; do kubectl patch node $n --subresource=status --type=json -p '[{"op":"remove","path":"/status/capacity/example.com~1slot"}]' >/dev/null; done
# 每个 Pod 自己的 IP：同一个节点上两个服务型 Pod 用同一个端口，都能跑，按各自的 Pod IP 访问到各自
ipod() { printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s}\nspec:\n  nodeName: sim-a\n  containers: [{name: agent, ports: [{containerPort: 8653}]}]\n  program: |\n    "%s" emit\n' "$1" "$1" | kubectl apply -f - >/dev/null; }
ipod same-port-1; ipod same-port-2
wait_for "two serving pods with the same port run on one node" 20 bash -c '[[ $(kubectl get pods same-port-1 same-port-2 -o jsonpath="{.items[*].status.phase}") == "Running Running" ]]'
IP1=$(kubectl get pod same-port-1 -o jsonpath='{.status.podIP}'); IP2=$(kubectl get pod same-port-2 -o jsonpath='{.status.podIP}')
NIP=$(kubectl get node sim-a -o jsonpath='{.spec.podCIDR}')
[[ -n "$IP1" && "$IP1" != "$IP2" && "${IP1%.*}.0/24" == "$NIP" && "${IP2%.*}.0/24" == "$NIP" ]] \
  && pass "each pod gets its own IP from the node's /24 podCIDR" || fail "pod ips: $IP1 $IP2 cidr $NIP"
[[ $(curl -s --noproxy "*" --max-time 5 "http://$IP1:8653/") == same-port-1 && $(curl -s --noproxy "*" --max-time 5 "http://$IP2:8653/") == same-port-2 ]] \
  && pass "each pod IP reaches its own pod on the shared port" || fail "pod ip reach: $(curl -s --noproxy "*" --max-time 5 http://$IP1:8653/) / $(curl -s --noproxy "*" --max-time 5 http://$IP2:8653/)"
kubectl delete pod same-port-1 same-port-2 >/dev/null
# 任意 TCP：名字是 tcp / tcp-… 的端口收原始字节（读到对方关掉写方向或停顿），输出原样写回
kubectl apply -f - >/dev/null <<'Q'
apiVersion: v1
kind: Pod
metadata: {name: tcp-echo, labels: {app: tcp-echo}}
spec:
  containers: [{name: agent, ports: [{name: tcp-echo, containerPort: 7000}]}]
  program: |
    "echo:" "REQUEST" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: tcp-echo}
spec:
  type: NodePort
  selector: {app: tcp-echo}
  ports: [{name: raw, port: 7, targetPort: 7000, nodePort: 30007}]
Q
wait_for "a raw TCP serving pod runs" 20 has "^Running$" kubectl get pod tcp-echo -o jsonpath='{.status.phase}'
TIP=$(kubectl get pod tcp-echo -o jsonpath='{.status.podIP}')
tcpq() { python3 - "$@" <<'PY'
import socket, sys, time
s = socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=10)
s.sendall(sys.argv[3].encode())
if sys.argv[4] == "shut": s.shutdown(socket.SHUT_WR)
out = b""
while True:
    b = s.recv(4096)
    if not b: break
    out += b
print(out.decode(), end="")
PY
}
export -f tcpq
[[ $(tcpq "$TIP" 7000 "hi there" shut) == "echo:hi there" ]] && [[ $(tcpq "$TIP" 7000 "no-fin" keep) == "echo:no-fin" ]] \
  && has '"name":"tcp-echo"' kubectl get pod tcp-echo -o jsonpath='{.spec.containers[0].ports[0]}' \
  && pass "a raw TCP client reaches the pod IP (with and without closing its write side)" || fail "raw tcp: $(tcpq "$TIP" 7000 hi shut 2>&1)"
wait_for "a raw TCP client reaches the pod through the NodePort 127.0.0.1:30007" 10 bash -c "[[ \$(tcpq 127.0.0.1 30007 via-np shut 2>/dev/null) == echo:via-np ]]"
kubectl apply -f - >/dev/null <<'Q'
apiVersion: v1
kind: Pod
metadata: {name: tcp-client}
spec:
  caps: [tcp]
  program: |
    "tcp-echo:7" "via-service" tcp emit " | " emit "tcp-echo.default.svc.cluster.local:7" "fqdn" tcp emit
Q
wait_for "an agent's tcp tool reaches the raw pod through its Service by name" 30 has "^echo:via-service \| echo:fqdn$" kubectl logs tcp-client
has "echo:GET / HTTP/1.1" bash -c "curl -s --http0.9 --noproxy '*' --max-time 5 http://$TIP:7000/ 2>&1" \
  && pass "HTTP sent to a raw TCP port arrives as raw bytes" || fail "http on raw: $(curl -s --http0.9 --noproxy '*' --max-time 5 http://$TIP:7000/ 2>&1)"
kubectl delete pod tcp-echo tcp-client >/dev/null; kubectl delete svc tcp-echo >/dev/null
# 按行的交互式 TCP：line-… 端口，连接一直开着，每一行跑一次程序；kv 按连接号记住会话里的状态
kubectl apply -f - >/dev/null <<'Q'
apiVersion: v1
kind: Pod
metadata: {name: line-echo, labels: {app: line-echo}}
spec:
  caps: [kv]
  containers: [{name: agent, ports: [{name: line-chat, containerPort: 7100}]}]
  program: |
    "REQUEST_CONN" env@ "n" cat dup kv@ dup len 0 = if drop "0" then num 1 + dup rot swap kv!
    "#" emit . "REQUEST" env@ emit
---
apiVersion: v1
kind: Service
metadata: {name: line-echo}
spec:
  type: NodePort
  selector: {app: line-echo}
  ports: [{port: 71, targetPort: 7100, nodePort: 30071}]
Q
wait_for "a line-protocol pod runs" 20 has "^Running$" kubectl get pod line-echo -o jsonpath='{.status.phase}'
LIP=$(kubectl get pod line-echo -o jsonpath='{.status.podIP}')
lineq() { python3 - "$@" <<'PY'
import socket, sys
s = socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=10)
f = s.makefile("rwb")
got = []
for msg in sys.argv[3:]:
    f.write((msg + "\n").encode()); f.flush()
    got.append(f.readline().decode().rstrip("\n"))
s.shutdown(socket.SHUT_WR)
rest = f.read().decode()
print("|".join(got) + ("" if not rest else "+" + rest), end="")
PY
}
export -f lineq
[[ $(lineq "$LIP" 7100 hello again) == "#1 hello|#2 again" ]] \
  && pass "a line-protocol client gets an answer per line on one open connection (pod IP)" || fail "line: $(lineq "$LIP" 7100 hello again 2>&1)"
wait_for "the same works through NodePort 30071, with state per connection" 10 bash -c '[[ $(lineq 127.0.0.1 30071 a b c) == "#1 a|#2 b|#3 c" ]]'
( kubectl port-forward pod/line-echo 38193:7100 > target/kubectl-pf-line.log 2>&1 & echo $! > target/kubectl-pf-line.pid )
wait_for "kubectl port-forward listens on the line port" 10 grep -q "Forwarding from 127.0.0.1:38193 -> 7100" target/kubectl-pf-line.log
[[ $(lineq 127.0.0.1 38193 x y) == "#1 x|#2 y" ]] \
  && pass "kubectl port-forward answers each line as it arrives" || fail "pf line: $(lineq 127.0.0.1 38193 x y 2>&1) $(cat target/kubectl-pf-line.log)"
kill "$(cat target/kubectl-pf-line.pid)" 2>/dev/null || true
kubectl delete pod line-echo >/dev/null; kubectl delete svc line-echo >/dev/null
# UDP：protocol: UDP 的端口每个数据报跑一次程序，输出作为一个数据报回给发送方
kubectl apply -f - >/dev/null <<'Q'
apiVersion: v1
kind: Pod
metadata: {name: udp-echo, labels: {app: udp-echo}}
spec:
  containers: [{name: agent, ports: [{containerPort: 5300, protocol: UDP}]}]
  program: |
    "pong:" "REQUEST" env@ cat " from " cat "REQUEST_SOURCE" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: udp-echo}
spec:
  type: NodePort
  selector: {app: udp-echo}
  ports: [{name: dns, port: 53, targetPort: 5300, protocol: UDP, nodePort: 30053}]
Q
wait_for "a UDP serving pod runs" 20 has "^Running$" kubectl get pod udp-echo -o jsonpath='{.status.phase}'
kubectl apply -f - >/dev/null <<'Q'
apiVersion: v1
kind: Pod
metadata: {name: udp-client}
spec:
  caps: [udp]
  program: |
    "udp-echo:53" "via-svc" udp emit
Q
UIP=$(kubectl get pod udp-echo -o jsonpath='{.status.podIP}')
udpq() { python3 -c '
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(5)
s.sendto(sys.argv[3].encode(), (sys.argv[1], int(sys.argv[2])))
print(s.recvfrom(2048)[0].decode(), end="")' "$@"; }
export -f udpq
[[ $(udpq "$UIP" 5300 ping) == "pong:ping from " ]] && has '"protocol":"UDP"' kubectl get pod udp-echo -o jsonpath='{.spec.containers[0].ports[0]}' \
  && pass "a UDP datagram to the pod IP gets one datagram back" || fail "udp pod: $(udpq "$UIP" 5300 ping 2>&1)"
has "udp-echo +NodePort +10\.96\.[0-9.]+ +<none> +53:30053/UDP" kubectl get svc udp-echo \
  && wait_for "a UDP NodePort 127.0.0.1:30053 reaches the pod" 10 bash -c '[[ $(udpq 127.0.0.1 30053 np 2>/dev/null) == "pong:np from " ]]' \
  || fail "udp svc: $(kubectl get svc udp-echo 2>&1)"
wait_for "an agent's udp tool reaches the UDP pod through its Service (with its identity)" 20 has "^pong:via-svc from default/udp-client$" kubectl logs udp-client
has "protocol SCTP is not supported" bash -c "printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: sctp}\nspec:\n  containers: [{name: a, ports: [{containerPort: 1, protocol: SCTP}]}]\n  program: x\n' | kubectl apply -f - 2>&1" \
  && pass "an SCTP port is refused" || fail "sctp"
kubectl delete pod udp-echo udp-client >/dev/null; kubectl delete svc udp-echo >/dev/null
kubectl create namespace prio-ns >/dev/null
kubectl apply -n prio-ns -f - >/dev/null <<'Q'
apiVersion: v1
kind: ResourceQuota
metadata: {name: high-pods}
spec:
  hard: {pods: "1"}
  scopeSelector:
    matchExpressions: [{scopeName: PriorityClass, operator: In, values: [kubectl-high]}]
Q
has "pod/sq1 created" ppod sq1 kubectl-high prio-ns && has "exceeded quota: high-pods" ppod sq2 kubectl-high prio-ns \
  && has "pod/sq3 created" ppod sq3 kubectl-low prio-ns \
  && has "^1$" kubectl get quota high-pods -n prio-ns -o jsonpath='{.status.used.pods}' \
  && pass "a ResourceQuota with a PriorityClass scopeSelector only counts matching pods" || fail "scoped quota: $(ppod sq2 kubectl-high prio-ns; kubectl get quota -n prio-ns -o yaml 2>&1 | tail -15)"
has "unsupported scope applied to resource" bash -c "printf 'apiVersion: v1\nkind: ResourceQuota\nmetadata: {name: bad}\nspec:\n  hard: {configmaps: \"1\"}\n  scopes: [BestEffort]\n' | kubectl apply -n prio-ns -f - 2>&1" \
  && pass "a scoped quota on a non-pod resource is refused" || fail "scope validation"
kubectl delete namespace prio-ns >/dev/null
kubectl delete pc kubectl-high kubectl-low kubectl-queue >/dev/null

echo "== node-local volumes (hostPath, local-path)"
has "local-path +ak.agent/local-path +Delete +WaitForFirstConsumer" kubectl get storageclass && pass "kubectl get sc shows local-path with WaitForFirstConsumer" || fail "sc: $(kubectl get sc 2>&1)"
kubectl apply -f examples/manifests/local-disk.yaml >/dev/null
wait_for "hostPath and local-path volumes work on the sim node with a disk" 30 has "wrote on sim-a: hello.txt" kubectl logs disk-writer
[[ -f target/kubectl-disk-a/data/hello.txt ]] && pass "the file is on sim-a's disk (host directory)" || fail "no file on sim-a's disk"
has "^kernel|^sim-a$" kubectl get pv -o jsonpath='{.items[0].spec.nodeAffinity.required.nodeSelectorTerms[0].matchExpressions[0].values[0]}' \
  && pass "kubectl reads the local PV's nodeAffinity (sim-a)" || fail "pv affinity: $(kubectl get pv -o yaml 2>&1 | head -40)"
has "Bound" kubectl get pvc notes && pass "the local-path PVC is Bound" || fail "pvc notes"
kubectl delete pod disk-writer >/dev/null; kubectl delete pvc notes >/dev/null
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-hp}
spec:
  nodeName: sim-a
  volumes: [{name: hp, hostPath: {path: /shell, type: DirectoryOrCreate}}]
  containers: [{name: agent, ports: [{containerPort: 8093}], volumeMounts: [{name: hp, mountPath: /hp}]}]
  program: '"up" emit'
POD
wait_for "a serving pod with a hostPath volume runs on sim-a" 20 has "kubectl-hp +[0-9]+/[0-9]+ +Running" kubectl get pod kubectl-hp
rc=0; out=$(printf 'echo on-disk > /hp/f.txt\ncat /hp/f.txt | grep -c disk\nls /hp\nrm /hp/f.txt; ls /hp | wc -l\n' | kubectl exec -i kubectl-hp -- sh 2>&1) || rc=$?
[[ $rc == 0 && $out == $'1\nf.txt\n0' ]] \
  && pass "the shell's file commands go to the node for a hostPath volume (> cat ls rm as AgentScript on sim-a)" \
  || fail "shell hostPath: rc=$rc $(printf '%q' "$out")"
kubectl delete pod kubectl-hp >/dev/null
wait_for "deleting the PVC removes its files from sim-a's disk" 20 bash -c "[[ -z \$(ls -A target/kubectl-disk-a/local-path 2>/dev/null) ]]"

echo "== CronJob time zones"
kubectl apply -f - >/dev/null <<'CJ'
apiVersion: batch/v1
kind: CronJob
metadata: {name: kubectl-tokyo}
spec:
  schedule: "0 9 * * *"
  timeZone: Asia/Tokyo
  startingDeadlineSeconds: 120
  jobTemplate:
    spec:
      template:
        spec: {program: '"good morning" emit'}
CJ
has "^Asia/Tokyo 120$" kubectl get cronjob kubectl-tokyo -o jsonpath='{.spec.timeZone} {.spec.startingDeadlineSeconds}' \
  && pass "CronJob keeps timeZone and startingDeadlineSeconds" || fail "cj tz: $(kubectl get cronjob kubectl-tokyo -o yaml 2>&1 | head -20)"
has "unknown time zone" kubectl apply -f - <<'CJ' && pass "an unknown timeZone is rejected" || fail "bad tz accepted"
apiVersion: batch/v1
kind: CronJob
metadata: {name: kubectl-badtz}
spec:
  schedule: "0 9 * * *"
  timeZone: Mars/Olympus_Mons
  jobTemplate: {spec: {template: {spec: {program: '"x" emit'}}}}
CJ
kubectl delete cronjob kubectl-tokyo >/dev/null

echo "== auth / delete"
has "^yes" kubectl auth can-i create pods && pass "kubectl auth can-i" || fail "can-i: $(kubectl auth can-i create pods 2>&1)"

echo "== describe, events, get -w"
out=$(kubectl describe pod kubectl-hello 2>&1) || fail "describe pod: $out"
grep -qE "Node: +sim-[ab]" <<<"$out" && grep -q "Exit Code: *0" <<<"$out" && pass "kubectl describe pod shows node and container exit code" || fail "describe pod: $out"
grep -qE "Scheduled +.*Successfully assigned default/kubectl-hello to sim-" <<<"$out" && pass "describe pod lists the pod's events" || fail "describe events: $out"
has "Completed +pod/kubectl-hello" kubectl get events && pass "kubectl get events" || fail "get events: $(kubectl get events 2>&1)"
has "NodeReady" kubectl describe node sim-a && pass "kubectl describe node shows node events" || fail "describe node: $(kubectl describe node sim-a 2>&1 | tail -20)"
has "Selector: +app=kubectl-loop" kubectl describe deployment kubectl-loop && pass "kubectl describe deployment" || fail "describe deploy: $(kubectl describe deployment kubectl-loop 2>&1 | head -20)"
kubectl get pods -w --request-timeout=0 > target/kubectl-watch.out 2>&1 &
WATCH=$!
PIDS+=($WATCH)
sleep 2
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-watched}
spec: {program: "\"watched\" emit"}
POD
wait_for "kubectl get -w prints a newly created pod" 20 grep -q "kubectl-watched" target/kubectl-watch.out
kill $WATCH 2>/dev/null || true
head -1 target/kubectl-watch.out | grep -q "^NAME\|^NAMESPACE" && pass "watch output starts with the table header" || fail "watch: $(head -3 target/kubectl-watch.out)"
kubectl create configmap kubectl-rv-a --from-literal=x=1 >/dev/null
RV=$(kubectl get --raw /api/v1/namespaces/default/configmaps | python3 -c "import sys,json; print(json.load(sys.stdin)['metadata']['resourceVersion'])")
kubectl create configmap kubectl-rv-b --from-literal=x=1 >/dev/null
kubectl patch configmap kubectl-rv-a -p '{"data":{"x":"2"}}' >/dev/null
kubectl delete configmap kubectl-rv-b >/dev/null
REPLAY=$(timeout 5 kubectl get --raw "/api/v1/namespaces/default/configmaps?watch=true&resourceVersion=$RV&timeoutSeconds=2" | python3 -c "import sys,json; print(' '.join(json.loads(l)['type']+':'+json.loads(l)['object']['metadata']['name'] for l in sys.stdin))")
[[ "$REPLAY" == "ADDED:kubectl-rv-b MODIFIED:kubectl-rv-a DELETED:kubectl-rv-b" ]] \
  && pass "watch from a list resourceVersion replays the changes since then in order" || fail "replay: $REPLAY"
NEW=$(kubectl get configmap kubectl-rv-a -o jsonpath='{.metadata.resourceVersion}')
(( NEW > RV )) && pass "resourceVersion only goes up" || fail "rv: $NEW <= $RV"
has '"reason":"Expired","code":410' bash -c "timeout 5 kubectl get --raw '/api/v1/namespaces/default/configmaps?watch=true&resourceVersion=5&timeoutSeconds=1'" \
  && pass "a watch from a too old resourceVersion gets 410 Expired" || fail "410"
timeout 10 kubectl get --raw '/api/v1/namespaces/default/pods?watch=true&fieldSelector=metadata.name%3Dkubectl-quick&timeoutSeconds=4' > target/quick-watch.out 2>&1 &
wp=$!; sleep 0.5
printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: kubectl-quick}\nspec:\n  program: %s\n' "'\"hi\" emit'" | kubectl apply -f - >/dev/null
wait $wp 2>/dev/null
phases=$(python3 -c '
import json, sys
out = []
for l in open(sys.argv[1]):
    try: e = json.loads(l)
    except ValueError: continue
    out.append(e["type"][0] + ":" + e["object"]["status"]["phase"])
print(" ".join(out))' target/quick-watch.out)
[[ $phases == "A:Pending M:Running M:Succeeded" ]] && pass "a watch sees a short pod go Pending, Running, Succeeded (no step merged)" || fail "quick watch: $phases"
kubectl delete pod kubectl-quick >/dev/null
kubectl delete configmap kubectl-rv-a >/dev/null
[[ $(grep -c "kubectl-hello" target/kubectl-watch.out) -eq 1 ]] && pass "watch does not replay objects the list already showed" || fail "watch replay: $(cat target/kubectl-watch.out)"

echo "== volumes"
has "persistentvolumeclaim/kubectl-claim created" kubectl apply -f examples/kubectl/pvc.yaml && pass "kubectl apply creates a PVC" || fail "pvc apply"
wait_for "kubectl get pvc shows it Bound" 10 has "kubectl-claim +Bound +pvc-default-" kubectl get pvc
has "standard \(default\) +ak.agent/akd" kubectl get storageclass && pass "kubectl get storageclass" || fail "sc: $(kubectl get sc 2>&1)"
has "default/kubectl-claim" kubectl get pv && pass "kubectl get pv shows the claim" || fail "pv: $(kubectl get pv 2>&1)"
has "Status: +Bound" kubectl describe pvc kubectl-claim && pass "kubectl describe pvc" || fail "describe pvc: $(kubectl describe pvc kubectl-claim 2>&1)"
has 'persistentvolumeclaim "kubectl-claim" deleted' kubectl delete pvc kubectl-claim && pass "kubectl delete pvc" || fail "delete pvc: $(kubectl delete pvc kubectl-claim 2>&1)"

echo "== ServiceAccount"
has "serviceaccount/ci-bot created" kubectl create serviceaccount ci-bot && pass "kubectl create serviceaccount" || fail "create sa: $(kubectl create serviceaccount ci-bot 2>&1)"
has "^ci-bot " kubectl get sa && has "^default " kubectl get sa && pass "kubectl get sa lists ci-bot and the implicit default" || fail "get sa: $(kubectl get sa 2>&1)"
SATOK=$(kubectl create token ci-bot --duration=10m 2>&1) || fail "create token: $SATOK"
has "Forbidden|forbidden" kubectl --token="$SATOK" get pods && pass "fresh ServiceAccount token has no permissions" || fail "sa forbidden: $(kubectl --token="$SATOK" get pods 2>&1)"
has "rolebinding.rbac.authorization.k8s.io/ci-view created" kubectl create rolebinding ci-view --clusterrole=view --serviceaccount=default:ci-bot \
  && pass "kubectl create rolebinding --serviceaccount" || fail "rolebinding: $(kubectl create rolebinding ci-view --clusterrole=view --serviceaccount=default:ci-bot 2>&1)"
has "kubectl-hello" kubectl --token="$SATOK" get pods && pass "the token can list pods once bound to view" || fail "sa list: $(kubectl --token="$SATOK" get pods 2>&1)"
has "^no" kubectl --token="$SATOK" auth can-i delete pods && pass "and still cannot delete them" || fail "sa can-i delete"
[[ $(tr -cd . <<<"$SATOK" | wc -c) -eq 2 && $SATOK == eyJ* ]] && pass "kubectl create token returns a JWT" || fail "token shape: ${SATOK:0:30}"
jwt_claims() { cut -d. -f2 <<<"$1" | tr '_-' '/+' | awk '{l=length($0)%4; if(l) $0=$0 substr("===",1,4-l); print}' | base64 -d 2>/dev/null; }
grep -q '"sub":"system:serviceaccount:default:ci-bot"' <<<"$(jwt_claims "$SATOK")" && pass "the JWT names the ServiceAccount as its subject" || fail "claims: $(jwt_claims "$SATOK")"
VAULT=$(kubectl create token ci-bot --audience=vault 2>&1)
has "Unauthorized|logged in" kubectl --token="$VAULT" get pods && pass "a token for another audience cannot call the API" || fail "aud: $(kubectl --token="$VAULT" get pods 2>&1)"
printf 'apiVersion: authentication.k8s.io/v1\nkind: TokenReview\nspec:\n  token: "%s"\n  audiences: [vault]\n' "$VAULT" > target/kubectl-tr.yaml
has "^true system:serviceaccount:default:ci-bot" kubectl create --validate=false -f target/kubectl-tr.yaml -o jsonpath='{.status.authenticated} {.status.user.username}' \
  && pass "TokenReview accepts it for its own audience" || fail "tokenreview: $(kubectl create --validate=false -f target/kubectl-tr.yaml -o yaml 2>&1)"
has "keys.*ES256" curl -s --cacert target/kubectl-tls/ca.crt https://$API/openid/v1/jwks && pass "the signing key is published at /openid/v1/jwks" || fail "jwks"
has "Username +system:serviceaccount:default:ci-bot" kubectl --token="$SATOK" auth whoami && pass "kubectl auth whoami with the ServiceAccount token" || fail "whoami: $(kubectl --token="$SATOK" auth whoami 2>&1)"
has "Username +dana" kubectl auth whoami --as dana --as-group qa && has "qa" kubectl auth whoami --as dana --as-group qa \
  && pass "kubectl --as / --as-group (admin may impersonate)" || fail "as: $(kubectl auth whoami --as dana --as-group qa 2>&1)"
has "Forbidden|forbidden" kubectl get pods --as dana && pass "the impersonated user only has its own permissions" || fail "as dana get"
has "^yes" kubectl auth can-i list pods --as system:serviceaccount:default:ci-bot && pass "kubectl auth can-i --as a ServiceAccount" || fail "can-i --as sa"
has "cannot impersonate" kubectl --token="$SATOK" get pods --as admin && pass "a ServiceAccount without the impersonate verb cannot impersonate" || fail "impersonate guard: $(kubectl --token="$SATOK" get pods --as admin 2>&1)"
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-web}
spec:
  serviceAccountName: ci-bot
  containers: [{name: agent, ports: [{containerPort: 8090}]}]
  env: [{name: GREETING, value: hello}]
  program: '"up" emit'
POD
wait_for "the serving pod for exec is Running" 20 has "kubectl-web +[0-9]+/[0-9]+ +Running" kubectl get pod kubectl-web
has "^hello from sim-" kubectl exec kubectl-web -- '"GREETING" env@ emit " from " emit node emit' && pass "kubectl exec runs a command with the pod's env on its node" || fail "exec: $(kubectl exec kubectl-web -- '"GREETING" env@ emit' 2>&1)"
has "^piped" bash -c "echo piped | kubectl exec -i kubectl-web -- '\"STDIN\" env@ emit'" && pass "kubectl exec -i passes stdin" || fail "exec -i"
rc=0; kubectl exec kubectl-web -- 'nosuchword' >/dev/null 2>&1 || rc=$?; [[ $rc -eq 1 ]] && pass "a failing exec command exits non-zero" || fail "exec exit code"
TOKF=$(kubectl exec kubectl-web -- '"/var/run/secrets/kubernetes.io/serviceaccount/token" file@ emit' 2>&1)
has "kubectl-web" kubectl --token="$TOKF" get pods && pass "the pod reads its own ServiceAccount token from the automounted path" || fail "automount: ${TOKF:0:80}"
has "Forbidden|forbidden" kubectl exec kubectl-web --as dana -- '1 .' && pass "kubectl exec needs pods/exec permission" || fail "exec rbac"
# 交互式 exec：命令用 stdin@ 一行一行地读，每一行马上有回答（输出边跑边送，不等命令结束）
REPL='"ready" emit cr begin stdin@ dup len 0 = if drop 1 else "> " swap cat emit 0 then until "bye" emit'
out=$(python3 scripts/drive.py "kubectl exec -i kubectl-web -- '$REPL'" '?ready' '>alpha' '?> alpha' '>beta' '?> beta' '.' '?bye'); rc=$?
[[ $rc == 0 && $out == *"> alpha"*"> beta"*bye* ]] \
  && pass "kubectl exec -i answers each line while the command is still running (REPL)" || fail "exec repl: rc=$rc $out"
out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- '$REPL'" '?ready' '>hi\r' '?> hi' '>xy\x7fz\r' '?> xz' '.' '?bye'); rc=$?
[[ $rc == 0 && $out == *"> hi"*"> xz"*bye* ]] \
  && pass "kubectl exec -it echoes, edits a line (backspace) and ends input on Ctrl-D" || fail "exec tty: rc=$rc $(printf '%q' "$out")"
python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- '$REPL'" '?ready' '>\x03' >/dev/null 2>&1 || true
wait_for "Ctrl-C in kubectl exec -it stops the command and removes its exec pod" 10 bash -c '! kubectl get pods --no-headers 2>/dev/null | grep -q "kubectl-web-exec"'
( timeout 60 kubectl exec -i kubectl-web -- "$REPL" < <(sleep 30) >/dev/null 2>&1 & echo $! > target/exec-hang.pid )
wait_for "an exec waiting for input has its exec pod running" 10 bash -c 'kubectl get pods --no-headers 2>/dev/null | grep -q "kubectl-web-exec.*Running"'
kill "$(cat target/exec-hang.pid)" 2>/dev/null || true
wait_for "a disconnected exec client removes its exec pod" 10 bash -c '! kubectl get pods --no-headers 2>/dev/null | grep -q "kubectl-web-exec"'
# 真正的终端：exec -it POD -- sh 是一个能交互的 shell（提示符、行编辑、历史、Tab 补全、窗口大小、Ctrl-C、退出码）
rc=0; out=$(python3 scripts/drive.py --pty "stty cols 90 rows 20; kubectl exec -it kubectl-web -- sh" '?$ ' \
  '>hostn\t\r' '~kubectl-web' '~$ ' '>"wo" "rld" cat emit\r' '~world' '~$ ' \
  '>\x1b[A\x1b[H"hello " emit \r' '~hello world' '~$ ' '>tty@ emit\r' '~90x20' '~$ ' \
  '#120x33' '>tty@ emit\r' '~120x33' '~$ ' '>history\r' '~1  hostname\r' '~4  tty@ emit' '~5  history' '~$ ' '>exit 3\r') || rc=$?
[[ $rc == 3 && $out == *"agent-kernel shell"* ]] \
  && pass "kubectl exec -it POD -- sh: prompt, Tab completion, Up-arrow history with Home editing, terminal size and resize, exit code" \
  || fail "exec shell: rc=$rc $(printf '%q' "${out: -600}")"
rc=0; out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- sh" '?$ ' \
  '>"wa" "it" cat emit stdin@ drop\r' '~wait' '>\x03' '~^C' '~$ ' \
  '>"p" "w:" cat emit "noecho" tty! stdin@ "got " swap cat emit\r' '~pw:' '>s3cret\r' '~got s3cret' '~$ ' '>\x04') || rc=$?
[[ $rc == 0 && $out != *"pw:s3cret"* ]] \
  && pass "in the shell, Ctrl-C stops a running command, tty! noecho hides typed input, Ctrl-D exits" \
  || fail "shell ctrl-c/noecho: rc=$rc $(printf '%q' "${out: -600}")"
rc=0; out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- '\"K\" \">\" cat emit \"raw\" tty! key@ \"[\" swap cat \"]\" cat emit key@ \"[\" swap cat \"]\" cat emit'" \
  '~K>' '>q\x1b[A' '~[q][\x1b[A]') || rc=$?
[[ $rc == 0 ]] && pass "key@ in raw mode reads single keys, an arrow key as one key, with no Enter" || fail "key@: rc=$rc $(printf '%q' "$out")"
rc=0; out=$(printf 'hostname\n"pi" "ped" cat emit\nexit 4\n' | kubectl exec -i kubectl-web -- sh 2>&1) || rc=$?
[[ $rc == 4 && $out == *kubectl-web*piped* && $out != *'$ '* ]] \
  && pass "kubectl exec -i POD -- sh < script runs each piped line, no prompt, exit code from exit" || fail "piped sh: rc=$rc $out"
# shell 的管道、列表、变量：export 的变量传给 AgentScript（env@），AgentScript 用 stdin@ / STDIN 读管道
rc=0; out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- sh" '?$ ' \
  '>X=wor; export G="hi ${X}ld"; echo $G | grep -c hi && echo yes || echo no\r' '~1' '~yes' '~$ ' \
  ">echo '\$G' \"\$G\"; false; echo \"rc=\$?\"\r" '~$G hi world' '~rc=1' '~$ ' \
  '>"G" env@ emit | "<" "STDIN" env@ cat ">" cat emit\r' '~<hi world>' '~$ ' \
  '>echo one two | begin stdin@ dup len 0 = if drop 1 else "got " swap cat emit 0 then until "eof" emit\r' '~got one two' '~eof' '~$ ' \
  '>"b\\na\\nb\\n" emit | sort | uniq -c | sort -rn\r' '~      2 b' '~      1 a' '~$ ' \
  '>G=temp-val "G" env@ "[" swap cat "]" cat emit; "G" env@ "(" swap cat ")" cat emit\r' '~[temp-val]' '~(hi world)' '~$ ' \
  '>exit\r') || rc=$?
[[ $rc == 0 ]] \
  && pass "the shell: pipes between AgentScript and built-ins (stdin@, STDIN), && || ; \$?, variables, quoting, export to env@" \
  || fail "shell pipes/vars: rc=$rc $(printf '%q' "${out: -900}")"
# 作业控制：后台作业、jobs、后台输出不弄乱正在编辑的行、Done 报告、Ctrl-Z / bg / fg、后台读终端停下、
# Ctrl-C 只停前台作业、wait、有作业时 exit 先警告
rc=0; out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- sh" '?$ ' \
  '>sleep 1 && "from" "-bg" cat emit &\r' '~[1] ' '~$ ' '>jobs\r' '~[1]+  Running                 sleep 1 && ' '~$ ' \
  '>echo half' '~from-bg' '~$ echo half' '>way\r' '~halfway' '~[1]+  Done                    sleep 1 && ' '~$ ' \
  '>"wa" "it" cat emit stdin@ "got " swap cat emit\r' '~wait' '>\x1a' '~^Z' '~[1]+  Stopped                 "wa" "it"' '~$ ' \
  '>jobs -l\r' '~ Stopped ' '~$ ' '>bg\r' '~[1]+ "wa" "it"' '>\r' '~[1]+  Stopped (tty input)' '~$ ' \
  '>fg %1\r' '~stdin@' '>resumed\r' '~got resumed' '~$ ' \
  '>sleep 30 &\r' '~$ ' '>"x" emit stdin@ drop\r' '~x' '>\x03' '~^C' '~$ ' '>jobs\r' '~[1]+  Running                 sleep 30 &' '~$ ' \
  '>exit\r' '~There are running jobs.' '~$ ' '>kill %1\r' '~[1]+  Terminated              sleep 30' '~$ ' \
  '>sleep 1 & wait; echo "waited $?"\r' '~waited 0' '~[1]+  Done                    sleep 1' '~$ ' \
  '>exit 5\r') || rc=$?
[[ $rc == 5 ]] \
  && pass "job control: cmd &, jobs, background output above the edited line, Done at the next prompt, Ctrl-Z, bg, fg, tty input stop, Ctrl-C only the foreground job, wait, exit warns" \
  || fail "shell jobs: rc=$rc $(printf '%q' "${out: -1200}")"
# Ctrl-Z 真的让节点上的程序停下：程序一直打印节点的时钟（秒），挂起 3 秒再 fg，打印出来的时钟跳了一下
rc=0; out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- sh" '?$ ' \
  '>0 begin clock . tty@ drop 1 + dup 3000 = until\r' '~until' '@1.5' '>\x1a' '~Stopped' '~$ ' \
  '>sleep 3\r' '~$ ' '>fg\r' '~until' '@1.5' '>\x03' '~^C' '~$ ' '>exit 0\r') || rc=$?
jump=$(python3 - "$out" <<'PY'
import re, sys
o = sys.argv[1]
# 敲的命令、[1]+ Stopped 那一行、fg 显示的命令都以 until 结尾：第一段是挂起前的输出，最后一段是 fg 之后的
parts = o.split("until\r\n")
before = parts[1].split("^Z")[0] if len(parts) > 2 else ""
after = parts[-1].split("^C")[0] if len(parts) > 2 else ""
nums = [int(x) for x in re.findall(r"\b\d+\b", before + " " + after)]
print(max([b - a for a, b in zip(nums, nums[1:])] or [0]), len(nums))
PY
)
[[ $rc == 0 && ${jump%% *} -ge 2 ]] \
  && pass "Ctrl-Z suspends the program on the node (STOP) and fg resumes it (CONT): its clock jumps ($jump)" \
  || fail "shell stop/cont: rc=$rc jump=$jump $(printf '%q' "${out: -600}")"
rc=0; out=$(printf 'X=piped\nexport X\n"X" env@ emit | "[" "STDIN" env@ cat "]" cat emit\nfalse || echo "or $?"\n"bg" "-job" cat emit &\nwait\necho end; exit 3\n' | kubectl exec -i kubectl-web -- sh 2>&1) || rc=$?
[[ $rc == 3 && $out == *"[piped]"*"or 1"*"bg-job"*end* && $out != *'[1]'* ]] \
  && pass "piped sh: variables, a pipe, || and a background job with wait, no job messages" || fail "piped sh jobs: rc=$rc $out"
# POSIX 风格的 shell：没写完的输入出 PS2 接着读、函数和 local / return、here-doc、for / if / case / continue、
# 从终端 read -p、管道的各段同时跑（yes | head、不会结束的 AgentScript | head 都能结束）、$( ) 和反引号、
# 算术、AgentScript 的错误在 stderr 上（2>/dev/null）、trap INT
rc=0; out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-web -- sh" '?$ ' \
  '>f() {\r' '~> ' '>  local n=$1; echo "f:$n:$#"; return 3\r' '~> ' '>}\r' '~$ ' '>f a b; echo "rc=$?"\r' '~f:a:2' '~rc=3' '~$ ' \
  '>cat <<EOF | tr a-z A-Z\r' '~> ' '>here $HOSTNAME doc\r' '~> ' '>EOF\r' '~HERE KUBECTL-WEB DOC' '~$ ' \
  '>for i in 1 2 3; do if [ $i = 2 ]; then continue; fi; case $i in 1) echo one;; *) echo "n$i";; esac; done\r' '~one' '~n3' '~$ ' \
  '>read -p "name? " who; echo "hi ${who:-nobody}"\r' '~name? ' '>bob\r' '~hi bob' '~$ ' \
  '>yes | head -n 2 | wc -l; begin "t" emit cr 0 until | head -n 3 | wc -l\r' '~2' '~3' '~$ ' \
  '>x=$(node emit); echo "node=$x" `echo back` $((6 * 7))\r' '~node=sim-' '~back 42' '~$ ' \
  '>echo "unfinished\r' '~> ' '>end"; nosuchword 2>/dev/null || echo "failed $?"\r' '~end' '~failed 1' '~$ ' \
  '>trap "echo caught" INT; sleep 10; echo after\r' '@0.5' '>\x03' '~caught' '~after' '~$ ' \
  '>exit 0\r') || rc=$?
[[ $rc == 0 && $out != *"unknown word"* ]] \
  && pass "the shell: PS2 continuation, functions with local/return, here-doc, for/if/case/continue, read -p, concurrent pipeline stages (yes | head, endless AgentScript | head), \$( ) and backticks, arithmetic, stderr redirection, trap INT" \
  || fail "posix shell: rc=$rc $(printf '%q' "${out: -1500}")"
# kubectl exec POD -- sh -c：参数是 $0 $1，标准错误单独送，退出码；exec -i 的 stdin 一行一行地喂给读 stdin@ 的 AgentScript
rc=0; out=$(seq 1 3000 | kubectl exec -i kubectl-web -- sh -c 'for i in 1 2 3; do echo $i; done | wc -l; echo to-err >&2; nosuchword; echo "$0 $1"; seq 1 500 | 0 begin stdin@ dup len 0 = if drop 1 else drop 1 + 0 then until . cr; 0 begin stdin@ dup len 0 = if drop 1 else drop 1 + 0 then until . cr; exit 7' zero one 2>target/kubectl-sh-c.err) || rc=$?
[[ $rc == 7 && $out == $'3\nzero one\n500 \n3000 ' && $(cat target/kubectl-sh-c.err) == *to-err*"unknown word 'nosuchword'"* ]] \
  && pass "kubectl exec POD -- sh -c CMD \$0 \$1: separate stderr, exit code, piped and exec -i stdin streamed to AgentScript's stdin@" \
  || fail "sh -c: rc=$rc $(printf '%q' "$out") err: $(cat target/kubectl-sh-c.err)"
wait_for "the shell's command pods are cleaned up" 10 bash -c '! kubectl get pods --no-headers 2>/dev/null | grep -q "kubectl-web-exec"'
# attach -i 和 logs -f：stdin: true 的 Pod 等 attach 送来的输入，logs -f 实时看到它的输出
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-repl}
spec:
  containers: [{name: agent, stdin: true}]
  program: |
    "waiting" emit cr begin stdin@ dup len 0 = if drop 1 else "got " swap cat emit 0 then until "bye" emit
POD
wait_for "the stdin pod is running" 20 has "^Running$" kubectl get pod kubectl-repl -o jsonpath='{.status.phase}'
( timeout 60 kubectl logs -f kubectl-repl > target/kubectl-logs-f.out 2>&1 & echo $! > target/logs-f.pid )
wait_for "kubectl logs -f shows the output of a running pod" 10 grep -q waiting target/kubectl-logs-f.out
out=$(python3 scripts/drive.py "kubectl attach -i kubectl-repl" '>one' '?got one' '>two' '?got two' '!'); rc=$?
grep -q "got two" target/kubectl-logs-f.out && has "^Running$" kubectl get pod kubectl-repl -o jsonpath='{.status.phase}' \
  && pass "kubectl attach -i feeds the pod's stdin@ and logs -f streams its answers while it runs" || fail "attach -i: rc=$rc $out | $(cat target/kubectl-logs-f.out)"
out=$(python3 scripts/drive.py "kubectl attach -i kubectl-repl" '>three' '?got three' '.' '?bye'); rc=$?
wait_for "closing stdin ends the pod; logs -f ends with it" 15 bash -c '! kill -0 $(cat target/logs-f.pid) 2>/dev/null && grep -q bye target/kubectl-logs-f.out'
has "^Succeeded$" kubectl get pod kubectl-repl -o jsonpath='{.status.phase}' && has "got three" kubectl logs kubectl-repl \
  && pass "the stdin pod finished after its input ended" || fail "attach eof: rc=$rc $out $(kubectl get pod kubectl-repl 2>&1)"
kubectl delete pod kubectl-repl >/dev/null
kubectl create configmap web-cfg --from-literal=mode=fast >/dev/null
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-box}
spec:
  containers:
  - name: agent
    ports: [{containerPort: 8091}]
    volumeMounts: [{name: scratch, mountPath: /data}, {name: cfg, mountPath: /etc/cfg}]
  volumes: [{name: scratch, emptyDir: {}}, {name: cfg, configMap: {name: web-cfg}}]
  program: '"up" emit'
POD
wait_for "the pod for kubectl cp is Running" 20 has "kubectl-box +[0-9]+/[0-9]+ +Running" kubectl get pod kubectl-box
rm -rf target/kubectl-cp && mkdir -p target/kubectl-cp && echo "from my laptop" > target/kubectl-cp/note.txt
kubectl cp target/kubectl-cp/note.txt kubectl-box:/data/note.txt && has "^from my laptop" kubectl exec kubectl-box -- '"/data/note.txt" file@ emit' \
  && pass "kubectl cp into a pod's emptyDir, and exec sees the same emptyDir" || fail "cp in: $(kubectl cp target/kubectl-cp/note.txt kubectl-box:/data/note.txt 2>&1)"
kubectl cp kubectl-box:/etc/cfg target/kubectl-cp/cfg >/dev/null 2>&1; [[ $(cat target/kubectl-cp/cfg/mode 2>/dev/null) == fast ]] \
  && pass "kubectl cp a ConfigMap volume directory out of a pod" || fail "cp out: $(ls -R target/kubectl-cp 2>&1)"
has "read-only file system" kubectl cp target/kubectl-cp/note.txt kubectl-box:/etc/cfg/x && pass "kubectl cp into a ConfigMap volume is refused" || fail "cp ro"
rc=0; out=$(printf 'cd /data\necho one > s.txt\necho two >> s.txt\n"/data/s.txt" file@ emit | grep -c o\ncat s.txt | wc -l\nls | grep s.txt\ncat /etc/cfg/mode | tee /data/m.txt\n' | kubectl exec -i kubectl-box -- sh 2>&1) || rc=$?
[[ $rc == 0 && $out == $'2\n2\ns.txt\nfast' ]] && has "^fast" kubectl exec kubectl-box -- '"/data/m.txt" file@ emit' \
  && pass "the shell's > >> < tee and cat read and write the pod's emptyDir and ConfigMap volumes; AgentScript sees the same files" \
  || fail "shell files: rc=$rc $(printf '%q' "$out")"
# 卷上的通配符、sh 文件、while read < 文件、<<- here-doc、按描述符的重定向、here-string、子 shell
rc=0; out=$(kubectl exec -i kubectl-box -- sh 2>&1 <<'SH'
cd /data
for n in 1 2 3; do echo "line $n" > "g$n.txt"; done
echo g*.txt; echo /data/g[23].* ; echo nomatch*.zz
count() { local c=0; while read -r l; do c=$((c+1)); done < "$1"; echo "$1:$c"; }
for f in g[12].txt; do count "$f"; done
cat <<-EOF > /data/h.txt
	via here-doc ${HOSTNAME}
	EOF
"/data/h.txt" file@ emit
{ echo out; echo err >&2; } > o.txt 2> e.txt; cat o.txt e.txt
read a b <<< "x y"; echo "$b$a"
(cd /etc/cfg && cat mode && echo); pwd
printf 'echo "script $1 $#"\nexit 3\n' > s.sh; sh s.sh A B; echo "rc=$?"
SH
) || rc=$?
[[ $rc == 0 && $out == $'g1.txt g2.txt g3.txt\n/data/g2.txt /data/g3.txt\nnomatch*.zz\ng1.txt:1\ng2.txt:1\nvia here-doc kubectl-box\nout\nerr\nyx\nfast\n/data\nscript A 2\nrc=3' ]] \
  && pass "the shell: globs over the pod's volumes, sh FILE, while read < file, <<- here-doc into a file AgentScript reads, 2> and >, here-string, subshell cd" \
  || fail "shell volumes: rc=$rc $(printf '%q' "$out")"
# nohup + disown 的作业在 shell 退出以后接着跑（输出在 nohup.out 里）；Ctrl-Z 停得下只有内置命令的管道
rc=0; out=$(python3 scripts/drive.py --pty "kubectl exec -it kubectl-box -- sh" '?$ ' \
  ">cd /data; nohup sh -c 'sleep 2; echo late' &\r" '~[1] ' '~$ ' '>disown; jobs\r' '~$ ' \
  '>yes | cat > /dev/null\r' '@0.3' '>\x1a' '~[1]+  Stopped                 yes | cat > /dev/null' '~$ ' \
  '>kill %1\r' '@0.5' '>\r' '?Terminated' '>exit\r') || rc=$?
[[ $rc == 0 ]] || fail "nohup/disown: rc=$rc $(printf '%q' "${out: -800}")"
wait_for "a nohup'd, disowned job keeps running after the shell exits; Ctrl-Z stops yes | cat" 15 has "^late" kubectl exec kubectl-box -- sh -c 'cat /data/nohup.out'
kubectl delete pod kubectl-box >/dev/null
kubectl apply -f - >/dev/null <<'POD'
apiVersion: v1
kind: Pod
metadata: {name: kubectl-eph}
spec:
  containers:
  - name: agent
    ports: [{containerPort: 8092}]
    volumeMounts: [{name: small, mountPath: /small}, {name: big, mountPath: /big}]
    resources: {requests: {ephemeral-storage: 20}, limits: {ephemeral-storage: 40}}
  volumes: [{name: small, emptyDir: {sizeLimit: 10}}, {name: big, emptyDir: {}}]
  program: x
POD
wait_for "a pod with ephemeral-storage limits and an emptyDir sizeLimit runs" 20 has "^Running$" kubectl get pod kubectl-eph -o jsonpath='{.status.phase}'
has '"ephemeral-storage":"40"' kubectl get pod kubectl-eph -o jsonpath='{.spec.containers[0].resources.limits}' \
  && has '"sizeLimit":"10"' kubectl get pod kubectl-eph -o jsonpath='{.spec.volumes[0].emptyDir}' \
  && pass "ephemeral-storage and sizeLimit read back" || fail "eph readback: $(kubectl get pod kubectl-eph -o jsonpath='{.spec}')"
has "^ok$" kubectl exec kubectl-eph -- '"/small/a" "12345678" file! "ok" emit' \
  && has "emptyDir sizeLimit 10" kubectl exec kubectl-eph -- '"/small/b" "12345" file! "ok" emit' \
  && pass "writes past an emptyDir sizeLimit fail" || fail "sizeLimit: $(kubectl exec kubectl-eph -- '"/small/b" "12345" file! "ok" emit' 2>&1)"
has "^ok$" kubectl exec kubectl-eph -- '"/big/a" "1234567890123456789012345" file! "ok" emit' \
  && has "ephemeral-storage limit 40" kubectl exec kubectl-eph -- '"/big/b" "12345678901" file! "ok" emit' \
  && pass "the pod's emptyDirs together stay within limits.ephemeral-storage" || fail "eph limit: $(kubectl exec kubectl-eph -- '"/big/b" "12345678901" file! "ok" emit' 2>&1)"
kubectl delete pod kubectl-eph >/dev/null
has "^kubectl-web " kubectl get pods && ! has "exec-" kubectl get pods && pass "exec leaves no extra pods behind" || fail "exec leftovers: $(kubectl get pods 2>&1)"
kubectl delete pod kubectl-web >/dev/null
has "Unauthorized|logged in" kubectl --token="$TOKF" get pods && pass "the pod-bound token stops working when the pod is deleted" || fail "bound token"
has "configmap/kc created" kubectl create configmap kc --from-literal=greeting=hi && has '"greeting": "hi"' kubectl get configmap kc -o json \
  && pass "kubectl create configmap (protobuf body)" || fail "create cm: $(kubectl create configmap kc2 --from-literal=a=b 2>&1)"
has "secret/ks created" kubectl create secret generic ks --from-literal=pw=s3cret && has '"pw": "czNjcmV0"' kubectl get secret ks -o json \
  && pass "kubectl create secret generic (bytes become base64)" || fail "create secret: $(kubectl get secret ks -o json 2>&1)"
has 'pod "kubectl-hello" deleted' kubectl delete pod kubectl-hello && pass "kubectl delete (waits via fieldSelector watch)" || fail "delete: $(kubectl delete pod kubectl-hello 2>&1)"
has 'deployment.apps "kubectl-loop" deleted' kubectl delete deployment kubectl-loop && pass "kubectl delete deployment" || fail "delete deploy"
has "NotFound|not found" kubectl get pod kubectl-hello && pass "deleted pod is gone" || fail "still there"
echo "== pod networks on different hosts"
# 模拟节点按机器报 Pod 网络的名字；--host-id 不同的模拟节点当作在别的宿主机上，Service 的请求经控制面转过去
./target/release/ak-node-sim --name sim-c --server $GW --host-id other-host 2>/dev/null &
PIDS+=($!); SIMC=$!
wait_for "a sim node that says it is on another host joins" 15 has "^host.other-host$" kubectl get node sim-c -o jsonpath='{.metadata.labels.ak\.agent/podnet}'
[[ $(kubectl get node sim-a -o jsonpath='{.metadata.labels.ak\.agent/podnet}') == host.* && $(kubectl get node sim-a -o jsonpath='{.metadata.labels.ak\.agent/podnet}') != host.other-host ]] \
  && pass "nodes report which pod network (host) they are on as ak.agent/podnet" || fail "podnet label: $(kubectl get node sim-a --show-labels 2>&1)"
kubectl apply -f - >/dev/null <<'Q'
apiVersion: v1
kind: Pod
metadata: {name: xh-web, labels: {app: xh-web}}
spec:
  nodeName: sim-c
  containers: [{name: agent, ports: [{containerPort: 8095}]}]
  program: |
    "on " emit node emit
---
apiVersion: v1
kind: Service
metadata: {name: xh-web}
spec:
  selector: {app: xh-web}
  ports: [{port: 80, targetPort: 8095}]
Q
wait_for "a serving pod runs on the other host" 20 has "^Running$" kubectl get pod xh-web -o jsonpath='{.status.phase}'
kubectl apply -f - >/dev/null <<'Q'
apiVersion: v1
kind: Pod
metadata: {name: xh-client}
spec:
  nodeName: sim-a
  caps: [http]
  program: |
    "GET" "http://xh-web/" "" http emit
Q
wait_for "a pod on this host reaches it through the Service" 20 has "^on sim-c$" kubectl logs xh-client
has "default/xh-web -> 127\.10\.[0-9.]+:8095 on sim-c \(via the control plane\)" kubectl get events --field-selector reason=service.route \
  && pass "between pod networks of different hosts the control plane relays instead of connecting directly" || fail "xhost route: $(kubectl get events 2>&1 | grep xh-web | tail -3)"
kubectl delete pod xh-web xh-client >/dev/null; kubectl delete svc xh-web >/dev/null
kill $SIMC 2>/dev/null || true
echo "== server-side dry run (dryRun=All)"
UUID_RE='^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$'
cmdry() { printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: %s}\ndata: {a: "%s"}\n' "$1" "$2"; }
kubectl get configmaps --watch-only --output-watch-events -o name --request-timeout=0 > target/kubectl-dry-watch.out 2>&1 &
DWATCH=$!
PIDS+=($DWATCH)
sleep 1
out=$(cmdry dry-new 1 | kubectl create --dry-run=server -f - -o jsonpath='{.metadata.name} {.metadata.uid} {.metadata.creationTimestamp}' 2>&1)
read -r dn du dc <<<"$out"
[[ $dn == dry-new && $du =~ $UUID_RE && -n $dc ]] && ! kubectl get configmap dry-new >/dev/null 2>&1 \
  && pass "kubectl create --dry-run=server returns the object with uid and creationTimestamp, but stores nothing" || fail "dry create: $out / $(kubectl get configmap dry-new 2>&1)"
has "configmap/dry-new created \(server dry run\)" bash -c "$(declare -f cmdry); cmdry dry-new 1 | kubectl apply --dry-run=server -f -" \
  && ! kubectl get configmap dry-new >/dev/null 2>&1 && pass "kubectl apply --dry-run=server of a new object creates nothing" || fail "dry apply new"
cmdry dry-cm 1 | kubectl apply -f - >/dev/null
LIVE=$(kubectl get configmap dry-cm -o jsonpath='{.metadata.uid} {.metadata.resourceVersion}')
out=$(cmdry dry-cm 2 | kubectl apply --dry-run=server -f - -o jsonpath='{.data.a} {.metadata.uid} {.metadata.resourceVersion}' 2>&1)
[[ $out == "2 $LIVE" && $(kubectl get configmap dry-cm -o jsonpath='{.data.a} {.metadata.uid} {.metadata.resourceVersion}') == "1 $LIVE" ]] \
  && pass "kubectl apply --dry-run=server returns the would-be object (same uid and resourceVersion) and changes nothing" || fail "dry apply: $out / live $(kubectl get configmap dry-cm -o jsonpath='{.data.a} {.metadata.uid} {.metadata.resourceVersion}')"
cmdry dry-cm 2 > target/kubectl-dry-cm.yaml
drc=0; dout=$(kubectl diff -f target/kubectl-dry-cm.yaml 2>&1) || drc=$?
[[ $drc -eq 1 ]] && grep -q '^-  a: "1"' <<<"$dout" && grep -q '^+  a: "2"' <<<"$dout" && [[ $(kubectl get configmap dry-cm -o jsonpath='{.data.a}') == 1 ]] \
  && pass "kubectl diff shows the change and leaves the object alone" || fail "diff ($drc): $dout"
has "configmap/dry-cm patched" kubectl patch configmap dry-cm --dry-run=server -p '{"data":{"a":"3"}}' \
  && has '^3$' kubectl patch configmap dry-cm --type=json --dry-run=server -p '[{"op":"replace","path":"/data/a","value":"3"}]' -o jsonpath='{.data.a}' \
  && has '^4$' bash -c "$(declare -f cmdry); cmdry dry-cm 4 | kubectl apply --server-side --force-conflicts --dry-run=server -f - -o jsonpath='{.data.a}'" \
  && has '^1$' kubectl get configmap dry-cm -o jsonpath='{.data.a}' \
  && pass "patch (merge, JSON) and server-side apply with --dry-run=server change nothing" || fail "dry patch: $(kubectl get configmap dry-cm -o yaml 2>&1)"
has 'configmap "dry-cm" deleted from default namespace \(server dry run\)' kubectl delete configmap dry-cm --dry-run=server \
  && has '^1$' kubectl get configmap dry-cm -o jsonpath='{.data.a}' && pass "kubectl delete --dry-run=server keeps the object" || fail "dry delete: $(kubectl get configmap dry-cm 2>&1)"
kubectl create namespace dry-ns >/dev/null
has 'namespace "dry-ns" deleted \(server dry run\)' kubectl delete namespace dry-ns --dry-run=server && has '^Active$' kubectl get namespace dry-ns -o jsonpath='{.status.phase}' \
  && pass "deleting a namespace with --dry-run=server keeps it" || fail "dry ns: $(kubectl get namespace dry-ns 2>&1)"
kubectl delete namespace dry-ns >/dev/null
has "deployment.apps/dry-deploy created \(server dry run\)" bash -c "sed 's/name: kubectl-loop/name: dry-deploy/; s/app: kubectl-loop/app: dry-deploy/g' examples/kubectl/deployment.yaml | kubectl apply --dry-run=server -f -" \
  && sleep 1 && has "No resources found" kubectl get deploy,rs,pods -l app=dry-deploy && pass "a dry-run Deployment starts no controller work (no ReplicaSet, no pods)" || fail "dry deploy: $(kubectl get deploy,rs,pods -l app=dry-deploy 2>&1)"
gen=$(printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {generateName: dry-gen-}\n' | kubectl create --dry-run=server -f - -o jsonpath='{.metadata.name}' 2>&1)
[[ $gen =~ ^dry-gen-[a-z0-9]{5}$ ]] && ! kubectl get configmap "$gen" >/dev/null 2>&1 \
  && pass "generateName is filled in the dry-run answer" || fail "dry generateName: $gen"
has 'strict decoding error: unknown field "bogus"' bash -c "printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: dry-bad}\nbogus: 1\n' | kubectl apply --dry-run=server -f - 2>&1" \
  && has 'is forbidden: exceeded quota' bash -c "kubectl create namespace dry-q >/dev/null; printf 'apiVersion: v1\nkind: ResourceQuota\nmetadata: {name: q, namespace: dry-q}\nspec: {hard: {configmaps: \"0\"}}\n' | kubectl apply -f - >/dev/null; printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: c, namespace: dry-q}\n' | kubectl apply --dry-run=server -f - 2>&1" \
  && pass "dry runs are validated (fieldValidation=Strict) and admitted (ResourceQuota) like real writes" || fail "dry validation"
kubectl delete namespace dry-q >/dev/null
has 'Invalid dry run value: \\?"Bogus\\?"' bash -c "kubectl create --raw '/api/v1/namespaces/default/configmaps?dryRun=Bogus' -f target/kubectl-dry-cm.yaml 2>&1" \
  && has 'BadRequest' curl -sk --noproxy '*' -H "Authorization: Bearer $TOKEN" -X DELETE -H 'Content-Type: application/json' -d '{"dryRun":["Nope"]}' https://$API/api/v1/namespaces/default/configmaps/dry-cm \
  && kubectl get configmap dry-cm >/dev/null && pass "an unknown dryRun value is rejected with 400" || fail "bad dryRun"
sleep 1.5
kill $DWATCH 2>/dev/null || true
[[ $(grep -c 'configmap/dry-' target/kubectl-dry-watch.out) -eq 1 ]] && grep -qE '^(ADDED )?configmap/dry-cm$' target/kubectl-dry-watch.out \
  && pass "a watch saw only the real create, no dry-run writes" || fail "dry watch: $(cat target/kubectl-dry-watch.out)"
! kubectl get events | grep -q 'dry-new\|dry-gen\|dry-deploy' && pass "dry runs record no events" || fail "dry events: $(kubectl get events | grep dry-)"

echo "== object uids"
U1=$(kubectl get configmap dry-cm -o jsonpath='{.metadata.uid}')
[[ $U1 =~ $UUID_RE ]] && pass "metadata.uid is a random (version 4) UUID" || fail "uid format: $U1"
kubectl label configmap dry-cm tier=x >/dev/null; cmdry dry-cm 5 | kubectl apply -f - >/dev/null
[[ $(kubectl get configmap dry-cm -o jsonpath='{.metadata.uid}') == "$U1" ]] && pass "the uid stays the same across updates" || fail "uid changed on update"
kubectl get configmap dry-cm -o yaml > target/kubectl-dry-old.yaml
kubectl delete configmap dry-cm >/dev/null; cmdry dry-cm 1 | kubectl apply -f - >/dev/null
U2=$(kubectl get configmap dry-cm -o jsonpath='{.metadata.uid}')
[[ $U2 =~ $UUID_RE && $U2 != "$U1" ]] && pass "deleting and recreating an object with the same name gives a new uid" || fail "recreate uid: $U1 $U2"
has "Precondition failed: UID in precondition: $U1" bash -c "grep -v resourceVersion target/kubectl-dry-old.yaml | kubectl replace -f - 2>&1" \
  && pass "kubectl replace with the old object's uid is refused (409)" || fail "replace stale uid: $(grep -v resourceVersion target/kubectl-dry-old.yaml | kubectl replace -f - 2>&1)"
pre() { curl -sk --noproxy '*' -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" -X DELETE -H 'Content-Type: application/json' -d "{\"preconditions\":{\"uid\":\"$1\"}}" https://$API/api/v1/namespaces/default/configmaps/dry-cm; }
[[ $(pre "$U1") == 409 ]] && kubectl get configmap dry-cm >/dev/null && [[ $(pre "$U2") == 200 ]] && ! kubectl get configmap dry-cm >/dev/null 2>&1 \
  && pass "DELETE honours preconditions.uid" || fail "delete preconditions"
kubectl apply -f - >/dev/null <<'Q'
apiVersion: apps/v1
kind: Deployment
metadata: {name: uid-deploy}
spec:
  replicas: 1
  template:
    metadata: {labels: {app: uid-deploy}}
    spec: {program: '"x" emit'}
---
apiVersion: batch/v1
kind: Job
metadata: {name: uid-job}
spec:
  template:
    spec: {program: '"j" emit'}
Q
wait_for "the uid-deploy and uid-job pods exist" 20 bash -c "kubectl get pods -l app=uid-deploy -o name | grep -q pod/ && kubectl get pods -l job-name=uid-job -o name | grep -q pod/"
DU=$(kubectl get deployment uid-deploy -o jsonpath='{.metadata.uid}')
RS=$(kubectl get rs -l app=uid-deploy -o jsonpath='{.items[0].metadata.uid} {.items[0].metadata.ownerReferences[0].uid}')
PO=$(kubectl get pods -l app=uid-deploy -o jsonpath='{.items[0].metadata.ownerReferences[0].uid}')
read -r rsu rso <<<"$RS"
[[ $DU =~ $UUID_RE && $rso == "$DU" && $PO == "$rsu" && $rsu =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[1-8] ]] \
  && pass "ownerReferences carry the owner's uid (Deployment -> ReplicaSet -> Pod)" || fail "owner refs: deploy $DU rs $RS pod $PO"
JU=$(kubectl get job uid-job -o jsonpath='{.metadata.uid}')
[[ $JU =~ $UUID_RE && $(kubectl get pods -l job-name=uid-job -o jsonpath='{.items[0].metadata.ownerReferences[0].uid}') == "$JU" ]] \
  && pass "a Job's pods point at the Job's uid" || fail "job owner uid: $JU $(kubectl get pods -l job-name=uid-job -o yaml 2>&1 | grep -A6 ownerReferences)"
kubectl delete deployment uid-deploy >/dev/null; kubectl delete job uid-job >/dev/null
kubectl apply -f - >/dev/null <<'Q'
apiVersion: apps/v1
kind: Deployment
metadata: {name: uid-deploy}
spec:
  replicas: 1
  template:
    metadata: {labels: {app: uid-deploy}}
    spec: {program: '"x" emit'}
Q
wait_for "the recreated Deployment has its own pod" 20 bash -c "kubectl get pods -l app=uid-deploy -o name | grep -q pod/"
DU2=$(kubectl get deployment uid-deploy -o jsonpath='{.metadata.uid}')
RS2=$(kubectl get rs -l app=uid-deploy -o jsonpath='{.items[0].metadata.uid}')
POWN=$(kubectl get pods -l app=uid-deploy -o jsonpath='{range .items[*]}{.metadata.ownerReferences[0].uid}{"\n"}{end}' | sort -u)
[[ $DU2 != "$DU" && $RS2 != "$rsu" && $POWN == "$RS2" ]] \
  && pass "a recreated Deployment (same name) gets a new uid, and so does its ReplicaSet and its pods' owner" || fail "recreated deploy: $DU $DU2 $rsu $RS2 pods: $POWN"
kubectl delete deployment uid-deploy >/dev/null
# 持久化：重启后 uid 不变；老的状态文件（没有 uid）读回来时补上一次，之后也不变
UD=target/kubectl-uid-data
rm -rf "$UD"; mkdir -p "$UD"
uakd() { ./target/release/akd --api 127.0.0.1:38280 --nodes 127.0.0.1:38270 --data-dir "$UD" 2>>target/kubectl-uid-akd.log & UPID=$!; PIDS+=($UPID); for _ in $(seq 50); do curl -s --noproxy '*' -o /dev/null http://127.0.0.1:38280/healthz && break; sleep 0.1; done; }
uk() { kubectl --kubeconfig=/dev/null -s http://127.0.0.1:38280 "$@"; }
uids() { uk get configmaps,serviceaccounts,namespaces,storageclasses -A -o jsonpath='{range .items[*]}{.kind}/{.metadata.name}={.metadata.uid}{"\n"}{end}' | sort; }
uakd
cmdry keep 1 | uk apply -f - >/dev/null; uk create namespace keep-ns >/dev/null; uk create serviceaccount keep-sa >/dev/null
sleep 1.5
A1=$(uids); kill $UPID; wait $UPID 2>/dev/null || true; uakd
A2=$(uids)
[[ -n $A1 && $A1 == "$A2" ]] && ! grep -qvE "=[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$" <<<"$A1" \
  && pass "uids survive an akd restart (kept in the state file)" || fail "restart uids: $A1 / $A2"
kill $UPID; wait $UPID 2>/dev/null || true
python3 - "$UD/state.json" <<'PY'
import re, sys
p = sys.argv[1]
t = open(p).read()
# 老版本的状态文件：没有 uid / owner_uid 字段
t = re.sub(r',"(uid|owner_uid)":"[^"]*"', '', t)
open(p, "w").write(t)
PY
grep -q '"uid":"' "$UD/state.json" && fail "old-state fixture still has uids"
uakd
B1=$(uids); sleep 1.5; kill $UPID; wait $UPID 2>/dev/null || true; uakd
B2=$(uids)
[[ -n $B1 && $B1 == "$B2" ]] && grep -q '^ConfigMap/keep=' <<<"$B1" && ! grep -qvE "=[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$" <<<"$B1" \
  && [[ $(grep '^ConfigMap/keep=' <<<"$B1") != $(grep '^ConfigMap/keep=' <<<"$A1") ]] \
  && pass "an old state file without uids loads, gets uids once and keeps them" || fail "old state: $B1 / $B2"
sleep 1.5
SNAP=$(sha256sum "$UD/state.json" "$UD/state.log")
cmdry keep 9 | uk apply --dry-run=server -f - >/dev/null; uk delete namespace keep-ns --dry-run=server >/dev/null; uk create configmap dry-only --dry-run=server >/dev/null
sleep 1.5
[[ $(sha256sum "$UD/state.json" "$UD/state.log") == "$SNAP" && $(uk get configmap keep -o jsonpath='{.data.a}') == 1 ]] && ! uk get configmap dry-only >/dev/null 2>&1 \
  && pass "dry runs leave the state files untouched" || fail "dry state file"
kill $UPID; wait $UPID 2>/dev/null || true
echo "kubectl compatibility test passed"
