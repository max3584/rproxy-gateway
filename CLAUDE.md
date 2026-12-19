# CLAUDE.md — rproxy-gateway

rproxy（`../rproxy-api`）の Kubernetes Gateway API コントローラ（Rust / kube-rs）。Gateway API のリソースを rproxy のルールセットにして、rproxy の制御 API で反映する。設計は rproxy-api の `docs/DESIGN-v0.4.md` 3.（#28）と 14.（決めたこと）。管理 UI は `../TCP-UDP-rproxy-ui`。3 つのリポジトリを同じフォルダに置いて一緒に扱う。

## コマンド

```bash
cargo build
cargo test                    # 単体テスト
cargo clippy --all-targets -- -D warnings
cargo fmt --check             # rustfmt.toml（タブ、幅 140）
RPROXY_BIN=.../rproxy-api cargo test --test rproxy   # 本物の rproxy（v0.4、ルールセット）で。CI の e2e の real rproxy ジョブ
cargo run -- crds > charts/rproxy-gateway/crds/rproxy.max3584.net.yaml   # CRD を変えたら（テストが食い違いを見つける）
cargo run -- render -f manifests.yaml                # クラスタなしでルールセットを描く
scripts/render-config.sh      # chart を変えたら・版を上げたら config/（Kustomize の base）を描き直す（CI の config (kustomize) が食い違いを見つける）
scripts/e2e.sh                # kind での e2e（Docker が要るので CI のランナーの VM で。手元にはない）
scripts/conformance.sh        # Gateway API の conformance（同上）
cargo +nightly fuzz run --debug-assertions render -- -max_total_time=60   # ファジング（fuzz/。下の「ファジング」）
scripts/acceptance.sh         # 受け入れテスト（同上。手動の acceptance ワークフローだけ。SOURCE=published|checkout、TOPOLOGY=l2-local|l2-cluster|bgp|nodeport-lb）
```

## 構成

- `src/render/`：変換（純粋な関数。`World` のスナップショット → `GatewayPlan`）。`http.rs`（HTTPRoute）、`l4.rs`（TLS・TCP・UDP）、`policy.rs`（RproxyPolicy・RproxyRule）、`params.rs`（RproxyGatewayParameters の参照・検証・合わせ方。docs/DESIGN-v0.4.x.md の A）、`migrate.rs`・`traefik_mw.rs`（Ingress・Traefik。ルーターのルール・ミドルウェア・TLS の対応づけは rproxy-api の crate `rproxy-traefik`（`rproxy-traefik-convert` と同じ実装。Cargo.toml で rproxy-api の git のタグを指す）を呼び、ここには Kubernetes 側（Secret・Service・namespace・ReferenceGrant）だけを書く。変換そのものを直すときは rproxy-api の crate を直してタグを上げる）、`backends.rs`（EndpointSlice）、`hostname.rs`、`status.rs`
- `src/controller/`：watch（`cache.rs`）、反映のループと `sync_pod`（`mod.rs`）、状態（`status.rs`）、rproxy の配置（`provision.rs`）、CA・トークンの Secret（`bootstrap.rs`）、UI に見せる発見の Secret と UI 用のトークン（`ui.rs`。`--ui-namespace`）。`tests.rs` は制御 API の文書どおりの偽の rproxy
- `src/rproxy/`：制御 API のクライアントと形。`src/certsync.rs`：rproxy の Pod の中で証明書をファイルにする
- `charts/rproxy-gateway/`：Helm chart（`crds/` は `rproxy-gateway crds` の出力。コントローラの設定は ConfigMap `rproxy-gateway-config` の `RPROXY_GATEWAY_*`）。`config/`：chart から描いた Kustomize の base（`default`・`fleet`・`crd`）と `samples/`（手で書く overlay の例）。`Dockerfile`（コントローラ）、`Dockerfile.rproxy`（rproxy）は Alpine で、Alpine のジョブが作った musl のバイナリを入れる。`FROM` はタグと digest で固定する（`alpine:3.24@sha256:…`、`test/stress/Dockerfile` も。Scorecard の Pinned-Dependencies）。digest は Renovate（`renovate.json` の dockerfile の `pinDigests`）が上げる
- 利用者向けの設定説明書（やりたいことごとの手順と YAML、運用、困ったとき）は docs/GUIDE.md。設定・挙動を変えたらここも直す
- 決めごとは docs/DESIGN.md、移行は docs/MIGRATION.md、conformance の結果は docs/CONFORMANCE.md、プラットフォームでのアドレスの用意（MetalLB・kube-vip・Cilium・クラウド・NodePort + L4・fleet の keepalived など）は docs/PLATFORM.md（どれも日本語・英語）

## ファジング

