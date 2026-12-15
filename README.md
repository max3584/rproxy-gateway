# rproxy-gateway

[![CI](https://github.com/max3584/rproxy-gateway/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/max3584/rproxy-gateway/actions/workflows/ci.yml)
[![e2e](https://github.com/max3584/rproxy-gateway/actions/workflows/e2e.yml/badge.svg?branch=main)](https://github.com/max3584/rproxy-gateway/actions/workflows/e2e.yml)
[![cargo-deny](https://github.com/max3584/rproxy-gateway/actions/workflows/deny.yml/badge.svg?branch=main)](https://github.com/max3584/rproxy-gateway/actions/workflows/deny.yml)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/max3584/rproxy-gateway/badge)](https://scorecard.dev/viewer/?uri=github.com/max3584/rproxy-gateway)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![Renovate](https://img.shields.io/badge/renovate-enabled-brightgreen?logo=renovatebot)](https://github.com/max3584/rproxy-gateway/issues?q=is%3Aissue+is%3Aopen+%22Dependency+Dashboard%22)

English: [README.en.md](README.en.md)

はじめての方は [docs/GUIDE.md](docs/GUIDE.md)（設定説明書：入れ方、Gateway とルートの書き方、HTTPS、L4、rproxy の CRD、運用、困ったとき）。

[rproxy](https://github.com/max3584/rproxy-api) の Kubernetes コントローラ。Gateway API（v1.6、standard channel）のリソースを rproxy のルールにして、rproxy の制御 API（ルールセット、`PUT /rulesets/{name}`）で反映する（max3584/rproxy-api#28、設計は rproxy-api の docs/DESIGN-v0.4.md 3.）。

- rproxy は Kubernetes の API を知らない。このコントローラと rproxy は制御 API（rproxy-api の `docs/openapi.json`）だけでつながる。rproxy v0.4.0 以降（`features.rulesets`）が要る。
- 最初のリリースは rproxy v0.4.0 と一緒に出す（マイルストーン v0.4.0）。

## できること

| リソース | rproxy |
|---|---|
| `GatewayClass`（`controllerName: rproxy.max3584.net/gateway-controller`） | `Accepted`、`supportedFeatures` |
| `Gateway` のリスナー `HTTP`・`HTTPS`・`TLS`（Passthrough / Terminate）・`TCP`・`UDP` | (プロトコル, アドレス, ポート) ごとに 1 つのルール。同じポートのリスナーはまとめる。`spec.addresses`、`infrastructure`、クライアント証明書の検証（`tls.frontend`）、backend へのクライアント証明書（`tls.backend`） |
| `ListenerSet` | Gateway のリスナーに足す（`allowedListeners`） |
| `HTTPRoute`・`GRPCRoute` | `http.routes`（path・header・query・method の一致、Gateway API の優先の順）、ヘッダの書き換え（`add` も）、リダイレクト（301〜308）、URL・Host の書き換え、CORS、ミラー、retry、タイムアウト、backendRef ごとのフィルタ、重み、h2c の backend、`RproxyMiddleware`（ExtensionRef） |
| `BackendTLSPolicy` | backend への TLS（CA・SNI・SAN） |
| `TLSRoute`・`TCPRoute`・`UDPRoute` | `tls.routes`（SNI、名前ごとに Pod の `targets`）、`targets` |
| `ReferenceGrant` | ほかの namespace の Service・Secret |
| backend | EndpointSlice の Pod の IP（rproxy が振り分けとヘルスチェックをする） |
| 状態 | Gateway・リスナー・ルートの `Accepted`・`Programmed`・`ResolvedRefs`（rproxy のルールの `conditions` から） |
| `RproxyMiddleware`・`RproxyPolicy`・`RproxyRule`（`rproxy.max3584.net/v1beta1`。v0.4.4 までの `v1alpha1` も同じ形で使える（非推奨）） | Gateway API にない設定（ミドルウェア、L4 の制限・帯域・GeoIP・受け身のヘルスチェック・中継の時間切れ（`idleTimeout`・`halfCloseTimeout`）、ルールそのもの） |
| `RproxyGatewayParameters`（GatewayClass・Gateway の `parametersRef`） | managed の rproxy の形を Gateway ごとに（replicas、PDB、resources、Pod・Service の設定、rproxy の性能の設定、HTTP の接続の上限（`rproxy.http`：`http2MaxStreams`・`writeStall`・`upgradedIdle` など）、転送先への TLS の鍵交換（`rproxy.tlsClient`）、前段の PROXY protocol を読む `proxyProtocol`（[docs/PLATFORM.md](docs/PLATFORM.md)）） |
| 移行（`--migrate-to`） | Ingress と Traefik の IngressRoute・IngressRouteTCP・IngressRouteUDP・Middleware・TLSOption を読む（[docs/MIGRATION.md](docs/MIGRATION.md)） |

決めごとと変換の表は [docs/DESIGN.md](docs/DESIGN.md)。Gateway API の conformance の結果は [docs/CONFORMANCE.md](docs/CONFORMANCE.md)。テナントの分け方・既定で止めているもの・権限は [docs/SECURITY.md](docs/SECURITY.md)。v0.4 の系列のパッチで足していく Kubernetes での運用（Gateway ごとの rproxy の設定、Kustomize、UI）の設計は [docs/DESIGN-v0.4.x.md](docs/DESIGN-v0.4.x.md)。Gateway のアドレスをプラットフォーム（MetalLB・kube-vip・Cilium・クラウドのロードバランサ・NodePort + 自前の L4・fleet の keepalived）で用意する書き方は [docs/PLATFORM.md](docs/PLATFORM.md)。

## 入れ方

```bash
# Gateway API の CRD（standard channel。HTTPRoute の retry を使うなら experimental-install.yaml）
kubectl apply --server-side -f https://github.com/kubernetes-sigs/gateway-api/releases/download/v1.6.3/standard-install.yaml
# コントローラ（CRD、RBAC、GatewayClass rproxy）
helm install rproxy-gateway oci://ghcr.io/max3584/charts/rproxy-gateway -n rproxy-gateway-system --create-namespace
```

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: web, namespace: default}
spec:
  gatewayClassName: rproxy
  listeners:
    - {name: http, port: 80, protocol: HTTP}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: app, namespace: default}
spec:
  parentRefs: [{name: web}]
  hostnames: [app.example.com]
  rules:
    - backendRefs: [{name: app, port: 8080}]
```

- 既定（managed）では、Gateway ごとに rproxy の Deployment と `LoadBalancer` の Service を Gateway の namespace に作る（`managed.serviceType`、`managed.replicas`）。Gateway の `spec.infrastructure` のラベル・注釈と `spec.addresses`（Service の `externalIPs`）を使う。
- Gateway ごとの rproxy の形（replicas・resources・PDB・Service の設定など）は `RproxyGatewayParameters` を Gateway の namespace に書き、`spec.infrastructure.parametersRef` で指す。全 Gateway の既定と、Gateway に許す項目（`policy`）は chart の `managed.parameters`（GatewayClass の参照）。v0.4.1 から `helm upgrade` するときは、先に CRD を入れる（`helm upgrade` は新しい CRD を入れない）：`kubectl apply --server-side -f https://github.com/max3584/rproxy-gateway/releases/download/v<版>/rproxy.max3584.net.yaml`。v0.4.4 からは、CRD を当てると `v1beta1` が使えるようになる（当てなくても `v1alpha1` のまま動く。[docs/DESIGN-v0.4.x.md](docs/DESIGN-v0.4.x.md) の 11.4）。

```yaml
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyGatewayParameters
metadata: {name: web, namespace: default}
spec:
  replicas: 3
  pod: {resources: {rproxy: {requests: {cpu: 500m, memory: 128Mi}}}}
---
# Gateway の spec に
#   infrastructure: {parametersRef: {group: rproxy.max3584.net, kind: RproxyGatewayParameters, name: web}}
```
- 管理 UI（[TCP-UDP-rproxy-ui](https://github.com/max3584/TCP-UDP-rproxy-ui) の chart。別に入れる）に Gateway の rproxy を読むだけで見せるには、chart の `ui.namespace` に UI の namespace を書く。コントローラがそこに Secret `rproxy-ui-discovery`（rproxy の Pod・CA の証明書・読むだけのトークン）を書く。rproxy v0.4.2 はトークンファイルの変化を読み直すので、`ui.namespace` を決めても・Gateway を見せる／隠しても Pod は入れ替わらない（UI に載るのは Pod が UI 用のトークンを受け付けてから。1〜2 分。古い rproxy のイメージでは Pod が 1 回入れ替わる）。見せない Gateway は parameters の `ui: {visible: false}`（[docs/SECURITY.md](docs/SECURITY.md) の「UI に見せる」）。
- コントローラは既定で 2 レプリカ。Lease でリーダーを選び、1 つだけが反映する（docs/DESIGN.md の「冗長化」）。
- `fleet.enabled=true` では、chart の DaemonSet（`hostNetwork: true`）の rproxy がすべての Gateway を受け持つ。`fleet.listen: addresses`（既定は `wildcard`。rproxy v0.4.3 の `listen_freebind`）で、`spec.addresses` を持つ Gateway は自分のアドレス（`managed.addressCIDRs` の内）でだけ待ち受ける：アドレスが違えば同じポート（443 など）を別の Gateway が使え、ノードにまだアドレスがなくても待ち受ける（アドレスを置くのは MetalLB・kube-vip・keepalived・クラウドの LB など。[docs/DESIGN-v0.4.x.md](docs/DESIGN-v0.4.x.md) の 12.）。同じアドレス（かワイルドカード）の同じポートは古い Gateway が持つ。止まるときは `fleet.shutdown.delay`（既定 5 秒）受け付けを続け、`fleet.shutdown.drain`（既定 25 秒）まで今の接続を待つ。前に置くロードバランサ・VIP のヘルスチェックを `https://<ノード>:9443/readyz`（止まり始めると 503）に向け、それがノードを外すまでの時間より delay を長くする。アドレス（VIP）は rproxy-gateway では持たない（v0.4.4 の `fleet.vip` は v0.4.5 で外した）。keepalived・自前の L4・fleet の Pod を選ぶ Service の書き方は [docs/PLATFORM.md](docs/PLATFORM.md) の「fleet」。rproxy v0.4.20 は組を 1000（`RPROXY_MAX_RULESETS`）、ルールを 10000（`RPROXY_MAX_RULES`）まで持つので、Gateway がそれを超えると後の Gateway が `Programmed: False`（`409 limit`）になる。`fleet.extraEnv` で rproxy に環境変数を渡して上げる（[docs/DESIGN.md](docs/DESIGN.md) の「rproxy の置き方」）。
- chart の値は [charts/rproxy-gateway/values.yaml](charts/rproxy-gateway/values.yaml)。コントローラの設定は ConfigMap `rproxy-gateway-config`（`RPROXY_GATEWAY_*` の環境変数）にして渡す（`controller.extraArgs` は引数のままで、ConfigMap より強い）。

### 対応する版

Kubernetes 1.26 以上（chart の `kubeVersion`。確かめているのは 1.26〜1.37.x、新しい版は毎週の互換性テストで足していきます）と、Gateway API v1.0 以上の CRD で動きます（v1.0・v1.1 は下の制限つき）。下の組み合わせは、互換性テスト（毎週月曜に自動で、手動では `gh workflow run e2e.yml -f compat=true`）で e2e が通ることを確かめています。組み合わせは実行のたびにその時点のリリースから作るので、新しい Kubernetes（最新のパッチと次のマイナーの beta・rc）と Gateway API が出ると次の実行に入ります。v1.5 と v1.6（直近 2 つ）は conformance の core も通ります。

| Gateway API の CRD | 必要な Kubernetes（CRD の検証の都合） | 確かめた組み合わせ |
|---|---|---|
| v1.0 | — | k8s 1.37。Gateway の `infrastructure.parametersRef` が v1.1 からなので、Gateway ごとの RproxyGatewayParameters は使えない（GatewayClass の parametersRef は使える） |
| v1.1 | — | k8s 1.37。conformance の GRPC の 3 つの試験は、v1.1 の試験の道具の不具合（並べて走る試験で GRPC の接続を共有し、最初に終わった試験が閉じる。v1.2 で直った）で落ちる。要求は正しい転送先に届いている（[#61](https://github.com/max3584/rproxy-gateway/issues/61)） |
| v1.2・v1.3・v1.4 | 1.26 以上（chart の下限） | k8s 1.26〜1.30（v1.4。1.26〜1.28 は v1.2 も）、1.37（v1.2〜v1.4） |
| v1.5 | 1.31 以上（`isIP`） | k8s 1.31・1.37 |
| v1.6 | 1.32 以上（`dns1123Label`） | k8s 1.32〜1.37 |
| v1.7.0-rc.1 | — | k8s 1.37 |

chart の範囲より古い Kubernetes も、試験のときだけ `kubeVersion` を外して確かめています（記録だけ）：1.23〜1.25 は PodDisruptionBudget の `unhealthyPodEvictionPolicy`（1.26 から）を断られ、replicas が 2 以上の Gateway に PodDisruptionBudget ができません（e2e はそこで止まり、その後は確かめていません。conformance は通ります）。1.22 は Gateway API の CRD が入りません。

次のマイナーの Kubernetes 1.38.0-beta.0 の API サーバは、Gateway API v1.7.0 の Gateway の CRD を断ります（`addresses[].routability` の CEL の規則が見積もりのコストの上限を超える。上流の問題で、rproxy-gateway を入れる前に止まる。[#125](https://github.com/max3584/rproxy-gateway/issues/125)）。互換性テストではこの組み合わせを既知の上流の問題として記録しています。

古い CRD では、TCPRoute・UDPRoute（v1.6 より前は `v1alpha2`）、TLSRoute（v1.4 は `v1alpha3`）、ReferenceGrant（v1.4 は `v1beta1`）を、API サーバが出している版で読み書きします。CRD は `experimental-install.yaml` を勧めます（TCPRoute・UDPRoute と HTTPRoute の retry のため）。

### Helm を使わずに入れる（kubectl・Kustomize）

リリースに、chart から描いたマニフェストを付けている：`install.yaml`（managed）、`install-fleet.yaml`（fleet）、`crds.yaml`（rproxy の CRD だけ。GitOps で CRD を先に当てるとき）。どれも Gateway API の CRD は含まない。

```bash
kubectl apply --server-side -f https://github.com/max3584/rproxy-gateway/releases/download/v<版>/install.yaml
```

Kustomize では [config/default](config/default)（fleet は [config/fleet](config/fleet)）を base にする。コントローラの設定は `rproxy-gateway controller --help` の `RPROXY_GATEWAY_*` で、`configMapGenerator` の `behavior: merge` で変える（ConfigMap の名前にハッシュが付くので、変えるとコントローラが入れ替わる）。例は [config/samples](config/samples)（イメージのダイジェスト固定、managed の replicas、コントローラ 1 台、クラスの既定の `RproxyGatewayParameters`（chart の `managed.parameters`））。

```yaml
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
resources:
  - github.com/max3584/rproxy-gateway//config/default?ref=v<版>
configMapGenerator:
  - name: rproxy-gateway-config
    namespace: rproxy-gateway-system
    behavior: merge
    literals: [RPROXY_GATEWAY_REPLICAS=2]
```

- `config/` は chart の既定の値を `scripts/render-config.sh` で描いたもの（手で直さない。CI が chart との食い違いを見つける）。
- RBAC の形が変わる値（`controller.watchNamespaces` の namespace ごとの Role）や、chart がほかの物を足す値（`migration.createIngressClass`、`rbac.admissionPolicy.enabled` の ValidatingAdmissionPolicy）は Helm で入れる。

## 可用性（`managed.replicas` が 2 以上）

rproxy の Pod は、コントローラがルールセットを反映してから Ready になり（readiness gate）、止まるときは SIGTERM の後 15 秒（`managed.shutdown.delay`）受け付けを続けながら `/readyz` で Service から外れ、そのあと待ち受けを閉じて今の接続の終わりを 25 秒（`managed.shutdown.drain`）まで待つ（rproxy v0.4.1。古い rproxy のイメージでは preStop 15 秒）。`managed.preStopSeconds` は 0.4.2 から既定で未設定。0.4.1 で値を書いていた場合はその preStop がどの Pod にも付き、delay と drain はその後に続く（要らなければ値を消す）。Gateway ごとに PodDisruptionBudget と、ノードへの分散が付く（docs/DESIGN.md の「rproxy の可用性」）。

形ごとのプラットフォームの書き方（MetalLB L2・BGP + BFD・kube-vip・Cilium・クラウド・NodePort + HAProxy・ClusterIP）は [docs/PLATFORM.md](docs/PLATFORM.md)。

受け入れテスト（kind 1+3 ノード、`managed.replicas=2`、HTTP・HTTPS・TCP を 100 ms ごとに新しい接続で）の、通らなかった最も長い間（秒）：

| 形（`TOPOLOGY`） | Pod の削除 | 告知するノードの Pod の削除 | drain | rollout restart | ノードが止まる |
|---|---|---|---|---|---|
| v0.4.0（MetalLB L2、Local） | 1.2 | 10.2〜14.9 | 2.0（drain 32.9 秒） | 10.8〜13.5 | 5.6 |
| MetalLB L2、`Local`（既定） | 0.2 | 0.3 | 1.2（drain 16.5 秒） | 0.2 | 7.8 |
| MetalLB L2、`Cluster` | 0.2 | 0.2 | 0.2 | 0.2 | 9.0（約 59 秒まで一部が落ちる） |
| MetalLB BGP + ECMP（BFD）、`Local` | 3.5 | — | 2.3 | 2.3 | 3.3 |
| MetalLB BGP + ECMP（BFD）、`Cluster` | 0.2 | — | 0.2 | 0.1 | 13.3（約 60 秒まで一部が落ちる） |
| NodePort + 自前の L4（HAProxy）、`Local` | 0.2 | — | 2.2 | 2.2 | 6.4 |
| NodePort + 自前の L4（HAProxy）、`Cluster` | 0.1 | — | 0.1 | 0.2 | 20.2（約 63 秒まで一部が落ちる） |

- **既定（LoadBalancer、`externalTrafficPolicy: Local`）を勧める**。クライアントの IP が rproxy に届き、Pod の入れ替え（削除・drain・rollout）の途切れは 1 秒ほどまで。MetalLB L2 は告知するノードを移すときに、その瞬間の接続を 1 つ落とすことがある（drain の 1.2 秒）。ノードが止まったときは、ロードバランサがノードの死を見つけるまで（MetalLB L2 の memberlist で 5〜8 秒）。
- **`Cluster`** は Pod の入れ替えではほぼ途切れない（どのノードも ready な Pod に送る）が、クライアントの IP は届かず、ノードが止まると、そのノードの Pod が endpoint から外れるまで（ノードが NotReady になるまで、40〜50 秒）一部の接続が落ち続ける。
- **BGP + ECMP**：`Local` では、MetalLB が終了中の Pod のあるノードの経路を Pod が消えてから取り下げる（FRR モードで 3〜4 秒かかる）ので、その間の分が落ちる（3〜4 秒）。計画した入れ替えでほぼ 0 にしたいなら `Cluster`（ノードが止まったときの尾は上と同じ）。BFD でノードの死は 1 秒ほどで経路から外れる。BGP の収束はネットワークの側の設定（BFD、タイマー）で決まるので、受け入れテストの `bgp` は測って記録するだけ（途切れで失敗にしない）。
- **NodePort と自前の L4 のロードバランサ**：`Local` では、ロードバランサは rproxy が止まってからでないとノードを外せない（NodePort には `healthCheckNodePort` がない）ので、止まる瞬間の接続が落ちる（2 秒ほど）。ロードバランサが Service の `healthCheckNodePort` を見られるなら `LoadBalancer` 型にするとよい（終了中の Pod だけのノードは失敗を返すので、rproxy が受け付けを続けている間に外れる）。
- ノードが止まったとき、そのノードの **backend** の Pod も、ノードが NotReady になるまで EndpointSlice に残る（どの形でも、表の値の後ろに 40〜60 秒の一部の失敗が続くことがある）。v0.4.5 からコントローラはすべての backend に rproxy の受け身のヘルスチェック（`outlier_detection`）と短い接続の時間を付けるので、その Pod は数回の失敗で外れる。HTTPRoute の転送先には応答ヘッダまでの時間 30 秒も付く（chart の `backends`。Gateway・リスナー・Service ごとには RproxyPolicy の `outlierDetection`・`connectTimeout`・`responseTimeout` が勝つ。[docs/DESIGN-v0.4.x.md](docs/DESIGN-v0.4.x.md) の 13.）。backend 自身も preStop で止まるようにする（受け入れテストの backend は 5 秒。ないと drain ごとに 1〜3 秒落ちる）。

## コマンド

| コマンド | 内容 |
|---|---|
| `rproxy-gateway controller` | コントローラ（フラグは `--help`。すべて `RPROXY_GATEWAY_*` の環境変数でも指定できる） |
| `rproxy-gateway certsync` | rproxy の Pod の中で、ボリュームの証明書のファイルが揃ったかをコントローラに答える（API は使わない） |
| `rproxy-gateway crds` | 自前の CRD の YAML を出す（chart の `crds/` と同じ） |
| `rproxy-gateway render -f <files>` | マニフェストからルールセットを描く（クラスタも rproxy も要らない。移行の下見にも） |

## 開発

```bash
cargo build
cargo test                                   # 単体テスト（偽の rproxy を含む）
RPROXY_BIN=/path/to/rproxy-api cargo test --test rproxy   # 本物の rproxy（v0.4、ルールセット）で
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

- e2e（`scripts/e2e.sh`）と conformance（`scripts/conformance.sh`）は kind で動く（Docker が要る。CI の `e2e` ワークフロー）。rproxy は rproxy-api の master（手動の実行ではほかの ref も）からビルドする。
- 受け入れテスト（`scripts/acceptance.sh`、手動の `acceptance` ワークフロー）：公開した chart とイメージを、ノード 4 つの kind・MetalLB・cert-manager に入れ、通信を流し続けながら冗長化・証明書の更新・状態の復旧を測る。

## セキュリティ

脆弱性は公開の issue ではなく、GitHub の非公開の脆弱性報告で知らせてください（[SECURITY.md](SECURITY.md)）。CodeQL の静的解析（`.github/workflows/codeql.yml`）を pull request ごとと毎週、OpenSSF Scorecard（`.github/workflows/scorecard.yml`）を毎週回す。

## ライセンス

MIT（[LICENSE](LICENSE)）
