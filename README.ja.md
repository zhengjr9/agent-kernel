<div align="center">

# agent-kernel

**起動した瞬間からクラスタのノードになる、AI ネイティブなエージェントカーネル**。

kubelet を内蔵し、AI エージェント向けのフックと入れ子仮想化を備えた小さな x86_64 カーネルと、<br/>
Kubernetes と同じ形のコントロールプレーン。すべて Rust でゼロから書いています。

[![CI](https://github.com/zhengjr9/agent-kernel/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/zhengjr9/agent-kernel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-stable-orange?logo=rust)
![Target](https://img.shields.io/badge/target-x86__64--unknown--none-6e40c9)
![kubectl](https://img.shields.io/badge/kubectl-compatible-326ce5?logo=kubernetes&logoColor=white)

[English](README.md) · [简体中文](README.zh-CN.md) · **日本語**

</div>

---

## なぜ作ったか

いまの AI エージェントは、高く積み上がったスタックの上で動いています。VM、Linux カーネル、コンテナランタイム、kubelet、ときにはサイドカー、その上にやっとエージェント。agent-kernel はこのスタックを取り払います。**カーネルそのものがノード**です。QEMU や KVM で起動し、自分でコントロールプレーンに登録し、サンドボックス化された VM でエージェントを動かします。AI エージェントはカーネルの要所にフックを掛け、あらゆるツール呼び出しを観察し、止めることもできます。コントロールプレーンは Kubernetes API を話すので、公式の `kubectl` がそのまま使えます。エージェントも、ほかのものと同じようにスケジュールできます。

## 特長

| | |
|---|---|
| 🧠 **カーネル＝ノード** | `no_std` の x86_64 カーネル、PVH ブート。kubelet の役割を内蔵し、登録、ハートビート、Pod の実行、ポートの公開、ボリュームのマウント、状態の報告を行います。割り込み駆動（APIC タイマ、IOAPIC、MSI-X）でマルチコア（SMP）、プリエンプティブな優先度スケジューラを持ち、Pod はそれぞれ自分のカーネルスレッドで動きます。ノードは既定で CPU ごとに 1 つの Pod を同時に動かします。独自のページテーブルで VM のメモリをすべて管理し、静的 ELF プログラムを隔離された ring 3 プロセスとして動かし、OCI イメージの Linux プログラム（静的または動的リンク、スレッド、シグナル、ソケットあり）を Linux システムコール層の上で動かし、ノードのディスクはジャーナルと権限のあるファイルシステムで管理します。NMI（入れ子も含む）、デバッグ例外、ダブルフォールト、マシンチェックはパラノイドな入口で受け、すべてのカーネルスタックにガードページがあります。 |
| 🪝 **AI エージェント向けフック** | カーネル内の `boot`、`task.start`、`tool.call`、`tool.result`、`model.before`、`model.after`、`task.exit`、`heartbeat`、`memory.pressure`、コントロールプレーンの `admission`、`schedule` にロジックを掛けられます。フックはツールの全引数を見て、観察、拒否、人への承認依頼ができ、名前空間に限定したり HMAC / Ed25519 の署名を必須にしたりできます。判定はすべて監査記録に残ります。 |
| 📜 **AgentScript サンドボックス** | 小さな Forth 方言。整数、浮動小数点、文字列、リストとマップ、JSON、正規表現、`try`/`catch`、名前付きの値、標準ライブラリがあります。権限はコンパイル時に検査し、燃料（fuel）とメモリの上限を強制します。ツールは `ask`、`chat`、`agent`、`kv`、`call`、`api`、`http`、`tcp`、`udp`、`ping`、`file`、`sleep` など。 |
| ♻️ **障害に強いエージェント** | 記憶はコントロールプレーンにあり、既定では Pod ごと、名前空間内で共有もでき、高可用で複製されます。`checkpoint: true` の Pod はノードを失っても別のノードで最後のツール呼び出しから再開し、済んだ呼び出しは繰り返しません。Pod ごとのツール予算と人による承認でエージェントを制御します。 |
| ☸️ **Kubernetes 形のコントロールプレーン** | `akd` は Pod、Deployment、Job、CronJob、DaemonSet、StatefulSet、Service、Ingress、Gateway API、CRD（CEL のルールと変換 Webhook 付き）、RBAC、クォータ、PDB などを提供し、スケジューラ、コントローラ、watch、server-side apply、アドミッション webhook（Mutating と Validating、HTTPS で呼び出し）と ValidatingAdmissionPolicy、APIService の裏の集約 API サーバー、API Priority and Fairness、gRPC でつなぐ外部 CSI ドライバ（プロビジョニング、attach、拡張、スナップショットと復元）、組み込みの akv で複製される高可用性（オブジェクトごとに 1 キー、etcd 流の Raft）も備えます。 |
| 🧬 **入れ子仮想化** | カーネル自身が L1 ハイパーバイザです。AMD は SVM＋ネストページング、Intel は VMX＋EPT。`runtimeClassName: l2` の Pod では、カーネルが自分を分離された L2 ゲストへ fork して実行します。複数のゲストが任意の CPU で同時に動き、`l2vcpus=N` ならゲストは複数の vCPU を持ち、エミュレートされた x2APIC を通して自分で起動します（AMD ではまず実モードのトランポリンを試します。実機ではまだ動かしておらず、だめなら準仮想化の起動レコードに戻ります）。Pod の `limits.cpu` でゲストの vCPU 数が決まり、ゲストカーネルは自分の（エミュレートされた）APIC タイマーを使い、NMI も受け取ります。 |
| 🌐 **Pod ネットワーク** | ノードごとに IPv4 の /24 と IPv6 の /64、Pod ごとにデュアルスタックのアドレスを割り当てます。ホストごとのスイッチを VXLAN オーバーレイでつなぎ、ホストをまたぐ 1 つの L2 ネットワークにします。オーバーレイはクラスタ鍵で暗号化・認証されます。カーネルノードでは各 Pod が自分のネットワーク名前空間（自分の送信元アドレス、ポート、ループバック、ソケット）を持ちます。サービス Pod は HTTP、生の TCP、行単位の TCP、UDP を受けられます。クラスタ DNS（A と AAAA）、デュアルスタックの ClusterIP、NetworkPolicy、Ingress、NodePort、アドレスプール内蔵の LoadBalancer、port-forward も組み込みです。 |
| 💬 **リアルタイムで対話できるエージェント** | プログラムの実行中から出力が流れます。`kubectl exec -it POD -- sh` で本物の端末と POSIX 風のシェル（関数、ループ、グロブ、ヒアドキュメント、`$( )`、同時に動くパイプ、ジョブ制御）が開きます。行編集、履歴、Tab 補完、ウィンドウサイズの変更、Ctrl-C に対応しています。プログラムは `stdin@` で 1 行、`key@` で 1 キーを読み、`tty!` で raw モードに切り替え、`tty@` でウィンドウサイズを読みます。`attach -i` と `logs -f` もリアルタイムです。 |
| 🌍 **マルチクラスタフェデレーション** | `akd --federation` は PropagationPolicy と OverridePolicy で普通のリソースをメンバークラスタに配ります（レプリカ分割、region 分散、フェイルオーバーと復帰）。Multi-Cluster Services API により、エージェントは相互 TLS のゲートウェイを通して別クラスタの Service を `clusterset.local` の名前で `call` できます。 |
| 🤖 **モデル側のエージェント・ハーネス** | `akd` が Anthropic Messages API と OpenAI 互換のエンドポイントに自分でつなぎます（ストリーミング、リトライ、レート制限、トークンと費用の記録、予算）。設定は名前空間ごとの ConfigMap と Secret です。`chat` は会話を保ち、`agent` ではモデルが主導します。モデルのツール呼び出し（組み込みツール、Pod が公開するワード、MCP サーバー）は Pod のノードに戻って実行され、Pod の caps、フック、NetworkPolicy がそのまま効きます。セッション、Pod ごとの実行記録、使用量、予算は複製されるコントロールプレーンの状態にあり、再起動やフェイルオーバーの後も残ります。中断されたエージェントループは副作用を繰り返さずに再開します。Prometheus の `/metrics`、評価ツールも付いています。 |
| 🔐 **必要なときにセキュリティ** | rustls による HTTPS、トークンとクライアント証明書の認証、ServiceAccount の JWT、CSR の署名、ノード用ブートストラップトークン、RBAC。 |
| 🗄️ **etcd 流のストア** | `akv` は etcd v3 の gRPC（公式の `etcdctl` と Go の clientv3 がそのまま使えます）と JSON ゲートウェイで話し、応答は etcd と同じです。下の Raft は etcd と同じ作り：パイプライン、まとめ書き、PreVote、ReadIndex、メンバー変更。同じマシンで etcd 自身のベンチマークツールで測ると etcd 3.6.4 の 1.3〜2.5 倍です。 |
| 🧪 **本物で検証** | CI で公式 `kubectl` が 364 項目を検査し、スモークテストは QEMU 上のカーネルノードで 149 項目を検査します。入れ子仮想化は実機 KVM の AMD と Intel の両方で検証済みです。 |

## アーキテクチャ

<p align="center">
  <img src="docs/assets/architecture.svg" alt="agent-kernel のアーキテクチャ：クライアント、akd コントロールプレーン、カーネルノード、シミュレーションノード、Pod ネットワーク" width="100%"/>
</p>

Pod が `kubectl apply` から動くエージェントになるまで：

```mermaid
sequenceDiagram
    autonumber
    participant U as kubectl / akctl
    participant A as akd API サーバ
    participant S as スケジューラ
    participant G as ノードゲートウェイ
    participant K as ak-kernel（内蔵エージェント）
    participant V as AgentScript VM
    participant H as AI エージェントのフック
    U->>A: Pod / Deployment を apply（YAML）
    A->>S: 未割り当ての Pod
    S->>G: ノードに割り当て（フィルタ＋スコア）
    G->>K: RUN タスク、プログラム、権限、Pod IP
    K->>H: task.start
    K->>V: コンパイル（権限検査）、燃料つきで実行
    V->>K: ツール呼び出し（kv、ask、http、tcp、api など）
    K->>H: tool.call（拒否できる）
    K->>G: 結果、出力、サービス状態
    G->>A: Pod のフェーズ、ログ、イベント
    A-->>U: watch イベント、kubectl logs
```

## 全体の考え方

1. **カーネルがノード**です。下に Linux はなく、コンテナランタイムもありません。`kernel/` はベアメタルの Rust カーネルで、ノードエージェント（`crates/ak-agent`）はそこに組み込まれる `no_std` ライブラリです。このエージェントが kubelet で、登録、ハートビート、Pod の実行、ポートの公開、ボリューム、状態の報告を、小さな行プロトコル（`crates/ak-proto`）でシリアルか TCP 越しに行います。カーネルはすべての CPU を立ち上げ、タイマとデバイスの割り込みを受け、プリエンプトします。Pod ごとにカーネルスレッドがあり、ノードは既定で CPU ごとに 1 つのタスクスロットを持ち、スケジューラは PriorityClass と QoS を CPU 優先度に変換します。
2. **ワークロードはまずプログラム**です。Pod は普通 AgentScript（`crates/ak-vm`）で、サンドボックス化されたインタプリタでコンパイル・実行されます。静的 ELF プログラムや、Linux プログラムをカーネルの Linux システムコール層で動かす OCI イメージも Pod にできます（後述の「OCI コンテナイメージ」）。ツールには Pod 仕様で与えた権限が必要で、権限のないツールを使うプログラムはコンパイルに失敗します。燃料が CPU を、`limits.memory` がメモリを制限し、VM が強制します（OOMKilled、終了コード 137）。
3. **AI エージェントがカーネルを操る**仕組みです。フックも AgentScript です。ポリシーエージェントは `ask` を禁止でき、監査エージェントはすべての `task.exit` を記録でき、オーケストレータは次の仕事を投入できます。フックはサイドカーではなく、カーネルの中、要所の経路上で動きます。
4. **Rust で書き直した Kubernetes**です。`akd`（`crates/ak-controller`）は API サーバ、スケジューラ、コントローラ、ノードゲートウェイ、クラスタ DNS、Ingress、Pod ネットワークのスイッチを 1 つのバイナリにまとめ、rustls と ring 以外は std だけを使います。ディスカバリ、OpenAPI v3、すべての組み込み型の protobuf、kube-apiserver と同じ列のサーバー側テーブル、再起動やリーダー交代の後も resourceVersion が有効な watch、server-side apply、strategic merge patch を備え、公式 `kubectl` が手を加えずに使えます。
5. **入れ子による分離**です。カーネル自身がハイパーバイザなので、`runtimeClassName: l2` の Pod は L2 ゲストで動きます。これはカーネルをコピーオンライトで fork したもので、メモリは独立しています。ツール呼び出しはハイパーコールで L1 に戻るので、フックもポリシーもそのまま効きます。
6. **本物の Pod ネットワーク**です。カーネルノードは 2 枚目の NIC で `akd` 内の L2 スイッチにつながります。ノードは /24 を持ち、Pod は自分の IP を持つので、同じノードの Pod が同じポートを使えます。カーネルノード間の通信はノード同士で直接行い、別のネットワークにいる Pod の間だけコントロールプレーンが中継します。ホストをまたぐときは、ホストごとのスイッチが VXLAN オーバーレイで 1 つの L2 ネットワークになります。共通の鍵ファイルを渡すとオーバーレイは暗号化・認証され（ChaCha20-Poly1305）、渡さないと平文です。

## クイックスタート

### 1. 必要なもの

- Rust stable。`rust-toolchain.toml` がバージョンを固定し、`x86_64-unknown-none` ターゲットも入れます。
- `qemu-system-x86_64`。`/dev/kvm` があればノードは KVM を、なければ TCG を使います。
- kubectl の節には `openssl` と `kubectl`、例の 1 つに `nc`、akv の節には `etcdctl`（[etcd のリリース](https://github.com/etcd-io/etcd/releases)に必ず入っています）が要ります。

### 2. ビルド

```bash
git clone https://github.com/zhengjr9/agent-kernel && cd agent-kernel
cargo build --release                    # akd、akctl、ak-node-sim
(cd kernel && cargo build --release)     # kernel/target/x86_64-unknown-none/release/ak-kernel
```

### 3. カーネルを一度起動する

カーネルは組み込みのセルフテスト（小さな AgentScript プログラム）を実行し、`[selftest] PASS` と表示して終了します。このとき QEMU の終了コードは 33 です。カーネルは `isa-debug-exit` デバイスで成功を知らせ、QEMU はそれを `(0x10 << 1) | 1` = 33 にして返します。セルフテストが失敗すると `[selftest] FAIL` と表示し、終了コードは 35 になります。

```bash
qemu-system-x86_64 -machine q35 -cpu max -m 256M -display none -serial stdio \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -kernel kernel/target/x86_64-unknown-none/release/ak-kernel -append "node=t selftest=1"
```

### 4. クラスタを起動する

```bash
# コントロールプレーン：API は 127.0.0.1:8080、ノードゲートウェイは 127.0.0.1:7000
./target/release/akd --dns 127.0.0.1:5353 --pod-net 127.0.0.1:47100 --node-ports 127.0.0.1 & AKD=$!

# Pod ネットワークにつながる 2 台のカーネルノード（ゲートウェイへはシリアル接続）
AK_PODNET=127.0.0.1:47100 ./scripts/run-node.sh kernel-1 &
AK_PODNET=127.0.0.1:47100 ./scripts/run-node.sh kernel-2 &

# QEMU がない？ シミュレーションノードが同じエージェントのコードをホストのプロセスで動かします
./target/release/ak-node-sim --name sim-a &

./target/release/akctl nodes
```

カーネルのログは `target/nodes/<ノード名>.log` に出ます。`scripts/run-node.sh` は `AK_NET=1`（virtio-net で TCP 接続）、`AK_DISK=disk.img`（`hostPath` やローカルボリューム用のノードディスク）、`AK_NODE_TOKEN`（ブートストラップトークン）も読みます。

### 5. 最初のエージェントを動かす

```bash
./target/release/akctl run examples/hello.ak --wait
./target/release/akctl run examples/memory.ak --caps kv --wait     # 記憶はコントロールプレーンに、この Pod 専用

# AI エージェントにカーネルを見張らせる：ask ツールを禁止し、すべての終了を監査
./target/release/akctl hook add tool.call examples/hooks/no-ask.ak --owner policy-agent
./target/release/akctl hook add task.exit examples/hooks/audit-exit.ak --owner audit-agent
./target/release/akctl events --follow
```

何も設定しないと `ask` は決定的なモックの答えを返します。本物のモデルを使うには、名前空間に `ak-model` ConfigMap を置くか（[モデルとエージェントループ](#モデルとエージェントループ)を参照）、`AK_LLM_CMD='モデルのコマンド'` を付けて `akd` を起動します。後者では質問が stdin に渡り、答えを stdout から読みます。

### 6. Kubernetes 風のワークロード

```bash
A=./target/release/akctl
$A apply -f examples/manifests/rolling.yaml        # ローリング更新つきの Deployment
$A apply -f examples/manifests/workloads.yaml      # DaemonSet + StatefulSet + CronJob
$A apply -f examples/manifests/l2-pod.yaml         # L2 の入れ子ゲストで動くエージェント
$A apply -f examples/manifests/pod-net.yaml        # サービス Pod、Service、NetworkPolicy
$A apply -f examples/manifests/pod-net-clients.yaml
$A get pods
$A get endpoints
$A logs allowed-client
```

## 公式 kubectl を使う

kubectl は HTTPS でしかトークンを送らないので、証明書とトークンファイルを付けて `akd` を起動し直します。新しい `akd` は手順 4 のものと同じポートを使うので、先に古いほうを止めます（手順 4 で pid を `$AKD` に入れてあるので、同じシェルで実行します）。ストアは空から始まる（`--data-dir` なし）ため、手順 5・6 のワークロードは消えます。ノードは自分で再接続し、登録し直します。

```bash
mkdir -p target
TOKEN=admin-$(openssl rand -hex 8)
printf '%s,alice,system:masters\n' "$TOKEN" > target/tokens.csv
scripts/gen-cert.sh target/tls 127.0.0.1 localhost

kill $AKD && wait $AKD                   # 手順 4 の akd を止める（新しい akd が同じポートを使う）

./target/release/akd --token-file target/tokens.csv \
  --https 127.0.0.1:6443 --tls-cert target/tls/server.crt --tls-key target/tls/server.key \
  --dns 127.0.0.1:5353 --pod-net 127.0.0.1:47100 --node-ports 127.0.0.1 &

export KUBECONFIG=$PWD/target/kubeconfig
kubectl config set-cluster ak --server=https://127.0.0.1:6443 --certificate-authority=$PWD/target/tls/ca.crt
kubectl config set-credentials alice --token="$TOKEN"
kubectl config set-context ak --cluster=ak --user=alice && kubectl config use-context ak

kubectl get nodes
kubectl apply -f examples/kubectl/deployment.yaml
kubectl get pods -w
kubectl explain deployment.spec.strategy
```

`--token-file` を付けたら akctl にもトークンが要ります：`export AK_TOKEN=$TOKEN`。

ネットワークを少しだけ。`tcp-*` という名前のポートは生のバイトを、`line-*` は行ごとの問答を、`protocol: UDP` はデータグラムを受けます。

```yaml
# echo.yaml
apiVersion: v1
kind: Pod
metadata: {name: echo, labels: {app: echo}}
spec:
  containers: [{name: agent, ports: [{name: tcp-echo, containerPort: 7000}]}]
  program: |
    "echo:" "REQUEST" env@ cat emit
---
apiVersion: v1
kind: Service
metadata: {name: echo}
spec:
  type: NodePort
  selector: {app: echo}
  ports: [{port: 7, targetPort: 7000, nodePort: 30007}]
```

```bash
kubectl apply -f echo.yaml
kubectl wait --for=condition=Ready pod/echo
printf 'hello' | nc -N 127.0.0.1 30007        # echo:hello
kubectl port-forward pod/echo 17000:7000 &     # 生の TCP も port-forward で通ります
```

動いている Pod ならどれでも端末を開けます。矢印キー、履歴、Tab が使え、組み込みでない行は AgentScript として Pod のノードで実行されます：

```console
$ kubectl exec -it echo -- sh
agent-kernel shell on pod default/echo (node sim-a). Type help for commands.
echo:/$ node emit
sim-a
echo:/$ tty@ emit
120x40
echo:/$ export WHO=agents; "WHO" env@ emit | grep -c agents && echo found
1
found
echo:/$ sleep 5 &
[1] 1005
echo:/$ jobs
[1]+  Running                 sleep 5 &
echo:/$ exit
There are running jobs.
echo:/$ exit
```

## akv：etcd 流のストア

`crates/ak-kv` は etcd と同じ作り方で書いた、std だけの複製キーバリューストアです。Raft は go.etcd.io/raft の構造に沿っています：パイプライン複製（AppendEntries を最大 256 本並行）、提案のまとめ書き（1 バッチ 1 回の fsync）、リーダーとフォロワーの並行ディスク書き込み、PreVote、CheckQuorum、ReadIndex 読み取り、learner 付きの 1 台ずつのメンバー変更、リーダー移譲、スナップショット。ログには操作（put、delete、txn、compact、lease）を記録し、リビジョン、履歴、コンパクション、トランザクション、リース、watch を持つ MVCC 状態機械に適用します。

クライアントは etcd v3 の gRPC か JSON ゲートウェイで話します。どちらもクライアントポートで受けます。gRPC 側は std だけで一から書いています：平文の HTTP/2（h2c。`etcdctl` が `http://` のエンドポイントで使う方式）、HPACK、フロー制御、手書きの protobuf（KV、Watch、Lease、Cluster、Maintenance の各サービス）、etcd と同じエラーコードとメッセージ。公式の `etcdctl` が動きます：put、get（プレフィックス、リビジョン、ソート、limit）、del、`txn -i`、watch（履歴、prev-kv、コンパクション済みのリビジョン）、リースと keep-alive、member add/remove/promote、endpoint status/health/hashkv、move-leader、compaction、defrag、snapshot save。新しい etcd 3.6.4 クラスタと新しい akv クラスタに同じ 52 個の etcdctl コマンドを流すと、ID と所要時間を伏せれば出力は一致し（`scripts/akv-etcdctl.py`）、同じ 46 個の JSON ゲートウェイのリクエストの応答はバイト単位で一致します（`scripts/akv-compat.py`）。どちらも CI で実行しています。

ほかにも、クライアントとピアの TLS とクライアント証明書（rustls）、etcd の認証と RBAC（`etcdctl user`、`role`、`auth`、simple token、クライアント証明書の CN をユーザー名に）、gRPC の gzip、watch のフラグメント、`member update`、追いついた learner だけの昇格（`--auto-promote-learners` も）、時間による自動コンパクション、etcd の HashKV のアルゴリズム、リースのチェックポイント、etcd の bbolt 形式で保存する `snapshot save` があります。`etcdutl snapshot restore` で akv のスナップショットから etcd のデータディレクトリを作れ、`akv --restore-snapshot` で etcd のスナップショットから復元できます。大きなスナップショットは遅れているメンバーへ専用の接続で分割して送ります。`scripts/akv-ext-test.sh` が etcd 3.6.4 と比べてこれらを確かめます。

```bash
cargo build --release -p ak-kv
CL=1=http://127.0.0.1:12380,2=http://127.0.0.1:22380,3=http://127.0.0.1:32380
for i in 1 2 3; do
  target/release/akv --name $i --data-dir /tmp/akv$i --initial-cluster $CL \
    --listen-client-urls http://127.0.0.1:${i}2379 --listen-peer-urls http://127.0.0.1:${i}2380 &
done
etcdctl --endpoints=127.0.0.1:12379,127.0.0.1:22379,127.0.0.1:32379 put foo bar
etcdctl --endpoints=127.0.0.1:32379 get foo
curl -s 127.0.0.1:22379/v3/kv/range -XPOST -d '{"key":"Zm9v"}'
```

4 vCPU の VM 1 台で測りました。どちらも 3 レプリカ、fsync あり、同時に動かすのは 1 クラスタだけです（`scripts/akv-bench.sh`）。どちらも etcd 自身の `benchmark` ツールで gRPC 経由で測っています。最後の列は akv の JSON ゲートウェイを、ずっと軽い `akv-bench` クライアントで測ったものです：

| シナリオ | akv 件/秒（gRPC） | etcd 件/秒（gRPC） | akv / etcd | akv 件/秒（JSON、akv-bench） |
|---|---:|---:|---:|---:|
| 書き込み、クライアント 1 | 1,472 | 1,052 | 1.4× | 1,923 |
| 書き込み、クライアント 100 | 20,525 | 10,069 | 2.0× | 32,727 |
| 書き込み、クライアント 1000 | 43,260 | 17,424 | 2.5× | 38,003 |
| 比較してから書くトランザクション、クライアント 100 | 18,259 | 9,594 | 1.9× | 26,872 |
| 線形化可能な読み取り、クライアント 1 | 2,755 | 1,664 | 1.7× | 3,679 |
| 線形化可能な読み取り、クライアント 100 | 28,491 | 21,712 | 1.3× | 78,772 |
| 線形化可能な読み取り、クライアント 1000 | 76,329 | 40,169 | 1.9× | 58,417 |
| ローカル読み取り、クライアント 100 | 44,179 | 30,964 | 1.4× | 145,565 |

同じクライアントで比べると etcd の 1.3〜2.5 倍で、100 倍ではありません。どのレプリカも etcd と同じく fsync とネットワーク 1 往復を待つ必要があります。クライアント 100 までは akv の gRPC が JSON ゲートウェイより遅くなります：Go の benchmark クライアント自身が 1 リクエストあたり数十マイクロ秒の CPU を使い、4 コアのマシンで 3 つのレプリカと CPU を取り合うこと、そして gRPC は akv 側でも HTTP/1.1 より手間がかかること（HTTP/2 のフレーム、HPACK、クライアントがほぼ応答ごとに送る PING への確認の書き込み）が理由です。TLS と認証はまだありません。`etcdctl snapshot save` が保存するのは akv 独自の形式で、bolt のファイルではありません。詳細は docs/DESIGN.md の 6.5 節にあります。

## AgentScript ひとめぐり

```forth
: sq dup * ;                         \ 語を定義する
10 0 do i sq . loop                  \ 0 1 4 9 ... 81
"hello from " node cat emit          \ node は現在のノード名
1.5 2 * .                            \ 浮動小数点：3.0
[ 3 1 2 ] sort >json emit            \ リストと JSON：[1,2,3]
{ "name" "ada" } "age" 36 put        \ マップは値。put は新しいマップを返す
[ 1 2 3 ] for dup * . next           \ リスト（またはマップのキーと値）を順に回る
"a,b,c" "," split "-" join emit      \ 文字列：split join find replace slice upper trim ...
"id=42" "id=(\\d+)" match 1 get     \ 正規表現のグループ："42"
10 -> n  n n * .                     \ 名前付きの値（語の中ではローカル）
try "q" ask emit catch error-msg emit end   \ 失敗したツール呼び出しは捕まえられるエラー値
"runs" kv@                           \ この Pod の記憶、コントロールプレーンに保存 （caps: kv）
"@team/plan" kv@                     \ 名前空間で共有するスコープ（spec.agent.memory）
"chat" "user" "hi" hist+  "chat" 10 hist@   \ 会話履歴
"what next?" ask emit                \ コントロールプレーンのモデルに聞く （caps: ask）
"c" "hi, I am Ada" chat drop "c" "who am I?" chat emit   \ akd が覚えている会話（caps: ask）
"tidy up the kv store" agent emit    \ モデルが主導し、Pod が提供するツールを呼ぶ（caps: ask）
"TOKEN" env@                         \ 環境変数、ConfigMap、Secret
"GET" "/api/v1/namespaces/default/pods" "" api   \ Pod の ServiceAccount としてクラスタ API を呼ぶ（caps: api）
"GET" "http://greeter/hello" "" http emit        \ クラスタ DNS で Service 名に HTTP（caps: http）
"redis:6379" "PING" tcp emit                     \ 生の TCP：送って書き込み側を閉じ、終わりまで読む（caps: tcp）
"dns-svc:53" "query" udp emit                    \ UDP データグラムを 1 つ送り、最初の返事を受け取る（caps: udp）
"/data/a.txt" "hi" file!                         \ マウントしたボリュームに書く
```

どのプログラムも小さな標準ライブラリ（`nip tuck -rot 2dup neg abs min max sum first last assert error-msg ...`）から始まります。文字列は既定で 64 KiB まで（`spec.agent.maxString` で 1 MiB まで）。フックは `event` でイベント全体を読み、`0` を残すと拒否、`"approval: 理由"` を残すと人に承認を求めます：

```yaml
spec:
  agent:
    checkpoint: true                 # ノードが変わっても最後のツール呼び出しから再開
    budgets: {ask: 3, "*": 100}      # ask は 3 回まで、ツール呼び出しは合計 100 回まで
    approval: [http]                 # http を呼ぶたびに待つ：akctl approval approve ID
    memory: {scope: team}            # この名前空間の team の Pod と記憶を共有
```

```bash
akctl approval ls                    # 承認待ちのツール呼び出し（kubectl get --raw /approvals でも可）
akctl approval approve 3 --note ok   # または deny。判定と判定した人は監査記録へ
akctl audit                          # フックの拒否、承認、予算、フックの登録
akctl memory ls                      # 記憶のスコープ。memory get / history / rm
akctl -n team-a hook add tool.call policy.ak --sign ci:SECRET   # 名前空間付きで署名したフック
```

## モデルとエージェントループ

モデルにつなぐのは `akd` で、カーネルは直接つなぎません。Pod の `ask`、`chat`、`agent` はノードのリンクを通ってコントロールプレーンに届き、鍵はコントロールプレーンに留まります。名前空間に `ak-model` ConfigMap を置き（`ak-system/ak-model` がクラスタの既定）、鍵は Secret に入れます：

```yaml
apiVersion: v1
kind: ConfigMap
metadata: {name: ak-model}
data:
  provider: anthropic                 # anthropic | openai（互換サーバーなら何でも）| cmd | mock
  model: claude-sonnet-4-5
  apiKeySecret: model-key/apiKey      # 同じ名前空間の Secret 名/キー
  maxTokens: "1024"
  stream: "true"                      # SSE。テキストは Pod のライブ出力に流れる
  retries: "3"                        # 429、5xx、タイムアウト。指数バックオフ、Retry-After に従う
  rateLimitPerMinute: "30"
  priceInputPerMTok: "3"              # 100 万トークンあたりの米ドル。費用の計算に使う
  priceOutputPerMTok: "15"
  budgetUSD: "5"                      # 名前空間ごと。podBudgetUSD / podBudgetTokens は Pod ごと
  budgets: "namespace/daily/usd=2, model/monthly/tokens=5000000, pod/rolling-24h/calls=200"   # 範囲/期間/単位=上限：total、daily、monthly、rolling-Nh/Nd、billing
  billingCycleDay: "15"               # billing の期間は毎月この日（UTC）に始まる
  tokensPerMinute: "40000"            # 名前空間ごとの 1 分あたりの推定トークン数（rateLimitPerMinute に加えて）
  contextTokens: "16000"
  contextStrategy: summarize          # 古いターンを捨てるか、要約する
  tools: kv,file,notify               # モデルが呼べる組み込みツール
```

Pod はアノテーションでモデルに使わせるものを決めます（上限は小さくできるだけで、接続先や鍵は変えられません）：

```yaml
metadata:
  annotations:
    model.ak.dev/words: "triple(n:int): multiplies n by three"   # ツールとして公開する AgentScript のワード
    model.ak.dev/mcp: "docs=http://mcp.internal:8080/mcp"    # MCP サーバー（Streamable HTTP）
spec:
  caps: [ask, kv, http]
  program: |
    : triple ( n -- 3n ) num 3 * ;
    "Store 14 under key n, triple it and report the result." agent emit
```

`agent` はツールを function 定義としてモデルに送り、モデルが答えるか、`maxSteps` に達するか、予算が尽きるまでループします。ツール呼び出しはそれぞれ Pod のノードに戻り（`TOOLCALL`）、ノードのエージェントが Pod の caps をもう一度確かめ、プログラム自身の呼び出しと同じ経路で実行するので、`tool.call` フック、NetworkPolicy、ボリュームのマウントがそのまま効きます。MCP サーバーのツールはノードで許可を取ってから `akd` が呼び出します。モデルが 1 ターンで複数の呼び出しを頼むと、互いに独立なものは同時に実行し（ノードでは呼び出しごとに 1 スレッド）、同じキー・パス・URL に触れるものはモデルの順番を守ります。結果はいつもモデルの順番で返します。AgentScript に加わった `par` も同じようにクォーテーションの列を並行に実行し、呼び出しごとに予算、フック、人による承認、冪等キーが効きます。各ステップは Pod の実行記録に残ります：

```bash
akctl transcript agent-loop          # モデル呼び出し、ツール呼び出し、トークン、費用、所要時間。実行ごとにトレース ID
akctl usage                          # 名前空間、Pod、モデルごとの呼び出し回数、トークン、費用：累計、今日、今月
akctl budgets                        # 予算ごとの使用量、残り、リセット時刻、EXHAUSTED
akctl sessions                       # chat の会話。session <pod> [会話] で 1 つ表示、session rm で削除
akctl agentruns                      # 実行中の ask / chat / agent リクエストと、ループが何ステップ目か
curl -s 127.0.0.1:8080/metrics       # Prometheus：リクエスト、エラー、リトライ、トークン、費用、所要時間、ツール呼び出し
akctl eval examples/evals/agent.eval # エージェントのタスクを並べて採点（モックでも動く）
```

会話、実行記録（`transcriptMaxSteps` / `transcriptRetentionSeconds` の上限つき）、使用量の台帳、予算、レート制限のウィンドウはコントロールプレーンの状態の一部です。`--data-dir` で保存され、HA では複製されるので、使い切った予算は再起動やフェイルオーバーの後も使い切ったままです。`akd` の再起動やフェイルオーバーのときに動いていたエージェントループは、ノードがリクエストを送り直すと最後に終わったステップから続きます。副作用のあるツール呼び出しは送る前にコミットされ、二度実行されることはありません。結果が失われた呼び出しはループを `outcome unknown` のエラーで終わらせ、プログラムは `try` で受け止められます。トークン数はモデルの系統（cl100k、o200k、Claude、Llama、Qwen、Gemma、DeepSeek など）ごとに推定し、コンテキストウィンドウはモデルごとの表から決まります。MCP サーバーは古い HTTP+SSE のトランスポートや、`ak-system` に登録された stdio のコマンドでもよく、サーバーからの通知、リソース、プロンプト、sampling の要求も扱います。`tools: model, terminal, agents` ならモデルがモデルに別に尋ね、入れ子のエージェントを動かし、端末を使い、ほかのエージェントに届きます。`akctl eval` ではモデルに採点させ（LLM-as-judge）、何回か実行して統計を取れます。Pod は `agent.ak.dev/skills` でできることを名乗り、`agents` で互いを見つけ、名前空間ごとのメッセージバス（`pub`、`sub`、`recv`、`request`、`reply`、ワークキュー）で話し、`handoff` で仕事を渡し、`delegate` で親の予算から切り出した予算を持つ子エージェントを起こします。モデルの各ステップは判断として記録され、`akctl replay` は同じ履歴でモデルにもう一度尋ねて、別のモデルやプロンプトならどのステップで違う判断をするかを示します。人の承認は複数の段と承認者を持てて、署名付きの Webhook 通知と `kubectl get approvals` のリソースがあり、`ak-tools` の ConfigMap で Pod をまたぐ時間枠つきのツール割り当てを設定できます。制限：予算をプロバイダーの請求と突き合わせることはしません。モデル呼び出しと副作用のあるツール呼び出しのたびに書き込みかコミットを待ちます。トークン数は推定です。ノード上のツール呼び出しは 1 つずつ実行します。再生は記録されたツールの結果を使います。
```bash
akctl agents --skill summarize                 # そのスキル（agent.ak.dev/skills）を名乗る動いているエージェント
akctl bus publish news "hello"                 # 名前空間のメッセージバス。akctl bus [トピック] で読む
akctl replay agent-loop --config other-model   # 記録された判断を別のモデル設定で再生（ツールは実行しない）
akctl toolquotas                               # Pod をまたぐ時間枠つきのツール割り当て（ak-tools ConfigMap）
kubectl get approvals                          # 多段の人の承認。kubectl patch approval approval-5 で決める
```全体の一覧は docs/DESIGN.md の「模型与 Agent harness」にあります。`examples/manifests/model-config.yaml` と `examples/manifests/agent-loop.yaml` はそのまま apply できます。

## ホストをまたぐ Pod

ホストをまたぐには、各ホストでスイッチを動かし（コントロールプレーンのあるホストは `akd --pod-net`、ほかは `ak-podnet`）、ほかのホストをピアとして並べます。全ホストに同じ鍵ファイルを渡すとホスト間の通信は暗号化・認証されます。`--pod-net-key` / `--key` がないとオーバーレイは平文の VXLAN で、ピアのアドレスで絞るだけです：

```bash
head -c 32 /dev/urandom | base64 > podnet.key     # 同じファイルを全ホストにコピー
# ホスト A（10.0.0.1、コントロールプレーン）
./target/release/akd --pod-net 127.0.0.1:47100 --pod-net-overlay 0.0.0.0:4789 --pod-net-peer 10.0.0.2:4789 --pod-net-key podnet.key &
# ホスト B（10.0.0.2）
./target/release/ak-podnet --listen 127.0.0.1:47100 --overlay 0.0.0.0:4789 --peer 10.0.0.1:4789 --key podnet.key &
```

鍵ファイルは 2 秒ごとに読み直されます。1 行に 1 つずつ 2 つの鍵を書けます。送信は 1 つ目、受信は両方なので、再起動なしに 3 段階で鍵を入れ替えられます（docs/DESIGN.md の「覆盖网络的加密和认证」を参照）。鍵はクラスタ全体で共有です。ホストごとの身元も前方秘匿性もありません。`scripts/podnet-crypto-test.sh` と `scripts/smoke.sh` がこの構成を 1 台のマシンで検証します。

## Pod のネットワーク名前空間、IPv6、LoadBalancer

カーネルノードでは、各 Pod が動いている間、自分のネットワーク名前空間を持ちます。自分のインターフェース（MAC、IPv4 と IPv6 のアドレス、近隣テーブル）、ポート空間、ソケットテーブルがあり、ブリッジでノードの Pod NIC につながります。Pod が Pod ネットワーク上で張る接続の送信元は Pod 自身のアドレスなので、相手の `REQUEST_PEER` も NetworkPolicy の `ipBlock` もノードではなくその Pod を見ます。同じノードの 2 つの Pod がどちらも 8080 で待ち受けられ、`127.0.0.1` / `::1` は Pod 自身にしか届きません。Pod ネットワークの外への通信は今まで通りノードのアドレスで出ていきます。シミュレートノードは簡略化したモデルで、送信時に Pod のアドレスを bind しますが、ポートとループバックはホストと共有です。

Pod ネットワークはデュアルスタックです。ノード *k* には `fd00:10:244:k::/64` もあり、Pod `10.244.k.h` には `fd00:10:244:k::h` もあります。Service は `ipFamilyPolicy`、`ipFamilies`、`clusterIPs` を受け付け（IPv6 の ClusterIP は `fd00:10:96::/112` から）、クラスタ DNS は AAAA と `ip6.arpa` に答え、EndpointSlice はアドレスファミリーごとに 1 つです。`http`、`tcp`、`udp` と `ping` ツール（caps `ping`）はオーバーレイ越しに IPv6 で動きます。

`type: LoadBalancer` は akd に組み込まれた MetalLB 風のコントローラーが扱います。`--lb-pool` と ConfigMap `kube-system/akd-loadbalancer` からアドレスを割り当て、`loadBalancerIP` と `loadBalancerClass` に従い、`status.loadBalancer.ingress` を書きます。プールが空なら Service は `<pending>` のままで、Service を消すとアドレスは解放されます。akd は割り当てた各アドレスで待ち受け、TCP と UDP をエンドポイントに転送します。`externalTrafficPolicy: Local` では Pod からクライアントのアドレスが見え、akd のホストからつながっているノードのエンドポイントだけを使います。`Cluster`（既定）ではクライアントのアドレスは見えません。

```bash
./target/release/akd --lb-pool 127.13.0.10-127.13.0.20 &   # 127/8 はループバック上なので root は不要
cat <<'YAML' | akctl apply -f -
apiVersion: v1
kind: Service
metadata: {name: web}
spec:
  type: LoadBalancer
  ipFamilyPolicy: PreferDualStack
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080}]
YAML
akctl get svc web                    # EXTERNAL-IP は 127.13.0.10、clusterIPs には IPv4 と IPv6 のアドレス
curl http://127.13.0.10/
```

akd はホストのネットワーク設定を変えません。実際の運用では、プールのアドレスを akd のホストのインターフェースに追加するか、`ip_nonlocal_bind` を有効にしてそのホストへルーティングします。ARP や BGP による広告はありません。`scripts/netns-test.sh` が 2 つの QEMU カーネルノードでこれをすべて確かめます。制限は docs/DESIGN.md の「每个 Pod 一个网络命名空间」「IPv6（双栈）」「LoadBalancer」を見てください。

## マルチクラスタフェデレーション

`akd --federation NAME` で akd はフェデレーションのコントロールプレーンになります。Karmada と Kubernetes の Multi-Cluster Services API（KEP-1645）にならったものです。akd の API、RBAC、watch、永続化はそのままで、ノードもワークロードコントローラも動かしません。普通のリソースを `PropagationPolicy` と一緒にここへ送ると、フェデレーションがメンバークラスタでそれを作成・更新・削除し、状態を集約し、障害が起きたクラスタからレプリカを移します。

```bash
# 普通の akd クラスタ 3 つ（それぞれフェデレーションゲートウェイ付き）とフェデレーションのコントロールプレーン
for i in 1 2 3; do
  ./target/release/akd --api 127.0.0.1:19${i}80 --nodes 127.0.0.1:19${i}70 --dns 127.0.0.1:19${i}53 \
    --fed-gateway 127.0.0.1:19${i}43 --pod-index-base ${i}0 --data-dir /tmp/member$i &
  ./target/release/ak-node-sim --name m$i-a --server 127.0.0.1:19${i}70 &
done
./target/release/akd --federation fed --api 127.0.0.1:19080 --data-dir /tmp/fed &
sleep 1
export AK_SERVER=127.0.0.1:19080
./target/release/akctl fed join m1 --cluster-server http://127.0.0.1:19180 --gateway 127.0.0.1:19143 --labels region=ap
./target/release/akctl fed join m2 --cluster-server http://127.0.0.1:19280 --gateway 127.0.0.1:19243 --labels region=ap
./target/release/akctl fed join m3 --cluster-server http://127.0.0.1:19380 --gateway 127.0.0.1:19343 --labels region=eu
./target/release/akctl fed clusters
```

```yaml
# web-fed.yaml：8 レプリカを 4/2/2 に分け、eu クラスタでは挨拶を変え、障害が 30 秒続いたら移す
apiVersion: apps/v1
kind: Deployment
metadata: {name: web}
spec:
  replicas: 8
  template:
    metadata: {labels: {app: web}}
    spec:
      env: [{name: GREETING, value: hello}]
      containers: [{name: agent, ports: [{containerPort: 8080}]}]
      program: '"GREETING" env@ emit " from " emit node emit'
---
apiVersion: fed.ak.agent/v1alpha1
kind: PropagationPolicy
metadata: {name: web}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, name: web}]
  placement:
    replicaScheduling:
      replicaSchedulingType: Divided
      weightPreference:
        staticWeightList:
        - {targetCluster: {clusterNames: [m1]}, weight: 2}
        - {targetCluster: {clusterNames: [m2, m3]}, weight: 1}
  failover: {tolerationSeconds: 30, purgeMode: Graciously, recovery: Return}
---
apiVersion: fed.ak.agent/v1alpha1
kind: OverridePolicy
metadata: {name: web-eu}
spec:
  resourceSelectors: [{apiVersion: apps/v1, kind: Deployment, name: web}]
  overrideRules:
  - targetCluster: {labelSelector: {matchLabels: {region: eu}}}
    overriders:
      envOverrider: [{operator: replace, value: [{name: GREETING, value: hallo}]}]
```

```bash
./target/release/akctl apply -f web-fed.yaml && sleep 3
./target/release/akctl fed bindings          # web-deployment  m1:4,m2:2,m3:2  8/8
./target/release/akctl get deployments       # フェデレーション側の Deployment は全体の READY 数を表示
```

あるメンバーからエクスポートした Service には、ほかのメンバーから `clusterset.local` の名前でアクセスできます。Pod ネットワークはクラスタごとのままです。呼び出し側の akd がリクエストを相互 TLS でエクスポート側クラスタのフェデレーションゲートウェイへ送ります。ゲートウェイの証明書は、各メンバーが参加したときにフェデレーション CA が発行します。

```bash
printf 'apiVersion: multicluster.x-k8s.io/v1alpha1\nkind: ServiceExport\nmetadata: {name: greeter}\n' \
  | ./target/release/akctl --server 127.0.0.1:19180 apply -f -     # m1 から greeter をエクスポート
# m3 では "greeter.default.svc.clusterset.local" "hi" call emit が ServiceImport の IP に解決され m1 で実行される
```

対応しているもの：健全性と容量つきのクラスタ登録、組み込みリソース・カスタムリソース・RBAC・NetworkPolicy・AI エージェント Hook の配布、名前・ラベル・region/zone 分散による配置、レプリカの複製または分割（静的な重み、空き容量、集約）、クラスタごとのオーバーライド（プログラム、イメージ、env、ラベル、JSON Pointer）、状態の集約、競合の扱い、グレースフルな退避つきのフェイルオーバー（回復後に戻すか戻さないか選べる）、ServiceExport/ServiceImport とクラスタ DNS、クラスタをまたぐ `call` と `http`、他クラスタからの呼び出し元に対する NetworkPolicy のチェック、きれいな離脱。その後に加わったもの：フェデレーションのコントロールプレーンの高可用（コントローラはリーダーだけで動く）、すべてのフィールドのドリフト修正、Job と CronJob の parallelism と completions による分割、ClusterOverridePolicy と ClusterResourceBinding、セレクタの具体性によるポリシーの選択、`propagateDeps`、重み・トポロジー・遅延による宛先クラスタの選択、クラスタを指定する名前、クラスタごとに 1 つのアドレスを持つヘッドレスのインポート、`<pod>.<cluster>.<svc>.<ns>.svc.clusterset.local` の名前と SRV レコード、クラスタをまたぐ呼び出しへの呼び出し元の egress NetworkPolicy、各メンバーで生成されフェデレーションは CSR に署名するだけのゲートウェイ鍵、有効期間の 2/3 での更新と失効（`akctl fed revoke`、離脱時）、クラスタをまたぐ一問一答の TCP と UDP、プル型のメンバー（メンバーが内側からトンネルでフェデレーションに接続するので、フェデレーションはそのアドレスもトークンも要らない）。信頼の単位はクラスタです。メンバーのゲートウェイが自分の Pod の身元を保証します。クラスタをまたぐ Pod 同士の直接のネットワークはなく、通信はゲートウェイを通ります。API、データパス、フェイルオーバーの規則、足りないものの一覧は docs/DESIGN.md の 6.6 節にあります。`scripts/multicluster-test.sh` は 1 台のマシンでフェデレーションとメンバークラスタ 3 つを動かします。
## カーネル：メモリ、ユーザープログラム、ディスク、デバイス

カーネルは VM のメモリをすべて自分で管理します。PVH のメモリマップに基づくフレームアロケータ、独自の 4 段ページテーブル（カーネルの各セクションは W^X、すべてのスタックの下にガードページ、0 番ページは未マップ）、フレームから伸びるヒープです。アドレスの配置はメモリ量に左右されません。物理メモリは 1 GiB ページで 4 段ページテーブルの上限 128 TiB まで直接マップし、カーネルスタックは上位半分の専用領域にあるので、どんなメモリ量でもガードページが付きます（`scripts/bigmem-test.sh` は QEMU がメモリをオンデマンドで割り当てる 600 GiB と 2 TiB のゲストを起動します）。静的 ELF プログラムを独立したアドレス空間の ring 3 プロセスとして動かします。アドレス空間の下半分はすべてユーザープログラムのもので（64 KiB から。0x400000 にリンクされたプログラムも読み込めます）、カーネルには上位半分の別名からアクセスし、Linux の KPTI と同じくカーネルへの出入りのたびに CR3 を切り替えます（KASLR は起動のたびにこのエイリアスとカーネルスタック領域を上位半分のランダムな位置に置きます。`nokaslr` で無効）。ノードのディスクはジャーナル付きでディレクトリと権限を持つファイルシステムで管理し、起動時に virtio-rng、virtio-vsock、ACPI を見つけます。カーネルの出入口は Linux と同じやり方で固めています。NMI、マシンチェック、デバッグトラップ、ダブルフォルトはそれぞれの IST スタックで動き、`MSR_GS_BASE` を読んで `swapgs` するかどうかを決めます（SYSCALL とその `swapgs` の間や、`swapgs` と `iretq` の間に来ても正しい CPU ごとのデータが見えます）。ネストした NMI は外側の NMI のやり直しにまとめ、ユーザーモードへ戻る `iretq` が失敗したらユーザーモードの例外として扱い、カーネルスタックのオーバーフローはトリプルフォルトではなくクラッシュ記録付きのダブルフォルトになります。

Pod は AgentScript の代わりに ELF プログラムを動かせます：

```yaml
apiVersion: v1
kind: Pod
metadata: {name: hello-elf}
spec:
  binary: /bin/hello                # Pod のボリューム内のパス
  args: ["exit=7"]
  securityContext: {runAsUser: 1000}
  volumes: [{name: bin, hostPath: {path: /opt/bin}}]
  volumeMounts: [{name: bin, mountPath: /bin, readOnly: true}]
```

- プログラムは `kernel/user` の `no_std` ランタイムでビルドします（`cd kernel/user && cargo build --release`、静的 PIE になります）。ノードの起動前に `./target/release/akfs put node.img /opt/bin/hello kernel/user/target/x86_64-unknown-none/release/hello --mode 755` でノードのディスクイメージに置くか、base64 にして ConfigMap に入れます。
- プログラムの出力が Pod のログに、終了コードがコンテナの `exitCode` になります。カーネルのメモリに触れる、ヌルポインタを参照する、特権命令を実行するプロセスは強制終了され（終了コード 139）、ノードはそのまま動き続けます。CPU 時間（fuel：1 = 10 マイクロ秒）と `limits.memory` は強制され、カーネルスレッドと同じ 100 Hz の APIC タイマ割り込みでプリエンプトされるので、無限ループも止まります。
- システムコール：write（ログ）、read（`attach -i` からの標準入力）、sleep、yield、メモリの拡張、時刻、乱数、hostPath と local ボリューム上のファイル操作（`runAsUser` で権限を確認）、そして `tool`。`tool` はエージェントのツールを呼び出し、権限の確認は AgentScript と同じです。
- 1 つの Pod に複数のプロセスとスレッドを置けます：コピーオンライトの `fork`、`exec`、`wait`、スレッドごとの `PT_TLS` ブロックと FS ベース、`futex_wait` / `futex_wake`、シグナル（ハンドラ、マスク、`kill`、Linux と同じ既定動作。SIGSEGV のハンドラは障害アドレスを受け取ります）、パイプ、オフセット付きのファイルディスクリプタ（`open`、`lseek`、`dup2`、`fstat`、`fsync`、`O_APPEND`、`O_CLOEXEC`）。`clock_gettime` は vDSO で計算し、スレッドは nice 値で Pod の CPU 時間を分け合います。Pod の最初のプロセスは PID 1 の役割で、孤児はこのプロセスに引き取られ、これが終わると Pod も終わります。
- ノードのディスクは akfs v2 です。ディレクトリ、所有者・グループ・権限ビット、ハードリンク、シンボリックリンク、アトミックな名前変更、ソケットファイル、メタデータのジャーナル、データのコピーオンライト、先読み付きのライトバックのページキャッシュ（fsync、sync、アンマウント、電源断のときと 5 秒たったら書き戻し、ファイルごとにジャーナル付きの 1 トランザクション）、relatime のアクセス時刻があるので、書き込みの途中で QEMU を止めてもディスクは整合していて、fsync したものは残ります。Linux のプログラムは POSIX レコードロック、OFD ロック、`flock` を使え、同じ hostPath を使う Pod どうしで見えます。古い akfs v1 のディスクは最初のマウントで自動的に移行されます。ホストでは `akfs mkfs|put|get|ls|fsck|crash` でイメージを操作できます。
- 起動時に見つかったデバイスはノードのラベル（`ak.agent/dev.virtio-rng`、`ak.agent/dev.acpi` など）になり、`ak.agent/feat.usermode` も付きます。`akctl node poweroff ノード`（または `reboot`）は ACPI で VM を落とします。`run-node.sh` で `AK_LINK=vsock` にするとコントロールプレーンへのリンクが virtio-vsock になり（ホストで `scripts/vsock-bridge.py` を動かします）、`AK_MEM` で VM のメモリを指定できます。
- カーネルの panic や例外ではレジスタとバックトレース（関数名つき：`run-node.sh` がカーネルのシンボル表を initrd として渡します）を表示し、クラッシュ記録をノードのディスクに書き、次の起動時にノードのイベントとして報告します（`akctl node crash ノード` で確認できます）。

制限：1 つの Pod のプロセスとスレッドはすべてその Pod の 1 本のカーネルスレッドの上で交代で動く（M:1）ので、2 つの CPU で同時に動くことはありません。ジョブ制御、`mmap`、`poll`、ソケットはなく、システムコール番号はカーネル独自のものです（Linux 互換ではありません。OCI イメージのコンテナは次の節のとおり Linux のシステムコール番号を使います）。Pod のスレッドはノードエージェントの大きなロックの外で動き、ほかのスレッドと同じようにプリエンプトされます。KASLR が動かすのは上位半分のエイリアスとカーネルスタックだけで、カーネルイメージ自体は再配置しません。`/dev/vhost-vsock` のないマシンでは vsock リンクは動かしていません。マシンチェックは CPU ごとに処理します（CPU 間のランデブーも不良ページの隔離もありません）。x2APIC の経路と Intel で ring 0 の `iretq` が失敗するケースは CI の KVM ランナーでしか確かめられません（QEMU TCG にはどちらもありません）。詳しくは docs/DESIGN.md の「内存管理」「用户态进程和系统调用」「进出内核的边界」「设备」「文件系统」「崩溃处理」を参照してください。

## OCI コンテナイメージ

Pod に普通の `containers: [{image, command, args, env, workingDir}]` を書くと（`program` も `binary` も書かない場合）、カーネルノードがそのイメージのプログラムを動かします：

```yaml
apiVersion: v1
kind: Pod
metadata: {name: hello-image}
spec:
  restartPolicy: Never
  imagePullSecrets: [{name: regcred}]       # kubectl create secret docker-registry regcred …
  containers:
  - name: app
    image: 127.0.0.1:5000/tools/hello:1.0
    args: ["from-a-pod"]
    env: [{name: GREETING, value: hi}]
```

- イメージは `akd` が pull します（HTTPS で外に出られるのは akd で、カーネルには TLS がありません）。Docker Registry v2 / OCI distribution で、イメージインデックスや manifest list から linux/amd64 を選び、マニフェスト、設定、レイヤー（gzip か非圧縮の tar）を取ります。Bearer トークンと Basic 認証には `imagePullSecrets`（`kubernetes.io/dockerconfigjson`）の資格情報を使います。blob はどれも sha256 を検証し、ダイジェストごとに `--image-cache`（既定は `--data-dir`/images）にキャッシュします。レイヤーは whiteout と opaque ディレクトリを処理しながら重ね、1 つのルートファイルシステムのアーカイブにします。`localhost`、`127.*` と `--insecure-registry` のレジストリは平文の HTTP です。
- `imagePullPolicy`（Always、IfNotPresent、Never）の既定値は Kubernetes と同じです。pull に失敗すると `ErrImagePull`、続いて `ImagePullBackOff`（5 秒から倍々で最大 2 分）になり、`Pulling`、`Pulled`、`Failed`、`BackOff` のイベントが出ます。`containerStatuses[].imageID` は解決した `名前@sha256:…` です。
- ノードはコントロールプレーンとのリンクでアーカイブを分割して取り、sha256 を検証してメモリにキャッシュし（96 MiB）、Pod ごとにメモリ上のルートファイルシステムへ展開します。Pod のボリュームはその上にマウントされます：hostPath と local はノードのディスク、ConfigMap、Secret、PVC、emptyDir はコントロールプレーン経由です。
- プログラムは約 170 個の呼び出しからなる Linux x86_64 のシステムコール層の上で動きます。静的リンクも動的リンクも、PIE も従来の 0x400000 にリンクされたものも読み込めます。`PT_INTERP` があればイメージ自身の `ld.so` を読み込み、`libc.so.6` などのライブラリは ld.so が `mmap`（`MAP_PRIVATE`、`MAP_FIXED`）と `mprotect` で自分で読み込みます。ファイルとディレクトリ、パイプ、`poll`/`select`/`epoll`、`/proc`（`self/exe`、`self/maps`、`cpuinfo`、`meminfo` など）、`/dev/null`、`/dev/zero`、`/dev/urandom`、kubelet と同じく管理する `/etc/hostname` と `/etc/hosts` があります。Entrypoint、Cmd、Env、WorkingDir は Kubernetes と同じ規則で Pod の指定に上書きされます。標準出力と標準エラーは Pod のログ（動いている間も見えます）、終了コードは `exitCode` になり、`restartPolicy`（既定は Always、OnFailure、Never）に従って CrashLoopBackOff でコンテナを再起動し、`restartCount` と `lastState` を報告します。
- スレッドとプロセスはノードの複数の CPU で並列に動きます。Linux のスレッドはそれぞれカーネルスレッドです。`CLONE_THREAD`/`CLONE_VM`/`CLONE_SETTLS`/`CLONE_CHILD_CLEARTID` 付きの `clone` で pthread と Rust の `std::thread` が動き（スレッドごとに FS ベースと浮動小数点の状態を持ちます）、`futex` の待機と起床はタイムアウト付き、`fork`、`vfork`、`execve`、`wait4` とパイプラインの各段は同時に動きます。`exit` は 1 つのスレッドを、`exit_group` はプロセス全体を終了します。
- シグナルは Linux と同じです。`sa_restorer` 付きの `rt_sigaction` と Linux のシグナルフレーム、`rt_sigreturn`、マスク、`kill`/`tgkill`、`sigaltstack`、`SA_RESTART`、SIGCHLD、SIGPIPE、タイマー、CPU 例外は SIGSEGV/SIGILL/SIGFPE になります。シグナルで終了したプロセスの終了コードは 128+n です。Pod を削除すると 1 番のプロセスに SIGTERM を送り、`terminationGracePeriodSeconds`（既定 30 秒）を過ぎたら SIGKILL します。1 番のプロセスはコンテナの init と同じく、ハンドラのないシグナルを受けても何も起きません。
- ソケット：Pod 自身のネットワーク名前空間の AF_INET、AF_INET6 の TCP と UDP で、`bind`、`listen`、`accept4`、ノンブロッキングの `connect`、`send`/`recv`、`sendmsg`/`recvmsg`、`sendmmsg`、ソケットオプションがあります。`127.0.0.1`、`::1`、Pod 自身のアドレスには Pod の中からつながります（`127.0.0.1` に bind した待ち受けにはその Pod からしか届きません）。ClusterIP への接続はコントロールプレーンにエンドポイントを問い合わせ、NetworkPolicy で確認します。`containerPort` を持つイメージの Pod は自分で待ち受けます。Service のエンドポイントになり、Pod ネットワーク上の Pod からは直接、Pod ネットワークにいない AgentScript の Pod、`services/proxy`、`kubectl port-forward` からはコントロールプレーン経由で届きます。
- 名前解決：ランタイムが kubelet と同じように `/etc/resolv.conf` を書きます（`dnsPolicy` は ClusterFirst、Default、None で、`dnsConfig` をマージします。ノードローカルのネームサーバー `169.254.20.10`、`<ns>.svc.cluster.local svc.cluster.local cluster.local`、`ndots:5`）。`/etc/hosts` には `hostAliases` を加え、イメージに `nsswitch.conf` がなければ用意します。`169.254.20.10:53` への UDP と TCP の問い合わせはソケット層で受け取り、コントロールプレーンとのリンク経由でクラスタ DNS が答えます（A、AAAA、SRV、PTR、ヘッドレス Service、ExternalName、上流への転送）。そのため glibc の `getaddrinfo`、`getent`、Rust の `TcpStream::connect("web:80")` が Service を名前で見つけます。
- AF_UNIX のストリーム、データグラム、seqpacket のソケット（コンテナのファイルシステム上のパスまたは抽象名前空間）、`socketpair`、`SCM_RIGHTS` によるディスクリプタの受け渡し、`SCM_CREDENTIALS`、`SO_PEERCRED`、`shutdown` が Pod のスレッドとプロセスの間、Pod の複数のコンテナの間で使えます。`eventfd`、`timerfd`、`signalfd` もあり、いずれも `poll` と `epoll` で使えます。
- 複数コンテナの Pod：`initContainers` は順番に動き、サイドカー（`restartPolicy: Always` の init コンテナ）はメインのコンテナがすべて終わるまで動き続けてから SIGTERM を受け取り、`containers[]` のコンテナは一緒に動きます。コンテナごとに自分のイメージ、ルートファイルシステム、pid 名前空間、環境変数、マウント、メモリ上限があり、コンテナどうしは Pod のネットワーク名前空間（`127.0.0.1` でサイドカーに届きます）、ボリューム（1 つの emptyDir を別々のパスにマウントできます）、AF_UNIX の名前を共有します。ノードは `restartPolicy` に従い kubelet と同じバックオフでコンテナを再起動し、`akd` は `initContainerStatuses`、`restartCount` と `lastState` を含む `containerStatuses` を返し、コンテナごとの `kubectl logs -c`、`--previous`、`-f` に応えます。サイドカーを含むどのコンテナにも自分の readiness・liveness・startup プローブと `postStart` / `preStop` フックがあり、コンテナの readiness がその `ready` と Pod の `Ready` を決め、liveness が失敗するとノードはそのコンテナだけを再起動し、Pod の削除時は動いている各コンテナの `preStop` が終わってからノードが SIGTERM を送ります。
- `kubectl run --image`、`kubectl create deployment|job|cronjob --image` が使えます。カーネルノードには `ak.agent/feat.oci` ラベルが付き、スケジューラはイメージの Pod をそこにだけ置きます（シミュレートノードにはありません）。

`fork` はコピーオンライトで、`MAP_SHARED` のマッピングはプロセス間で共有され、`clock_gettime` などは vDSO の中で計算され、SIGSTOP / SIGTSTP / SIGCONT でプロセスが止まって再開し、`inotify` は Pod 自身のファイルの変更を報告し、スレッドは `requests.cpu` で CPU 時間を分け合い `limits.cpu` で上限が付き、コンテナはノードのアップリンクでの送信元アドレス変換でクラスタ外の IPv4 アドレスにつながり（アップリンクのないノードでは TCP を `akd` が中継します）、NetworkPolicy の送信ルールも効き、プロセス間で共有するミューテックス、条件変数、セマフォが共有マッピング上で使え、ファイルの末尾を越えたマッピングは SIGBUS になり、FSGSBASE のある CPU ではプログラムが `rdfsbase` / `wrgsbase` を使えます。制限：スワップはスワップディスクのあるノードの Burstable の Pod だけ（LimitedSwap）で、書き込みは同期、zswap はありません。アップリンクのないノードからクラスタ外へ出られるのは TCP だけで、送受信のたびにコントロールリンクを 1 往復します。複数コンテナの Pod は最初のコンテナの requests でスケジュールされ、削除するとコンテナが同時に SIGTERM を受け取ります。DNS の問い合わせは Pod ネットワーク上のネームサーバーに送られるのではなくソケット層でコントロールプレーンに渡され、`dnsPolicy: Default` はクラスタ DNS の上流を意味します。AF_UNIX のソケットファイルはコンテナ自身のファイルシステムとノードのディスク上のボリュームに作れ、コントロールプレーン側のボリュームには作れません。musl、busybox の `nslookup`、Go のリゾルバは試していません。自分で待ち受けるコンテナへ転送するリクエストは 1 接続 1 リクエストで、本文はテキストです。Go のプログラムは試していません。イメージはコントロールプレーンとのリンクでノードへ送られ（TCG ではシリアルリンクで約 100 KB/s なので、大きなイメージには virtio-net のリンクを使います）、丸ごとメモリに置かれ、最大 512 MiB です。コンテナの環境変数 `AK_STRACE=1` でそのシステムコールをノードのログに記録します。詳しくは docs/DESIGN.md の「OCI 容器镜像」を参照してください。

## リポジトリ構成

```
kernel/                    ベアメタルカーネル（no_std）：ブート、メモリとページング、プロセスとシステムコール、VFS、ドライバ、smoltcp、L1 ハイパーバイザ
kernel/user/               ユーザーモード ELF Pod 用の no_std ランタイムとテストプログラム
crates/ak-agent            内蔵ノードエージェント（＝kubelet）と AI フックバス（no_std）
crates/ak-linux            OCI イメージのルートファイルシステムのアーカイブ、メモリ上のファイルシステム、Linux システムコールのファイル部分（no_std、カーネルと akd で共有）
crates/ak-vm               AgentScript のコンパイラとサンドボックスインタプリタ（no_std）
crates/ak-proto            ノードとコントロールプレーンの行プロトコル、DNS コーデック、akfs v2 ファイルシステム（no_std）とホスト用ツール akfs
crates/ak-controller       akd と akctl：API サーバ、スケジューラ、コントローラ、ゲートウェイ、DNS、Ingress、
                           マルチクラスタフェデレーション（src/fed/）とマルチクラスタサービス（src/mcs.rs）
crates/ak-node-sim         シミュレーションノード：同じエージェントのコードをホストのプロセスで
crates/ak-kv               akv：etcd 流の複製ストア（Raft、MVCC、WAL）と akv-bench
examples/                  タスク、フック、akctl と kubectl 用のマニフェスト
scripts/                   run-node.sh、gen-cert.sh、各テストスイート
deploy/docker-compose.yml  公開イメージでローカルにクラスタを立てる
docs/DESIGN.md             完全な設計文書（中国語）。対応済みと未対応の一覧つき
```

## テストと CI

| スクリプト | 確かめること |
|---|---|
| `cargo test --workspace` | VM、エージェント、プロトコル、コントローラのユニットテスト（モデルのクライアント、SSE の解析、リトライ、MCP、ハーネスを含む） |
| `scripts/kernel-test.sh` | 55 項目でカーネル自体を確認：メモリサイズ、フレームアロケータとページング、起動のたびに変わる KASLR の配置（`nokaslr` では固定）、ユーザーモード ELF Pod の出力と終了コード、26 項目のプロセスモデルの自己テスト（fork、exec、wait、パイプ、ディスクリプタ、TLS 付きスレッド、futex、シグナル、vDSO）、nice による CPU の配分と Pod 削除時の SIGTERM、プロセス内で完結するシステムコールがノードエージェントの大きなロックを取らないこと、カーネルのメモリに書くプロセスの強制終了とノードの継続、システムコール、virtio-rng、ACPI の電源断と再起動、クラッシュダンプとクラッシュ記録、書き込み途中での QEMU 停止と再マウント（ライトバックキャッシュ経由の追記、fsync、名前変更でも）、v1 ディスクの移行、hostPath 越しのディレクトリと権限。`/dev/vhost-vsock` があれば vsock リンクも |
| `scripts/smoke.sh` | 149 項目：QEMU 上のカーネルノードで Kubernetes API の全経路。認証、RBAC、永続化、再起動、ディスク上のボリューム、L2 Pod、暗号化されたホスト間の Pod ネットワーク、生の TCP、UDP、NodePort、端末を含みます |
| `scripts/podnet-crypto-test.sh` | 23 項目：QEMU なしでオーバーレイの暗号化を確認。経路上に平文がないこと、リプレイや改ざんしたパケットの破棄、違う鍵のホストの締め出し、フレームを失わない鍵の入れ替え |
| `scripts/netns-test.sh` | 49 項目：2 台の「ホスト」上の 2 つの QEMU カーネルノードで、Pod 自身のネットワーク名前空間（サーバーと NetworkPolicy から見える Pod 自身の送信元アドレス、同じノードでの同じポート、専用のループバック）、オーバーレイ越しの IPv6 での Pod 間 http・TCP・UDP・ping、デュアルスタックと IPv6 だけの Service、AAAA と `ip6.arpa`、IPv6 の EndpointSlice、IPv6 の `ipBlock`、LoadBalancer の割り当て・転送（TCP と UDP）・`Local` と `Cluster`・解放と `<pending>` |
| `scripts/nodeport-test.sh` | 36 項目：各ノード自身のアドレスで開く NodePort。2 つのシミュレートノードはそれぞれ自分のループバックアドレス（`--node-ip`）、QEMU のカーネルノードには QEMU の hostfwd と Pod ネットワークのアドレスでつなぎます。Cluster は全ノードの Pod に振り分けてクライアントのアドレスを隠し、Local は受けたノードの Pod だけを使ってクライアントのアドレスを残し、なければ 503、ノードをまたぐ `sessionAffinity: ClientIP`、NetworkPolicy の ipBlock、行単位の TCP と UDP、`akd` 自身のノードポートはそのまま、Service を消すとポートが閉じ、`akd` を止めた後もノードが手元のエンドポイント表で転送を続ける（Local、シミュレートノードをまたぐ Cluster、アフィニティ、ipBlock、行単位の TCP、UDP、カーネルノードのアップリンク） |
| `scripts/svcpar-test.sh` | 25 項目：シミュレートノードと 2 CPU の QEMU カーネルノードで、1 つのサービス Pod へのリクエストも 2 つのノードの Pod へのリクエストも並行に処理（500 ms のリクエスト 8 つで約 0.5 秒、`services/proxy` 経由でも Pod のアドレスへの直接接続でも）、アノテーションによる Pod ごとの同時実行数の上限、キューがあふれたら即 503、リクエストごとのタイムアウトで 504 とハンドラの停止、1 本の接続上の行は順番どおり、Pod 削除時に実行中のリクエストは最後まで処理 |
| `scripts/kubectl-test.sh` | 364 項目：公式 `kubectl` が HTTPS で `akd` を操作します。何も変更しないサーバー側 dry run（`--dry-run=server`、`kubectl diff`）とオブジェクトの uid（ランダムな UUID、作り直すと新しくなり、再起動しても変わらない）を含みます |
| `scripts/webhook-test.sh` | 45 項目：公式 `kubectl` で偽の HTTPS AdmissionReview サーバーを相手に、JSONPatch による変更、拒否のメッセージと警告、サブリソースを含むルール、名前空間とオブジェクトのセレクタ、`matchConditions`、再呼び出し、サーバー停止時の `failurePolicy` Ignore と Fail、タイムアウト、`caBundle`、Service 参照、dry run と `sideEffects`、Pod、`deployments/scale`、カスタムリソースを確かめます |
| `scripts/k8s-work-test.sh` | 公式の `kubectl` でワークロード、スケジューリング、ネットワーク、kubectl の 82 項目を確認：旧来の SPDY/3.1 アップグレードでの exec・attach・cp・port-forward、Gateway API（クラス・Gateway・リスナーのステータス、3:1 の重み付きバックエンド、ヘッダー・正規表現・メソッド・クエリのマッチ、リダイレクトと書き換え、SNI で Secret の証明書を使う HTTPS リスナー、名前空間をまたぐ `allowedRoutes`）、スケジューリングゲート、スケジューリングとクォータに入る Pod オーバーヘッド付きの RuntimeClass、StatefulSet の `ordinals.start`、UDP・TCP・SCTP 別の NetworkPolicy のポートと `endPort`、EndpointSlice のゾーンヒントと `PreferSameNode`、バイナリファイルと hostPath ボリュームの双方向の `kubectl cp`、`kubectl debug -it` のエフェメラルコンテナ、Pod アンチアフィニティのためのプリエンプション |
| `scripts/k8s-api-test.sh` | 公式の `kubectl` と偽の HTTPS 拡張サーバーで API の仕組みの 65 項目を確認：ValidatingAdmissionPolicy（バインディング、パラメータ、`messageExpression`、Deny、Warn、`auditAnnotations` 付きの Audit、`namespaceSelector`、`parameterNotFoundAction`）、CRD 変換 Webhook（両バージョンでの読み書き、ストレージバージョンと `storedVersions`、表示列、バージョンをまたぐ merge patch・scale・replace・watch、managedFields が各バージョンの apiVersion とフィールド名を保つ server-side apply、変換の失敗と合わない `caBundle`）、APIService の裏の集約 API サーバー（可用性、ディスカバリのマージ、プロキシ経由の `kubectl apply` と `get`、`X-Remote-User` と `X-Remote-Group`、プロキシ前の RBAC、使えないときの 503）、API Priority and Fairness（必須オブジェクト、`Dangling`、`X-Kubernetes-PF-*` ヘッダー、`system:masters` の除外、シャッフルシャーディングされたキューでの待ち、キューが満杯のときや Reject での 429）、ネストしたフィールドでの `fieldValidation` の Strict・Warn・Ignore、server-side apply を含む CBOR のリクエストとレスポンス |
| `scripts/k8s-machinery-test.sh` | 公式の `kubectl` と curl で 28 項目、client-go v0.35.0（`scripts/k8s-pb-probe`）で 24 項目を確認：`kubectl describe` と `kubectl events -w` が読む protobuf の応答、リスト、エラー、watch のストリーム、手書きのデコーダがない型の protobuf リクエストボディ、kube-apiserver と同じカスタムリソースの応答（protobuf が先なら 406 と protobuf の Status、protobuf のボディは 400）、protobuf での CRD と APIService の作成・取得・一覧・watch、protobuf の Table はないこと、metadata クライアントの PartialObjectMetadata；kube-apiserver と同じテーブルの列（akd 独自の列は `-o wide`）；リソースごとのフィールドセレクタと既定値、CRD の `selectableFields`；`akd` の再起動前と HA のリーダー交代前に得た resourceVersion からの watch の再開（DELETED、MODIFIED、ADDED、古すぎるときだけ 410） |
| `scripts/k8s-ext-test.sh` | 公式の `kubectl` で 83 項目を確認：HorizontalPodAutoscaler と `kubectl top`、偽の発行者が出す OIDC トークン、監査ログ、Job（Indexed、`backoffLimitPerIndex`、`podFailurePolicy`、`successPolicy`、`suspend`、`activeDeadlineSeconds`、TTL、`kubectl wait`）、readiness・liveness・startup プローブ、`preStop` と猶予付きの終了、ノードポートでの `sessionAffinity: ClientIP` と `externalTrafficPolicy`、`/openapi/v2`、シェルのパラメータ展開・算術展開・`test`・`printf` |
| `scripts/csi-test.sh` | 57 項目：TCP と unix ソケットで gRPC を話す偽の CSI ドライバを相手に、プロビジョニング、Pod によるボリュームの読み書き、VolumeAttachment による attach と detach、ノードに代わっての NodeStage と NodePublish、オンライン拡張、スナップショット、復元とクローン、回収ポリシー、ドライバのエラーのイベント、`akd` の再起動を確かめます |
| `scripts/linux-kernel-test.sh` | カーネルの Linux 層を 79 項目、公式の `kubectl` と 2 CPU の QEMU カーネルノード（最後にシリアルリンクのノードも起動）で：コピーオンライトの `fork`、匿名とファイルの共有マッピング、プロセス間で共有するミューテックス・条件変数・セマフォ、ファイル末尾を越えたマッピングの SIGBUS、FSGSBASE、vDSO、ジョブ制御、`inotify`、akfs v2 のリンクと名前変更、CPU の配分と `limits.cpu`、NAT でのクラスタ外への接続と NetworkPolicy の送信ルール、複数コンテナの Pod（init コンテナ、`127.0.0.1` と抽象 AF_UNIX 名で応えるサイドカー、コンテナごとのログ・状態・再起動・`--previous`、コンテナごとの readiness・liveness プローブと `preStop`、削除）、アップリンクのないノードから `akd` が中継する TCP |
| `scripts/linux-par-test.sh` | Linux の Pod がノードエージェントのビッグロックに並ばず、1 つの Pod のスレッドとプロセスが互いに並ばないことを 34 項目、2 CPU の QEMU カーネルノードで：CPU とシステムコールの多いループを回す 2 つの Pod を同時に動かすと実行区間が重なり、重なった区間で両方が進み、システムコールとページフォルトが並行に処理される（終了行にその数とビッグロックを取った回数。KVM では 1 つの Pod の 1.4 倍以上のスループット）、3 スレッドの futex の Pod と fork・コピーオンライトの Pod の同時実行、1 つの Pod の 2 スレッドと別の Pod の 2 プロセスが Pod の共有ロックでスレッド自身のシステムコールとデマンドページングを同時に行うこと（終了行に数が出る。KVM では 1 ワーカーの 1.4 倍以上）、1 つの Pod の 2 スレッドと 2 プロセスが共有ロックでファイル・パイプ・AF_UNIX ソケットのシステムコール、mprotect、brk を同時に行うこと（ディスクリプタ表、オープンファイル、パイプ、ソケットごとのロック。両者の間でパイプのブロッキング読み込み。KVM では 1 ワーカーの 1.4 倍以上）、2 つの Pod がディスクに書く（ファイルごとに fsync）間も 3 つ目の Pod のループが止まらないこと |
| `scripts/akfs-test.sh` | ノードディスクのファイルシステムと Linux プログラムのファイルの意味論を 6 項目（テストプログラムの中で 900 以上）、ディスク付き 2 CPU の QEMU カーネルノードで確認：hostPath とコンテナ内の POSIX ロック、OFD ロック、`flock`（競合、`F_GETLK`、範囲の分割、`F_SETLKW`、close での解放、`EDEADLK`、ハードリンク、`/proc/locks`）、同じ hostPath を使う 2 つの Pod の間のロック（ロックの種類ごとに 2 Pod の 6 プロセスでロックを取って 240 回加算）、relatime と `utimensat`、ライトバックのページキャッシュ（`/proc/meminfo` の `Dirty`、fsync、`O_APPEND`、任意の長さへの `ftruncate`） |
| `scripts/swap-test.sh` | ノードのメモリを 26 項目、公式の `kubectl` と 2 台の QEMU カーネルノードで：256 MiB のスワップディスク、メモリ上限を超えた Burstable の Pod がスワップアウトとスワップインをしても全ページが正しいこと（fork の後も）、`/proc/meminfo` の LimitedSwap の割り当て、`VmSwap` と `pswpin` / `pswpout`、スワップせず OOMKilled になる Guaranteed の Pod、デマンドページングのプライベートなファイルマッピング、`oom_score_adj`、Guaranteed の Pod を残すノードの OOM キラー、overcommit の 0 と 2 のモード、2 つの Pod が同時にノードのメモリを使い切るとノード全体の回収がスワップアウトし、全ページが正しいこと、Linux 層が数えたその Pod の上限・スワップ・回収バイト数を持つ Pod ごとの `memory.pressure` フックのイベント |
| `scripts/oci-test.sh` | 120 項目で OCI イメージを確認（公式 `kubectl` と QEMU のカーネルノード）：Python 標準ライブラリだけのレジストリで、マルチアーキテクチャのインデックス、Docker の manifest list、whiteout のあるレイヤー、Bearer 認証。イメージはテスト内でコンパイルした C と Rust のプログラムと、このマシンの busybox、ツール、`ld.so`、ライブラリから作ります。pull、imageID、イベント、command/args/env/workingDir の上書き、ログ、終了コード、パイプと fork/execve/wait4 を使う小さなシェル、ConfigMap/Secret/emptyDir/hostPath のボリューム、imagePullSecrets、誤った資格情報、ダイジェストの不一致、存在しないタグ、pull ポリシーとキャッシュ、OnFailure/Always の再起動、`kubectl run/create job/create deployment --image`、スケジューラの `feat.oci` 制約、busybox の `sh -c` と十数個のツール、2 つの CPU での Rust std のスレッドと pthread、シグナルハンドラ、削除時の SIGTERM による正常終了と猶予期間後の SIGKILL、動的リンクの C と Rust のプログラム、そして Service の後ろの TCP/UDP サーバーのイメージに ClusterIP、Pod IP（IPv4 と IPv6）、nc、AgentScript の呼び出し側、`services/proxy`、`port-forward` から接続し、NetworkPolicy も確認。名前解決（生成された `resolv.conf` と `hosts`、`dnsConfig`、`hostAliases`、`dnsPolicy` の None と Default。静的・動的リンクの glibc の `getaddrinfo` による Service、ヘッドレス、デュアルスタック、ExternalName の解決、SRV と PTR、TCP 上の DNS、`getent`、Rust の `TcpStream::connect` による名前での接続、イメージのサーバーと AgentScript のサービス Pod への名前での接続、AgentScript の Pod からの名前での Service 呼び出し）、AF_UNIX（socketpair、プロセス間の SCM_RIGHTS、パスと抽象名のソケット、データグラム、seqpacket、SCM_CREDENTIALS）、eventfd、timerfd、signalfd、Pod 内のループバック |
| `scripts/quickstart-test.sh` | 36 項目：この README のクイックスタート、kubectl、akv の各節のコマンドを読者と同じように順にそのまま実行し（端末セッションも）、結果を一つずつ確かめ、起動したプロセスをすべて止めます。中国語版・日本語版の README のコマンドが英語版と同じことも確かめます |
| `scripts/agent-runtime-test.sh` | 146 項目、シミュレートノード 2 台：AgentScript の新しい値と `try`/`catch`、Pod ごとの記憶と共有の記憶（コントロールプレーンの再起動後も残る）、署名付き・名前空間付きで全引数を見るフック、再起動なしの鍵の読み直し・ローテーション・失効と登録者に結びついた署名、admission フック、予算、akctl と `kubectl create --raw` による人の承認、タイムアウト、同時に動き承認をそれぞれ受け予算を共有する `par` のレーン、複数の承認者による 2 段の承認と署名付き Webhook と `kubectl get`/`patch approvals`、Pod をまたいで共有するツール割り当て、監査記録、実行中にノードを止められた Pod がもう一方のノードでチェックポイントから再開し POST を一度も繰り返さないことさらに、クラスタ CA が発行した署名証明書で署名した Hook（チェーン、期限切れ、CRL による失効、CA のローテーション、OpenSSL との相互運用）、複製される Hook の信頼設定、Slack とローカルの偽 SMTP サーバー経由のメールへの承認通知（リトライ付き）、テスト時に作った CA による STARTTLS と SMTPS（別の CA の証明書は拒否）、再起動後も残る配信記録；Pod ごとの `memory.pressure` と PodMetrics の Pod のメモリ；共有スコープ専用の記憶の割り当て；ツール割り当ての前払い；ノードとコントロールプレーンの再起動後も残り `cluster/` のキーを共有するフックの kv；再スケジュール後に分割キャッシュから返る 180 KiB の POST の結果。 |
| `scripts/agent-harness-test.sh` | モデル側の 67 項目。ローカルの偽の Anthropic、OpenAI 互換、MCP サーバーを相手に（本物の API にはつながない）：鍵は Secret から取りログに出ない、SSE ストリーミングが `logs -f` に流れる、429 とタイムアウトのリトライ、5xx、予算、レート制限、コンテキストの要約、組み込みツール・ワード・MCP ツールを使うエージェントループ（MCP とノードのツールの並列呼び出し、同じ URL への呼び出しは順番どおり）、モデル主導の呼び出しにも caps・フック・NetworkPolicy が効く、HTTPS、実行記録、`/metrics`、`akctl eval` |
| `scripts/agent-multi-test.sh` | 96 項目、シミュレートノード 2 台：ノード上の高階ワード、真偽値、libm、正規表現の後方参照、エクスポートしたワードの型つき引数、モデルが呼ぶ ask・入れ子のエージェント・端末のツール、stdio と古い SSE の MCP サーバー（リソース、プロンプト、sampling、通知）、`AK_LLM_CMD` のツール呼び出し、トークンでのレート制限、ローリングと請求サイクルの予算、モデルが採点する評価、スキルでの発見、メッセージバス、仕事の受け渡しと予算つきの委任、別のモデル設定での判断の再生、再スケジュール後も続くエージェントループ、採点する schedule フック、増分チェックポイント、Pod テンプレートのアノテーションコントロールプレーンはチェックポイントをベースと差分で保存します。 |
| `scripts/harness-persist-test.sh` | モデル側ハーネスの状態の 48 項目。途中で `akd` を `kill -9` し、3 レプリカではリーダーを止めます：chat の履歴が続く、使用量と使い切った日次予算が残る、エージェントループが続きから最後まで動き副作用のあるツール（呼び出しを数える偽のエンドポイント）がそれぞれ一度だけ実行される、途中で切れた呼び出しは `outcome unknown` で終わり繰り返さない、実行記録の上限と保持期間で古いステップが消える、Pod や名前空間を消すと片付く、状態は `state.json` と追記される `state.log` から戻る（追記のたびに突き合わせ）、差分の複製が状態全体と一致するフェイルオーバー後、新しいリーダーは古いリーダーで設定した信頼設定で証明書と鍵で署名した Hook を検証します。 |
| `scripts/e2e.sh` | フック、ask、カーネルノード上のエージェントループ、権限、燃料、Pod ごとの記憶と共有の記憶、VMX への配置、ノード障害時の再スケジュール |
| `scripts/ha-test.sh` | akv 上の akd 3 レプリカ：書き込み確定直後のリーダー停止、少数派への分断、スナップショットでの追いつき、全台再起動後のログからの復元。その間オブジェクトの uid は変わらない。各レプリカの `state.json` と `state.log` は追記のたびに突き合わせ。承認通知の配信記録は新しいリーダーにもある |
| `scripts/nested-test.sh` | カーネルの下で L2 ゲストを動かします（KVM があれば KVM、なければ TCG）。VM は 2 CPU で、隣でスケジューラの自己テストも動かし、ゲストを動かしている CPU に送った NMI は L1 へ抜けます。2 つのゲストを 2 つの CPU で同時に動かし、タイマー割り込みで L1 へ抜けます（Intel でもすべての CPU で VMX が有効なら同じ）。2 vCPU のゲストはエミュレートされた x2APIC の INIT/SIPI で AP を起動し、2 つ目のタスクがそこに加わって AP で動きます。ゲストカーネル自身の APIC タイマー（ワンショット・周期・TSC-deadline・マスク）、NMI（ICR・LINT1）と LVT エラー割り込み、ゲストのタイマーで動く `sleep`、Pod の CPU で決まるゲストの vCPU 数、AP が実モードのトランポリンと、戻り先の準仮想化の起動レコードのどちらから起動したか（AMD。TCG では必ず戻り、KVM で戻ったときは警告を出します）、`l2tramp=spin` ではトランポリンで止まった AP をウォッチドッグが起動レコードからやり直すこと。1 vCPU のゲストの同じ vCPU を 2 つの Pod のタスクが共有し、ゲストカーネルが自分の APIC タイマーでプリエンプトしながら交互に動かし、それぞれのツール呼び出しはそれぞれのホストに戻ること。ゲストがローカル APIC を xAPIC モードに切り替え、エミュレートされた MMIO で同じタイマーの自己テストをすること。忙しいゲストの TSC-deadline タイマーが 3 ms 以内に届くこと（AMD では L1 が期限にゲストを追い出します）。`par` のレーンがゲストのもう 1 つの vCPU で動くこと |
| `scripts/l2-share-test.sh` | `akd` と、1 vCPU のゲストスロットを 1 つ持つ 1 CPU のカーネルノード 2 台で 8 項目：同じ名前空間の 2 つ目の L2 Pod が動いているゲストに vCPU 0 の 2 つ目のゲストスレッドとして加わり、両方の Pod が同時に進み、各 Pod のツール呼び出しは自分のタスクホストに届き、別の名前空間の Pod は自分のゲストを待ち、`l2threads=1` では 2 つ目の Pod も待つこと |
| `scripts/l2-ckpt-test.sh` | `akd` と L2 サンドボックスを持つカーネルノード 2 台で 11 項目：`spec.agent.checkpoint` の L2 Pod がゲストの中からチェックポイントを取り、ノードを kill すると別のノードのゲストでチェックポイントから再開します。各ステップは一度だけ現れ、済んだ `notify` は繰り返されません |
| `scripts/kernel-edge-test.sh` | カーネルの出入口の境界ケースを QEMU TCG で 18 項目（2 項目は SKIP、KVM では 18〜20 項目）：1・2・4 CPU でローカル APIC からの NMI の嵐の中、ユーザープログラムがシステムコール・例外・CPU 移動をこなすこと（レジスタ、XMM、GS、CPU ごとのデータを確認）、ネストした NMI、`swapgs` の窓に入る NMI、ユーザーモードの `int3` / `ud2` / シングルステップ、非正規の戻りアドレス、失敗する `iretq`、QEMU モニタからユーザーモードとカーネルモードに注入するマシンチェック（壊れたページの隔離、ポーリングで見つかる訂正可能なエラー）、FSGSBASE ありと `fsgsbase=off` のパラノイドな入口、ダブルフォルト経由で報告されるスタックオーバーフロー。x2APIC は KVM のみ、NMI をまたいで変わらない CR2、起動時の仮の IDT が受け止める IDT より前の NMI、2 CPU のマシンチェックのランデブー |
| `scripts/bigmem-test.sh` | 大容量メモリを QEMU TCG で 7 項目、コントロールプレーンなし：600 GiB と 2 TiB のゲスト（`memory-backend-ram,reserve=off` で、ホストはゲストが触ったページにだけメモリを割り当てます）が起動し、すべてのカーネルスタックが上位半分の専用領域でガード付き、プロセスのページテーブルでも同じマッピング、全メモリを 1 GiB ページで直接マップ（`gbpages=off` なら 2 MiB ページ）、512 GiB より上のフレームを割り当てて書き込めること、フレームのビットマップがヒープの外にあることを確かめ、続けて 28 項目のセルフテスト。600 GiB でカーネルスレッドのスタックがあふれるとガードページに当たり、クラッシュ記録付きのダブルフォルトになります |
| `scripts/smp-test.sh` | マルチ CPU のカーネルノードで 40 項目：1・2・4 CPU と割り込みなしの自己テスト、2 CPU のノードで CPU を食う Pod 2 つが同時に動くこと、忙しい Pod の隣での L2 Pod（AMD では 2 つ同時）、`limits.cpu` が 2 と 1 の L2 Pod がそれぞれ 2 vCPU と 1 vCPU のゲストを得ること、同じ名前空間の 2 つの L2 Pod が 1 つの 2 vCPU ゲストを共有し別の名前空間の Pod は自分のゲストを待つこと、1 CPU で無限ループが動いていてもサービス Pod と 2 つ目の Pod がすぐ応えること、高優先度の Pod が先に終わること、`sleep` / `time` / `ms`、APIC タイマ・MSI-X・IPI の回数、統計行の CPU ごとの実行キュー、デバイス割り込みが両方の CPU に分かれること（`irqaff=spread`）、ティックレスアイドル |
| `scripts/akv-test.sh` | 3 レプリカの akv で 61 項目：リーダー停止、全台再起動、壊れた WAL、スナップショットでの追いつき、リース、watch、learner の参加と昇格、リーダーの削除と移譲、公式 `etcdctl` による gRPC、etcd 3.6.4 との応答と etcdctl 出力の比較 |
| `scripts/akv-ext-test.sh` | etcd 3.6.4 と比べる akv の 58 項目：gRPC の gzip と watch のフラグメント、member update、learner の昇格と自動昇格、時間によるコンパクション、リーダー交代をまたぐリースのチェックポイント、新しいメンバーへの大きなスナップショットの分割送信、TLS とクライアント証明書、認証と RBAC、akv のスナップショットから etcd への復元と etcd のスナップショットから akv への復元 |
| `scripts/akv-bench.sh` | 同じマシンでの akv と etcd の比較ベンチマーク（gRPC と JSON ゲートウェイ） |
| `scripts/multicluster-test.sh` | 96 項目、QEMU 不要。フェデレーション 1 つとメンバークラスタ 3 つ：参加、レプリカ分割とオーバーライド、ClusterOverridePolicy、任意のフィールドのドリフト、依存の配布、Job と DaemonSet、状態の集約、競合、メンバー停止時のフェイルオーバーと復帰、ServiceExport/ServiceImport と clusterset DNS、エージェントからのクラスタをまたぐ `call` と `http`、ゲートウェイの相互 TLS（不正な証明書は拒否）、クラスタをまたぐ NetworkPolicy、RBAC と Hook の配布、離脱 |
| `scripts/fed-ha-test.sh` | フェデレーションのレプリカ 3 つで 14 項目：コントローラはリーダーだけで動き、リーダーを止めた後の変更もメンバーに届き、元のリーダーはフォロワーとして戻る |
| `scripts/fed-pull-test.sh` | プル型メンバーの 23 項目：参加トークンと CA、接続するまで Ready にならない、トンネル経由の配布・状態・ゲートウェイ証明書・サービス、不正なトークンの拒否、再起動後の再接続、離脱 |
| `scripts/mcs-ext-test.sh` | マルチクラスタサービスの 50 項目：重み・トポロジー・遅延による宛先クラスタの選択、クラスタを指定する名前、クラスタをまたぐヘッドレスサービス・Pod の名前・SRV、クラスタをまたぐ生の TCP と UDP、呼び出し元の egress NetworkPolicy、メンバーが生成するゲートウェイ鍵、証明書の更新と失効 |

`main` に push するたびに GitHub Actions がすべてを実行します。さらに AMD と Intel のランナーで実機 KVM 上にカーネルを起動し、ネストページングで L2 ゲストを動かします。イメージは GHCR に `ghcr.io/zhengjr9/agent-kernel/controller`、`ghcr.io/zhengjr9/agent-kernel/node`、`ghcr.io/zhengjr9/agent-kernel/akv` として公開され、毎回の実行でカーネルイメージも `ak-kernel` 成果物としてアップロードされます。`deploy/docker-compose.yml` はそのイメージでローカルにクラスタを立てます。

## 対応範囲

agent-kernel は Kubernetes の大きな、テスト済みのサブセットを実装していますが、そのまま置き換えられるものではありません。ワークロードは AgentScript、ノードのカーネルが動かす静的 ELF プログラム、または OCI イメージ（中の Linux プログラムがカーネルの Linux システムコール層の上で動きます。スレッド、シグナル、TCP・UDP・AF_UNIX のソケット、ループバック、`/etc/resolv.conf` による名前解決、eventfd / timerfd / signalfd、動的リンク、コピーオンライトの fork、共有マッピング、vDSO、ジョブ制御、inotify、アドレス変換によるクラスタ外の IPv4 アドレスへの接続はあり、Kubernetes の LimitedSwap の規則でノードのディスクにスワップします）です。コントロールプレーンの高可用は Raft グループが 1 つです。レプリカはオンラインで追加・削除できます（1 つずつ）が、新しいレプリカのアドレスはノードやクライアントに自動では伝わりません。コントローラによる変更は 200 ms ごとにコミットされ、リーダー上ではコミット前から見えます。`exec -it`（と `exec POD -- sh -c`）のシェルはコントロールプレーンに組み込まれた POSIX 風の sh で、bash ではありません。Pod のボリューム上のグロブ、サブシェル、コマンド置換、ヒアドキュメント、関数、`if` / `for` / `while` / `case`、`read`、ファイル記述子ごとのリダイレクトと独立した stderr、trap、ジョブ制御があり、パイプラインの各段は同時に動きますが、配列、ブレース展開、プロセス置換はなく、組み込みコマンドと AgentScript 以外の外部プログラムもありません。アドミッション webhook が見るのは API リクエストだけで、`akd` の中のコントローラが作るオブジェクトは通りません。カーネルノードは外部 CSI ドライバのノードプラグインを動かせないので、ノードプラグインは `akd` からマウント先のディレクトリが見える場所で動かす必要があります。`akd` がノードに代わって NodeStage と NodePublish を呼び、Pod のボリュームの読み書きもそこで行います。マルチクラスタフェデレーションではメンバーの API リクエストはすべてフェデレーション自身が送り（プッシュ型、またはプル型のトンネル経由）、クラスタをまたぐ通信はゲートウェイ経由の一問一答の `call`、`http`、`tcp`、`udp` です。モデル側のハーネスは状態を永続化し、リーダーが替わったときや Pod が再スケジュールされたときもノードがリクエストを送り直せばエージェントループは続きから再開しますが、トークン数はモデルの系統ごとの推定で、予算はプロバイダの請求とは突き合わせません。チェックポイントは L2 サンドボックスの Pod とサービス型 Pod には効きません。ノード上の複数の Pod のプログラムは並列に動き、Linux の Pod のシステムコールとページフォルトはその Pod 自身の読み書きロックだけを取りますが（スレッド自身だけに触れるシステムコール、futex、匿名 mmap / munmap、デマンドゼロとコピーオンライトのページフォルトは共有ロックで済むので同じ Pod のスレッドやプロセスが同時に処理し、ファイル・パイプ・ソケット・プロセス管理のシステムコールと遅いページフォルトは今も排他ロックで互いに待ちます）、ツール呼び出し、ネットワークスタック、エージェントの状態は 1 つの大きなロックを共有し、サービス Pod のリクエストはそれぞれのスレッドで並行に処理されますが、共有状態に触れるときはそのロックに並び、ノード自身のアドレスのノードポートはノード自身がパケット単位ではなくリクエストや接続単位で転送し（別の Pod ネットワーク、つまりシミュレートノードとカーネルノードの間のエンドポイントへは今も `akd` を経由します）、L2 Pod は任意の CPU で複数が同時に動きます（メモリが許す限り CPU ごとに 1 スロット。Intel ではすべての CPU で VMX が有効なときだけで、そうでなければ一度に 1 つ、ブートプロセッサでだけ動きます）。複数 vCPU のゲストは準仮想化の SIPI の約束事とエミュレートされた x2APIC で AP を起動し、APICv や AVIC はありません。一つのゲストを共有する 2 つの Pod の間は AgentScript の VM でしか隔てられていないので、共有するのは同じ名前空間の Pod だけです。何が対応済みで何が未対応かは、docs/DESIGN.md の第 3〜6 節に正直に書いてあります。

**最新**：`binary` の Pod にプロセスモデルが入りました（コピーオンライトの fork、exec、wait、TLS 付きスレッド、シグナル、パイプ、オフセット付きのファイルディスクリプタ、vDSO の時計、nice による CPU の配分）。KASLR は起動のたびにカーネルの上位半分のエイリアスとスタック領域を動かします。Linux の Pod のファイル・パイプ・AF_UNIX ソケットのシステムコール（と匿名メモリの mprotect / brk）は Pod の共有ロックで処理され、プロセスごとのディスクリプタ表、オープンファイル・パイプ・ソケットごとのロックがあります。ノードディスクの akfs には POSIX / OFD / flock のファイルロック（hostPath を共有する Pod どうしで見える）、relatime、ジャーナル付きで先読みもするライトバックのページキャッシュが入りました。エージェントランタイムの `memory.pressure` フックが各 Pod の `limits.memory` までの距離を見られるようになり（VM とカーネルの Linux 層による Pod ごとの計上、スワップと回収。PodMetrics にもメモリが出ます）、承認メールは STARTTLS または SMTPS でサーバー証明書を検証して送られ、配信記録は永続化されて HA で複製され、フックの kv はノードとコントロールプレーンの再起動後も残って `cluster/` のキーはノード間で共有され、共有の記憶スコープは専用の割り当て（`ak-memory`）を持ち、ツール割り当ては呼び出しごとの往復ではなくまとめて前払いされ、256 KiB を超える副作用のある呼び出しの結果は分割してキャッシュされます。カーネルのスケジューラは CPU ごとに専用ロック付きの実行キューを持ち（起床時はスレッドが前回動いた CPU を優先、アイドル時の奪取と定期的な引き寄せ、アイドルの CPU はタイマを止める、デバイス割り込みは `irqaff=` で各 CPU に分散）、Linux の Pod のロックは読み書きロックになって、同じ Pod のスレッドとプロセスがアドレス空間ごとのロックの下でスレッド自身のシステムコール、futex、匿名 mmap / munmap、デマンドゼロとコピーオンライトのページフォルトを同時に処理し、シグナルは IPI で他の CPU のスレッドにすぐ届きL2 サンドボックスの Pod がゲストの中から L1 と同じ形式でチェックポイントを取り、ノードが落ちると別のノードのゲストで再開するようになり、コントロールプレーンはチェックポイントをベースと差分で保存・永続化・複製し、Hook はクラスタ CA の証明書で署名でき（期限切れ、シリアルによる CRL 失効、CA のローテーション）、信頼設定は HA の全レプリカに複製され、承認通知は Slack と SMTP のメールにもポリシーごとのリトライ付きで届き、schedule Hook のスコアは候補ノード間で正規化されます。サービス Pod へのリクエストはノード上で並行に処理され（Pod ごとの上限、バックプレッシャー、リクエストごとのタイムアウトとキャンセル）、HA では Pod の状態の変更で変わったフィールドだけをシリアライズして複製し、`--data-dir` は毎秒 `state.json` 全体を書き直す代わりに変更を `state.log` に追記します。Linux の Pod が専用のロックを持つようになり（システムコール、ページフォルト、ディスク待ちがノードエージェントのビッグロックに並ばず、2 CPU のノードで 2 つの Pod が 1 つの 2 倍のスループット）、2 つの Pod のタスクが L2 ゲストの同じ vCPU を共有できるようになりました（ゲストカーネルがスレッドとしてスケジュールし、自分の APIC タイマーでプリエンプトし、各タスクのハイパーコールをそのタスクのホストに渡します）。タスクの `par` のレーンはゲストの別の vCPU で動き、ゲストのローカル APIC はエミュレートされた MMIO で xAPIC モードでも使え、AMD では L1 がゲストのタイマーの期限に忙しいゲストを追い出すので、自分の 10 ms のクロック割り込みを待たなくなりました。カスタムリソースは kube-apiserver と同じように protobuf に答え（406 と protobuf の Status）、CRD と APIService は client-go と protobuf で話し、metadata クライアントは PartialObjectMetadata を受け取れ、ノードポートはノードが手元のエンドポイント表で自分で転送するので `akd` が止まっても通じ、HA はカスタムオブジェクトを 1 つ変えたときにその CRD のほかのオブジェクトをシリアライズしなくなりました。カーネルのメモリ配置がメモリ量に左右されなくなりました（スタックはガードページ付きで上位半分の専用領域に、1 GiB ページの直接マップは 128 TiB まで。600 GiB と 2 TiB のゲストで確認）。ユーザープログラムのプロセス内で完結するシステムコールはノードの大きなロックを取りません。L2 ゲストにエミュレートされたローカル APIC タイマー（ワンショット・周期・TSC-deadline）、LVT と NMI の配送が入りました（SVM と VMX の両方。ゲストカーネルの sleep は自分のタイマーを使います）。vCPU 数は Pod の `limits.cpu` / `requests.cpu` で決まり、AMD では AP にまず実モードのトランポリンを試します（実機ではまだ動かしておらず、だめならウォッチドッグが準仮想化の起動レコードに戻します）。API の仕組みはすべての組み込み型で protobuf を話すようになりました（応答、リスト、エラー、watch のストリーム、リクエストボディ。メッセージ表は k8s.io/api から生成）。テーブルの列とフィールドセレクタは kube-apiserver と同じになり、watch キャッシュは再起動と HA のリーダー交代の後も有効で、conversion webhook を通る managedFields は apiVersion ごとに記録され、大きなオブジェクトは変わった部分だけを複製します。NodePort の Service が kube-proxy と同じように各ノード自身のアドレスで開くようになりました（カーネルノードはアップリンクと Pod ネットワークのアドレス、シミュレートノードは `--node-ip`。`externalTrafficPolicy` の Local と Cluster、`sessionAffinity`、NetworkPolicy、TCP と UDP に対応）。また 1 つのタスクの中のツール呼び出しが並行に動きます：モデルが 1 ターンで頼む独立した呼び出しと、AgentScript に加わった `par` です。L2 サンドボックスが育ちました。Intel VMX でも複数のゲストが任意の CPU で同時に動き（vCPU ごとの VMCS と VPID、スレッドが CPU を移るときの VMCLEAR と VMPTRLD、VMX プリエンプションタイマー）、`l2vcpus=N` ではゲストがエミュレートされた x2APIC を通して INIT と SIPI で自分の AP を起動し、IPI がゲストに注入され、同じ名前空間の 2 つ目の L2 Pod がそのゲストの AP で 1 つ目と同時に動きます。今回も四つの方向を同時に進めました。`exec -it` のシェルが POSIX 風の sh になりました。Pod のボリューム上のグロブ、サブシェル、`$( )` とバッククォート、ヒアドキュメントとヒアストリング、`local` と `return` のある関数、`if` / `for` / `while` / `until` / `case`、`[[ ]]`、`read`、本物の stderr への `2>` と `2>&1`、完全なパラメータ展開と代入つきの算術、`set -e/-u/-x`、`trap`、`source`、書きかけの入力に出る `> ` のプロンプト、同時に動くパイプラインの各段（`yes | head` が終わる）、`nohup` と `disown`、そして `kubectl exec POD -- sh -c` / `sh ファイル` です。`akd` のワークロードとネットワーク側に、Gateway API（GatewayClass、Gateway、マッチ・フィルター・重み付きバックエンド・TLS リスナー付きの HTTPRoute）、エフェメラルコンテナによる `kubectl debug`、バイナリファイルとノードローカルボリュームの `kubectl cp`、exec・attach・cp・port-forward の旧来の SPDY/3.1 アップグレード、スケジューリングゲート、Pod オーバーヘッド付きの RuntimeClass、StatefulSet の `ordinals.start`、プロトコル別の NetworkPolicy ポート、`trafficDistribution` による EndpointSlice のトポロジーヒント、Pod 間アンチアフィニティとトポロジー分散を解消するプリエンプションが加わりました。API の仕組みも kube-apiserver に追いつきました。より完全な CEL（オプショナル値、timestamp と duration、quantity、URL、IP と CIDR、strings・lists・sets・math のライブラリ、コストの上限）、CRD のルールでのスキーマに沿った型、`messageExpression`、`reason`、`optionalOldSelf`、list-map での遷移ルール、バインディングとパラメータと Deny・Warn・Audit を備えた ValidatingAdmissionPolicy、ストレージバージョン付きの CRD 変換 Webhook、APIService の裏にある集約 API サーバー、シャッフルシャーディングで公平にキューイングする API Priority and Fairness、すべての組み込み型のネストしたフィールドでの `fieldValidation`（Strict・Warn・Ignore）、そして CBOR です。そしてカーネルノードがスワップするようになりました。2 台目の virtio-blk ディスクがスワップ領域になり、アクセスビットで老化させる LRU、`limits.memory` は常駐メモリで数えて Kubernetes の LimitedSwap の割り当てでスワップし、ノードのメモリが尽きると OOM キラーが `oom_score_adj` で選び、プライベートなファイルマッピングとネイティブ ELF プログラムのヒープとスタックはデマンドページングになり、`overcommit` には Linux の三つのモードがあります。AMD では複数の L2 ゲストが任意の CPU で同時に動きタイマー割り込みでゲストが抜け、Intel ではマシンチェックが Monarch のランデブーを行い、IDT より前の NMI と NMI をまたぐ CR2 も扱えるようになりました。その前に、四つの方向を同時に進めました。エージェントが協力できるようになりました。Pod はスキルを名乗って互いを見つけ、名前空間ごとのメッセージバスで話し、仕事を渡したり、自分の予算から切り出した予算を持つ子エージェントに委任したりでき、`akctl replay` は記録された履歴でモデルにもう一度尋ねて、別のモデルやプロンプトならどこで判断が変わるかを示します。あわせて、署名付き Webhook と `kubectl get approvals` を備えた多段の承認、Pod をまたぐ時間枠つきのツール割り当て、ローリングと請求サイクルの予算とトークンでのレート制限、モデルごとのトークン推定、stdio と古い SSE の MCP と sampling、モデルが採点する評価、AgentScript の高階ワードとより完全な正規表現、増分チェックポイント、採点できる schedule フック、ローテーションできるフックの鍵、Pod テンプレートから受け継ぐモデル設定が入りました。カーネルでは、Pod のすべてのコンテナが動くようになり（init コンテナ、サイドカー、ネットワーク名前空間とボリュームを共有する複数のコンテナ、コンテナごとの状態・ログ・再起動・`--previous`・プローブ・`preStop`）、Linux プログラムにコピーオンライトの `fork`、共有マッピング、プロセス間共有の futex、ファイル末尾を越えたマッピングでの SIGBUS、vDSO、FSGSBASE、ジョブ制御のシグナル、`inotify` が入り、Pod はノードのアップリンクでのアドレス変換（アップリンクのないノードでは `akd` 経由）でクラスタ外のネットワークにつながり NetworkPolicy の送信ルールも効き、スレッドは `requests.cpu` と `limits.cpu` で CPU 時間を分け合い、akfs v2 にハードリンク、シンボリックリンク、名前変更、ソケットファイル、ブロックキャッシュが入り、PCID、マシンチェックでの壊れたページの隔離、L2 ゲストに当たった NMI の L1 への退出、関数名付きのクラッシュのバックトレースでカーネル自体も堅くなりました。`akd` の Kubernetes 側も埋まりました。HorizontalPodAutoscaler と `kubectl top`、OIDC のサインインと監査ログ、Indexed・インデックスごとの再試行・`podFailurePolicy`・`successPolicy`・`suspend`・期限・TTL を備えた Job、readiness・liveness・startup プローブと `preStop`・猶予付きの終了、ノードポートでの `sessionAffinity: ClientIP` と `externalTrafficPolicy`、`/openapi/v2`、`exec -it` のシェルのパラメータ展開・算術展開・`test`・`printf` です。さらに akv に TLS、etcd の認証と RBAC、etcd が復元できる bbolt 形式のスナップショット、分割されたスナップショット転送が加わり、フェデレーションは高可用になり、重み・トポロジー・遅延による宛先クラスタの選択、クラスタをまたぐヘッドレスサービスと SRV、クラスタをまたぐ TCP と UDP、クラスタをまたぐ呼び出しへの egress ポリシー、メンバーが生成し更新と失効ができるゲートウェイ鍵、プル型のメンバーが入りました。その前に、コンテナイメージの中のプログラムが Service を名前で見つけ、Unix ソケットで通信できるようになりました。どのイメージのコンテナにも kubelet と同じ形の `/etc/resolv.conf`（`dnsPolicy`、`dnsConfig`）、`hostAliases` を含む `/etc/hosts`、足りなければ `nsswitch.conf` が用意され、ノードローカルのネームサーバー `169.254.20.10` への UDP や TCP の問い合わせにはクラスタ DNS が答えるので、静的・動的リンクの glibc、`getent`、Rust の `TcpStream::connect("web:80")` が Service、ヘッドレス Service、ExternalName、SRV と PTR のレコードを解決します。`akd` が `--dns` なしで動いていても、カーネルノード上の AgentScript の Pod が Service を名前で見つけられるようになりました。AF_UNIX のストリーム、データグラム、seqpacket のソケットはパスと抽象名前空間で使え、`socketpair`、`SCM_RIGHTS`、`SCM_CREDENTIALS`、`SO_PEERCRED` があります。`eventfd`、`timerfd`、`signalfd` は `epoll` に入れられ、`127.0.0.1`、`::1`、Pod 自身のアドレスが Pod のネットワーク名前空間の中でつながるようになりました。その前に、カーネルの Linux 層で一般的なコンテナイメージが動くようになりました。どのアドレス空間でも下半分はすべてユーザープログラムのもので、カーネルは上位半分の別名に置かれ、Linux の KPTI と同じくカーネルへの出入りのたびに CR3 を切り替えるので、busybox のような 0x400000 にリンクされた非 PIE のプログラムも読み込めます。Linux のスレッドはカーネルスレッドとしてノードのすべての CPU で動き（pthread、Rust の `std::thread`、タイムアウト付きの futex）、パイプラインのプロセスは同時に動きます。シグナルは Linux のシグナルフレームと `rt_sigreturn` でハンドラに届き、Pod を削除すると 1 番のプロセスに SIGTERM を送り、猶予期間を過ぎたら SIGKILL します。TCP と UDP のソケットは Pod 自身のネットワーク名前空間にあるので、`containerPort` を持つイメージの Pod が Service、NetworkPolicy、`services/proxy`、`kubectl port-forward` の後ろでサービスを提供できます。動的リンクのプログラムはイメージ自身の `ld.so` で読み込まれ、`/proc`、`/dev`、`/etc/hosts` もプログラムが期待する形になっています。その前に、OCI イメージ、Pod ごとのネットワーク名前空間とデュアルスタックのクラスタ、フェイルオーバーを越えて状態が残るモデル・ハーネス、カーネルのパラノイドな入口、受付 Webhook と外部 CSI ドライバが一緒に入りました。さらにその前に、エージェント・ハーネス、エージェントのランタイム、マルチコアのカーネル、カーネルのメモリ管理とユーザーモード、マルチクラスタフェデレーションが一緒に入りました。さらにその前に、akv の etcd v3 gRPC API、変更されたオブジェクトだけを記録しレプリカをオンラインで追加・削除できる高可用、暗号化されたホスト間の Pod ネットワーク、`exec -it` のシェルのパイプとジョブ制御、CI でのクイックスタートの全コマンドの実行が入りました。さらにその前に、コントロールプレーンの高可用の akv への移行、`kubectl exec -it` の本物の端末、ホストをまたぐ Pod ネットワーク（VXLAN オーバーレイ）、対話型の `exec`/`attach`、Raft による強い整合性のストレージが入りました。

## ライセンス

[Apache-2.0](LICENSE)
