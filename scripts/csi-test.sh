#!/usr/bin/env bash
# 外部 CSI 驱动测试：官方 kubectl + akd（HTTPS、--data-dir）+ 两个模拟节点 + scripts/fake-csi.py
# （CSI v1 gRPC，h2c，手写的 HTTP/2 / HPACK / protobuf）。
# 驱动一：fake.csi.example.com，TCP，用 --csi-driver 注册，要 attach，能扩容和快照。
# 驱动二：unix.csi.example.com，unix 套接字，用 CSIDriver 对象的注解注册，attachRequired: false，
#         每个节点一个节点插件（csi.ak.agent/node-endpoint 里的 {node}），不能扩容。
# 测：建卷、Pod 用上卷（文件写进驱动的卷里，下一个 Pod 读到）、attach / detach（VolumeAttachment）、
# NodeStage / NodePublish 的顺序和参数、在线扩容、快照和从快照恢复、克隆、回收策略、驱动出错时的事件、
# akd 重启后卷还在。没有 kubectl 时跳过。端口在 13900–13949。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
if ! command -v kubectl >/dev/null; then
  echo "SKIP: kubectl not installed"
  exit 0
fi
API=127.0.0.1:13901
GW=127.0.0.1:13902
CSI=127.0.0.1:13910
D=$ROOT/target/csi-test
PIDS=()
AKD=""
cleanup() { for p in "${PIDS[@]}" $AKD; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
pass() { printf '  PASS %s\n' "$1"; }
fail() {
  printf '  FAIL %s\n' "$1"
  echo "--- akd log"; tail -30 $D/akd.log || true
  echo "--- driver log"; tail -8 $D/csi.log || true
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
# 驱动日志里符合条件的调用数：calls 日志 方法 [python 条件]
calls() {
  python3 - "$1" "$2" "${3:-True}" <<'PY'
import json, sys
from collections import defaultdict
log, method, cond = sys.argv[1:]
n = 0
for line in open(log):
    r = json.loads(line)
    if r["method"] == method and eval(cond, {}, defaultdict(str, r)):
        n += 1
print(n)
PY
}
# 调用的先后：order 日志 方法1 方法2 条件 → 方法1 第一次成功在方法2 第一次成功之前
order() {
  python3 - "$@" <<'PY'
import json, sys
from collections import defaultdict
log, a, b, cond = sys.argv[1:]
seq = [r["method"] for r in map(json.loads, open(log)) if r.get("ok") and eval(cond, {}, defaultdict(str, r))]
sys.exit(0 if a in seq and b in seq and seq.index(a) < seq.index(b) else 1)
PY
}
control() { printf '%s\n' "$1" > $D/control.json; }

cargo build --release -q
rm -rf $D
mkdir -p $D/state $D/ustate
TOKEN=adm-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf '%s,alice,system:masters\n' "$TOKEN" > $D/tokens.csv
scripts/gen-cert.sh $D/tls 127.0.0.1 >/dev/null
control '{}'
: > $D/csi.log
: > $D/u.log
start_driver() {
  python3 scripts/fake-csi.py --name fake.csi.example.com --endpoint tcp://$CSI --state $D/state --log $D/csi.log \
    --node-id fake-node-1 --control $D/control.json >/dev/null 2>&1 &
  DRIVER=$!
  PIDS+=($DRIVER)
}
start_driver
# 驱动二：控制器一个实例，每个节点一个节点插件
python3 scripts/fake-csi.py --name unix.csi.example.com --endpoint unix://$D/u-ctrl.sock --state $D/ustate --log $D/u.log \
  --no-attach --no-expand >/dev/null 2>&1 &
PIDS+=($!)
for n in sim-a sim-b; do
  python3 scripts/fake-csi.py --name unix.csi.example.com --endpoint unix://$D/u-node-$n.sock --state $D/ustate --log $D/u.log \
    --node-id unix-$n --no-attach --no-expand >/dev/null 2>&1 &
  PIDS+=($!)
done
start_akd() {
  ./target/release/akd --api 127.0.0.1:13900 --nodes $GW --token-file $D/tokens.csv --data-dir $D/data \
    --https $API --tls-cert $D/tls/server.crt --tls-key $D/tls/server.key \
    --csi-driver fake.csi.example.com=tcp://$CSI 2>>$D/akd.log &
  AKD=$!
}
start_akd
sleep 0.5
for n in sim-a sim-b; do
  ./target/release/ak-node-sim --name $n --server $GW 2>/dev/null &
  PIDS+=($!)
done
export KUBECONFIG=$D/kubeconfig
cat > "$KUBECONFIG" <<KC
apiVersion: v1
kind: Config
clusters:
- name: ak
  cluster: {server: "https://$API", certificate-authority: "$D/tls/ca.crt"}
users:
- name: alice
  user: {token: "$TOKEN"}
contexts:
- name: ak
  context: {cluster: ak, user: alice, namespace: default}
current-context: ak
KC
chmod 600 "$KUBECONFIG"
wait_for "akd is up with two Ready nodes" 20 bash -c "[[ \$(kubectl get nodes | grep -c ' Ready') -eq 2 ]]"
L=$D/csi.log
U=$D/u.log

echo "== discovery and registration"
for r in "csidrivers +storage.k8s.io/v1 +false +CSIDriver" "csinodes +storage.k8s.io/v1 +false +CSINode" \
  "volumeattachments +storage.k8s.io/v1 +false +VolumeAttachment" "volumesnapshots +vs +snapshot.storage.k8s.io/v1 +true +VolumeSnapshot" \
  "volumesnapshotclasses +vsclass,vsclasses +snapshot.storage.k8s.io/v1 +false" "volumesnapshotcontents +vsc,vscs +snapshot.storage.k8s.io/v1 +false"; do
  has "$r" kubectl api-resources || fail "api-resources: $r"
done
pass "kubectl api-resources lists CSIDriver, CSINode, VolumeAttachment and the snapshot kinds"
has "storageclasses +sc +storage.k8s.io/v1" kubectl api-resources && pass "the built-in storageclasses are still in storage.k8s.io/v1" || fail "sc lost"
kubectl apply -f - >/dev/null <<EOF
apiVersion: storage.k8s.io/v1
kind: CSIDriver
metadata:
  name: unix.csi.example.com
  annotations:
    csi.ak.agent/endpoint: unix://$D/u-ctrl.sock
    csi.ak.agent/node-endpoint: "unix://$D/u-node-{node}.sock"
spec: {attachRequired: false, podInfoOnMount: true}
---
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata: {name: fake}
provisioner: fake.csi.example.com
reclaimPolicy: Delete
allowVolumeExpansion: true
parameters: {type: fast, csi.storage.k8s.io/fstype: ext4}
---
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata: {name: unix-retain}
provisioner: unix.csi.example.com
reclaimPolicy: Retain
---
apiVersion: snapshot.storage.k8s.io/v1
kind: VolumeSnapshotClass
metadata:
  name: fake-snap
  annotations: {snapshot.storage.kubernetes.io/is-default-class: "true"}
driver: fake.csi.example.com
deletionPolicy: Delete
parameters: {tier: cold}
---
apiVersion: snapshot.storage.k8s.io/v1
kind: VolumeSnapshotClass
metadata: {name: fake-keep}
driver: fake.csi.example.com
deletionPolicy: Retain
EOF
has "unix.csi.example.com +false +true" kubectl get csidriver && pass "kubectl get csidriver (attachRequired false, podInfoOnMount true)" || fail "csidriver: $(kubectl get csidriver 2>&1)"
out=$(kubectl apply -f - 2>&1 <<'EOF'
apiVersion: storage.k8s.io/v1
kind: CSIDriver
metadata: {name: bad.csi.example.com, annotations: {csi.ak.agent/endpoint: "ftp://x"}}
spec: {volumeLifecycleModes: [Sometimes]}
EOF
) && fail "bad CSIDriver accepted"
grep -q "volumeLifecycleModes: Unsupported value" <<<"$out" && grep -q "csi.ak.agent/endpoint" <<<"$out" \
  && pass "CSIDriver validation (lifecycle modes, endpoint annotation)" || fail "csidriver validation: $out"
out=$(kubectl apply -f - 2>&1 <<'EOF'
apiVersion: snapshot.storage.k8s.io/v1
kind: VolumeSnapshot
metadata: {name: nosource}
spec: {source: {}}
EOF
) && fail "VolumeSnapshot without a source accepted"
grep -q "exactly one of persistentVolumeClaimName and volumeSnapshotContentName" <<<"$out" && pass "VolumeSnapshot validation" || fail "vs validation: $out"

echo "== provisioning and a pod that uses the volume"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: data}
spec:
  storageClassName: fake
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 2Gi}}
EOF
wait_for "the PVC is bound to a volume the driver created (2Gi, above the control plane's own 1Gi limit)" 15 has "^Bound 2Gi$" kubectl get pvc data -o jsonpath='{.status.phase} {.status.capacity.storage}'
PV=$(kubectl get pvc data -o jsonpath='{.spec.volumeName}')
UID_=$(kubectl get pvc data -o jsonpath='{.metadata.uid}')
[[ $PV == pvc-$UID_ ]] && has "^fake.csi.example.com vol-pvc-$UID_ ext4 Delete$" kubectl get pv $PV -o jsonpath='{.spec.csi.driver} {.spec.csi.volumeHandle} {.spec.csi.fsType} {.spec.persistentVolumeReclaimPolicy}' \
  && pass "the PV is named pvc-<uid> and has spec.csi from CreateVolume" || fail "pv: $(kubectl get pv $PV -o yaml 2>&1)"
