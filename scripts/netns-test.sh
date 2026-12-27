#!/usr/bin/env bash
# Pod 网络命名空间、IPv6 双栈和 type: LoadBalancer 的集成测试：akd + 两个 QEMU 内核节点。
#   - kernel-a 用 virtio-net 网卡连控制面，Pod 网卡接 akd 自己的交换机；kernel-b 走串口，Pod 网卡接另一台
#     “宿主机”的 ak-podnet，两台交换机之间是 VXLAN 覆盖网络，所以 kernel-a 和 kernel-b 之间的 IPv4 和 IPv6
#     Pod 流量（ARP、邻居发现、ICMPv6、TCP、UDP）都经过覆盖网络；
#   - 每个 Pod 一个网络命名空间：Pod 发起的连接的源地址是它自己的 IP（对方的 REQUEST_PEER、NetworkPolicy 的
#     ipBlock 看到的都是它），同一个节点上两个 Pod 监听同一个端口，回环只到 Pod 自己；
#   - 双栈：Pod 和节点的 IPv6 地址 / 网段、ipFamilies / ipFamilyPolicy / clusterIPs、AAAA 和 ip6.arpa、IPv6 的
#     EndpointSlice、Pod 之间的 IPv6 http / tcp / udp / ping、IPv6 的 ipBlock；
#   - LoadBalancer：--lb-pool 和 ConfigMap 的地址池、loadBalancerIP、loadBalancerClass、status.loadBalancer、
#     akd 在分到的地址上转发 TCP 和 UDP、externalTrafficPolicy Local / Cluster、删掉释放、池用完时 pending。
# 端口只用 13200–13399；LoadBalancer 的地址在 127.13.32.0/24（Linux 上整个 127/8 都在回环上，不要 root）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
API=127.0.0.1:13200
GW=127.0.0.1:13201
DNS=127.0.0.1:13253
export AK_SERVER=$API
A=./target/release/akctl
OUT=$ROOT/target/netns-test
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; wait 2>/dev/null || true; }
trap cleanup EXIT
PASSED=0
pass() { printf '  PASS %s\n' "$1"; PASSED=$((PASSED + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -40 "$OUT/akd.log" || true
  for n in kernel-a kernel-b; do echo "--- $n console"; tail -25 "$OUT/nodes/$n.log" || true; done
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
# jq 风格的取值：jget <对象> <名字> <python 表达式（j 是对象的 JSON）>
jget() { $A get "$1" "$2" -o json | python3 -c "import json,sys; j=json.load(sys.stdin); print($3)"; }
podip() { jget pod "$1" 'j["status"].get("podIP","")'; }
podip6() { jget pod "$1" '([x["ip"] for x in j["status"].get("podIPs",[]) if ":" in x["ip"]] or [""])[0]'; }
# done_pod <名字>：Pod 跑完了（成功或失败）
done_pod() { has '"phase":"(Succeeded|Failed)"' $A get pod "$1" -o json; }
logs() { $A logs "$1" 2>/dev/null || true; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$OUT" && mkdir -p "$OUT/nodes"

echo "== cluster up: akd (pod network switch, DNS, LoadBalancer pool) + 2 kernel nodes on two \"hosts\""
./target/release/akd --api $API --nodes $GW --dns $DNS --pod-net 127.0.0.1:13210 \
  --pod-net-overlay 127.0.0.1:13211 --pod-net-peer 127.0.0.1:13213 \
  --lb-pool 127.13.32.10-127.13.32.11 2>"$OUT/akd.log" &
PIDS+=($!)
./target/release/ak-podnet --listen 127.0.0.1:13212 --overlay 127.0.0.1:13213 --peer 127.0.0.1:13211 2>"$OUT/podnet-b.log" &
PIDS+=($!)
sleep 0.5
AK_NET=1 AK_PODNET=127.0.0.1:13210 AK_PODNET_PORT=13220 AK_LOGDIR=$OUT/nodes ./scripts/run-node.sh kernel-a $GW >/dev/null 2>&1 &
PIDS+=($!)
AK_PODNET=127.0.0.1:13212 AK_PODNET_PORT=13221 AK_LOGDIR=$OUT/nodes ./scripts/run-node.sh kernel-b $GW >/dev/null 2>&1 &
PIDS+=($!)
wait_for "2 kernel nodes Ready" 120 bash -c "[[ \$($A get nodes | grep -c ' Ready') -ge 2 ]]"
CIDRS_A=$(jget node kernel-a '",".join(j["spec"].get("podCIDRs",[]))')
CIDRS_B=$(jget node kernel-b '",".join(j["spec"].get("podCIDRs",[]))')
[[ $CIDRS_A =~ ^10\.244\.[0-9]+\.0/24,fd00:10:244:[0-9a-f]+::/64$ && $CIDRS_B =~ ^10\.244\.[0-9]+\.0/24,fd00:10:244:[0-9a-f]+::/64$ ]] \
  && pass "each kernel node has an IPv4 /24 and an IPv6 ULA /64 (spec.podCIDRs: $CIDRS_A / $CIDRS_B)" || fail "podCIDRs: $CIDRS_A $CIDRS_B"
NET6_A=${CIDRS_A#*,}

echo "== serving pods on both nodes"
cat <<'YAML' | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: web-a, labels: {app: web, at: a}}
spec:
  nodeName: kernel-a
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "web-a peer=" "REQUEST_PEER" env@ cat " src=" cat "REQUEST_SOURCE" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: web-b, labels: {app: web, at: b}}
spec:
  nodeName: kernel-b
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "web-b peer=" "REQUEST_PEER" env@ cat " src=" cat "REQUEST_SOURCE" env@ cat emit
---
# 同一个节点上两个 Pod 监听同一个端口
apiVersion: v1
kind: Pod
metadata: {name: twin-1}
spec:
  nodeName: kernel-b
  containers: [{name: agent, ports: [{containerPort: 8090}]}]
  program: '"twin-1" emit'
---
apiVersion: v1
kind: Pod
metadata: {name: twin-2}
spec:
  nodeName: kernel-b
  containers: [{name: agent, ports: [{containerPort: 8090}]}]
  program: '"twin-2" emit'
---
# 回环只到 Pod 自己：处理 /outer 的程序连 127.0.0.1 上自己的端口
apiVersion: v1
kind: Pod
metadata: {name: selfcall}
spec:
  nodeName: kernel-b
  caps: [http]
  containers: [{name: agent, ports: [{containerPort: 8095}]}]
  program: |
    "REQUEST_PATH" env@ "/inner" = if
      "inner peer=" "REQUEST_PEER" env@ cat emit
    else
      "outer:" emit "GET" "http://127.0.0.1:8095/inner" "" http emit
      " v6:" emit "GET" "http://[::1]:8095/inner" "" http emit
    then
---
apiVersion: v1
kind: Pod
metadata: {name: raw-b}
spec:
  nodeName: kernel-b
  containers: [{name: agent, ports: [{name: tcp-echo, containerPort: 7000}]}]
  program: |
    "raw:" "REQUEST" env@ cat " peer=" cat "REQUEST_PEER" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: udp-b, labels: {app: udp}}
spec:
  nodeName: kernel-b
  containers: [{name: agent, ports: [{containerPort: 7001, protocol: UDP}]}]
  program: |
    "dgram:" "REQUEST" env@ cat " peer=" cat "REQUEST_PEER" env@ cat emit
---
apiVersion: v1
kind: Pod
metadata: {name: guarded-b, labels: {app: guarded}}
spec:
  nodeName: kernel-b
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    "guarded peer=" "REQUEST_PEER" env@ cat emit
---
# 双栈的 Service（IPv4 在前）和只要 IPv6 的 Service
apiVersion: v1
kind: Service
metadata: {name: web-ds}
spec:
  ipFamilyPolicy: PreferDualStack
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: web-b6}
spec:
  ipFamilies: [IPv6]
  selector: {app: web, at: b}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: web-b4}
