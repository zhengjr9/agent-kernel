#!/usr/bin/env bash
# 照 README 走一遍：从 README 的“Quick start”到 akv 一节抽出每条命令（scripts/readme-steps.py），
# 在这个仓库里原样、按顺序执行，再检查每一步的结果。README 改了，这里跑的命令跟着变。
# 人照着做时会等几秒再看结果；这里在少数命令之前等到前一步真的好了（见 run 里的 case）。
# 另外检查中文、日文 README 的这几节命令和英文的一字不差（只有行尾注释是翻译的）。
# 需要：qemu-system-x86_64、kubectl、openssl、nc、curl、python3、setsid、pkill。用到的端口和 README
# 里写的一样（8080、7000、6443、5353、47100、30007、17000、12379…），跑之前要空着。
#
# 结构：外层检查前提、比较三份 README，然后在一个新会话（setsid）里跑内层，也就是 README 的命令；
# README 在后台起的进程（akd、QEMU 节点、ak-node-sim、port-forward、akv）都在这个会话里，
# 结束时（正常结束、失败或被中断）外层按会话号把它们全部停掉，再删掉 /tmp/akv1..3。
set -uo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD

if [[ ${1:-} != --inner ]]; then
  # ---------------- 外层 ----------------
  PORTS="8080 7000 6443 5353 47100 30007 17000 12379 22379 32379 12380 22380 32380"
  port_busy() { ss -ltnu 2>/dev/null | grep -qE "[:.]$1\b"; }
  for p in $PORTS; do
    port_busy "$p" && { echo "port $p is in use; stop whatever is on it first"; exit 2; }
  done
  for d in /tmp/akv1 /tmp/akv2 /tmp/akv3; do [[ -e $d ]] && { echo "$d exists (from an earlier run); remove it first"; exit 2; }; done
  [[ -e $ROOT/echo.yaml ]] && { echo "$ROOT/echo.yaml exists; remove it first"; exit 2; }
  for c in qemu-system-x86_64 kubectl openssl nc curl python3 setsid pkill pgrep; do
    command -v "$c" >/dev/null || { echo "missing: $c"; exit 2; }
  done
  # akv 一节用官方的 etcdctl（etcd 发行包里有）：不在 PATH 上时找 ETCDCTL 或 ETCD_BIN 旁边的
  if ! command -v etcdctl >/dev/null; then
    for d in "$(dirname "${ETCDCTL:-/nonexistent/x}")" "$(dirname "${ETCD_BIN:-/nonexistent/x}")" /tmp/etcd-v3.6.4-linux-amd64; do
      if [[ -x $d/etcdctl ]]; then export PATH=$d:$PATH; break; fi
    done
  fi
  command -v etcdctl >/dev/null || { echo "missing: etcdctl (it comes with an etcd release; or set ETCDCTL=path)"; exit 2; }

  # 每条命令的输出放在 target/quickstart.*/ 下（CI 失败时作为日志上传）
  mkdir -p target
  W=$(mktemp -d "$ROOT/target/quickstart.XXXXXX")
  PASSES=0
  FAILS=0
  pass() { echo "  PASS $*"; PASSES=$((PASSES + 1)); }
  fail() { echo "  FAIL $*"; FAILS=$((FAILS + 1)); }

  echo "== the three READMEs give the same commands"
  python3 scripts/readme-steps.py --compare README.md >"$W/cmds.en"
  NC=$(grep -c '^run ' "$W/cmds.en")
  [[ $NC -ge 40 ]] && pass "README.md: $NC commands extracted" || fail "README.md: only $NC commands extracted"
  for f in README.zh-CN.md README.ja.md; do
    python3 scripts/readme-steps.py --compare "$f" >"$W/cmds.other"
    if diff -u "$W/cmds.en" "$W/cmds.other" >"$W/cmds.diff"; then
      pass "$f has the same commands, manifests and terminal session as README.md"
    else
      fail "$f differs from README.md:"
      cat "$W/cmds.diff"
    fi
  done

  SID=
  cleanup() {
    trap - EXIT INT TERM
    if [[ -n $SID ]]; then
      # 会话里所有进程：先 TERM，等它们退出，剩下的 KILL
      pkill -TERM -s "$SID" 2>/dev/null
      for ((t = 0; t < 50; t++)); do pgrep -s "$SID" >/dev/null || break; sleep 0.2; done
      if pgrep -s "$SID" >/dev/null; then
        echo "  still running 10 s after SIGTERM, killing:"
        ps -o pid=,args= -s "$SID" | sed 's/^/    /'
        pkill -KILL -s "$SID" 2>/dev/null
        sleep 0.5
      fi
    fi
    rm -rf /tmp/akv1 /tmp/akv2 /tmp/akv3
    rm -f "$ROOT/echo.yaml"
  }
  trap cleanup EXIT
  trap 'echo "interrupted"; exit 130' INT TERM

  # 内层在新会话里：setsid 在后台启动时不是进程组组长，直接 setsid() 再 exec，会话号就是它的 pid
  AK_QS_DIR=$W setsid bash "$0" --inner &
  SID=$!
  wait "$SID"
  RC=$?
  if [[ -f $W/counts ]]; then
    read -r P F <"$W/counts"
    PASSES=$((PASSES + P))
    FAILS=$((FAILS + F))
  else
    fail "the README steps did not finish (exit $RC)"
  fi

  echo "== cleanup"
  LEFT=$(ps -o pid=,args= -s "$SID" 2>/dev/null)
  if [[ -n $LEFT ]]; then
    echo "  started by the README and still running (stopping them now):"
    sed 's/^/    /' <<<"$LEFT"
  fi
  cleanup
  pgrep -s "$SID" >/dev/null && fail "processes the README started are still running" || pass "every process the README started is stopped"
  BUSY=
  for p in $PORTS; do port_busy "$p" && BUSY+=" $p"; done
  [[ -z $BUSY ]] && pass "the ports are free again" || fail "ports still in use:$BUSY"
  [[ ! -e /tmp/akv1 && ! -e /tmp/akv2 && ! -e /tmp/akv3 ]] && pass "/tmp/akv1..3 are removed" || fail "/tmp/akv1..3 are still there"
  echo "logs: $W"
  if [[ $FAILS == 0 ]]; then echo "quickstart test passed ($PASSES checks)"; else echo "quickstart test: $FAILS failed, $PASSES passed"; fi
  [[ $FAILS == 0 ]]
  exit