[[ $(calls $L CreateVolume "ok and name == '$PV' and bytes == 2147483648 and params == {'type': 'fast'} and caps[0]['fsType'] == 'ext4' and caps[0]['mode'] == 1") == 1 ]] \
  && pass "CreateVolume got the name, size, parameters (without csi.storage.k8s.io/ keys) and the capability" || fail "CreateVolume: $(grep CreateVolume $L)"
has "ProvisioningSucceeded +.*Successfully provisioned volume $PV" kubectl describe pvc data && pass "ProvisioningSucceeded event on the PVC" || fail "event: $(kubectl describe pvc data 2>&1 | tail -5)"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: init}
spec:
  nodeName: sim-a
  containers:
  - name: agent
    volumeMounts: [{name: d, mountPath: /data}]
  volumes: [{name: d, persistentVolumeClaim: {claimName: data}}]
  program: '"/data/hello.txt" "written by writer" file! "/data/hello.txt" file@ emit'
EOF
wait_for "a pod writes to the volume and reads it back" 20 has "^written by writer$" kubectl logs init
VOL=vol-$PV
grep -q "written by writer" $D/state/vols/$VOL/hello.txt && pass "the pod's file lands in the driver's volume" || fail "file not in the volume: $(ls -la $D/state/vols/$VOL)"
kubectl delete pod init >/dev/null
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: writer}
spec:
  nodeName: sim-a
  containers:
  - name: agent
    ports: [{containerPort: 8091}]
    volumeMounts: [{name: d, mountPath: /data}]
  volumes: [{name: d, persistentVolumeClaim: {claimName: data}}]
  program: '"up" emit'
