#!/usr/bin/env bash
# OCI 容器镜像：Pod 的 containers[].image 在 QEMU 里的内核节点上作为 Linux 程序运行（官方 kubectl 操作）。
#
# 测试里现场编译静态 PIE 的程序（scripts/oci-progs/ 的 C 和 Rust 源码，gcc -static-pie、rustc +crt-static），
# 由 scripts/oci-registry.py（只用 Python 标准库的 Docker Registry v2）造成镜像：
#   oci-test/box      OCI 多架构索引（linux/arm64 的假镜像 + linux/amd64），两层：tar.gz 一层、不压缩的 tar 一层，
#                     第二层有 whiteout（删文件）和 opaque 目录、覆盖文件；Entrypoint / Cmd / Env / WorkingDir
#   oci-test/rust     Docker 的 manifest list 和 Docker 的媒体类型，Rust 标准库程序
#   oci-test/private  要 Bearer 令牌（Basic 认证换），只给 alice
#   oci-test/corrupt  层的内容和摘要对不上
#   oci-test/busybox  本机有静态 busybox 时（链接在 0x400000 的非 PIE 程序，内核拒绝，报清楚原因）
# 检查：拉取（索引里挑 amd64、清单、配置、层）、imageID 是索引的摘要、事件、Entrypoint/Cmd/Env/WorkingDir 和
# Pod 的 command/args/env/workingDir 覆盖、日志（stdout + stderr）、退出码、层叠和 whiteout、sh -c 的管道和
# fork/execve/wait4、卷（ConfigMap、Secret、emptyDir、节点磁盘上的 hostPath）、Bearer 认证 + imagePullSecrets
# （kubectl create secret docker-registry）、认证失败、摘要不对、tag 不存在、ErrImagePull / ImagePullBackOff、
# imagePullPolicy（Never / IfNotPresent 用缓存 / Always 重新解析清单）、restartPolicy（OnFailure / Always 的
# CrashLoopBackOff、restartCount、lastState）、kubectl run --image、kubectl create job --image、kubectl create deployment --image（扩缩容）、
# 调度器只把镜像 Pod 放到声明了 feat.oci 的节点（模拟节点没有）；
# 名字解析：/etc/resolv.conf（dnsPolicy ClusterFirst / Default / None、dnsConfig）、/etc/hosts（hostAliases）、
# 节点本地名字服务器 169.254.20.10 的 UDP 和 TCP 查询经控制面到集群 DNS：静态和动态 glibc 的 getaddrinfo、
# res_query 的 SRV / PTR、Rust std 的 TcpStream::connect("名字:端口")、getent，按名字连到镜像服务和 AgentScript
# 服务型 Pod 背后的 Service，AgentScript Pod 在 akd 没开 --dns 时按名字调 Service；AF_UNIX（socketpair、路径和
# 抽象名字、流 / 数据报 / seqpacket、SCM_RIGHTS、SCM_CREDENTIALS、SO_PEERCRED）、eventfd、timerfd、signalfd、
# Pod 网络命名空间里的回环（127.0.0.1、::1、Pod 自己的地址），见 scripts/oci-progs/ipc.c 和 dnstest.c。
#
# 端口：仓库 13150，akd HTTPS 13143 / HTTP 13180，节点网关 13100，Pod 网络交换机 13160（节点那一头 13161）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for t in kubectl gcc qemu-system-x86_64 openssl curl; do
  command -v $t >/dev/null || { echo "SKIP: $t not installed"; exit 0; }
done
OUT=$ROOT/target/oci-test
REG=127.0.0.1:13150
API=127.0.0.1:13143
GW=127.0.0.1:13100
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
NPASS=0
pass() { printf '  PASS %s\n' "$1"; NPASS=$((NPASS + 1)); }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 "$OUT/akd.log" 2>/dev/null || true
  echo "--- node log"; tail -30 "$OUT/oci-node.log" 2>/dev/null || true
  exit 1
}
wait_for() {
  local what=$1 t=$2; shift 2
  for _ in $(seq 1 $((t * 5))); do
    if "$@" >/dev/null 2>&1; then pass "$what"; return; fi
    sleep 0.2
  done
  # 等的是 has 某命令的输出：把那条命令最后的输出也打出来
  if [[ $1 == has ]]; then fail "$what: $("${@:3}" 2>&1 | tail -8)"; fi
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>&1) || true; grep -qE -- "$pat" <<<"$out"; }
jp() { kubectl get pod "$1" -o jsonpath="$2" 2>/dev/null; }
phase_is() { [[ $(jp "$1" '{.status.phase}') == "$2" ]]; }
waiting_is() { [[ $(jp "$1" '{.status.containerStatuses[0].state.waiting.reason}') == "$2" ]]; }
code() { jp "$1" '{.status.containerStatuses[0].state.terminated.exitCode}'; }
finished() { phase_is "$1" Succeeded || phase_is "$1" Failed; }
blob_gets() { curl -s --noproxy '*' "http://$REG/_stats" | python3 -c "import json,sys; d=json.load(sys.stdin); print(d.get('/v2/oci-test/$1/blobs/$2',0))"; }
manifest_gets() { curl -s --noproxy '*' "http://$REG/_stats" | python3 -c "import json,sys; d=json.load(sys.stdin); print(sum(v for k,v in d.items() if k.startswith('/v2/oci-test/$1/manifests/')))"; }

echo "== build"
cargo build --release -q
(cd kernel && cargo build --release -q)
rm -rf "$OUT"
mkdir -p "$OUT/bin"
# 测试程序：静态 PIE（内核把用户程序装在 512 GiB 以上，只能装位置无关的）
gcc -static-pie -O2 -s -o "$OUT/bin/ocibox" scripts/oci-progs/ocibox.c
RUST=0
if rustc -O -C target-feature=+crt-static -C strip=symbols -o "$OUT/bin/rhello" scripts/oci-progs/rhello.rs 2>"$OUT/rustc.log" \
  && file "$OUT/bin/rhello" 2>/dev/null | grep -q 'static-pie'; then
  RUST=1
fi
[[ $RUST == 1 ]] || { [[ -x "$OUT/bin/rhello" ]] && file "$OUT/bin/rhello" | grep -q 'static-pie' && RUST=1; } || true
# 多线程（Rust std 和 pthread）、信号、动态链接的测试程序
CW="-O2 -Wno-unused-result"
gcc $CW -pthread -static-pie -o "$OUT/bin/pthr" scripts/oci-progs/pthr.c
gcc $CW -static-pie -o "$OUT/bin/sigtest" scripts/oci-progs/sigtest.c
gcc $CW -static-pie -o "$OUT/bin/netsrv" scripts/oci-progs/netsrv.c 2>/dev/null
gcc $CW -static-pie -o "$OUT/bin/netcli" scripts/oci-progs/netcli.c 2>/dev/null
# AF_UNIX、eventfd / timerfd / signalfd、回环；名字解析（静态的 glibc getaddrinfo / res_query，动态的另编一份）
gcc $CW -pthread -static-pie -o "$OUT/bin/ipc" scripts/oci-progs/ipc.c
gcc $CW -static-pie -o "$OUT/bin/dnstest" scripts/oci-progs/dnstest.c 2>/dev/null
gcc $CW -o "$OUT/bin/dnstest-dyn" scripts/oci-progs/dnstest.c
RDNS=0
rustc -O -C target-feature=+crt-static -C strip=symbols -o "$OUT/bin/rdns" scripts/oci-progs/rdns.rs 2>>"$OUT/rustc.log" && RDNS=1 || true
RTHR=0
rustc -O -C target-feature=+crt-static -C strip=symbols -o "$OUT/bin/rthreads" scripts/oci-progs/rthreads.rs 2>>"$OUT/rustc.log" && RTHR=1 || true
# 动态链接：ld.so 和库（ldd 列出来的，去掉 vdso 和宿主机 /etc/ld.so.preload 加进来的）从这台机器拷进镜像
gcc $CW -pthread -o "$OUT/bin/dyn" scripts/oci-progs/dyn.c
rustc -O -C strip=symbols -o "$OUT/bin/rdyn" scripts/oci-progs/rhello.rs 2>>"$OUT/rustc.log" || true
PRE=$(cat /etc/ld.so.preload 2>/dev/null || true)
libs_of() { # libs_of 程序...：这些程序要的 ld.so 和共享库（宿主机上的路径）
  local b l
  for b in "$@"; do
    for l in $(ldd "$b" 2>/dev/null | awk '/=>/ {print $3; next} $1 ~ /^\// {print $1}'); do
      [[ -n $PRE ]] && grep -qxF "$l" <<<"$PRE" && continue
      [[ -f $l ]] && echo "$l"
    done
  done | sort -u | tr '\n' ' '
}
DYNLIBS=$(libs_of "$OUT/bin/dyn" "$OUT/bin/dnstest-dyn" $([[ -x $OUT/bin/rdyn ]] && echo "$OUT/bin/rdyn"))
# 镜像里的常用工具：这台机器上动态链接的 coreutils / grep / sed / awk / nc，连同它们的库
TOOLS=""
for t in ls cat echo wc grep sed awk sleep head tail sort cut seq expr xargs tr env nc true false getent; do
  for d in /usr/bin /bin; do [[ -x $d/$t ]] && { TOOLS="$TOOLS $t=$(readlink -f $d/$t)"; break; }; done