fi

# ---------------- 内层：README 的命令 ----------------
W=$AK_QS_DIR
PASSES=0
FAILS=0
pass() { echo "  PASS $*"; PASSES=$((PASSES + 1)); }
fail() { echo "  FAIL $*"; FAILS=$((FAILS + 1)); }
python3 scripts/readme-steps.py README.md >"$W/steps.sh"

# 每条命令的输出记到自己的文件里（后台命令也写进它那条命令的文件）
N=0
step() { echo "== $1"; }
wait_until() { # wait_until 秒数 命令…
  local secs=$1
  shift
  for ((t = 0; t < secs * 5; t++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done
  return 1
}
ready_nodes() { [[ $(./target/release/akctl nodes 2>/dev/null | grep -c Ready) -ge $1 ]]; }
pod_phase() { ./target/release/akctl get pod "$1" -o json 2>/dev/null | grep -qE "\"phase\": ?\"$2\""; }
kubectl_ready_nodes() { [[ $(kubectl get nodes --no-headers 2>/dev/null | grep -c ' Ready') -ge 3 ]]; }
run() {
  N=$((N + 1))
  # 人会等前一步好了再往下：节点注册完、Pod 跑完、服务起来
  case "$1" in
    *"akctl nodes"*) wait_until 120 ready_nodes 3 ;;
    *"akctl run examples/hello.ak"*) wait_until 60 ready_nodes 3 ;;
    *'$A get pods'*) wait_until 90 pod_phase allowed-client Succeeded ;;
    "export KUBECONFIG"*) wait_until 30 bash -c "curl -sk https://127.0.0.1:6443/healthz | grep -q ok" ;;
    *"kubectl get nodes"*) wait_until 120 kubectl_ready_nodes ;;
    *"kubectl get pods -w"*) wait_until 90 bash -c "kubectl get pods 2>/dev/null | grep -q kubectl-loop" ;;
    *"v3/kv/put"* | "etcdctl "*" put "*) wait_until 30 bash -c "curl -sf 127.0.0.1:12379/health | grep -q true" ;;
  esac
  # 有几条命令按 README 的说法不以 0 退出：自检成功时 QEMU 的退出码是 33，
  # 停掉的 akd 的 wait 是 143（SIGTERM），timeout 停掉的 -w / --follow 是 124
  local want=0
  case "$1" in
    *selftest=1*) want=33 ;;
    "kill "*"wait "*) want=143 ;;
    "timeout "*) want=124 ;;
  esac
  echo "+ $1" >"$W/cmd.$N"
  echo "+ $1"
  eval "$1" >"$W/out.$N" 2>&1
  local rc=$?
  cat "$W/out.$N"
  [[ -s $W/out.$N && $(tail -c1 "$W/out.$N" | od -An -c) != *'\n'* ]] && echo
  [[ $rc == "$want" ]] || fail "exit $rc (expected $want): $1"
}
# 终端会话：`$ 命令` 开始，`提示符$ 输入` 是要打的字，其余是要等到的输出
console_session() {
  local body cmd node args=() line
  body=$(cat)
  cmd=$(sed -n 's/^\$ //p' <<<"$body" | head -1)
  node=$(kubectl get pod echo -o jsonpath='{.spec.nodeName}' 2>/dev/null)
  args+=("#120x40")
  while IFS= read -r line; do
    [[ $line == '$ '* ]] && continue
    if [[ $line =~ ^[^\ ]*\$\ (.*)$ ]]; then
      args+=(">${BASH_REMATCH[1]}\\r")
    else
      args+=("~${line//sim-a/$node}")
    fi
  done <<<"$body"
  N=$((N + 1))
  echo "+ $cmd" >"$W/cmd.$N"
  echo "+ $cmd (terminal, the pod is on $node)"
  python3 scripts/drive.py --pty --plain "$cmd" "${args[@]}" >"$W/out.$N" 2>&1
  local rc=$?
  cat "$W/out.$N"
  # drive.py 等不到某一行时退出码是 99；别的退出码是 shell 自己的（README 里最后一条 exit 前那次 exit 失败过，所以是 1）
  [[ $rc != 99 ]] && pass "the terminal session in the README runs as shown" || fail "terminal session ($cmd) exit $rc"
}
out_of() { # 第一条含 $1 的命令的输出
  local f
  for f in $(ls "$W"/cmd.* | sort -t. -k2 -n); do
    if grep -qF -- "$1" "$f"; then
      cat "${f/cmd./out.}"
      return
    fi
  done
}