`fuzz/` は cargo-fuzz の別の crate（自分の `Cargo.toml`・`Cargo.lock`・ワークスペース。nightly が要るのでリポジトリの直下の cargo build・test・deny には入らない）。権限の低い利用者が書ける入力を読むところをターゲットにする：

- `render`：マニフェスト（YAML・JSON）を `World::read_manifests` で読み、Gateway ごとに `render_gateway`（既定の設定と、Ingress・Traefik の移行・新しい機能のない rproxy の設定の 2 通り）。ルールが直列化できることと、2 回描いて同じになること（違うと反映のたびに PUT し直す）を確かめる
- `traefik_middleware`：Traefik の `Middleware` の spec（`traefik_mw::convert`、rproxy-api の `rproxy-traefik`）と、その結果の `validate::middleware`
- `validate`：`match` の式・正規表現・ヘッダの名前と値・ミドルウェア（RproxyMiddleware、フィルタ）の検査（`render::validate`）と `supported`
- `hostname`：ホスト名の照合・共通部分・`effective`（`render::hostname`）。関数どうしの関係（共通部分は両方に含まれる、など）も確かめる。Gateway API のホスト名の形（CRD の pattern）でないものは除く
- `pem`：`certificateRefs`・CA の Secret の PEM（`pem::check_pair`・`check_certs`）と、そこから作るファイル

種の入力は `fuzz/seeds/<target>/`（`python3 fuzz/gen_seeds.py` で作り直す。docs/GUIDE.md の YAML と `src/render/tests.rs` のマニフェストを使う）。ターゲットを足したら `fuzz/Cargo.toml` の `[[bin]]` と種を足す。CI：

- `fuzz.yml`：PR（`src/`・`fuzz/` などを変えたもの）と main への push で、ターゲットごとに 90 秒（matrix）。長い実行のコーパスを読むだけ
- `fuzz-long.yml`：毎週と手動（`-f seconds=`、既定 3600）。ターゲットごとに 1 時間。**`max-parallel: 3` より増やさない**（アカウントの同時実行のジョブ 20 をリポジトリ全部で分けている。dtls13 の長いファジングがほかの CI を止めた、dtls13 の PR #43）。コーパスは actions/cache（`fuzz-corpus-<target>-`）に入れる
- どちらも nightly・ASan・debug assertions で `fuzz-build.yml` が 1 回ビルドし（`scripts/fuzz.sh`）、ランナーの VM で動かす。落ちた入力は成果物 `fuzz-crash-<target>`。必須のチェックではない
- 落ちたら原因を直し、その入力を単体テストに足す。手元では ASan が zig の shim でリンクできないことがあるので `cargo +nightly fuzz build -s none --debug-assertions`
- `.clusterfuzzlite/`：同じターゲットを ClusterFuzzLite（OSS-Fuzz の道具）でビルドする設定。CI では使わない（OSS-Fuzz の `helper.py build_fuzzers --external` で手元で動かすときと、OpenSSF Scorecard の Fuzzing の検出のため。Scorecard は Rust の cargo-fuzz を OSS-Fuzz・ClusterFuzzLite の設定でしか見つけない）。`Dockerfile` は OSS-Fuzz の `base-builder-rust`（Alpine の例外）で、タグと digest で固定する
- 書式：`fuzz/fuzz_targets/*.rs` も CI の fmt が `rustfmt --edition 2024 --check` で確かめる（`cargo fmt` は別のワークスペースを見ない）

## 約束