done
TOOLLIBS=$(libs_of $(for x in $TOOLS; do echo "${x#*=}"; done))
# 本机的静态 busybox（有的话）
BUSYBOX=${AK_BUSYBOX:-}
if [[ -z "$BUSYBOX" ]]; then
  for c in "$(command -v busybox 2>/dev/null || true)" /bin/busybox /usr/bin/busybox /nix/store/*-busybox-*/bin/busybox; do
    [[ -n "$c" && -x "$c" ]] && file -L "$c" | grep -q 'statically linked\|static-pie' && { BUSYBOX=$c; break; }
  done
fi
echo "   ocibox $(stat -c %s "$OUT/bin/ocibox") bytes; rust: $([[ $RUST == 1 ]] && echo "$(stat -c %s "$OUT/bin/rhello") bytes" || echo "no static rustc"); busybox: ${BUSYBOX:-none} $([[ -n $BUSYBOX ]] && file -L "$BUSYBOX" | grep -o 'pie executable\|LSB executable' || true)"

echo "== images and the registry"
# 这台机器上的 busybox 可能只编进了 sh（nix 的最小版本）：有 --list 就用它列出的 applet
BBLIST=""
[[ -n "$BUSYBOX" ]] && BBLIST=$( ("$BUSYBOX" --list 2>/dev/null || true) | grep -x '[a-z0-9_.-]*' | tr '\n' ' ' || true)
python3 - "$OUT" "$RUST" "$BUSYBOX" "$BBLIST" "$RTHR" "$DYNLIBS" "$TOOLS" "$TOOLLIBS" "$RDNS" <<'PY'
import json, os, sys
out, rust, busybox, bblist = sys.argv[1], sys.argv[2] == "1", sys.argv[3], sys.argv[4].split()
rdns = sys.argv[9] == "1"
rthr, dynlibs = sys.argv[5] == "1", sys.argv[6].split()
hosttools = [t.split("=", 1) for t in sys.argv[7].split()]
toollibs = sys.argv[8].split()
def with_libs(ents, libs):
    """库按宿主机上的路径放进镜像（ld.so 在默认的目录里找），父目录先建"""
    dirs = set()
    for l in libs:
        d = os.path.dirname(l).lstrip("/")
        while d and d not in dirs:
            dirs.add(d)
            d = os.path.dirname(d)
    return [["dir", d] for d in sorted(dirs)] + ents + \
        [["file", l.lstrip("/"), {"src": os.path.realpath(l)}, "755"] for l in libs]
box = f"{out}/bin/ocibox"
tools = ["echo", "cat", "ls", "pwd", "env", "id", "true", "false", "sleep", "sh", "write", "append", "stat",
         "uname", "mkdir", "rm", "hello", "exit"]
base = [["dir", "bin"], ["dir", "etc"], ["dir", "tmp", "1777"], ["dir", "var/lib/old"],
        ["file", "bin/ocibox", {"src": box}, "755"], ["file", "etc/motd", {"text": "base motd\n"}],
        ["file", "etc/old.conf", {"text": "old\n"}], ["file", "var/lib/old/x", {"text": "x\n"}],
        ["hardlink", "bin/box2", "bin/ocibox"]] + [["symlink", "bin/" + t, "ocibox"] for t in tools]
top = [["whiteout", "etc/old.conf"], ["opaque", "var/lib/old"], ["file", "var/lib/old/new", {"text": "new\n"}],
       ["file", "etc/motd", {"text": "layer2 motd\n"}], ["dir", "app"], ["file", "app/data.txt", {"text": "app data\n"}]]
cfg = {"Entrypoint": ["/bin/hello"], "Cmd": ["from-image", "0"],
       "Env": ["PATH=/bin", "GREETING=from-image", "IMG_ONLY=yes"], "WorkingDir": "/app"}
images = [
    {"repo": "oci-test/box", "tags": ["1.0", "latest"], "index": "oci", "config": cfg,
     "layers": [{"entries": base}, {"gzip": False, "entries": top}]},
    {"repo": "oci-test/private", "tags": ["1.0"], "private": True, "config": cfg,
     "layers": [{"entries": base}, {"gzip": False, "entries": top}]},
    {"repo": "oci-test/corrupt", "tags": ["1.0"], "config": cfg, "corrupt": True,
     "layers": [{"entries": [["file", "bin/x", {"text": "x"}, "755"]]}]},
]
if rust:
    images.append({"repo": "oci-test/rust", "tags": ["1.0"], "index": "docker", "media": "docker",
                   "config": {"Entrypoint": ["/usr/bin/rhello"], "Env": ["APP_FROM_IMAGE=1"]},
                   "layers": [{"entries": [["dir", "usr/bin"], ["file", "usr/bin/rhello", {"src": f"{out}/bin/rhello"}, "755"],
                                           ["file", "etc/hostname-hint", {"text": "rust image\n"}]]}]})
if busybox:
    # 本机的 busybox（链接在 0x400000 的静态程序）当 /bin/sh，它有的 applet 也链过去；
    # 别的工具是这台机器上动态链接的程序（ld.so 和库一起拷进来）
    applets = sorted(set(a for a in bblist if a not in ("busybox", "sh")))
    have = {t for t, _ in hosttools}
    etc = [["file", "etc/passwd", {"text": "root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/:/bin/false\n"}],
           ["file", "etc/group", {"text": "root:x:0:\nnobody:x:65534:\n"}],
           ["file", "etc/hosts", {"text": "127.0.0.1 localhost\n"}],
           ["dir", "tmp", "1777"], ["dir", "root"]]
    ents = [["dir", "bin"], ["file", "bin/busybox", {"src": busybox}, "755"], ["symlink", "bin/sh", "busybox"]] + \
        [["symlink", "bin/" + a, "busybox"] for a in applets if a not in have] + \
        [["file", "bin/" + t, {"src": src}, "755"] for t, src in hosttools] + etc
    images.append({"repo": "oci-test/busybox", "tags": ["1.0"], "config": {"Cmd": ["sh"], "Env": ["PATH=/bin"]},
                   "layers": [{"entries": with_libs(ents, toollibs)}]})
procs = [["dir", "bin"], ["dir", "data"], ["file", "bin/pthr", {"src": f"{out}/bin/pthr"}, "755"],
         ["file", "bin/sigtest", {"src": f"{out}/bin/sigtest"}, "755"]]
if rthr:
    procs.append(["file", "bin/rthreads", {"src": f"{out}/bin/rthreads"}, "755"])
if busybox:
    procs += [["file", "bin/busybox", {"src": busybox}, "755"], ["symlink", "bin/sh", "busybox"]]
net = [["dir", "bin"], ["dir", "tmp", "1777"]] + \
    [["file", "bin/" + b, {"src": f"{out}/bin/{b}"}, "755"] for b in ["netsrv", "netcli", "ipc", "dnstest"]]
if rdns:
    net.append(["file", "bin/rdns", {"src": f"{out}/bin/rdns"}, "755"])
images.append({"repo": "oci-test/net", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]},
               "layers": [{"entries": net}]})
images.append({"repo": "oci-test/procs", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]}, "layers": [{"entries": procs}]})
if dynlibs:
    ents = [["dir", "bin"], ["file", "bin/dyn", {"src": f"{out}/bin/dyn"}, "755"],
            ["file", "bin/dnstest-dyn", {"src": f"{out}/bin/dnstest-dyn"}, "755"]]
    if os.path.exists(f"{out}/bin/rdyn"):
        ents.append(["file", "bin/rdyn", {"src": f"{out}/bin/rdyn"}, "755"])
    images.append({"repo": "oci-test/dyn", "tags": ["1.0"], "config": {"Env": ["PATH=/bin"]},
                   "layers": [{"entries": with_libs(ents, dynlibs)}]})