EOF
wait_for "a long-running pod with the same volume runs" 20 has "^Running$" kubectl get pod writer -o jsonpath='{.status.phase}'
has "^written by writer$" kubectl exec writer -- '"/data/hello.txt" file@ emit' && pass "the next pod (kubectl exec) reads the file through the volume" || fail "exec read"
has "csi-[0-9a-f]+ +fake.csi.example.com +$PV +sim-a +true" kubectl get volumeattachments && pass "a VolumeAttachment shows the volume attached to sim-a" || fail "va: $(kubectl get volumeattachments 2>&1)"
has "^fake-node-1$" kubectl get csinode sim-a -o jsonpath='{.spec.drivers[?(@.name=="fake.csi.example.com")].nodeID}' && pass "CSINode records the node plugin's node ID" || fail "csinode: $(kubectl get csinode sim-a -o yaml 2>&1)"
[[ $(calls $L ControllerPublishVolume "ok and volume == '$VOL' and node == 'fake-node-1'") -ge 1 ]] \
  && [[ $(calls $L NodeStageVolume "ok and publishContext == {'devicePath': '/dev/fake/$VOL'} and '/plugins/kubernetes.io/csi/fake.csi.example.com/' in staging") -ge 1 ]] \
  && [[ $(calls $L NodePublishVolume "ok and target.endswith('/volumes/kubernetes.io~csi/$PV/mount') and '/nodes/sim-a/pods/' in target") -ge 1 ]] \
  && order $L ControllerPublishVolume NodeStageVolume True && order $L NodeStageVolume NodePublishVolume True \
  && pass "ControllerPublish (node ID), NodeStage (publish context), NodePublish (kubelet-style target) in order" || fail "attach/mount: $(tail -6 $L)"
