# セキュリティの方針 / Security policy

English follows the Japanese text: [English](#english).

## 脆弱性の報告

脆弱性は公開の issue・pull request・discussion ではなく、**非公開で**知らせてください。

GitHub の非公開の脆弱性報告（private vulnerability reporting）を使います。リポジトリの **Security** タブで **Report a vulnerability** を選んでください（<https://github.com/max3584/rproxy-gateway/security/advisories/new>）。報告はメンテナだけが見られます。

分かる範囲で次を書いてください。

- 影響のある版（リリースのタグ、イメージのタグ、またはコミット）と、入れ方（Helm chart・`install.yaml`・Kustomize）と主な設定
- 攻撃者にできること（例：ほかの namespace のルートや Secret を使う・読む、コントローラや rproxy を止める、権限を越えて rproxy の設定を変える）
- 再現の手順や入力（マニフェスト、要求の並びなど）

## 返事の目安

小さなプロジェクトで、できる範囲で対応します。専任のセキュリティの担当や報奨金（bug bounty）はありません。目安は次のとおりです。

- 7 日以内に受け取ったことを知らせる
- 30 日以内に、問題かどうかと深刻さの最初の見立てを知らせる
- 直したら新しい版を出し、GitHub の security advisory を公開する。報告した人の名前を載せる（名前を出したくなければ載せない）

公開する前に、直すための時間をください。公開の日は相談して決めます。7 日たっても返事がなければ、同じ報告にもう一度書いてください。

## 対象の版

セキュリティの修正は最新のリリースにだけ入れます。前の版は直さないので、最新に上げてください。

| 版 | 対象 |
|---|---|
| 最新の 0.x のリリース | はい |
| それより前の 0.x のリリース | いいえ |

## 範囲

このリポジトリにあるもの、たとえば次の問題が対象です。

- コントローラ（`src/`）：Gateway API・`ReferenceGrant`・`allowedRoutes` の決まりを越えて、ほかの namespace のルート・Service・Secret を使えること、制御 API のトークン・CA・証明書の秘密の鍵の漏れ、Kubernetes の API や rproxy からの入力による panic や止まらない処理
- Helm chart（`charts/rproxy-gateway/`）と Kustomize の base（`config/`）：要るより広い RBAC、安全でない既定値
- コンテナのイメージ（`Dockerfile`、`Dockerfile.rproxy`）

ここでは扱わないもの（それぞれの報告先へ）：

- rproxy 本体（制御 API・転送）の脆弱性：[rproxy-api](https://github.com/max3584/rproxy-api/security/advisories/new) に非公開で報告してください
- 管理 UI の脆弱性：[TCP-UDP-rproxy-ui](https://github.com/max3584/TCP-UDP-rproxy-ui/security/advisories/new) に非公開で報告してください
- 依存（kube-rs、rustls など）や Kubernetes・Gateway API の脆弱性：それぞれの上流へ。rproxy-gateway の使い方で届くようになっているなら、こちらにも知らせてください
- 試験のためのもの：`tests/`、`test/`、`scripts/` と CI のワークフロー
- クラスタの管理者の権限（CRD・RBAC・Secret を自由に変えられる人）が要る攻撃

<a id="english"></a>

## English

### Reporting a vulnerability

Please report vulnerabilities **privately**, not in a public issue, pull request or discussion.

Use GitHub's private vulnerability reporting: on the repository's **Security** tab, choose **Report a vulnerability** (<https://github.com/max3584/rproxy-gateway/security/advisories/new>). Only the maintainers see the report.

Please include what you can of:

- the affected version (release tag, image tag or commit), how it is installed (Helm chart, `install.yaml`, Kustomize) and the relevant settings;
- what an attacker can do (for example: use or read routes or Secrets of another namespace, stop the controller or rproxy, change rproxy's configuration beyond their permissions);
- the steps or input that reproduce it, such as manifests or a sequence of requests.

### What to expect

This is a small project maintained on a best-effort basis; there is no paid security team and no bug bounty. The aim is:

- to acknowledge a report within 7 days;
- to confirm or reject it, with a first assessment of its severity, within 30 days;
- to release a fix and publish a GitHub security advisory once a fix is available, crediting the reporter unless they ask not to be named.

Please give us a reasonable time to fix the problem before you disclose it; we will agree on a date with you. If you do not hear back within 7 days, please send a reminder on the same report.

### Supported versions

Only the latest release gets security fixes. Older releases are not patched: upgrade to the latest one.

| Version | Supported |
|---|---|
| latest 0.x release | yes |
| older 0.x releases | no |

### Scope

In scope: what is in this repository, for example:

- the controller (`src/`): using routes, Services or Secrets of another namespace beyond what the Gateway API, `ReferenceGrant` and `allowedRoutes` allow; leaks of the control API token, the CA or certificate private keys; panics or endless work caused by input from the Kubernetes API or from rproxy;
- the Helm chart (`charts/rproxy-gateway/`) and the Kustomize bases (`config/`): RBAC broader than needed, insecure defaults;
- the container images (`Dockerfile`, `Dockerfile.rproxy`).

Out of scope here (please report them where they belong):

- vulnerabilities in rproxy itself (the control API, forwarding): report them privately to [rproxy-api](https://github.com/max3584/rproxy-api/security/advisories/new);
- vulnerabilities in the management UI: report them privately to [TCP-UDP-rproxy-ui](https://github.com/max3584/TCP-UDP-rproxy-ui/security/advisories/new);
- vulnerabilities in dependencies (kube-rs, rustls and others), Kubernetes or the Gateway API: report them upstream; tell us too if the way rproxy-gateway uses them makes the issue reachable;
- test code and tooling: `tests/`, `test/`, `scripts/` and the CI workflows;
- attacks that need cluster-admin rights (freely changing CRDs, RBAC or Secrets).
