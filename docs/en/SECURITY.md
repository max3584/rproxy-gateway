日本語: [../SECURITY.md](../SECURITY.md)

# rproxy-gateway security

What the controller trusts, and what tenants (whoever can write Gateways and routes) cannot do. The overall design: [DESIGN.md](DESIGN.md).

## Trust boundaries

| Who | Can | Cannot |
|---|---|---|
| Cluster administrator | set the chart values and controller flags | — |
| Gateway owner (a namespace's editor) | write Gateways, routes, RproxyRules, RproxyMiddlewares in their namespace | use Services or Secrets of other namespaces without a ReferenceGrant there; take cluster IPs; use other Gateways' keys or rproxy; name another route's (another tenant's) rproxy service from an RproxyMiddleware on a shared Gateway; make the Gateway's pods call URLs the class does not allow through RproxyMiddlewares (and migrated Traefik Middlewares with `policy.middlewares.applyToMigrated`). **RproxyRules are outside these limits**: an RproxyRule is a whole rproxy rule (any backend URL, `forward_auth.address`, L4 destination), so whoever may write one is fully trusted as the Gateway's owner. Where that trust is not there, turn them off with the class's `policy.rproxyRules: false` (fleet mode does not read them by default) |
| A managed rproxy pod | read its Gateway's certificates (a mounted Secret) | use the Kubernetes API (no token, no RBAC); use other Gateways' credentials |
| Whoever can read Secrets in the UI's namespace (with `ui.namespace`) | read the rules (targets, labels) and statistics of the rproxy of Gateways shown to the UI | write or delete rules; read keys; reach the rproxy of Gateways not shown |

## Managed and fleet

- **managed (default)**: one rproxy per Gateway, in the Gateway's namespace, with its own control API certificate (issued by the CA for `<id>.rproxy-api.rproxy-gateway.internal`) and token (HMAC-derived from the master token). This is the mode that separates tenants.
- **fleet**: every Gateway uses the same rproxy pods (a hostNetwork DaemonSet). **It is for one trust domain (one administrator)** and does not separate tenants: every Gateway's certificates go into one Secret (`rproxy-fleet-certs`) mounted into every pod, and a node port belongs to the older Gateway (the newer one's listener gets `Accepted: False`, `PortUnavailable`; v0.4.5). With `fleet.listen: addresses` (v0.4.5, rproxy v0.4.3) a Gateway with `spec.addresses` listens on its own addresses only (inside `managed.addressCIDRs`): Gateways on different addresses can use the same port, and traffic to an address reaches only its Gateways (the platform puts the addresses on the nodes: MetalLB, kube-vip, keepalived...). In fleet mode RproxyRules are not read by default (`fleet.rproxyRules` / `--fleet-rproxy-rules`).

## Limits on tenant input