has "SuccessfulAttachVolume" kubectl describe pod writer && pass "SuccessfulAttachVolume event on the pod" || fail "attach event"

echo "== online expansion"
kubectl patch pvc data -p '{"spec":{"resources":{"requests":{"storage":"3Gi"}}}}' >/dev/null
wait_for "the PVC grows to 3Gi after ControllerExpandVolume" 15 has "^3Gi$" kubectl get pvc data -o jsonpath='{.status.capacity.storage}'
[[ $(calls $L ControllerExpandVolume "ok and bytes == 3221225472") == 1 ]] && wait_for "NodeExpandVolume on the node where the volume is mounted" 10 \
  bash -c "[[ \$(python3 -c \"import json;print(sum(1 for l in open('$L') if json.loads(l)['method']=='NodeExpandVolume' and json.loads(l)['ok']))\") -ge 1 ]]"
has "FileSystemResizeSuccessful" kubectl describe pvc data && has "VolumeResizeSuccessful" kubectl describe pvc data && pass "resize events on the PVC" || fail "resize events: $(kubectl describe pvc data | tail -6)"

echo "== snapshot and restore"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: snapshot.storage.k8s.io/v1
kind: VolumeSnapshot
metadata: {name: snap1}
spec:
  source: {persistentVolumeClaimName: data}
EOF
wait_for "the VolumeSnapshot becomes readyToUse" 15 has "^true$" kubectl get vs snap1 -o jsonpath='{.status.readyToUse}'
VSC=$(kubectl get vs snap1 -o jsonpath='{.status.boundVolumeSnapshotContentName}')
has "^fake-snap$" kubectl get vs snap1 -o jsonpath='{.spec.volumeSnapshotClassName}' \
  && has "^true Delete snap-snapshot-" kubectl get vsc $VSC -o jsonpath='{.status.readyToUse} {.spec.deletionPolicy} {.status.snapshotHandle}' \
  && [[ $(calls $L CreateSnapshot "ok and source == '$VOL' and params == {'tier': 'cold'}") -ge 1 ]] \
  && pass "default snapshot class, VolumeSnapshotContent and CreateSnapshot with the class parameters" || fail "snapshot: $(kubectl get vs,vsc -o yaml 2>&1 | head -60)"
has "snap1 +true +data" kubectl get vs && pass "kubectl get vs shows the printer columns" || fail "vs columns: $(kubectl get vs 2>&1)"
kubectl exec writer -- '"/data/hello.txt" "changed after the snapshot" file! "ok" emit' >/dev/null
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: restored}
spec:
  storageClassName: fake
  accessModes: [ReadWriteOnce]
  dataSource: {apiGroup: snapshot.storage.k8s.io, kind: VolumeSnapshot, name: snap1}
  resources: {requests: {storage: 3Gi}}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: cloned}
spec:
  storageClassName: fake
  accessModes: [ReadWriteOnce]
  dataSource: {kind: PersistentVolumeClaim, name: data}
  resources: {requests: {storage: 3Gi}}