json.dump({"users": {"alice": "s3cret"}, "images": images}, open(f"{out}/registry.json", "w"), indent=1)
PY
python3 scripts/oci-registry.py --port 13150 --spec "$OUT/registry.json" --digests "$OUT/digests.txt" 2>"$OUT/registry.log" &
PIDS+=($!)
for _ in $(seq 1 50); do curl -s --noproxy '*' -o /dev/null "http://$REG/v2/" && break; sleep 0.1; done
[[ $(curl -s --noproxy '*' -o /dev/null -w '%{http_code}' "http://$REG/v2/") == 401 ]] \
  && pass "the test registry asks for a Bearer token: $(curl -s --noproxy '*' -D - -o /dev/null "http://$REG/v2/" | grep -i '^www-authenticate' | tr -d '\r' | cut -c1-90)" \
  || fail "registry"
BOX_DIGEST=$(awk '$1=="oci-test/box:1.0"{print $2}' "$OUT/digests.txt")

echo "== akd + a kernel node (QEMU) + a simulated node"
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" >"$OUT/tokens.csv"
scripts/gen-cert.sh "$OUT/tls" 127.0.0.1 >/dev/null
./target/release/akd --api 127.0.0.1:13180 --nodes $GW --token-file "$OUT/tokens.csv" \
  --https $API --tls-cert "$OUT/tls/server.crt" --tls-key "$OUT/tls/server.key" \
  --image-cache "$OUT/image-cache" --pod-net 127.0.0.1:13160 2>"$OUT/akd.log" &
PIDS+=($!)
sleep 0.5
# 两个 CPU（多线程的程序真的在几个 CPU 上跑）、接 Pod 网络（镜像容器的 socket 在 Pod 自己的网络命名空间里）、
# 控制面链路走 virtio-net（镜像经链路送到节点，串口在 TCG 下只有 100 KB/s 左右）
AK_NET=1 AK_DISK=$OUT/node.img AK_MEM=768M AK_CPUS=2 AK_SLOTS=4 AK_PODNET=127.0.0.1:13160 AK_PODNET_PORT=13161 \
  AK_LOGDIR=$OUT AK_NODE_TOKEN= ./scripts/run-node.sh oci-node $GW >/dev/null 2>&1 &
PIDS+=($!)
./target/release/ak-node-sim --name oci-sim --server $GW 2>/dev/null &
PIDS+=($!)
export KUBECONFIG=$OUT/kubeconfig
cat >"$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters:
- name: ak
  cluster: {server: "https://$API", certificate-authority: "$OUT/tls/ca.crt"}