| Item | Default | How to change |
|---|---|---|
| `spec.addresses` (managed: the Service's `externalIPs`) | **off** (`Programmed: False`, `AddressNotUsable`). Even within allowed ranges, another Service's ClusterIP, externalIPs or LB IP cannot be taken (the CVE-2020-8554 shape) | `managed.addressCIDRs` / `--address-cidr`; never include the Service or pod ranges |
| `routability: Cluster` in `spec.addresses` (v0.4.22, GEP-5093) | valueless entries are allowed: each gets a ClusterIP Service in the Gateway's namespace (made by the controller; the tenant needs no right to make Services). When every entry is `Cluster`, the Gateway's own Service is ClusterIP too. **A value (a given ClusterIP) is off** (`AddressesAssigned: False`): with it a tenant could take any free ClusterIP through the controller's permissions | `policy.clusterIPs: true` in the GatewayClass's parameters |
| `spec.infrastructure.annotations` onto the Service | annotations that pick addresses, load balancers or DNS names stay off the Service (pods and the ServiceAccount get them). What is refused is a list of known prefixes (MetalLB, Cilium, kube-vip, PureLB, OpenELB, LoxiLB, Calico, Kube-OVN, `service.beta.kubernetes.io/`, `service.kubernetes.io/` and the clouds' own (GKE, Hetzner, OpenStack, OCI, DigitalOcean, Tencent, Huawei, Yandex), external-dns, kops DNS, k8s_gateway (`coredns.io/`), Tailscale; the list is `SERVICE_ANNOTATION_DENY` in `src/render/params.rs`), **not everything**: with a load balancer or DNS controller that reads other annotations, tenants can take addresses or names through them | cluster-wide: `managed.serviceAnnotationPrefixes` / `--service-annotation-prefix`. Per class: `policy.serviceAnnotationPrefixes` of the GatewayClass's parameters (v0.4.18; open it only on classes of trusted tenants) |
| Status of BackendTLSPolicies in other namespaces | a Service's BackendTLSPolicies get the Gateway in `status.ancestors` only from routes whose backendRef to it a ReferenceGrant allows (v0.4.18; before, a reference that was not allowed was enough). `ancestors` stop at 16, the CRDs' limit | — |
| Precedence of migrated (Ingress, Traefik) routes | migration does not look at Gateways' `allowedRoutes`. Whoever can write what is migrated (Ingresses of `--ingress-class`, IngressRoutes) can send requests for the host of an HTTPRoute on the same port to their own backend with an IngressRoute's `priority` ("Migration" below) | — |
| ExternalName Services as backends | **off** (`ResolvedRefs: False`): they can name anything (the API server, other namespaces, metadata endpoints) | `controller.allowExternalNameServices` / `--allow-external-name-services` |
| Files RproxyRules and RproxyMiddlewares name (`*_file`, `file`, `*_path`) | only the Gateway's own certificate files in the certificate directory; others get `Accepted: False` / `UnsupportedValue` | — |
| Services RproxyMiddlewares name (`errors.service`, `mirror.service`, `forward_auth.service`) | only the rules of the HTTPRoute using it (a rule's `name`, `r<i>`, `<namespace>/<route>/r<i>`; the controller rewrites them to that route's rproxy service names). Another route's service (one port's rproxy rule holds every tenant's services on that port) gets `Accepted: False` / `UnsupportedValue`. When the named rule has no usable backend, the name answers 500 (`forward_auth` lets nothing through) | — |
| URLs RproxyMiddlewares call out to (`forward_auth.address`, `oidc.issuer`) | **not usable** (`Accepted: False` / `UnsupportedValue`): they would make the Gateway's pods send requests into the cluster or to metadata endpoints (SSRF) | `policy.middlewares.outboundHosts` in the GatewayClass's parameters (`*`, a host name, `*.example.com`, an IP range; an IP range only matches URLs whose host is an IP address). Only `oidc.issuer` is checked: the endpoints its OIDC discovery document returns (`token_endpoint`, `jwks_uri`, ...) are connected to as the IdP says (opening an issuer means trusting that IdP) |
| Kinds of RproxyMiddlewares | all | `policy.middlewares.allowedKinds` in the GatewayClass's parameters (rproxy's kind names; others get `Accepted: False`) |
| URLs out (`forwardAuth.address`) and kinds of middlewares migrated from Traefik (`migration.migrateTo`, set up by the administrator) | **usable as before** (as in Traefik: migration is the administrator's setting) | `policy.middlewares.applyToMigrated: true` applies `outboundHosts` and `allowedKinds` to them too (routes that fail are left out with a note, never served without their auth) |
| While the GatewayClass's parameters are invalid (Gateways keep running) | no RproxyMiddleware, migrated Traefik Middleware or RproxyRule is used (`Accepted: False`), so that a mistake elsewhere does not open `policy` | fix the class's parameters |
| RproxyRules | usable (in the Gateway's namespace; from other namespaces with a ReferenceGrant; not read in fleet mode by default) | `policy.rproxyRules: false` in the GatewayClass's parameters turns them off |
| Migration (Ingress, Traefik) references to other namespaces (Services, Middlewares, TLSOptions, the errors service) | not converted without a ReferenceGrant in the target namespace (from `traefik.io` `IngressRoute*`, `Middleware`), as Traefik's `allowCrossNamespace=false` | `migration.allowCrossNamespace` / `--migration-allow-cross-namespace` |
| Ingress paths | not converted with backticks, quotes, control characters, or not starting with `/` (they are embedded in a `match` expression) | — |
| Ingress `defaultBackend` | only from the target Gateway's namespace | — |
| A Gateway's `RproxyGatewayParameters` (`infrastructure.parametersRef`, same namespace only) | only replicas (up to `policy.maxReplicas`, 10 by default), PDB, resources, pod and Service labels and annotations, topology spread, externalTrafficPolicy, source ranges, ipFamilyPolicy, logLevel, performance. Annotations that pick load balancer addresses only through the allow list above (others: `InvalidParameters`). `service.type`, `loadBalancerClass`, nodeSelector, tolerations, affinity, priorityClassName, `proxyProtocol` (the peers whose PROXY protocol headers are believed: they can claim to be any client) are off by default. Never rproxy's image, extra environment variables or `policy`; never labels or annotations with the controller's prefixes (`rproxy.max3584.net/`, ...) | `policy` of the GatewayClass's `RproxyGatewayParameters` (the chart's `managed.parameters`): `gatewayOverrides`, `maxReplicas`, `allowedPriorityClasses`, `allowedLoadBalancerClasses`, `serviceAnnotationPrefixes`. The image and environment variables cannot be opened ([DESIGN-v0.4.x.md](DESIGN-v0.4.x.md), 2.5). `policy.middlewares` (what tenants' middlewares reach) is the class's only too (15. there) |

## Classes and namespaces

A GatewayClass is cluster-wide, and its `policy` **cannot limit which namespaces' Gateways use the class**. A class with a loose `policy` (wider `gatewayOverrides`, `serviceAnnotationPrefixes` or `middlewares.outboundHosts` opened, `rproxyRules` left on, ...) is open to every tenant that can write a Gateway naming it in `gatewayClassName`. To keep tenants apart, limit the namespaces that may use loose classes with admission (Gatekeeper, Kyverno, or a ValidatingAdmissionPolicy on Kubernetes 1.30 or later). For example, only namespaces labelled `rproxy.example.com/trusted: "true"` may use the class `rproxy-trusted`:

```yaml
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicy
metadata: {name: rproxy-trusted-class}
spec:
  failurePolicy: Fail
  matchConstraints:
    resourceRules:
      - {apiGroups: [gateway.networking.k8s.io], apiVersions: ["*"], operations: [CREATE, UPDATE], resources: [gateways]}
  validations:
    - expression: >-
        object.spec.gatewayClassName != "rproxy-trusted" ||
        (has(namespaceObject.metadata.labels) && "rproxy.example.com/trusted" in namespaceObject.metadata.labels &&
         namespaceObject.metadata.labels["rproxy.example.com/trusted"] == "true")
      message: the GatewayClass rproxy-trusted is for trusted namespaces only
---
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicyBinding
metadata: {name: rproxy-trusted-class}
spec: {policyName: rproxy-trusted-class, validationActions: [Deny]}
```

Keep tenants from writing namespace labels (do not give them update on namespaces).

## Migration (Ingress, Traefik) and route precedence

With `migration.migrateTo`, Ingress and Traefik routes go into the target Gateway's rule set ([MIGRATION.md](MIGRATION.md)). Migration does not look at the listeners' `allowedRoutes` (which namespaces' routes a Gateway accepts), and migrated routes keep Traefik's precedence (`priority`, else the length of `match`), so they are often tried before Gateway API routes. So **whoever can write what is migrated can take requests for another tenant's HTTPRoute host on the same port (`` Host(`app.example.com`) ``) with an IngressRoute of a high `priority`**.

- Use migration only when the writers of Ingresses and IngressRoutes are trusted as much as the target Gateway's owner.
- Migrate into a Gateway of its own (listeners and ports that do not take other tenants' HTTPRoutes).
- Limit with RBAC who can write `traefik.io` CRDs and Ingresses of `--ingress-class`.

## Keys from other namespaces (M7)

When `certificateRefs` (or `spec.tls.backend.clientCertificateRef`) names a Secret in another namespace with a ReferenceGrant, managed mode copies that key into a Secret in the Gateway's namespace (`rproxy-<id>-certs`; an rproxy pod can only mount Secrets of its own namespace). So **whoever can read Secrets in the Gateway's namespace can read that key**: the ReferenceGrant, a permission to refer, ends up being a permission to read. If that matters (a shared wildcard certificate, say):

- `controller.crossNamespaceSecrets: false` (`--cross-namespace-secrets=false`) refuses keys of other namespaces (`ResolvedRefs: False`, `RefNotPermitted`); Gateway API's conformance tests of cross-namespace certificates then fail
- or keep the key in the Gateway's namespace

## The controller's permissions (M10)

- By default the controller's ClusterRole has, **in every namespace**, get, list, watch, create, update, patch and delete on Secrets, Services, ServiceAccounts, Deployments, NetworkPolicies and PodDisruptionBudgets, patch on Pods (the certificate annotation) and `pods/status` (the readiness gate), reads of Gateway API kinds and writes of their status (managed mode deploys rproxy into Gateways' namespaces, and certificates may be referenced from anywhere). It sets the readiness gate condition only on pods that declare it.
- So a compromised controller can read every Secret in the cluster, create Deployments (any pod, any ServiceAccount of that namespace), Services and Secrets in any namespace, and change or delete others. On clusters shared by tenants:
  - `controller.watchNamespaces` (below) narrows the permissions to Roles in the namespaces that hold Gateways (the only way to narrow reading Secrets).
  - `rbac.admissionPolicy.enabled: true` (v0.4.18, Kubernetes 1.30 or later, off by default): the chart installs a ValidatingAdmissionPolicy `rproxy-gateway-managed-only` limiting the controller's ServiceAccount's writes to:
    - creating, updating and deleting Services, Secrets, ServiceAccounts, Deployments, NetworkPolicies and PodDisruptionBudgets only when they carry `app.kubernetes.io/managed-by: rproxy-gateway` (before and after the change: adding the label does not take another object over);
    - `Opaque` Secrets only (no `kubernetes.io/service-account-token` Secret to get another ServiceAccount's token), and ServiceAccounts with `automountServiceAccountToken: false` only;
    - Deployments of rproxy's shape only: a name starting with `rproxy-`, pods running as the ServiceAccount of that name (the one the controller makes per Gateway) without a token, no hostNetwork, hostPID, hostIPC, hostPort or hostPath (Secret volumes only, no init containers), non-root (`runAsNonRoot`), no `privileged`, `allowPrivilegeEscalation` or added capabilities;
    - pods: annotations only (never their spec), on its own pods (managed-by) and the chart's fleet pods (`app.kubernetes.io/component: fleet` in the release namespace); no pod creation or deletion.
    - **What it does not stop**: reads (every Secret in the watched namespaces can be read; only `watchNamespaces` narrows that); status writes (`pods/status`, Gateway API kinds) and the leader election Lease; what new labelled objects hold beyond the above: a Deployment's image and command (any code, as a token-less, unprivileged pod), a Service's `externalIPs` or `type: LoadBalancer` (`managed.addressCIDRs` is checked inside the controller, not by the policy), NetworkPolicies (they can cut the namespace's pods off), PodDisruptionBudgets. Changing or deleting its own objects (other Gateways' rproxy included) is not stopped either.
    - Try it first with `rbac.admissionPolicy.validationActions: [Warn, Audit]`. A Secret you make by hand for the controller to update (the control API token, say) needs that label and type `Opaque`.
  - Together, the controller writes only its own objects of the shapes above in the namespaces it watches, and reads only within those namespaces. A hijacked controller can still read those namespaces' Secrets and run rproxy-shaped pods there, so keeping Gateways in namespaces of their own remains the basis.
- The chart aggregates a ClusterRole `rproxy-gateway-parameters-edit` (read and write `rproxygatewayparameters`) to namespace admins (`rbac.authorization.k8s.io/aggregate-to-admin`; not to edit; `rbac.aggregateToAdmin: false` turns it off). The class's `policy` bounds what they can set. A GatewayClass's `parametersRef` is used only in the controller's namespace, so tenants cannot change the class's defaults.
- With `controller.watchNamespaces` (`--watch-namespaces`) it watches only those namespaces (and its own), and the chart makes a Role in each. The ClusterRole keeps only GatewayClasses, ClusterTrustBundles and namespaces (allowedRoutes selectors).
- The ClusterRole has get, list and watch on ClusterTrustBundles (`certificates.k8s.io` `clustertrustbundles`: cluster-wide CA bundles, not secret; v0.4.22, for `caCertificateRefs`, GEP-5075). Kubernetes lets every authenticated user read them by default (ClusterRoleBinding `system:cluster-trust-bundle-discovery`). On a hardened cluster without it, and with the chart's rule removed, the controller cannot list them and treats the kind as not served (no waiting at start, no stop): references are `InvalidKind` (`InvalidCACertificateKind` on a Gateway) and `ClusterTrustBundle` is not claimed. While the watch keeps failing with 403 or 404 (the version gone, no longer readable), no bundle is used (no stale CA lets anything through); an API server restart or a dropped connection does not stop their use. Until the first list, references are `Pending`.

## Network

- managed: a NetworkPolicy per Gateway (`managed.networkPolicy`, default true): rproxy's control API (9443) and certsync (9444) only from the controller's pods, listener ports from anyone. It has no effect if the CNI does not implement NetworkPolicy.
- certsync never lists its files: the controller sends names (content hashes) and gets back which are there. It listens on the pod's IP.
- fleet (hostNetwork): NetworkPolicy does not apply. The control API and certsync listen on the pod's IP (the node's), so firewall traffic from outside to the nodes.

## Control API credentials and rotation

- The CA (`rproxy-gateway-ca`) has pathLen 0, the name constraint `rproxy-gateway.internal`, and 10 years. Control API certificates last 1 year, are issued again 30 days before they end, and the rproxy pods roll (an annotation on the pod template).
- The controller reads at most 8 MiB of rproxy's answers and 1 MiB of certsync's. It talks only to managed pods owned by the Gateway's Deployment's ReplicaSet (`rproxy-<id>-...`).
- Rotation:
  - CA: `kubectl -n rproxy-gateway-system delete secret rproxy-gateway-ca rproxy-gateway-api-tls`, then restart the controller: every control API certificate is issued again by the new CA and the rproxy pods roll
  - master token: `kubectl -n rproxy-gateway-system delete secret rproxy-gateway-token`, then restart the controller: the per-Gateway tokens change and the rproxy pods roll (restart the DaemonSet in fleet mode). The UI's tokens (`ui.namespace`) change too and `rproxy-ui-discovery` is written again

## Showing Gateways to the UI (`ui.namespace`)

How the management UI (TCP-UDP-rproxy-ui's chart, installed apart) reads the rproxy on Kubernetes ([DESIGN-v0.4.x.md](DESIGN-v0.4.x.md), 4.). **Off by default** (`ui.namespace: ""`: nothing is made). Both sides must opt in: the administrator sets the chart's `ui.namespace` (`--ui-namespace`), and the Gateway's `RproxyGatewayParameters` do not set `ui.visible` to false (default true; when the GatewayClass sets false, a Gateway cannot set true).

- The controller writes the Secret `rproxy-ui-discovery` in the UI's namespace: `nodes.yaml` (each shown Gateway's rproxy pods, `https://<pod IP>:9443`, and their certificate's name), `ca.crt` (the control API CA's certificate only: **no key**), and per Gateway the UI's token `token-<id>`. It deletes the Secret when no Gateway is shown.
- The UI's token is derived from the master token (HMAC-SHA256 of `rproxy-gateway-ui/<id>`; not the controller's token). It is added to each Gateway's rproxy token file as `rproxy-ui` with the scopes **`rules:read` and `metrics:read` only**: rproxy refuses writes (rules, rule sets, ACME) with `403`, whatever the UI does. rproxy v0.4.2 reads a changed token file again (`features.tokens_reload`, checked every 10 s), so adding or removing the token (setting `ui.namespace`, showing or hiding a Gateway) does not roll the pods. The controller lists a pod in the discovery Secret only once it has seen the pod take the UI's token (`GET /rules`, asked every 15 s): the kubelet updates the mounted Secret and rproxy reads it within a minute or two, and rproxy locks out a source that keeps failing, so pods that would refuse the token are not given to the UI. Older rproxy (v0.4.1) reads its token file only at start and on SIGHUP, so that Gateway's rproxy pods roll once (the rollout keeps traffic flowing: readiness gate, graceful shutdown; with `ui.namespace` empty the pods stay as they are).
- **Whoever can read this Secret can read the rules (targets, labels) and statistics of every Gateway shown.** They cannot write, get no key, and get no token of Gateways not shown. Limit who can read Secrets in the UI's namespace (no `get secrets` beyond the UI chart's ServiceAccount). Hide a Gateway with `ui: {visible: false}` in its parameters; hide a class's Gateways by default with `ui: {visible: false}` in the chart's `managed.parameters`.
- NetworkPolicy: a shown Gateway's NetworkPolicy also lets the pods of `ui.podSelector` (default `app.kubernetes.io/name: rproxy-ui`, `app.kubernetes.io/component: ui`) in the UI's namespace reach the control API (9443) only (not certsync's 9444).
- RBAC: the chart makes a Role `rproxy-gateway-ui` in the UI's namespace (Secrets `create`; `get`, `update`, `patch`, `delete` of `rproxy-ui-discovery` only). It works with `controller.watchNamespaces` too.
- fleet: fleet pods hold every Gateway's rules, so they are listed (and the UI's token `rproxy-gateway-ui/fleet` added to `rproxy-gateway-token`'s `tokens.yaml`) only when **every** Gateway they serve is shown. rproxy v0.4.2 reads it again by itself (pods are listed once they take it). With older rproxy, the fleet's DaemonSet is the chart's: after the token is added or removed, have rproxy read it with `kubectl -n rproxy-gateway-system rollout restart daemonset -l app.kubernetes.io/component=fleet`. The fleet's control API is not protected by a NetworkPolicy ("Network" above).
- Turning it off: set `ui.namespace` back to empty (`helm upgrade`). The UI's tokens leave the token files and rproxy refuses them at once. The controller no longer looks at the old namespace: delete `rproxy-ui-discovery` there by hand (`kubectl -n <UI namespace> delete secret rproxy-ui-discovery`).
- Rotation: the UI's tokens derive from the master token, so rotating it ("Control API credentials and rotation" below) changes them too, and the controller writes the rproxy token files and `rproxy-ui-discovery` again (the rproxy pods roll; the UI reads the Secret volume again when it changes, so until the kubelet updates it, 1 to 2 minutes, the old token is refused).

## Owners of rproxy's rule sets

rproxy makes a rule set belong to the name of the token that created it (other non-admin tokens cannot change it). The controller's token is always named `rproxy-gateway` whatever its value, so after a token rotation (and after re-PUTs once rproxy restarts) the owner stays the same. The tokens' `allow_rulesets` are `k8s/` for the fleet's and, for each managed Gateway's, only that Gateway's rule set (`k8s/<namespace>/<name>`; a long name ends in a hash, [DESIGN.md](DESIGN.md), "Overview").

The controller's token never gets the `admin` scope. rproxy's `global` settings (RproxyGatewayParameters `rproxy.http`, v0.4.21) are not sent with `PATCH /config/global`, which needs `admin`, but as rproxy's settings file in the Gateway's control API Secret (`config.json`, `RPROXY_CONFIG`) ([DESIGN-v0.4.x.md](DESIGN-v0.4.x.md) 16.2). Whether the file is written is decided from each pod's answer, as `allow_freebind` below (v0.4.19 and earlier do not start with names they do not know). By default a Gateway's parameters (a tenant) may set `rproxy.http` too (only the limits of their own Gateway's pods' connections, like `rproxy.performance`). For a class whose tenants should not, leave `rproxy.http` out of the class parameters' `policy.gatewayOverrides` (a list replaces the default).

Tenants may also decide the key exchange of TLS where rproxy is the client by default (RproxyGatewayParameters `rproxy.tlsClient`, the BackendTLSPolicy `options` key `rproxy.max3584.net/key-exchange`, v0.4.26). `Classic` leaves the post-quantum key exchange out, but only for the outgoing TLS of that tenant's own Gateway pods. The environment variable `RPROXY_TLS_CLIENT_KEY_EXCHANGE` stays refused in `rproxy.extraEnv` (`RPROXY_TLS_*`) and is passed only from the field ([DESIGN-v0.4.x.md](DESIGN-v0.4.x.md) 18.). For a class whose tenants should not, leave `rproxy.tlsClient` out of `policy.gatewayOverrides` (BackendTLSPolicy `options` cannot be closed).

When the rproxy is known to have `features.control_limits` (rproxy v0.4.20), the token file also says `allow_freebind: true` (#105). The fleet's `listen: addresses` listens on Gateways' `spec.addresses` with `listen_freebind`, and rproxy v0.4.20 allows `listen_freebind` rules only to an `admin` token, a token with `allow_freebind: true`, or, for a rule set's `PUT`, a token with `allow_rulesets`. The controller's token passes on the last one, but without the field rproxy logs a `token.freebind` warning once per token, so the file says the use is intended. Each managed Gateway's token is decided the same way (managed does not use `listen_freebind`, and `allow_rulesets` already allows as much).

rproxy v0.4.19 and earlier do not know the field and refuse a token file with it (such a pod cannot start again), so it is written only when known ([DESIGN-v0.4.x.md](DESIGN-v0.4.x.md), 6.1). Unlike `features.graceful_shutdown`, an image remembered by name is not trusted (a tag can be pushed again, and `IfNotPresent` may pull other contents on another node; a wrong "has it" keeps pods from starting):

- **Every** pod there is now (Pending ones and those without an IP yet too; pods that have ended, `Failed` such as an evicted one or `Succeeded`, are not counted) must itself have answered `control_limits` in its `/capabilities`. With one pod that has not answered, it is left out. During a rollout with a pod of an older image still there, it is left out (that pod would read the new file if it restarted). Answers are remembered per rproxy container of the pod (v0.4.21, #112): a container that restarted or whose `imageID` changed (the restart count, `imageID` and `containerID` of `containerStatuses`) is asked again, and the answers of pods that are gone are dropped. After a tag is pushed again onto older contents with `imagePullPolicy: Always`, a container restarting in the same pod does not keep the field from the earlier answer (asked again without `control_limits`, it is left out; while crash-looping it does not answer, so the field goes, and it starts once the Secret is synced).
- Managed: the image the pods roll to (the Gateway's rproxy image) must also be known: the one the controller ships (the default of `--rproxy-image`), or one a pod running it now answered for. A new Gateway without pods gets it only with the shipped image. Adding it later does not roll the pods: because the rproxy has `tokens_reload` (v0.4.20 reads its token file again), the field is not part of the pod template's hash annotation.
- Fleet: the controller writes `tokens.yaml` of `rproxy-gateway-token` on every pass, and says it only when there is at least one fleet pod and every one has answered. The controller's check at start does not write it (the next pass adds it). Rolling the DaemonSet back to v0.4.19 or earlier makes its new pods fail to start once; they come up after the controller removes the field and the kubelet syncs the Secret (about a minute).
- Keeping an older rproxy image (the chart's `rproxy.image`, the GatewayClass parameters' `rproxy.image`, `--rproxy-image`) leaves the token file as before, and rproxy keeps running. An rproxy of v0.4.20 or later logs the `token.freebind` warning only while it is not known yet.

## rproxy's file owner check

rproxy checks that the certificate and key files rules and settings name belong to its user (`global.files.owner_check`). The kubelet mounts Secret volumes as root's files (group fsGroup, mode 0440), so the controller gives rproxy `RPROXY_FILES_TRUSTED_DIRS` for those directories (managed: `/var/run/rproxy-gateway/certs`, `/etc/rproxy-gateway/api`; fleet: also `/etc/rproxy-gateway/api-tls`, `/etc/rproxy-gateway/token`), where root's files are accepted too. The mode checks (not writable by the group or others, keys not readable by others) stay.

## Images

`controller.image.digest` and `rproxy.image.digest` (`sha256:...`) pin the images (over the tags).