---
apiVersion: v1
kind: Pod
metadata: {name: reader}
spec:
  containers:
  - name: agent
    volumeMounts: [{name: r, mountPath: /r, readOnly: true}, {name: c, mountPath: /c}]
  volumes: [{name: r, persistentVolumeClaim: {claimName: restored}}, {name: c, persistentVolumeClaim: {claimName: cloned}}]
  program: '"/r/hello.txt" file@ emit " | " emit "/c/hello.txt" file@ emit'
EOF
wait_for "the pod with the restored and cloned volumes finishes" 25 has "^Succeeded$" kubectl get pod reader -o jsonpath='{.status.phase}'
has "^written by writer \| changed after the snapshot$" kubectl logs reader \
  && pass "restore from the snapshot has the data at snapshot time; the clone has the current data" || fail "restore: $(kubectl logs reader 2>&1)"
[[ $(calls $L CreateVolume "ok and fromSnapshot.startswith('snap-')") == 1 && $(calls $L CreateVolume "ok and fromVolume == '$VOL'") == 1 ]] \
  && has "^snapshot.storage.k8s.io VolumeSnapshot snap1$" kubectl get pvc restored -o jsonpath='{.spec.dataSource.apiGroup} {.spec.dataSource.kind} {.spec.dataSource.name}' \
  && pass "CreateVolume got the snapshot and the source volume as content sources" || fail "content source: $(grep CreateVolume $L | tail -2)"
[[ $(calls $L NodePublishVolume "ok and readonly and target.endswith('$(kubectl get pvc restored -o jsonpath='{.spec.volumeName}')/mount')") -ge 1 ]] \
  && pass "a readOnly mount is published read-only" || fail "readonly: $(grep NodePublish $L | tail -2)"

echo "== detach, delete and reclaim"
kubectl delete pod writer reader >/dev/null
wait_for "deleting the pods detaches the volume (VolumeAttachment removed)" 15 has "No resources found" kubectl get volumeattachments
[[ $(calls $L NodeUnpublishVolume "ok and volume == '$VOL'") -ge 1 && $(calls $L NodeUnstageVolume "ok and volume == '$VOL'") -ge 1 && $(calls $L ControllerUnpublishVolume "ok and volume == '$VOL'") -ge 1 ]] \
  && order $L NodeUnpublishVolume NodeUnstageVolume "volume == '$VOL'" && order $L NodeUnstageVolume ControllerUnpublishVolume "volume == '$VOL'" \
  && pass "NodeUnpublish, NodeUnstage, ControllerUnpublish in order" || fail "teardown: $(tail -6 $L)"
[[ -z $(find $D/data/csi/nodes -name mount 2>/dev/null) ]] && pass "the pod volume directories are cleaned up" || fail "leftover: $(find $D/data/csi/nodes -name mount)"
kubectl delete vs snap1 >/dev/null
wait_for "deleting the VolumeSnapshot deletes its content (deletionPolicy Delete)" 15 bash -c "! kubectl get vsc $VSC >/dev/null 2>&1"
[[ $(calls $L DeleteSnapshot "ok") == 1 && -z $(ls $D/state/snaps) ]] \
  && pass "DeleteSnapshot was called" || fail "DeleteSnapshot: $(grep DeleteSnapshot $L)"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: snapshot.storage.k8s.io/v1
kind: VolumeSnapshot
metadata: {name: keep}
spec:
  volumeSnapshotClassName: fake-keep
  source: {persistentVolumeClaimName: data}