spec:
  selector: {app: web, at: b}
  ports: [{port: 80, targetPort: 8080}]
YAML
wait_for "the serving pods are Running" 120 bash -c \
  "[[ \$($A get pods | grep -cE '(web-a|web-b|twin-1|twin-2|selfcall|raw-b|udp-b|guarded-b) .*Running') -eq 8 ]]"
WA=$(podip web-a); WB=$(podip web-b); WB6=$(podip6 web-b); WA6=$(podip6 web-a)
T1=$(podip twin-1); T2=$(podip twin-2); SC=$(podip selfcall); RB6=$(podip6 raw-b); UB6=$(podip6 udp-b)
GB=$(podip guarded-b); GB6=$(podip6 guarded-b)
echo "  web-a $WA $WA6, web-b $WB $WB6"
[[ $WB6 == fd00:10:244:* && $WA6 == fd00:10:244:* && ${WB6##*:} == "$(printf '%x' "${WB##*.}")" ]] \
  && pass "pods on kernel nodes have an IPv6 address too (status.podIPs: $WB, $WB6)" || fail "podIPs: $WB $WB6"
[[ $T1 != "$T2" ]] && pass "two pods on kernel-b listen on the same port 8090, each in its own namespace ($T1, $T2)" || fail "twins $T1 $T2"

echo "== dual-stack Services, DNS and EndpointSlices"
DSIPS=$(jget svc web-ds '",".join(j["spec"]["clusterIPs"])')
DSFAM=$(jget svc web-ds '",".join(j["spec"]["ipFamilies"])+" "+j["spec"]["ipFamilyPolicy"]')
[[ $DSIPS =~ ^10\.96\.[0-9.]+,fd00:10:96::[0-9a-f]+$ && $DSFAM == "IPv4,IPv6 PreferDualStack" ]] \
  && pass "PreferDualStack gets an IPv4 and an IPv6 ClusterIP (clusterIPs $DSIPS, ipFamilies $DSFAM)" || fail "web-ds: $DSIPS $DSFAM"
B6IP=$(jget svc web-b6 'j["spec"]["clusterIP"]')
[[ $B6IP == fd00:10:96::* && $(jget svc web-b6 '",".join(j["spec"]["ipFamilies"])') == IPv6 ]] \
  && pass "ipFamilies: [IPv6] gets only an IPv6 ClusterIP ($B6IP)" || fail "web-b6: $B6IP"
DS6=${DSIPS#*,}; DS4=${DSIPS%,*}
has "^AAAA $DS6$" python3 scripts/dnsq.py $DNS web-ds.default.svc.cluster.local AAAA \
  && has "^A $DS4$" python3 scripts/dnsq.py $DNS web-ds.default.svc.cluster.local A \
  && pass "cluster DNS answers A and AAAA for the dual-stack Service" || fail "dns web-ds: $(python3 scripts/dnsq.py $DNS web-ds.default.svc.cluster.local AAAA)"
has "^NOERROR-EMPTY$" python3 scripts/dnsq.py $DNS web-b6.default.svc.cluster.local A \
  && has "^AAAA $B6IP$" python3 scripts/dnsq.py $DNS web-b6.default.svc.cluster.local AAAA \
  && pass "an IPv6-only Service has an AAAA record and no A record" || fail "dns web-b6"
REV6=$(python3 -c 'import ipaddress,sys; print(ipaddress.IPv6Address(sys.argv[1]).reverse_pointer)' "$B6IP")
has "^PTR web-b6\.default\.svc\.cluster\.local$" python3 scripts/dnsq.py $DNS "$REV6" PTR \
  && pass "ip6.arpa PTR maps the IPv6 ClusterIP back to the Service" || fail "ptr6: $(python3 scripts/dnsq.py $DNS "$REV6" PTR)"
has "^AAAA $WB6$" python3 scripts/dnsq.py $DNS "${WB6//:/-}.default.pod.cluster.local" AAAA \
  && pass "pod AAAA names (${WB6//:/-}.default.pod.cluster.local)" || fail "pod aaaa"
wait_for "IPv6 EndpointSlice web-ds-ak6 (addressType IPv6) lists both pods' IPv6 addresses" 30 bash -c \
  "curl -s http://$API/apis/discovery.k8s.io/v1/namespaces/default/endpointslices/web-ds-ak6 | python3 -c 'import json,sys; j=json.load(sys.stdin); a=sorted(x for e in j[\"endpoints\"] for x in e[\"addresses\"]); sys.exit(0 if j[\"addressType\"]==\"IPv6\" and a==sorted([\"$WA6\",\"$WB6\"]) else 1)'"
ES=http://$API/apis/discovery.k8s.io/v1/namespaces/default/endpointslices
has '"addressType":"IPv4"' curl -s $ES/web-ds-ak && [[ $(curl -s -o /dev/null -w '%{http_code}' $ES/web-b6-ak) == 404 ]] \
  && pass "the IPv4 slice stays; an IPv6-only Service has no IPv4 slice" || fail "slices"

echo "== pod-initiated traffic leaves from the pod's own network namespace"
# 客户端程序：每一项的结果（或错误）后面跟 " | "
LIB=': get -> u try "GET" u "" http catch error-msg "ERR " swap cat end emit " | " emit ;
: tq -> d -> a try a d tcp catch error-msg "ERR " swap cat end emit " | " emit ;
: uq -> d -> a try a d udp catch error-msg "ERR " swap cat end emit " | " emit ;
: pg -> h try h ping drop "PONG" catch error-msg "ERR " swap cat end emit " | " emit ;'
client() { # client <名字> <节点> <标签> <程序>
  printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s, labels: {%s}}\nspec:\n  nodeName: %s\n  restartPolicy: Never\n  caps: [http, tcp, udp, ping]\n  program: |\n' "$1" "$3" "$2"
  printf '%s\n%s\n' "$LIB" "$4" | sed 's/^/    /'
}
{
  client client-a kernel-a "role: c" "
\"A1=\" emit \"http://$WB:8080/v4\" get
\"A2=\" emit \"http://[$WB6]:8080/v6\" get
\"A3=\" emit \"http://web-b4/svc\" get
\"A4=\" emit \"http://web-b6/svc6\" get
\"A5=\" emit \"http://[$DS6]/ds6\" get
\"A6=\" emit \"[$RB6]:7000\" \"hello6\" tq
\"A7=\" emit \"[$UB6]:7001\" \"dgram6\" uq
\"A8=\" emit \"$WB\" pg
\"A9=\" emit \"$WB6\" pg
\"A10=\" emit \"http://$T1:8090/\" get
\"A11=\" emit \"http://$T2:8090/\" get
\"A12=\" emit \"http://[$(podip6 twin-1)]:8090/\" get
\"A13=\" emit \"http://127.0.0.1:8090/\" get
\"A14=\" emit \"http://$SC:8095/outer\" get
\"A15=\" emit \"http://$WA:8080/same-node\" get"
} | $A apply -f - >/dev/null
wait_for "client-a (kernel-a) finished" 180 done_pod client-a
CA=$(podip client-a); CA6=$(podip6 client-a); OUTA=$(logs client-a)
echo "  client-a $CA $CA6"
echo "$OUTA" | tr '|' '\n' | sed 's/^/    /' | head -20
field() { grep -oE "$1=[^|]*" <<<"$OUTA" | head -1; }
[[ $(field A1) == "A1=web-b peer=$CA src=default/client-a " ]] \
  && pass "IPv4 pod to pod across the overlay: the server sees the client's own pod IP as the source ($CA, not the node's .1)" || fail "A1: $(field A1)"
[[ $(field A2) == "A2=web-b peer=$CA6 src=default/client-a " ]] \
  && pass "IPv6 pod to pod across the overlay (ND, TCP over IPv6): the source is the client's own IPv6 address" || fail "A2: $(field A2)"
[[ $(field A3) == "A3=web-b peer=$CA src=default/client-a " ]] \
  && pass "via a ClusterIP Service the endpoint still sees the client pod's own IP" || fail "A3: $(field A3)"
[[ $(field A4) == "A4=web-b peer=$CA6 src=default/client-a " ]] \
  && pass "an IPv6-only Service by name: AAAA lookup, IPv6 ClusterIP, direct IPv6 to the endpoint" || fail "A4: $(field A4)"
[[ $(field A5) =~ ^A5=web-[ab]\ peer=$CA6 ]] \
  && pass "the dual-stack Service's IPv6 ClusterIP works too" || fail "A5: $(field A5)"
[[ $(field A6) == "A6=raw:hello6 peer=$CA6 " ]] && pass "raw TCP over IPv6 between pods (tcp tool)" || fail "A6: $(field A6)"
[[ $(field A7) == "A7=dgram:dgram6 peer=$CA6 " ]] && pass "UDP over IPv6 between pods (udp tool)" || fail "A7: $(field A7)"
[[ $(field A8) == "A8=PONG " && $(field A9) == "A9=PONG " ]] \
  && pass "ping: ICMP echo and ICMPv6 echo between pods' network namespaces" || fail "ping: $(field A8) $(field A9)"
[[ $(field A10) == "A10=twin-1 " && $(field A11) == "A11=twin-2 " && $(field A12) == "A12=twin-1 " ]] \
  && pass "each same-port pod is reached by its own IPv4 and IPv6 address" || fail "twins: $(field A10) $(field A11) $(field A12)"
[[ $(field A13) =~ ^A13=ERR.*refused ]] \
  && pass "a pod's loopback is its own: 127.0.0.1:8090 is refused although pods on kernel-b listen on 8090" || fail "A13: $(field A13)"
[[ $(field A14) == "A14=outer:inner peer=$SC v6:inner peer=$SC " ]] \
  && pass "a pod reaches its own port on 127.0.0.1 and ::1" || fail "A14: $(field A14)"
[[ $(field A15) == "A15=web-a peer=$CA src=default/client-a " ]] \
  && pass "a pod on the same node is reached with the caller's own address as the source" || fail "A15: $(field A15)"
grep -q "netns $CA" "$OUT/nodes/kernel-a.log" && grep -qE "netns $CA down" "$OUT/nodes/kernel-a.log" \
  && pass "kernel-a set up client-a's network namespace and tore it down when the pod ended" || fail "netns log: $(grep netns "$OUT/nodes/kernel-a.log" | tail -3)"
grep -q "learned 0a:58:" "$OUT/podnet-b.log" && pass "the overlay switches learned the pods' own MACs (one per namespace)" || fail "pod macs: $(tail -3 "$OUT/podnet-b.log")"

echo "== NetworkPolicy sees the pod's real source address (IPv4 and IPv6 ipBlock)"
# relay-a 是 kernel-a 上的服务型 Pod：每个请求它都从自己的网络命名空间去连 guarded-b
cat <<YAML | $A apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata: {name: relay-a}
spec:
  nodeName: kernel-a
  caps: [http]
  containers: [{name: agent, ports: [{containerPort: 8098}]}]
  program: |
    try "GET" "http://$GB:8080/" "" http catch error-msg "ERR " swap cat end emit
YAML
wait_for "relay-a is Running on kernel-a" 60 bash -c "$A get pods | grep -qE 'relay-a .*Running'"
RA=$(podip relay-a)
cat <<YAML | $A apply -f - >/dev/null
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: guard}
spec:
  podSelector: {matchLabels: {app: guarded}}
  policyTypes: [Ingress]
  ingress:
  - from:
    - ipBlock: {cidr: $RA/32}
    - ipBlock: {cidr: $NET6_A}
YAML
sleep 2
{
  client pol-a kernel-a "role: x" "
\"P1=\" emit \"http://$GB:8080/\" get
\"P2=\" emit \"http://[$GB6]:8080/\" get
\"P3=\" emit \"http://$RA:8098/\" get"
  echo ---
  client pol-b kernel-b "role: x" "
\"P2=\" emit \"http://[$GB6]:8080/\" get
\"P3=\" emit \"http://$RA:8098/\" get"
} | $A apply -f - >/dev/null
wait_for "policy clients finished" 120 bash -c "$(declare -f done_pod has); A=$A; done_pod pol-a && done_pod pol-b"
OUTA=$(logs pol-a); PA=$(podip pol-a); PA6=$(podip6 pol-a)
echo "$OUTA" | tr '|' '\n' | sed 's/^/    /'
[[ $(field P1) =~ ^P1=ERR.*denied ]] \
  && pass "another pod on kernel-a ($PA) is denied over IPv4: the ipBlock $RA/32 matches only relay-a's own address" || fail "pol-a v4: $(field P1)"
[[ $(field P2) == "P2=guarded peer=$PA6 " ]] \
  && pass "the same pod is allowed over IPv6 by the IPv6 ipBlock $NET6_A (kernel-a's pods)" || fail "pol-a v6: $(field P2)"
[[ $(field P3) == "P3=guarded peer=$RA " ]] \
  && pass "relay-a's own outbound connection (source $RA) is allowed by the /32 ipBlock" || fail "pol-a relay: $(field P3)"
OUTA=$(logs pol-b)
echo "$OUTA" | tr '|' '\n' | sed 's/^/    /'
[[ $(field P2) =~ ^P2=ERR.*denied ]] && pass "a pod on kernel-b is denied over IPv6 (not in $NET6_A)" || fail "pol-b v6: $(field P2)"
[[ $(field P3) == "P3=guarded peer=$RA " ]] \
  && pass "through relay-a the kernel-b pod gets in: the policy sees relay-a's address, not the original caller's" || fail "pol-b relay: $(field P3)"
has "networkpolicy.deny .*\($PA\).* denied" $A events && pass "the denial is recorded with the caller's address" || fail "denied event: $($A events | grep denied | tail -3)"

echo "== type: LoadBalancer"
cat <<'YAML' | $A apply -f - >/dev/null
apiVersion: v1
kind: Service
metadata: {name: lb-web}
spec:
  type: LoadBalancer
  selector: {app: web, at: b}
  ports: [{port: 13280, targetPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: lb-local}
spec:
  type: LoadBalancer
  loadBalancerIP: 127.13.32.11
  externalTrafficPolicy: Local
  allocateLoadBalancerNodePorts: false
  selector: {app: web, at: b}
  ports: [{port: 13280, targetPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: lb-other-class}
spec:
  type: LoadBalancer
  loadBalancerClass: example.com/other
  selector: {app: web}
  ports: [{port: 13282, targetPort: 8080}]
YAML
wait_for "lb-web gets the first pool address" 20 has '"loadBalancer":\{"ingress":\[\{"ip":"127.13.32.10","ipMode":"VIP"\}\]' $A get svc lb-web -o json
wait_for "lb-local gets the address it asked for (loadBalancerIP)" 20 has '"ingress":\[\{"ip":"127.13.32.11"' $A get svc lb-local -o json
has '"loadBalancer":\{\}' $A get svc lb-other-class -o json && pass "a Service with another loadBalancerClass is left alone" || fail "other class"
has 'lb-web +LoadBalancer +10\.96\.[0-9.]+ +13280:3[0-9]+/TCP +127\.13\.32\.10' $A get svc \
  && has 'lb-local +LoadBalancer +10\.96\.[0-9.]+ +13280/TCP +127\.13\.32\.11' $A get svc \
  && pass "get svc shows TYPE LoadBalancer, a node port unless allocateLoadBalancerNodePorts: false, and EXTERNAL-IP" || fail "table: $($A get svc)"
lbget() { curl -s --max-time 20 "http://$1/$2"; }
wait_for "traffic to 127.13.32.10:13280 reaches the pod on kernel-b (served from the akd host)" 30 has '^web-b peer= src=$' lbget 127.13.32.10:13280 x
has '^web-b peer=127\.0\.0\.1 src=$' lbget 127.13.32.11:13280 y \
  && pass "externalTrafficPolicy: Local keeps the client's address (REQUEST_PEER 127.0.0.1); Cluster hides it" || fail "local: $(lbget 127.13.32.11:13280 y)"
cat <<'YAML' | $A apply -f - >/dev/null
apiVersion: v1
kind: Service
metadata: {name: lb-wait}
spec:
  type: LoadBalancer
  selector: {app: web}
  ports: [{port: 13283, targetPort: 8080}]
YAML
wait_for "the pool is exhausted: lb-wait stays <pending> with an AllocationFailed event" 20 bash -c \
  "$(declare -f has); A=$A; has 'lb-wait +LoadBalancer .*<pending>' \$A get svc && has 'AllocationFailed.*no available IPs' \$A events"
$A delete svc lb-web >/dev/null
wait_for "deleting lb-web releases 127.13.32.10 and lb-wait gets it" 20 has '"ingress":\[\{"ip":"127.13.32.10"' $A get svc lb-wait -o json
wait_for "the old listener closed and the address now serves lb-wait" 20 has '^web-[ab] peer= src=$' lbget 127.13.32.10:13283 z
curl -s --max-time 3 http://127.13.32.10:13280/ >/dev/null 2>&1 && fail "lb-web's port is still open" || pass "lb-web's listener is gone after the delete"
cat <<'YAML' | $A apply -f - >/dev/null
apiVersion: v1
kind: ConfigMap
metadata: {name: akd-loadbalancer, namespace: kube-system}
data:
  addresses: |
    # 再加一个地址
    127.13.32.12
---
apiVersion: v1
kind: Service
metadata: {name: lb-udp}
spec:
  type: LoadBalancer
  selector: {app: udp}
  ports: [{port: 13281, targetPort: 7001, protocol: UDP}]
YAML
wait_for "an address added in ConfigMap kube-system/akd-loadbalancer is used (lb-udp gets 127.13.32.12)" 20 has '"ingress":\[\{"ip":"127.13.32.12"' $A get svc lb-udp -o json
udpq() { python3 - "$1" "$2" <<'EOF'
import socket, sys
h, p = sys.argv[1].rsplit(":", 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(5)
for _ in range(6):
    s.sendto(sys.argv[2].encode(), (h, int(p)))
    try:
        print(s.recvfrom(2048)[0].decode()); break
    except socket.timeout:
        pass
EOF
}
wait_for "UDP to the LoadBalancer address reaches the UDP pod on kernel-b" 30 has '^dgram:hi peer=$' udpq 127.13.32.12:13281 hi
for s in lb-local lb-wait lb-udp lb-other-class; do $A delete svc $s >/dev/null; done
wait_for "all LoadBalancer listeners are closed after the deletes" 20 bash -c \
  "! curl -s --max-time 2 http://127.13.32.11:13280/ >/dev/null 2>&1 && ! curl -s --max-time 2 http://127.13.32.10:13283/ >/dev/null 2>&1"

echo
$A get pods
echo "netns test passed ($PASSED checks)"