source "$W/steps.sh"

echo "== checks"
out_of "selftest=1" | grep -q "\[selftest\] PASS" && pass "the kernel boots and its self-test passes (QEMU exit 33)" || fail "selftest: $(out_of selftest=1 | tail -3)"
for n in kernel-1 kernel-2 sim-a; do
  out_of "akctl nodes" | grep -qE "^$n .*Ready" && pass "akctl lists node $n as Ready" || fail "node $n: $(out_of 'akctl nodes')"
done
out_of "examples/hello.ak" | grep -qi "hello" && pass "hello.ak runs" || fail "hello: $(out_of examples/hello.ak)"
out_of "examples/memory.ak" | grep -qiE "ok|stored|memory|[0-9]" && pass "memory.ak runs" || fail "memory: $(out_of examples/memory.ak)"
out_of "hook add tool.call" | grep -qiE "hook|added|[0-9]" && pass "the policy hook is added" || fail "hook: $(out_of 'hook add tool.call')"
out_of "hook add task.exit" | grep -qiE "hook|added|[0-9]" && pass "the audit hook is added" || fail "hook: $(out_of 'hook add task.exit')"
for m in rolling workloads l2-pod pod-net pod-net-clients; do
  out_of "manifests/$m.yaml" | grep -qE "created|configured|unchanged" && pass "akctl apply $m.yaml" || fail "apply $m: $(out_of "manifests/$m.yaml")"
done
out_of '$A get pods' | grep -q "allowed-client" && pass "the workloads are listed" || fail "pods: $(out_of '$A get pods')"
out_of '$A get endpoints' | grep -qE "[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+" && pass "the Service has endpoints" || fail "endpoints: $(out_of '$A get endpoints')"
[[ -n "$(out_of 'logs allowed-client')" ]] && pass "allowed-client printed something" || fail "allowed-client logs are empty"
for n in kernel-1 kernel-2 sim-a; do
  out_of "kubectl get nodes" | grep -qE "^$n +Ready" && pass "after the restart, kubectl lists node $n as Ready over HTTPS" || fail "kubectl nodes ($n): $(out_of 'kubectl get nodes')"
done
out_of "deployment.yaml" | grep -qE "created|configured|unchanged" && pass "kubectl apply works" || fail "apply: $(out_of deployment.yaml)"
out_of "kubectl get pods -w" | grep -qE "^kubectl-loop-[0-9]+ +[0-9]+/[0-9]+ +(Pending|Running|Completed)" && pass "kubectl get pods -w shows the Deployment's pods" || fail "get pods -w: $(out_of 'kubectl get pods -w')"
out_of "explain deployment.spec.strategy" | grep -qi "rollingUpdate" && pass "kubectl explain works" || fail "explain: $(out_of explain)"
out_of "apply -f echo.yaml" | grep -q "pod/echo created" && out_of "apply -f echo.yaml" | grep -q "service/echo created" &&
  pass "kubectl apply -f echo.yaml creates the pod and the Service" || fail "echo.yaml: $(out_of 'apply -f echo.yaml')"
out_of "wait --for=condition=Ready pod/echo" | grep -q "condition met" && pass "kubectl wait sees the echo pod Ready" || fail "kubectl wait: $(out_of 'kubectl wait')"
out_of "nc -N" | grep -qx "echo:hello" && pass "the NodePort echo answers echo:hello" || fail "nc: $(out_of 'nc -N')"
wait_until 15 bash -c '[[ $(printf pf | nc -N 127.0.0.1 17000) == echo:pf ]]'
[[ $(printf 'pf' | nc -N 127.0.0.1 17000 2>/dev/null) == "echo:pf" ]] && pass "port-forward carries raw TCP" || fail "port-forward: $(out_of 'port-forward')"
out_of "put foo bar" | grep -qx "OK" && pass "etcdctl writes to akv over gRPC" || fail "etcdctl put: $(out_of 'put foo bar')"
[[ "$(out_of 'get foo')" == $'foo\nbar' ]] && pass "etcdctl reads it back from another replica" || fail "etcdctl get: $(out_of 'get foo')"
out_of "v3/kv/range" | grep -q '"value":"YmFy"' && pass "the JSON gateway on another replica reads it too" || fail "akv range: $(out_of v3/kv/range)"
echo "$PASSES $FAILS" >"$W/counts"