EOF
wait_for "a snapshot with the Retain class is ready" 15 has "^true$" kubectl get vs keep -o jsonpath='{.status.readyToUse}'
KVSC=$(kubectl get vs keep -o jsonpath='{.status.boundVolumeSnapshotContentName}')
kubectl delete vs keep >/dev/null; sleep 1.5
has "$KVSC" kubectl get vsc && [[ $(calls $L DeleteSnapshot "ok") == 1 ]] && pass "deletionPolicy Retain keeps the VolumeSnapshotContent and the snapshot" || fail "retain vsc"
kubectl delete pvc data restored cloned >/dev/null
wait_for "deleting the PVCs deletes their volumes (reclaimPolicy Delete)" 15 bash -c "[[ \$(kubectl get pv --no-headers 2>/dev/null | wc -l) -eq 0 ]]"
[[ $(calls $L DeleteVolume "ok") == 3 && ! -d $D/state/vols/$VOL ]] && pass "DeleteVolume was called for each volume" || fail "DeleteVolume: $(grep DeleteVolume $L)"

echo "== the second driver: CSIDriver annotation, unix sockets, one node plugin per node, no attach"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: u1}
spec:
  storageClassName: unix-retain
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Gi}}
---
apiVersion: v1
kind: Pod
metadata: {name: uwriter}
spec:
  nodeName: sim-b
  containers:
  - name: agent
    volumeMounts: [{name: d, mountPath: /data}]
  volumes: [{name: d, persistentVolumeClaim: {claimName: u1}}]
  program: '"/data/x.txt" "on sim-b" file! "/data/" files emit'
EOF
wait_for "the pod on sim-b with the unix driver's volume finishes" 20 has "^Succeeded$" kubectl get pod uwriter -o jsonpath='{.status.phase}'
has "^x.txt$" kubectl logs uwriter && has "^unix-sim-b$" kubectl get csinode sim-b -o jsonpath='{.spec.drivers[?(@.name=="unix.csi.example.com")].nodeID}' \
  && [[ $(calls $U ControllerPublishVolume) == 0 ]] && has "No resources found" kubectl get volumeattachments \
  && pass "the sim-b node plugin served the pod (node ID unix-sim-b); attachRequired false skips ControllerPublish" || fail "unix driver: $(tail -5 $U)"
[[ $(calls $U NodePublishVolume "ok and context.get('csi.storage.k8s.io/pod.name') == 'uwriter' and context.get('csi.storage.k8s.io/serviceAccount.name') == 'default'") == 1 ]] \
  && pass "podInfoOnMount passes the pod's name and service account in the volume context" || fail "pod info: $(grep NodePublish $U)"
kubectl patch pvc u1 -p '{"spec":{"resources":{"requests":{"storage":"2Gi"}}}}' >/dev/null
wait_for "expanding a volume of a driver without EXPAND_VOLUME fails with an event" 10 has "Warning +VolumeResizeFailed .*does not support volume expansion" kubectl describe pvc u1
kubectl delete pod uwriter >/dev/null; kubectl delete pvc u1 >/dev/null
wait_for "reclaimPolicy Retain leaves the PV Released" 10 has "Retain +Released +default/u1" kubectl get pv
[[ $(calls $U DeleteVolume) == 0 ]] && pass "DeleteVolume is not called for a retained volume" || fail "retain called DeleteVolume"

echo "== driver errors become events"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata: {name: full}
provisioner: fake.csi.example.com
parameters: {fail: "yes"}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: nospace}
spec:
  storageClassName: full
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Gi}}
EOF
wait_for "CreateVolume failing is a ProvisioningFailed warning with the gRPC status" 10 \
  has "Warning +ProvisioningFailed .*rpc error: code = ResourceExhausted desc = fake driver is out of space" kubectl describe pvc nospace
has "Pending" kubectl get pvc nospace && pass "the PVC stays Pending" || fail "nospace bound?"
kubectl delete pvc nospace >/dev/null
control '{"fail": {"ControllerPublishVolume": "fake attach failure"}}'
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: e1}
spec:
  storageClassName: fake
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Gi}}
---
apiVersion: v1
kind: Pod
metadata: {name: e1}
spec:
  containers:
  - name: agent
    volumeMounts: [{name: d, mountPath: /data}]
  volumes: [{name: d, persistentVolumeClaim: {claimName: e1}}]
  program: '"/data/a" "1" file! "done" emit'