- rproxy とは制御 API（rproxy-api の `docs/openapi.json`）だけでつながる。rproxy のコードや DB を直接使わない。例外は Traefik からの変換の crate `rproxy-traefik`（rproxy の本体ではなく、rproxy-api のリポジトリにある変換だけのライブラリ。`deny.toml` の `allow-git` もこの 1 つだけ）。制御 API に足りないものがあれば rproxy-api に issue を立てる。
- `Cargo.lock` はコミットしている。CI・イメージのビルドは `--locked`。依存を変えたら `Cargo.lock` も同じ PR に入れる。Renovate は cargo を `rangeStrategy: update-lockfile` で更新する。
- `deny.toml` と `.github/workflows/deny.yml`（`cargo deny --locked check`）：RustSec の勧告、ライセンス、取得元を、依存を変える PR と毎日確かめる（必須のチェックではない）。直せない勧告は `advisories.ignore` に理由と外す条件を書いて足す。
- CI の実行環境：ジョブは Alpine のコンテナ（`container: alpine:3.24`）で動かし、Debian / Ubuntu の重いイメージは使わない（rproxy-api と同じ）。最初のステップで `apk add` する（`actions/checkout` には git、`actions/cache`・`rust-cache` には GNU の tar と zstd、`run:` を bash で動かすには bash が要る）。コンテナの中では `$RUNNER_TEMP`・`$GITHUB_WORKSPACE` を使う。例外は 2 つで、ランナーの VM（ubuntu-latest）で直接動かす：kind を使うジョブ（e2e・conformance。kind がノードを Docker のコンテナとして作る。そこでは Rust をビルドせず、Alpine のジョブが作ったバイナリを使う）と、ファジング（fuzz.yml・fuzz-long.yml・fuzz-build.yml。Rust の AddressSanitizer は glibc のターゲットにしかなく、musl では使えない）。
- 必須のチェックはジョブの `name:` で照合するので、名前を変えない。必須のチェックはジョブが main に入ってから足す（先に足すとほかの PR が止まる）。
- 利用者向けの文書は日本語と英語の両方がある（日本語は `README.md`・`docs/*.md`、英語は `README.en.md`・`docs/en/`）。片方を変えたら、同じ PR でもう片方も直す。文書を足したら英語版も作り、互いの先頭のリンクを揃える。
- コミットのメッセージと PR は日本語（rproxy-api と同じ形：`feat: ...`、`fix: ...`、`docs: ...`、`ci: ...`、`chore: ...`）。PR にはマイルストーン（いまは v0.4.0）を付ける。
- PR のブランチに追加で push する前に、その PR がまだ開いているか（`gh pr view <n> --json state`）を確かめる。マージ後に push したコミットは main に入らない。
- e2e・conformance は rproxy-api の master（`RPROXY_REF`、手動の実行ではタグやブランチも指定できる）から rproxy をビルドする。rproxy v0.4.0 が出たら、そのタグに固定するか考える。
- managed の rproxy の Pod・Service の形（終わり方（preStop・`RPROXY_SHUTDOWN_*`）、readiness gate、プローブ、PDB、externalTrafficPolicy）を変えたら、受け入れテストをブランチから回す（`gh workflow run acceptance.yml --ref <branch> -f source=checkout -f topology=<形>`）。replicas が 2 以上では Pod の削除・drain・rollout restart・parameters の変更の途切れが `GAP_LIMIT`（既定 3 秒）を超えると失敗する（l2-local・l2-cluster・nodeport-lb。`bgp` とノードの喪失は CNI・ロードバランサ・ネットワークの側の時間なので記録だけ）。
- UI（C）を変えたら受け入れテストを `-f source=checkout -f ui=true -f ui_ref=<UI のブランチ> -f scenarios=u` で回す（UI の chart とイメージを UI のリポジトリから作り、同梱の MariaDB で入れる。シナリオ u：発見の Secret、UI の見るだけの表示と 409、UI のトークンの 200 / 403、利用量の行、UI と MariaDB の Pod の再起動でデータが残ること。時間は記録だけ）。
- アドレス（VIP）を用意して移すのはプラットフォームの仕事で、rproxy-gateway には組み込まない（v0.4.4 の `fleet.vip` は v0.4.5 で外した。docs/DESIGN-v0.4.x.md の 7.）。rproxy-gateway は rproxy を正しいアドレスで待ち受けさせるだけにし、プラットフォームの書き方は docs/PLATFORM.md に足す。chart の `fleet.vip` は `fail` で止める（`templates/config.yaml`）。
- 変換を変えたら、rproxy が受け付けるか（`tests/rproxy.rs`）と conformance の結果（docs/CONFORMANCE.md）も確かめる。`SUPPORTED_FEATURES`（`src/controller/mod.rs`）と `scripts/conformance.sh` の `FEATURES` を揃える。
- 互換性テスト（e2e.yml の `compat`。毎週月曜と手動の `-f compat=true`）の組み合わせは `scripts/compat-matrix.py` が実行のたびに作る（Kubernetes は chart の `kubeVersion` から最新のパッチと次のマイナーの beta・rc まで、Gateway API は v1.0 から次の rc まで、chart の範囲より古いものは `FLOOR`）。kind がまだ出していないノードのイメージは `node-images` が作って GHCR（`kind-node`）に置く。新しい Gateway API の CRD がもっと新しい Kubernetes を要るようになったら `CRD_NEEDS` に足す。Kubernetes の beta・rc の API サーバが Gateway API の CRD を断る上流の問題は、issue を立てて `KNOWN_UPSTREAM`（(Kubernetes のマイナー, Gateway API のリリース) → issue）に足す。CRD が断られたときだけ通り（要約に issue 付きで出る）、それ以外の失敗・正式版の Kubernetes・ほかの Gateway API は落ちる。直ったら（警告が出る）外す。毎週の実行が落ちると issue「Weekly compatibility run failed」が立つ。
- バージョンは rproxy-api・UI と別々に進める。最初のリリース（v0.4.0）は rproxy v0.4.0 と一緒に出す。