users:
- name: alice
  user: {token: "$TOKEN"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
wait_for "the kernel node and the simulated node are Ready" 120 bash -c "[[ \$(kubectl get nodes 2>/dev/null | grep -c ' Ready') -eq 2 ]]"
[[ $(kubectl get node oci-node -o jsonpath='{.metadata.labels.ak\.agent/feat\.oci}') == true ]] \
  && [[ -z $(kubectl get node oci-sim -o jsonpath='{.metadata.labels.ak\.agent/feat\.oci}') ]] \
  && pass "the kernel node advertises image support (label ak.agent/feat.oci=true), the simulated node does not" \
  || fail "feat.oci labels: $(kubectl get nodes --show-labels 2>&1)"

apply() { printf '%s\n' "$1" | kubectl apply -f - >/dev/null; }
pod() { # pod <名字> <容器的 yaml（缩进 4）> [Pod 级的 yaml（缩进 2）]
  apply "apiVersion: v1
kind: Pod
metadata: {name: $1}
spec:
  restartPolicy: Never
${3:-}
  containers:
  - name: app
$2"
}

echo "== pull and run: index → linux/amd64, Entrypoint + Cmd + Env + WorkingDir from the image config"
pod box1 "    image: $REG/oci-test/box:1.0"
wait_for "a Pod with an image from an OCI index runs on the kernel node and completes" 180 phase_is box1 Succeeded
[[ $(jp box1 '{.spec.nodeName}') == oci-node ]] || fail "box1 on $(jp box1 '{.spec.nodeName}')"
L=$(kubectl logs box1)
grep -q "hello from hello: from-image 0" <<<"$L" && grep -q "GREETING=from-image" <<<"$L" && grep -q "cwd=/app" <<<"$L" \
  && pass "the image's Entrypoint, Cmd, Env and WorkingDir are used" || fail "box1 logs: $L"
grep -q "this line goes to stderr" <<<"$L" && pass "stdout and stderr both go to kubectl logs" || fail "stderr: $L"
[[ $(jp box1 '{.status.containerStatuses[0].imageID}') == "$REG/oci-test/box@$BOX_DIGEST" ]] \
  && pass "containerStatuses[0].imageID is the index digest ($BOX_DIGEST)" || fail "imageID $(jp box1 '{.status.containerStatuses[0].imageID}') != $BOX_DIGEST"
[[ $(code box1) == 0 && $(jp box1 '{.status.containerStatuses[0].state.terminated.reason}') == Completed ]] \
  && pass "terminated: exitCode 0, reason Completed" || fail "box1 state: $(jp box1 '{.status.containerStatuses[0].state}')"
has "Pulling +.*Pulling image" kubectl get events --field-selector involvedObject.name=box1 \
  && has "Pulled +.*Successfully pulled image" kubectl get events --field-selector involvedObject.name=box1 \
  && pass "events: Pulling, Pulled (kubectl get events)" || fail "events: $(kubectl get events --field-selector involvedObject.name=box1 2>&1)"
grep -q "pulled image $REG/oci-test/box ($BOX_DIGEST, 2 layer(s)" "$OUT/akd.log" && pass "akd pulled 2 layers (gzip + plain tar) and verified each blob's sha256" || fail "akd pull log"
grep -qE "\[oci\] $REG/oci-test/box@sha256:[0-9a-f]+: root filesystem sha256:[0-9a-f]+ .*fetched and verified" "$OUT/oci-node.log" \
  && pass "the node fetched the root filesystem from akd and checked its sha256" || fail "node fetch: $(grep '\[oci\]' "$OUT/oci-node.log")"

echo "== Pod overrides: command, args, env, workingDir; exit codes"
pod over "    image: $REG/oci-test/box:1.0
    command: [/bin/hello]
    args: [overridden, \"7\"]
    workingDir: /tmp/work
    env: [{name: GREETING, value: from-pod}]"
wait_for "command/args/env/workingDir from the Pod win (exit 7 → Failed)" 90 phase_is over Failed
L=$(kubectl logs over)
grep -q "hello from hello: overridden 7" <<<"$L" && grep -q "GREETING=from-pod" <<<"$L" && grep -q "cwd=/tmp/work" <<<"$L" \
  && [[ $(code over) == 7 ]] && pass "logs show the Pod's argv, env and a created workingDir; exitCode 7" || fail "over: $L / $(code over)"
has "process exited with code 7" jp over '{.status.containerStatuses[0].state.terminated.message}' \
  && pass "terminated.message says why: $(jp over '{.status.containerStatuses[0].state.terminated.message}')" || fail "message"
pod argsonly "    image: $REG/oci-test/box:1.0
    args: [only-args]"
wait_for "args alone replace Cmd and keep the Entrypoint" 90 has "hello from hello: only-args" kubectl logs argsonly
pod envs "    image: $REG/oci-test/box:1.0
    command: [env]
    env: [{name: GREETING, value: pod-wins}, {name: EXTRA, value: \"1\"}]"
wait_for "env runs" 90 phase_is envs Succeeded
L=$(kubectl logs envs)
grep -qx "PATH=/bin" <<<"$L" && grep -qx "IMG_ONLY=yes" <<<"$L" && grep -qx "GREETING=pod-wins" <<<"$L" && ! grep -qx "GREETING=from-image" <<<"$L" \
  && grep -qx "EXTRA=1" <<<"$L" && grep -qx "HOSTNAME=envs" <<<"$L" \
  && pass "the environment is the image's Env with the Pod's env on top, plus HOSTNAME" || fail "env: $L"

echo "== layers: whiteouts, opaque directories, overwritten files, hard and symbolic links"
pod layers "    image: $REG/oci-test/box:1.0
    command: [sh, -c, \"cat /etc/motd; ls /etc; echo --; ls /var/lib/old; echo --; ls -l /bin/box2 /bin/sh | ocibox cat; cat /app/data.txt\"]"
wait_for "sh -c in the image" 90 phase_is layers Succeeded
L=$(kubectl logs layers)
grep -q "^layer2 motd$" <<<"$L" && ! grep -q "old.conf" <<<"$L" && ! grep -qx "x" <<<"$L" && grep -qx "new" <<<"$L" \
  && grep -q "app data" <<<"$L" && pass "upper layer overwrites, .wh. whiteout deletes, .wh..wh..opq hides the lower directory" || fail "layers: $L"

echo "== a small shell: pipes, ; && ||, fork + execve + wait4, redirections, exit code"
pod shell "    image: $REG/oci-test/box:1.0
    command: [sh, -c, \"echo one two | cat | cat; false || echo fallback \$?; true && echo chained; write /tmp/f hi; echo more >> /tmp/f; cat < /tmp/f; ls /nope; exit 3\"]"
wait_for "the shell pod finishes" 90 phase_is shell Failed
L=$(kubectl logs shell)
grep -qx "one two" <<<"$L" && grep -qx "fallback 1" <<<"$L" && grep -qx "chained" <<<"$L" && grep -qx "hi" <<<"$L" && grep -qx "more" <<<"$L" \
  && grep -q "ls: /nope: No such file or directory" <<<"$L" && [[ $(code shell) == 3 ]] \
  && pass "pipelines, fork/execve/wait4, redirections and \$? work; exit 3 is the exitCode" || fail "shell: $L / $(code shell)"

echo "== volumes: ConfigMap, Secret, emptyDir, hostPath on the node's disk"
kubectl create configmap oci-cm --from-literal=greeting=hello-from-configmap >/dev/null
kubectl create secret generic oci-sec --from-literal=token=s3cret-token >/dev/null
pod vol-w "    image: $REG/oci-test/box:1.0
    command: [sh, -c, \"cat /config/greeting; echo; cat /secret/token; echo; write /scratch/x empty-dir-ok; cat /scratch/x; write /data/shared written-by-vol-w; write /config/nope x\"]
    volumeMounts:
    - {name: cm, mountPath: /config}
    - {name: sec, mountPath: /secret}
    - {name: scratch, mountPath: /scratch}
    - {name: data, mountPath: /data}" "  volumes:
  - {name: cm, configMap: {name: oci-cm}}
  - {name: sec, secret: {secretName: oci-sec}}
  - {name: scratch, emptyDir: {}}
  - {name: data, hostPath: {path: /oci-data, type: DirectoryOrCreate}}"
wait_for "a Pod with four kinds of volumes finishes" 90 phase_is vol-w Failed
L=$(kubectl logs vol-w)
grep -q "hello-from-configmap" <<<"$L" && grep -q "s3cret-token" <<<"$L" && grep -q "empty-dir-ok" <<<"$L" \
  && grep -q "write: /config/nope: Read-only file system" <<<"$L" \
  && pass "ConfigMap and Secret files are readable, read-only (EROFS); emptyDir is writable" || fail "vol-w: $L"
pod vol-r "    image: $REG/oci-test/box:1.0
    command: [cat, /data/shared]
    volumeMounts: [{name: data, mountPath: /data}]" "  volumes: [{name: data, hostPath: {path: /oci-data}}]"
wait_for "another Pod reads the hostPath file the first one wrote (node disk, kernel VFS)" 90 has "written-by-vol-w" kubectl logs vol-r

if [[ $RUST == 1 ]]; then
  echo "== a Rust std program from a Docker manifest list (Docker media types)"
  pod rust "    image: $REG/oci-test/rust:1.0
    args: [a, b, exit=4, cat=/etc/hostname-hint]
    env: [{name: APP_X, value: \"42\"}]"
  wait_for "the Rust program runs" 120 phase_is rust Failed
  L=$(kubectl logs rust)
  grep -q 'rust hello \["a", "b", "exit=4", "cat=/etc/hostname-hint"\]' <<<"$L" && grep -qx "APP_FROM_IMAGE=1" <<<"$L" && grep -qx "APP_X=42" <<<"$L" \
    && grep -q "/etc/hostname-hint: rust image" <<<"$L" && grep -q "sum 5000050000" <<<"$L" && [[ $(code rust) == 4 ]] \
    && pass "Rust std: args, env, file read, heap; std::process::exit(4) is exitCode 4" || fail "rust: $L / $(code rust)"
else
  echo "  (no static Rust toolchain: the Rust image is skipped)"
fi

if [[ -n "$BUSYBOX" ]]; then
  echo "== busybox sh from this machine ($BUSYBOX: $(file -L "$BUSYBOX" | grep -o 'pie executable\|LSB executable')) with this machine's dynamically linked tools ($(wc -w <<<"$TOOLS") tools, $(wc -w <<<"$TOOLLIBS") libraries)"
  pod bb "    image: $REG/oci-test/busybox:1.0
    command: [sh, -c, \"echo busybox-ok; ls / | sort | tr '\\\\n' ' '; echo; echo one two three | wc -w; (echo a; echo b; echo c) | grep b; echo hello world | sed s/hello/bye/; echo 3 4 | awk '{print \$1*\$2}'; sleep 0.3; seq 1 5 | tail -n 2 | head -n 1; grep -c processor /proc/cpuinfo; cat /etc/passwd | cut -d: -f1 | sort | xargs echo users:; for i in 1 2 3; do echo loop \$i; done | wc -l; x=\$(echo sub); echo \$x; test -d /bin && echo test-ok; expr 6 \\\\* 7; echo hn=\$(cat /etc/hostname) hosts=\$(grep -c bb /etc/hosts) null=\$(wc -c < /dev/null) rnd=\$(head -c 6 /dev/urandom | wc -c) zero=\$(head -c 5 /dev/zero | tr -d '\\\\000' | wc -c); echo done\"]"
  wait_for "the busybox Pod (non-PIE, linked at 0x400000) finishes" 120 bash -c "[[ \$(kubectl get pod bb -o jsonpath='{.status.phase}') =~ Succeeded|Failed ]]"
  L=$(kubectl logs bb 2>&1)
  grep -qx "busybox-ok" <<<"$L" && grep -q "^bin " <<<"$L" && grep -qx 3 <<<"$L" && grep -qx b <<<"$L" && grep -qx "bye world" <<<"$L" \
    && grep -qx 12 <<<"$L" && grep -qx 4 <<<"$L" && grep -qx "users: nobody root" <<<"$L" && grep -qx "sub" <<<"$L" \
    && grep -qx "test-ok" <<<"$L" && grep -qx 42 <<<"$L" && grep -qx done <<<"$L" && [[ $(code bb) == 0 ]] \
    && grep -qx "hn=bb hosts=1 null=0 rnd=6 zero=0" <<<"$L" \
    && pass "busybox sh -c: pipes, subshells, \$(...), for loops, ls, wc, grep, sed, awk, sleep, seq, head, tail, cut, sort, xargs, expr, /proc/cpuinfo, /etc/hostname and /etc/hosts, /dev/null, /dev/urandom, /dev/zero" \
    || fail "busybox: $L / $(code bb)"
fi

echo "== threads: Rust std (thread::spawn, Mutex, Condvar, mpsc) and pthreads, on several CPUs"
if [[ $RTHR == 1 ]]; then
  pod rthr "    image: $REG/oci-test/procs:1.0
    command: [/bin/rthreads]"
  wait_for "the multi-threaded Rust program finishes" 180 bash -c "[[ \$(kubectl get pod rthr -o jsonpath='{.status.phase}') =~ Succeeded|Failed ]]"
  L=$(kubectl logs rthr 2>&1)
  grep -q "threads: 4 messages, counter 4000, joins \[0, 10, 20, 30\], distinct thread ids 4, thread-locals \[0, 100, 200, 300\]" <<<"$L" \
    && grep -q "ping-pong: 200 handoffs" <<<"$L" && grep -q "panicking thread joined: is_err=true" <<<"$L" && grep -q "rust threads ok" <<<"$L" \
    && [[ $(code rthr) == 0 ]] && pass "Rust std threads: spawn/join, Mutex, Condvar ping-pong, mpsc, thread-locals, a panicking thread" \
    || fail "rthreads: $L / $(code rthr)"
fi
pod pthr "    image: $REG/oci-test/procs:1.0
    command: [/bin/pthr]"
wait_for "the pthread program finishes" 180 bash -c "[[ \$(kubectl get pod pthr -o jsonpath='{.status.phase}') =~ Succeeded|Failed ]]"
L=$(kubectl logs pthr 2>&1)
grep -q "pthread: counter 40000, joined sum 4012, once 1, main tls -1" <<<"$L" && grep -q "condvar ping-pong turn 200" <<<"$L" \
  && grep -q "SIGUSR1 handled in the target thread: yes" <<<"$L" && grep -q "detached thread ran: 1" <<<"$L" && [[ $(code pthr) == 0 ]] \
  && pass "pthreads: create/join, mutex, condvar, pthread_once, __thread, pthread_kill to one thread, detached threads" \
  || fail "pthr: $L / $(code pthr)"

echo "== signals: handlers, masks, alarm, SIGCHLD, SIGPIPE, kill, SA_RESTART, sigaltstack, SIGTERM on delete"
pod sigs "    image: $REG/oci-test/procs:1.0
    command: [/bin/sigtest]"
wait_for "the signal test finishes" 120 bash -c "[[ \$(kubectl get pod sigs -o jsonpath='{.status.phase}') =~ Succeeded|Failed ]]"
L=$(kubectl logs sigs 2>&1)
grep -q "handler: got_usr1=1 si_code=0 si_pid_is_self=1" <<<"$L" && grep -q "pending while blocked=1, delivered on unblock=1" <<<"$L" \
  && grep -q "alarm+pause: got_alrm=1" <<<"$L" && grep -q "child: exit 5, SIGCHLD handled=1" <<<"$L" \
  && grep -q "SIGPIPE ignored: write=-1 errno=EPIPE:1" <<<"$L" && grep -q "SIGPIPE default: child killed by signal 13" <<<"$L" \
  && grep -q "kill: child killed by signal 15" <<<"$L" && grep -q "SA_RESTART read: 2 bytes 'ok'" <<<"$L" \
  && grep -q "SIGSEGV handler: si_addr=0x1234 on the alternate stack=1" <<<"$L" && grep -q "abort: child killed by signal 6" <<<"$L" \
  && grep -q "signals ok" <<<"$L" && [[ $(code sigs) == 0 ]] \
  && pass "signals: SA_SIGINFO handlers, sigprocmask/sigpending, alarm+pause, SIGCHLD, SIGPIPE, kill → WTERMSIG, SA_RESTART, SIGSEGV on sigaltstack, abort" \
  || fail "sigtest: $L / $(code sigs)"
pod term "    image: $REG/oci-test/procs:1.0
    command: [/bin/sigtest, term, /data/term-ok]
    volumeMounts: [{name: data, mountPath: /data}]" "  terminationGracePeriodSeconds: 20
  volumes: [{name: data, hostPath: {path: /oci-term, type: DirectoryOrCreate}}]"
wait_for "a Pod whose pid 1 handles SIGTERM is running" 90 has "waiting for SIGTERM" kubectl logs term
kubectl delete pod term --wait=false >/dev/null
# akd 传的是剩下的宽限时间（terminationGracePeriodSeconds: 20 减去已经过去的），所以是 15–20 秒
wait_for "deleting it sends SIGTERM to pid 1, which exits gracefully (the node log)" 60 grep -qE "SIGTERM to pid 1, (1[5-9][0-9]{3}|20000) ms grace period" "$OUT/oci-node.log"
pod term-check "    image: $REG/oci-test/box:1.0
    command: [cat, /data/term-ok]
    volumeMounts: [{name: data, mountPath: /data}]" "  volumes: [{name: data, hostPath: {path: /oci-term}}]"
wait_for "the SIGTERM handler ran before the container ended (it wrote a file on the node's disk)" 90 has "^graceful$" kubectl logs term-check
if [[ -n "$BUSYBOX" ]]; then
  pod nohandler "    image: $REG/oci-test/busybox:1.0
    command: [sleep, \"3600\"]" "  terminationGracePeriodSeconds: 2"
  wait_for "a pid 1 without a SIGTERM handler (sleep) is running" 90 phase_is nohandler Running
  kubectl delete pod nohandler --wait=false >/dev/null
  wait_for "pid 1 ignores SIGTERM like a container init; after the 2 s grace period it is killed" 60 grep -q "killed after the grace period (SIGKILL)" "$OUT/oci-node.log"
fi

if [[ -n $DYNLIBS ]]; then
  echo "== dynamic linking: the program's ld.so and libraries copied from this machine ($DYNLIBS)"
  pod dyn "    image: $REG/oci-test/dyn:1.0
    command: [/bin/dyn, from-ld.so]
    env: [{name: GREETING, value: hi}]"
  wait_for "a dynamically linked C program finishes" 120 bash -c "[[ \$(kubectl get pod dyn -o jsonpath='{.status.phase}') =~ Succeeded|Failed ]]"
  L=$(kubectl logs dyn 2>&1)
  grep -q "dynamically linked: from-ld.so, libc says hi, thread returned 42" <<<"$L" && [[ $(code dyn) == 0 ]] \
    && pass "a dynamically linked glibc program runs: PT_INTERP ld.so from the image, libc.so.6 by mmap, a thread" || fail "dyn: $L / $(code dyn)"
  if grep -q "bin/rdyn" "$OUT/registry.json"; then
    pod rdyn "    image: $REG/oci-test/dyn:1.0
    command: [/bin/rdyn, a, exit=3]
    env: [{name: APP_X, value: \"1\"}]"
    wait_for "a dynamically linked Rust program finishes" 120 bash -c "[[ \$(kubectl get pod rdyn -o jsonpath='{.status.phase}') =~ Succeeded|Failed ]]"
    L=$(kubectl logs rdyn 2>&1)
    grep -q 'rust hello \["a", "exit=3"\]' <<<"$L" && grep -qx "APP_X=1" <<<"$L" && [[ $(code rdyn) == 3 ]] \
      && pass "a dynamically linked Rust std program runs (exit 3)" || fail "rdyn: $L / $(code rdyn)"
  fi
fi

echo "== sockets: an image Pod serving TCP and UDP itself, behind Services; clients by ClusterIP and Pod IP; NetworkPolicy"
apply "apiVersion: v1
kind: Pod
metadata: {name: websrv, labels: {app: websrv}}
spec:
  restartPolicy: Never
  terminationGracePeriodSeconds: 10
  containers:
  - name: web
    image: $REG/oci-test/net:1.0
    command: [/bin/netsrv, \"8080\", \"9090\"]
    ports: [{containerPort: 8080}, {containerPort: 9090, protocol: UDP}]
---
apiVersion: v1
kind: Service
metadata: {name: websrv}
spec:
  selector: {app: websrv}
  ports: [{port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: websrv-udp}
spec:
  selector: {app: websrv}
  ports: [{port: 9090, targetPort: 9090, protocol: UDP}]"
wait_for "a Pod with containerPort and an image runs and listens itself (socket, bind, listen, epoll)" 120 has "listening on tcp \[::\]:8080 \(getsockname port 8080\) and udp 0.0.0.0:9090" kubectl logs websrv
PIP=$(jp websrv '{.status.podIP}')
wait_for "the Service's Endpoints list the container's Pod IP" 30 has "$PIP" kubectl get endpoints websrv -o jsonpath='{.subsets[0].addresses[0].ip}'
SVC=$(kubectl get svc websrv -o jsonpath='{.spec.clusterIP}')
USVC=$(kubectl get svc websrv-udp -o jsonpath='{.spec.clusterIP}')
pod cli-svc "    image: $REG/oci-test/net:1.0
    command: [/bin/netcli, tcp, \"$SVC\", \"80\", /via-service]"
wait_for "a client container connects to the Service's ClusterIP ($SVC:80 → $PIP:8080)" 90 phase_is cli-svc Succeeded
L=$(kubectl logs cli-svc)
grep -q "status line 'HTTP/1.0 200 OK'" <<<"$L" && grep -q "hello from websrv, path /via-service" <<<"$L" \
  && pass "TCP through the Service: non-blocking connect + poll, send, recv to EOF ($(grep -o 'request [0-9]*' <<<"$L"))" || fail "cli-svc: $L"
pod cli-udp "    image: $REG/oci-test/net:1.0
    command: [/bin/netcli, udp, \"$USVC\", \"9090\", ping]"
wait_for "a UDP client through the UDP Service gets an answer" 90 has "udp: pong:ping from websrv" kubectl logs cli-udp
PIP6=$(jp websrv '{.status.podIPs[1].ip}')
pod cli-direct "    image: $REG/oci-test/net:1.0
    command: [/bin/netcli, tcp, \"$PIP\", \"8080\", /direct]"
wait_for "a client connects to the Pod IP directly over the pod network" 90 has "hello from websrv, path /direct" kubectl logs cli-direct
if [[ -n $PIP6 ]]; then
  pod cli-v6 "    image: $REG/oci-test/net:1.0
    command: [/bin/netcli, tcp, \"$PIP6\", \"8080\", /v6]"
  wait_for "and over IPv6 ([$PIP6]:8080; the server listens on [::])" 90 has "hello from websrv, path /v6" kubectl logs cli-v6
fi
has "connection from (::ffff:)?10\\.244\\." kubectl logs websrv && pass "the server sees the clients' own Pod IPs as the peer address (accept4)" || fail "peer: $(kubectl logs websrv)"
if [[ -n "$BUSYBOX" ]] && grep -q "nc=" <<<"$TOOLS"; then
  pod nc-cli "    image: $REG/oci-test/busybox:1.0
    command: [sh, -c, 'printf \"GET /nc HTTP/1.0\\\\r\\\\n\\\\r\\\\n\" | nc -v -n -N -w 5 $SVC 80']"
  wait_for "nc (this machine's OpenBSD netcat, dynamically linked) through the Service" 90 has "hello from websrv, path /nc" kubectl logs nc-cli
fi
# AgentScript 的调用方：同一个 Pod 网络上的（内核节点）直连，不在 Pod 网络上的（模拟节点）经控制面转（INVOKE）
for n in oci-node oci-sim; do
  pod "as-$n" "    image: agentscript" "  program: '\"GET\" \"http://$SVC/as-$n\" \"\" http emit'
  caps: [http]
  nodeSelector: {kubernetes.io/hostname: $n}"
done
wait_for "an AgentScript Pod on the kernel node calls the Service with http (direct over the pod network)" 90 has "hello from websrv, path /as-oci-node" kubectl logs as-oci-node
wait_for "an AgentScript Pod on a node off the pod network gets the container's answer through the control plane" 90 has "hello from websrv, path /as-oci-sim" kubectl logs as-oci-sim
has "hello from websrv, path /proxied" kubectl get --raw /api/v1/namespaces/default/services/websrv/proxy/proxied \
  && pass "kubectl get --raw .../services/websrv/proxy/... reaches the container's own port" \
  || fail "services/proxy: $(kubectl get --raw /api/v1/namespaces/default/services/websrv/proxy/proxied 2>&1)"
kubectl port-forward pod/websrv 13170:8080 > "$OUT/pf.log" 2>&1 &
PF=$!
PIDS+=("$PF")
wait_for "kubectl port-forward to the container's port listens" 20 grep -q "Forwarding from 127.0.0.1:13170 -> 8080" "$OUT/pf.log"
has "hello from websrv, path /forwarded" curl -s --noproxy '*' -m 20 http://127.0.0.1:13170/forwarded \
  && pass "kubectl port-forward carries requests to the container listening itself (from the node's namespace to the Pod IP)" \
  || fail "port-forward: $(curl -s --noproxy '*' -m 20 http://127.0.0.1:13170/forwarded 2>&1; cat "$OUT/pf.log")"
kill "$PF" 2>/dev/null || true
has "connection from (::ffff:)?10\\.244\\.[0-9]+\\.1$" kubectl logs websrv \
  && pass "the forwarded requests come from the node's own pod-network address" || fail "pf peer: $(kubectl logs websrv)"
apply "apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: websrv-only-allowed}
spec:
  podSelector: {matchLabels: {app: websrv}}
  policyTypes: [Ingress]
  ingress: [{from: [{podSelector: {matchLabels: {role: allowed}}}]}]"
pod cli-denied "    image: $REG/oci-test/net:1.0
    command: [/bin/netcli, tcp, \"$SVC\", \"80\", /denied]"
wait_for "with a NetworkPolicy, a client without the allowed label is refused at the ClusterIP" 90 has "connect: Connection refused" kubectl logs cli-denied
apply "apiVersion: v1
kind: Pod
metadata: {name: cli-allowed, labels: {role: allowed}}
spec:
  restartPolicy: Never
  containers:
  - name: app
    image: $REG/oci-test/net:1.0
    command: [/bin/netcli, tcp, \"$SVC\", \"80\", /allowed]"
wait_for "a client with the allowed label still gets through" 90 has "hello from websrv, path /allowed" kubectl logs cli-allowed
kubectl delete networkpolicy websrv-only-allowed >/dev/null
echo "== names: /etc/resolv.conf, the node-local name server and the cluster DNS (static and dynamic glibc, Rust std, SRV, PTR, TCP)"
apply "apiVersion: v1
kind: Service
metadata: {name: websrv-hl}
spec:
  clusterIP: None
  selector: {app: websrv}
  ports: [{name: http, port: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: websrv-ds}
spec:
  ipFamilyPolicy: PreferDualStack
  selector: {app: websrv}
  ports: [{name: http, port: 80, targetPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: websrv-alias}
spec:
  type: ExternalName
  externalName: websrv.default.svc.cluster.local
---
apiVersion: v1
kind: Pod
metadata: {name: asweb, labels: {app: asweb}}
spec:
  nodeSelector: {kubernetes.io/hostname: oci-node}
  containers: [{name: agent, ports: [{containerPort: 8080}]}]
  program: |
    \"asweb answered \" \"REQUEST_PATH\" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: asweb}
spec:
  selector: {app: asweb}
  ports: [{port: 80, targetPort: 8080}]"
DSIPS=$(kubectl get svc websrv-ds -o jsonpath='{.spec.clusterIPs[*]}')
ASVC=$(kubectl get svc asweb -o jsonpath='{.spec.clusterIP}')
wait_for "an AgentScript serving Pod behind the Service asweb is up" 90 phase_is asweb Running
pod dns-files "    image: $REG/oci-test/box:1.0
    command: [cat, /etc/resolv.conf, /etc/hosts, /etc/nsswitch.conf]" "  hostAliases: [{ip: 10.1.2.3, hostnames: [foo.local, bar.local]}]
  dnsConfig:
    searches: [corp.example]
    options: [{name: edns0}, {name: ndots, value: \"3\"}]"
wait_for "an image container gets a resolv.conf, hosts file and nsswitch.conf" 90 phase_is dns-files Succeeded
L=$(kubectl logs dns-files)
FIP=$(jp dns-files '{.status.podIP}')
grep -qx "nameserver 169.254.20.10" <<<"$L" && grep -qx "search default.svc.cluster.local svc.cluster.local cluster.local corp.example" <<<"$L" \
  && grep -qx "options ndots:3 edns0" <<<"$L" \
  && pass "/etc/resolv.conf: the node-local name server 169.254.20.10, the namespace's search path and ndots (dnsConfig merged: corp.example, ndots:3, edns0)" \
  || fail "resolv.conf: $L"
grep -qP "^10\\.1\\.2\\.3\\tfoo\\.local\\tbar\\.local$" <<<"$L" && grep -qP "^$FIP\\tdns-files$" <<<"$L" && grep -qx "hosts: files dns" <<<"$L" \
  && pass "/etc/hosts has the Pod's own name and the hostAliases; nsswitch.conf (the image has none) says files then dns" || fail "hosts: $L"
pod dns-static "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, addr, websrv, websrv.default, websrv-hl, websrv-ds, websrv-alias, kubernetes.default, asweb, foo.local, nosuch.default.svc.cluster.local.]" \
  "  hostAliases: [{ip: 10.1.2.3, hostnames: [foo.local]}]"
wait_for "static glibc getaddrinfo in an image container finishes" 120 finished dns-static
L=$(kubectl logs dns-static)
grep -qx "websrv -> $SVC" <<<"$L" && grep -qx "websrv.default -> $SVC" <<<"$L" && grep -qx "kubernetes.default -> 10.96.0.1" <<<"$L" \
  && grep -qx "asweb -> $ASVC" <<<"$L" \
  && pass "getaddrinfo (static glibc) of short and namespace-qualified Service names through the search path: websrv → $SVC, kubernetes.default, asweb" || fail "dnstest: $L"
grep -qE "^websrv-hl -> $PIP( |\$)" <<<"$L" && grep -qx "websrv-alias -> $SVC" <<<"$L" \
  && pass "a headless Service resolves to the Pod IP, an ExternalName Service through its CNAME" || fail "headless / ExternalName: $L"
for ip in $DSIPS; do grep -qE "^websrv-ds ->.* $ip( |\$)" <<<"$L" || fail "dual-stack $ip: $L"; done
pass "a PreferDualStack Service answers A and AAAA ($DSIPS)"
grep -qx "foo.local -> 10.1.2.3" <<<"$L" && grep -qx "nosuch.default.svc.cluster.local. -> error: Name or service not known" <<<"$L" \
  && pass "hostAliases resolve through /etc/hosts; a missing cluster name is NXDOMAIN" || fail "hosts / NXDOMAIN: $L"
CIP_REV=$(awk -F. '{print $4"."$3"."$2"."$1".in-addr.arpa"}' <<<"$SVC")
PIP_REV=$(awk -F. '{print $4"."$3"."$2"."$1".in-addr.arpa"}' <<<"$PIP")
pod dns-srv "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, srv, _http._tcp.websrv-ds.default.svc.cluster.local]"
pod dns-ptr "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, ptr, $CIP_REV, $PIP_REV]"
pod dns-tcp "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, tcp, websrv, websrv-hl]"
wait_for "SRV through res_query" 90 has "^srv 0 100 80 websrv-ds\\.default\\.svc\\.cluster\\.local$" kubectl logs dns-srv
ptr_ok() { has "^ptr websrv\\.default\\.svc\\.cluster\\.local$" kubectl logs dns-ptr && has "^ptr ${PIP//./-}\\.default\\.pod\\.cluster\\.local$" kubectl logs dns-ptr; }
tcp_ok() { has "^websrv -> $SVC$" kubectl logs dns-tcp && has "^websrv-hl -> $PIP" kubectl logs dns-tcp; }
wait_for "PTR through res_query: the ClusterIP and the Pod IP" 90 ptr_ok
wait_for "queries over TCP (resolv.conf use-vc) reach the cluster DNS too" 90 tcp_ok
pod dns-get "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, get, websrv, \"80\", /static-by-name]"
pod dns-as "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, get, asweb, \"80\", /linux-to-agentscript]"
wait_for "connect by name to the Service backed by the image server" 90 has "hello from websrv, path /static-by-name" kubectl logs dns-get
wait_for "connect by name to a Service backed by an AgentScript serving Pod" 90 has "asweb answered /linux-to-agentscript" kubectl logs dns-as
if [[ $RDNS == 1 ]]; then
  pod dns-rust "    image: $REG/oci-test/net:1.0
    command: [/bin/rdns, \"websrv:80\", /rust-by-name]"
  wait_for "Rust std: TcpStream::connect(\"websrv:80\")" 90 has "TcpStream::connect\\(\"websrv:80\"\\) got: hello from websrv, path /rust-by-name" kubectl logs dns-rust
fi
if [[ -n $DYNLIBS ]]; then
  pod dns-dyn "    image: $REG/oci-test/dyn:1.0
    command: [/bin/dnstest-dyn, get, websrv-ds, \"80\", /dynamic-glibc]"
  wait_for "dynamically linked glibc (this machine's libc.so.6) resolves and connects by name" 90 has "hello from websrv, path /dynamic-glibc" kubectl logs dns-dyn
fi
if [[ -n "$BUSYBOX" ]] && grep -q "getent=" <<<"$TOOLS"; then
  pod dns-getent "    image: $REG/oci-test/busybox:1.0
    command: [sh, -c, 'getent hosts websrv; getent ahostsv4 websrv-hl | head -n 1']"
  getent_ok() { has "^$SVC +websrv" kubectl logs dns-getent && has "^$PIP " kubectl logs dns-getent; }
  wait_for "getent (this machine's, dynamically linked) through NSS" 90 getent_ok
fi
if [[ " $BBLIST " == *" nslookup "* ]]; then
  pod dns-nslookup "    image: $REG/oci-test/busybox:1.0
    command: [nslookup, websrv.default.svc.cluster.local]"
  wait_for "busybox nslookup" 90 has "$SVC" kubectl logs dns-nslookup
fi
pod dns-default "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, addr, websrv.default.svc.cluster.local.]" "  dnsPolicy: Default"
pod dns-none "    image: $REG/oci-test/net:1.0
    command: [/bin/dnstest, addr, websrv]" "  dnsPolicy: None
  dnsConfig: {nameservers: [169.254.20.10], searches: [default.svc.cluster.local]}"
wait_for "dnsPolicy None: only dnsConfig (its name server and search path) is used" 90 has "^websrv -> $SVC$" kubectl logs dns-none
wait_for "dnsPolicy Default: the node's resolver (169.254.20.11, straight upstream) does not know cluster names" 120 \
  has "^websrv.default.svc.cluster.local. -> error: " kubectl logs dns-default
pod as-name "    image: agentscript" "  program: '\"GET\" \"http://websrv/as-by-name\" \"\" http emit'
  caps: [http]
  nodeSelector: {kubernetes.io/hostname: oci-node}"
wait_for "an AgentScript Pod on the kernel node calls the Service by name (akd without --dns: resolved through the control plane)" 90 \
  has "hello from websrv, path /as-by-name" kubectl logs as-name

echo "== AF_UNIX, eventfd / timerfd / signalfd and loopback inside one Pod"
pod ipc "    image: $REG/oci-test/net:1.0
    command: [/bin/ipc]"
wait_for "the IPC test program runs to the end" 120 finished ipc
L=$(kubectl logs ipc)
for t in socketpair scm_rights unix_path unix_abstract unix_dgram scm_credentials; do
  grep -q "^ok $t:" <<<"$L" || fail "ipc $t: $L"
done
pass "AF_UNIX: socketpair, SCM_RIGHTS between processes, path sockets (SO_PEERCRED, shutdown, EPOLLRDHUP), abstract SOCK_SEQPACKET, SOCK_DGRAM, SCM_CREDENTIALS"
for t in eventfd timerfd signalfd; do grep -q "^ok $t:" <<<"$L" || fail "ipc $t: $L"; done
pass "eventfd (woken by a thread), timerfd (periodic, through epoll), signalfd (blocked signals, the sender's pid)"
grep -q "^ok loopback: .*own Pod IP" <<<"$L" && grep -q "^ipc: all 10 checks passed" <<<"$L" && [[ $(code ipc) == 0 ]] \
  && pass "loopback: TCP over 127.0.0.1 and ::1 between threads, UDP to itself, a refused port, the Pod's own IP" || fail "ipc loopback: $L"

kubectl delete pod websrv --wait=false >/dev/null
wait_for "deleting the server Pod: its SIGTERM handler runs and it exits 0" 60 grep -qE "pid 1 of [^ ]*oci-test/net[^ ]* exited with code 0" "$OUT/oci-node.log"

echo "== private repository: Bearer token auth and imagePullSecrets"
pod priv-anon "    image: $REG/oci-test/private:1.0"
wait_for "without credentials the pull fails: ErrImagePull" 30 waiting_is priv-anon ErrImagePull
has "unauthorized" jp priv-anon '{.status.containerStatuses[0].state.waiting.message}' \
  && pass "the waiting message says why: $(jp priv-anon '{.status.containerStatuses[0].state.waiting.message}' | cut -c1-100)" || fail "anon message"
wait_for "then ImagePullBackOff (retries with a growing back-off)" 30 waiting_is priv-anon ImagePullBackOff
has "Failed +.*Failed to pull image" kubectl get events --field-selector involvedObject.name=priv-anon && pass "a Failed event is recorded" || fail "failed event"
kubectl create secret docker-registry regcred --docker-server=$REG --docker-username=alice --docker-password=s3cret >/dev/null
kubectl create secret docker-registry badcred --docker-server=$REG --docker-username=alice --docker-password=wrong >/dev/null
pod priv "    image: $REG/oci-test/private:1.0
    args: [with-secret]" "  imagePullSecrets: [{name: regcred}]"
wait_for "with imagePullSecrets (kubernetes.io/dockerconfigjson) the private image runs" 120 has "hello from hello: with-secret" kubectl logs priv
pod priv-bad "    image: $REG/oci-test/private:1.0" "  imagePullSecrets: [{name: badcred}]"
wait_for "a wrong password fails the pull" 30 waiting_is priv-bad ErrImagePull
has "refused the credentials" jp priv-bad '{.status.containerStatuses[0].state.waiting.message}' && pass "the token service refused the credentials" || fail "bad creds: $(jp priv-bad '{.status.containerStatuses[0].state.waiting.message}')"

echo "== integrity and missing images"
pod corrupt "    image: $REG/oci-test/corrupt:1.0"
wait_for "a layer whose content does not match its digest is rejected" 30 has "digest mismatch" jp corrupt '{.status.containerStatuses[0].state.waiting.message}'
pod missing "    image: $REG/oci-test/box:no-such-tag"
wait_for "a missing tag: ErrImagePull, not found" 30 has "not found" jp missing '{.status.containerStatuses[0].state.waiting.message}'
has 'Unsupported value: "Sometimes"' kubectl apply -f - <<<"apiVersion: v1
kind: Pod
metadata: {name: badpolicy}
spec:
  containers: [{name: app, image: $REG/oci-test/box:1.0, imagePullPolicy: Sometimes}]" \
  && pass "an invalid imagePullPolicy is rejected by the API" || fail "imagePullPolicy validation"

echo "== imagePullPolicy and the content-addressed cache"
# box 的一个 blob（哪个都行：每个都应该只下载过一次）
LAYER=$(curl -s --noproxy '*' "http://$REG/_stats" | python3 -c "import json,sys; d=json.load(sys.stdin); print(sorted(k for k in d if k.startswith('/v2/oci-test/box/blobs/'))[0].rsplit('/',1)[1])")
B0=$(blob_gets box "$LAYER")
M0=$(manifest_gets box)
pod never-pulled "    image: $REG/oci-test/box:latest
    imagePullPolicy: Never"
wait_for "imagePullPolicy Never on an image that was never pulled: ErrImageNeverPull" 30 waiting_is never-pulled ErrImageNeverPull
pod never-ok "    image: $REG/oci-test/box:1.0
    imagePullPolicy: Never
    args: [never-ok]"
wait_for "imagePullPolicy Never on a pulled image runs it" 60 has "hello from hello: never-ok" kubectl logs never-ok
pod again "    image: $REG/oci-test/box:1.0
    args: [again]"
wait_for "IfNotPresent (the default for a tag) runs again" 60 has "hello from hello: again" kubectl logs again
[[ $(manifest_gets box) == "$M0" ]] && pass "IfNotPresent and Never did not ask the registry again" || fail "manifest gets $M0 → $(manifest_gets box)"
pod always "    image: $REG/oci-test/box:1.0
    imagePullPolicy: Always
    args: [always]"
wait_for "imagePullPolicy Always runs" 60 has "hello from hello: always" kubectl logs always
[[ $(manifest_gets box) -gt "$M0" && $(blob_gets box "$LAYER") == "$B0" ]] \
  && pass "Always re-resolved the manifest ($M0 → $(manifest_gets box) GETs) but no blob was downloaded twice (cache by digest, $B0 GET)" \
  || fail "always: manifests $M0 → $(manifest_gets box), blob $B0 → $(blob_gets box "$LAYER")"
[[ -n $(find "$OUT/image-cache" -type f | head -1) ]] && pass "akd keeps blobs and root filesystems in --image-cache ($(du -sh "$OUT/image-cache" | cut -f1))" || fail "image cache dir"
grep -q "cached in" "$OUT/oci-node.log" \
  && pass "the node reused its verified copy of the root filesystem" || fail "node cache: $(grep '\[oci\]' "$OUT/oci-node.log" | tail -3)"

echo "== restartPolicy: OnFailure and Always restart the container (CrashLoopBackOff)"
apply "apiVersion: v1
kind: Pod
metadata: {name: onfail}
spec:
  restartPolicy: OnFailure
  volumes: [{name: data, hostPath: {path: /oci-restart, type: DirectoryOrCreate}}]
  containers:
  - name: app
    image: $REG/oci-test/box:1.0
    command: [sh, -c, \"cat /data/flag && exit 0; write /data/flag ran-once; echo failing; exit 2\"]
    volumeMounts: [{name: data, mountPath: /data}]"
wait_for "the first run fails and the container waits in CrashLoopBackOff" 90 waiting_is onfail CrashLoopBackOff
[[ $(jp onfail '{.status.containerStatuses[0].lastState.terminated.exitCode}') == 2 ]] \
  && pass "lastState.terminated.exitCode is 2; $(jp onfail '{.status.containerStatuses[0].state.waiting.message}')" || fail "lastState: $(jp onfail '{.status.containerStatuses[0]}')"
wait_for "after the back-off it restarts and succeeds" 90 phase_is onfail Succeeded
[[ $(jp onfail '{.status.containerStatuses[0].restartCount}') == 1 ]] && has "ran-once" kubectl logs onfail \
  && pass "restartCount 1, the second run's logs" || fail "onfail: $(jp onfail '{.status.containerStatuses[0].restartCount}') $(kubectl logs onfail 2>&1)"
apply "apiVersion: v1
kind: Pod
metadata: {name: always-restart}
spec:
  containers: [{name: app, image: $REG/oci-test/box:1.0, args: [loop]}]"
wait_for "restartPolicy Always (the default) restarts a container that exits 0" 90 bash -c "[[ \$(kubectl get pod always-restart -o jsonpath='{.status.containerStatuses[0].restartCount}') -ge 1 ]]"
has "Back-off restarting failed container" kubectl get events --field-selector involvedObject.name=always-restart && pass "BackOff events are recorded" || fail "backoff events"
kubectl delete pod always-restart --wait=false >/dev/null

echo "== kubectl run --image and kubectl create deployment --image"
kubectl run runner --image=$REG/oci-test/box:1.0 --restart=Never --command -- echo from kubectl run >/dev/null
wait_for "kubectl run --image --restart=Never --command" 90 has "^from kubectl run$" kubectl logs runner
kubectl create job oci-job --image=$REG/oci-test/box:1.0 -- echo job done >/dev/null
wait_for "kubectl create job --image: the Job completes" 90 has "^1$" kubectl get job oci-job -o jsonpath='{.status.succeeded}'
kubectl create deployment web --image=$REG/oci-test/box:1.0 -- sh -c 'echo web started; sleep 3600' >/dev/null
wait_for "kubectl create deployment --image: the Pod is Running" 120 bash -c "kubectl get pods -l app=web -o jsonpath='{.items[*].status.phase}' | grep -qx Running"
P=$(kubectl get pods -l app=web -o jsonpath='{.items[0].metadata.name}')
wait_for "its log shows the command" 60 has "web started" kubectl logs "$P"
kubectl scale deployment web --replicas=2 >/dev/null
wait_for "scaled to 2 replicas, both Running" 120 bash -c "[[ \$(kubectl get pods -l app=web -o jsonpath='{.items[*].status.phase}') == 'Running Running' ]]"
[[ $(kubectl get pods -l app=web -o jsonpath='{.items[*].spec.nodeName}') == "oci-node oci-node" ]] \
  && pass "the scheduler put both on the kernel node (the simulated node has no feat.oci)" || fail "nodes: $(kubectl get pods -l app=web -o wide)"
wait_for "the Deployment reports 2 available replicas" 60 has "^2$" kubectl get deploy web -o jsonpath='{.status.availableReplicas}'
kubectl delete deployment web >/dev/null
wait_for "deleting the Deployment stops its containers" 60 bash -c "[[ -z \$(kubectl get pods -l app=web -o name 2>/dev/null) ]]"

echo "== the scheduler respects image support"
pod pinned "    image: $REG/oci-test/box:1.0" "  nodeSelector: {kubernetes.io/hostname: oci-sim}"
wait_for "a Pod pinned to the simulated node is not scheduled: FailedScheduling says the node cannot run container images" 30 \
  has "FailedScheduling +.*cannot run container images \(no feat.oci\)" kubectl get events --field-selector involvedObject.name=pinned
phase_is pinned Pending && [[ $(jp pinned '{.status.conditions[?(@.type=="PodScheduled")].reason}') == Unschedulable ]] \
  && pass "it stays Pending (PodScheduled: Unschedulable)" || fail "pinned: $(jp pinned '{.status}')"
pod agentscript-ok "    image: agentscript" "  program: '\"still schedulable on \" emit node emit'
  nodeSelector: {kubernetes.io/hostname: oci-sim}"
wait_for "AgentScript Pods still run on the simulated node" 60 has "still schedulable on oci-sim" kubectl logs agentscript-ok

echo "oci-test: $NPASS checks passed"
