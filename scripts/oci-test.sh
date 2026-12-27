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
# 调度器只把镜像 Pod 放到声明了 feat.oci 的节点（模拟节点没有）。
#
# 端口：仓库 13150，akd HTTPS 13143 / HTTP 13180，节点网关 13100。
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
  fail "$what"
}
has() { local pat=$1 out; shift; out=$("$@" 2>&1) || true; grep -qE -- "$pat" <<<"$out"; }
jp() { kubectl get pod "$1" -o jsonpath="$2" 2>/dev/null; }
phase_is() { [[ $(jp "$1" '{.status.phase}') == "$2" ]]; }
waiting_is() { [[ $(jp "$1" '{.status.containerStatuses[0].state.waiting.reason}') == "$2" ]]; }
code() { jp "$1" '{.status.containerStatuses[0].state.terminated.exitCode}'; }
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
# 本机的静态 busybox（有的话）
BUSYBOX=${AK_BUSYBOX:-}
if [[ -z "$BUSYBOX" ]]; then
  for c in "$(command -v busybox 2>/dev/null || true)" /bin/busybox /usr/bin/busybox /nix/store/*-busybox-*/bin/busybox; do
    [[ -n "$c" && -x "$c" ]] && file -L "$c" | grep -q 'statically linked\|static-pie' && { BUSYBOX=$c; break; }
  done
fi
echo "   ocibox $(stat -c %s "$OUT/bin/ocibox") bytes; rust: $([[ $RUST == 1 ]] && echo "$(stat -c %s "$OUT/bin/rhello") bytes" || echo "no static rustc"); busybox: ${BUSYBOX:-none} $([[ -n $BUSYBOX ]] && file -L "$BUSYBOX" | grep -o 'pie executable\|LSB executable' || true)"

echo "== images and the registry"
python3 - "$OUT" "$RUST" "$BUSYBOX" <<'PY'
import json, sys
out, rust, busybox = sys.argv[1], sys.argv[2] == "1", sys.argv[3]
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
    images.append({"repo": "oci-test/busybox", "tags": ["1.0"], "config": {"Cmd": ["sh"], "Env": ["PATH=/bin"]},
                   "layers": [{"entries": [["dir", "bin"], ["file", "bin/busybox", {"src": busybox}, "755"]] +
                               [["symlink", "bin/" + t, "busybox"] for t in ["sh", "echo", "cat", "ls"]]}]})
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
  --image-cache "$OUT/image-cache" 2>"$OUT/akd.log" &
PIDS+=($!)
sleep 0.5
AK_DISK=$OUT/node.img AK_MEM=768M AK_SLOTS=4 AK_LOGDIR=$OUT AK_NODE_TOKEN= ./scripts/run-node.sh oci-node $GW >/dev/null 2>&1 &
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
  echo "== busybox from this machine ($BUSYBOX)"
  pod bb "    image: $REG/oci-test/busybox:1.0
    command: [sh, -c, \"echo busybox-ok; ls /\"]"
  wait_for "the busybox Pod finishes" 120 bash -c "[[ \$(kubectl get pod bb -o jsonpath='{.status.phase}') =~ Succeeded|Failed ]]"
  if file -L "$BUSYBOX" | grep -q 'pie executable'; then
    has "busybox-ok" kubectl logs bb && pass "busybox (static PIE) runs sh -c" || fail "busybox: $(kubectl logs bb 2>&1)"
  else
    has "segment at 0x400000 is outside user space" jp bb '{.status.containerStatuses[0].state.terminated.message}' && [[ $(code bb) == 126 ]] \
      && pass "busybox is linked at 0x400000 (not PIE): the kernel refuses it with a clear message, exit 126" \
      || fail "busybox: $(kubectl logs bb 2>&1) / $(code bb)"
  fi
fi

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