EOF
wait_for "a failing ControllerPublishVolume is a FailedAttachVolume warning on the pod" 15 \
  has "Warning +FailedAttachVolume .*attachdetach-controller +AttachVolume.Attach failed for volume .*fake attach failure" kubectl describe pod e1
has "^Pending$" kubectl get pod e1 -o jsonpath='{.status.phase}' && pass "the pod waits for its volume" || fail "pod ran without its volume"
control '{"fail": {"NodePublishVolume": "fake mount failure"}}'
wait_for "a failing NodePublishVolume is a FailedMount warning" 15 has "Warning +FailedMount .*MountVolume.SetUp failed for volume .*fake mount failure" kubectl describe pod e1
control '{}'
wait_for "the pod runs once the driver recovers" 20 has "^Succeeded$" kubectl get pod e1 -o jsonpath='{.status.phase}'
kubectl delete pod e1 >/dev/null
control '{"fail": {"DeleteVolume": "fake delete failure"}}'
kubectl delete pvc e1 >/dev/null
wait_for "a failing DeleteVolume is a VolumeFailedDelete warning and the PV stays Released" 15 \
  bash -c "kubectl get events | grep -E 'Warning +VolumeFailedDelete +persistentvolume/pvc-.*fake delete failure' && kubectl get pv | grep 'default/e1' | grep -q Released"
control '{}'
wait_for "the PV goes away once DeleteVolume succeeds" 20 bash -c "! kubectl get pv | grep -q 'default/e1'"
kubectl apply -f - >/dev/null <<EOF
apiVersion: storage.k8s.io/v1
kind: CSIDriver
metadata: {name: wrong.csi.example.com, annotations: {csi.ak.agent/endpoint: "tcp://$CSI"}}
spec: {}
---
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata: {name: wrong}
provisioner: wrong.csi.example.com
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: wrong}
spec:
  storageClassName: wrong
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Gi}}
EOF
wait_for "an endpoint that reports another driver name is refused" 10 has 'ProvisioningFailed .*reports name "fake.csi.example.com", not "wrong.csi.example.com"' kubectl describe pvc wrong
kubectl delete pvc wrong >/dev/null
kill $DRIVER; wait $DRIVER 2>/dev/null || true
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: later}
spec:
  storageClassName: fake
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Gi}}
EOF
wait_for "a driver that is down is a ProvisioningFailed warning (Unavailable)" 10 has "ProvisioningFailed .*code = Unavailable desc = connection error" kubectl describe pvc later
start_driver
wait_for "provisioning is retried once the driver is back" 25 has "^Bound$" kubectl get pvc later -o jsonpath='{.status.phase}'

echo "== akd restart"
LPV=$(kubectl get pvc later -o jsonpath='{.spec.volumeName}')
kill $AKD; wait $AKD 2>/dev/null || true
start_akd
wait_for "akd restarts from its data directory" 20 has " Ready" kubectl get nodes
has "^fake.csi.example.com vol-$LPV$" kubectl get pv $LPV -o jsonpath='{.spec.csi.driver} {.spec.csi.volumeHandle}' \
  && has "^Bound$" kubectl get pvc later -o jsonpath='{.status.phase}' && has "unix.csi.example.com" kubectl get csidriver \
  && has "fake-snap" kubectl get volumesnapshotclass && has "^fast$" kubectl get sc fake -o jsonpath='{.parameters.type}' \
  && pass "PVs with spec.csi, CSIDriver objects, snapshot classes and StorageClass parameters survive a restart" || fail "restart: $(kubectl get pv,pvc 2>&1)"
kubectl apply -f - >/dev/null <<'EOF'
apiVersion: v1
kind: Pod
metadata: {name: after}
spec:
  containers:
  - name: agent
    volumeMounts: [{name: d, mountPath: /data}]
  volumes: [{name: d, persistentVolumeClaim: {claimName: later}}]
  program: '"/data/f" "after restart" file! "/data/f" file@ emit'
EOF
wait_for "a pod uses the volume after the restart" 20 has "^after restart$" kubectl logs after
echo "csi-test: all passed"
