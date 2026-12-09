日本語: [../DESIGN-v0.4.x.md](../DESIGN-v0.4.x.md)

# v0.4.x design: running on Kubernetes

Fills the gaps that the v0.4.0 and v0.4.1 acceptance tests found in running on Kubernetes. Of the design decided together with rproxy-api and the UI (approved by the owner), this page holds rproxy-gateway's parts: A, the gateway side of B, C and E, and F. rproxy's certificate API (rproxy-api #240) and rule set persistence (#241) are in rproxy-api's design; rproxy-gateway does not use them (5.).

The current decisions: [DESIGN.md](DESIGN.md); the tenant boundaries: [SECURITY.md](SECURITY.md).

## 1. Principles

| Item | Decision |
|---|---|
| Goal | managed rproxy cannot be set per Gateway, installing without Helm is awkward, the UI cannot run on Kubernetes, rproxy stops at once on SIGTERM, there is no VIP without a Service (F was dropped: 7.) |
| Versions | **There is no v0.5.0.** Everything ships as patches of the v0.4 line (v0.4.2, v0.4.3, ...). Patches may add CRDs and values, but must not break existing installs (chart values, flags, Gateways) |
| Compatibility | Everything added can be left out; left out, the pods and Services are those of v0.4.1 |
| Boundaries | The lines drawn in the v0.4.0 security review (tenants stay in their namespace, the allow list of load balancer annotations, rproxy pods do not use the Kubernetes API, keys never cross the control API) hold. An item that crosses one is opened explicitly by the administrator |
| New rproxy endpoints | Told apart by `features` of `GET /capabilities` (the controller keeps working with older rproxy) |

### Items

| Item | What rproxy-gateway does | Version |
|---|---|---|
| A. managed rproxy per Gateway | the `RproxyGatewayParameters` CRD, merging, status, RBAC | v0.4.2 |
| B. Install with Kustomize | the chart's controller settings in a ConfigMap, `config/`, `install.yaml` on releases, CI | v0.4.2 |
| C. The UI on Kubernetes | read-only tokens for the UI and a discovery Secret (the UI's chart is in the UI's repository) | v0.4.3 |
| E. Stopping on SIGTERM | passing rproxy's `RPROXY_SHUTDOWN_*`, the grace period | v0.4.2 (rproxy v0.4.1) |
| F. VIPs held by pods | the fleet's `vip` sidecar, Leases, status | added in v0.4.4, dropped in v0.4.5 (7.) |

### Done in v0.4.1

v0.4.1 (#32) brought the availability of managed pods and Services. A and E build on it and do not redo it.

| In v0.4.1 | In A and E |
|---|---|
| The readiness gate `rproxy.max3584.net/ruleset-applied` | kept |
| preStop (`--pre-stop-secs`, 15 s by default), `terminationGracePeriodSeconds` = preStop + 15 | only for rproxy without `features.graceful_shutdown`; with it, 6.'s shape (no preStop, delay + drain + 5) |
| With 2 or more replicas, a PDB (`maxUnavailable: 1`) and a `kubernetes.io/hostname` topology spread | the default stays; A's `podDisruptionBudget` and `pod.topologySpreadConstraints` change it |
| Probe timing (`--readiness-probe`, `--liveness-probe`) | kept; the readiness path is `/readyz` for rproxy with `features.graceful_shutdown` (6.3) |
| `externalTrafficPolicy` (`Local` for `LoadBalancer`, `Cluster` for `NodePort`) | the default stays (making NodePort `Local` is not taken: in the v0.4.1 acceptance test, NodePort behind one's own L4 balancer had shorter outages with `Cluster`); A's `service.externalTrafficPolicy` changes it |

## 2. A. managed rproxy per Gateway

The controller creates the managed Deployments and Services at run time, so neither Helm values nor Kustomize reach them. Today only flags change them (`--replicas`, `--service-type`, ...), for every Gateway at once. A Gateway with `spec.infrastructure.parametersRef` is `Accepted: False` (`InvalidParameters`).

### 2.1 Shape

A CRD `RproxyGatewayParameters` (`rproxy.max3584.net/v1alpha1`, `v1beta1` from v0.4.5 (11.4), namespaced, shortname `rpgwp`), named both by a GatewayClass's `spec.parametersRef` (the class's defaults) and by a Gateway's `spec.infrastructure.parametersRef` (that Gateway's overrides).

```yaml
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyGatewayParameters
metadata: {name: web, namespace: team-a}
spec:
  replicas: 3
  podDisruptionBudget: {maxUnavailable: 1}
  pod:
    labels: {cost-center: a}
    annotations: {prometheus.io/scrape: "true"}
    resources:
      rproxy: {requests: {cpu: 500m, memory: 128Mi}, limits: {memory: 512Mi}}
      certsync: {requests: {cpu: 5m, memory: 16Mi}}
    topologySpreadConstraints:          # without a labelSelector, one selecting the Gateway's pods is filled in
      - {maxSkew: 1, topologyKey: topology.kubernetes.io/zone, whenUnsatisfiable: ScheduleAnyway}
    nodeSelector: {}                    # the class only, by default (2.5)
    tolerations: []
    affinity: {}
    priorityClassName: ""
  service:
    type: LoadBalancer
    externalTrafficPolicy: Local
    loadBalancerClass: ""
    loadBalancerSourceRanges: [203.0.113.0/24]
    ipFamilyPolicy: PreferDualStack
    labels: {}
    annotations: {}                     # from a Gateway's reference, load balancer annotations only through the allow list (--service-annotation-prefix)
  rproxy:
    image: ""                           # the class only
    logLevel: info
    performance: {workers: 4, udpShards: auto, cpuAffinity: none, busyPollUsecs: 0, splice: {enabled: true}}
    shutdown: {delay: 15s, drain: 25s}  # E (6.)
    http: {http2MaxStreams: 1000, timeouts: {writeStall: 2m}}  # 16.2 (v0.4.21): rproxy's global.http (a settings file)
    tlsClient: {keyExchange: Classic}   # 18. (v0.4.26): rproxy's global.tls_client (RPROXY_TLS_CLIENT_KEY_EXCHANGE)
    extraEnv: []                        # the class only; names the controller sets are refused
  ui: {visible: true}                   # C: shown to the UI (a Gateway can only turn the class's default to false)
  proxyProtocol:                        # 14. (v0.4.13): PROXY protocol headers from the front end, read on TCP ports
    from: [10.0.0.0/16]
    required: true
    listeners: [https]
  policy:                               # only in the class's reference (InvalidParameters from a Gateway)
    gatewayOverrides: [replicas, podDisruptionBudget, pod.labels, pod.annotations, pod.resources,
      pod.topologySpreadConstraints, service.externalTrafficPolicy, service.loadBalancerSourceRanges,
      service.ipFamilyPolicy, service.labels, service.annotations, rproxy.logLevel, rproxy.performance,
      rproxy.shutdown, rproxy.http, rproxy.tlsClient, ui]
    maxReplicas: 10
    allowedPriorityClasses: []
    allowedLoadBalancerClasses: []
    middlewares:                        # 15. (v0.4.17): kinds and URLs out tenants' middlewares may use
      allowedKinds: [headers, rate_limit, forward_auth]   # omitted: all
      outboundHosts: [auth.example.com]                   # omitted: no URL out
      applyToMigrated: false                              # true: bind middlewares migrated from Traefik too
    rproxyRules: true                   # 15.: false turns RproxyRules off (policy.middlewares does not bound them)
    serviceAnnotationPrefixes: []        # address/DNS annotations Gateways may put on the Service (v0.4.18)
    clusterIPs: false                    # true: spec.addresses with routability: Cluster may name a ClusterIP (v0.4.22)
```

### 2.2 Fields

The default column applies when neither reference sets the field; each is the v0.4.1 flag's value.

| Field | Goes to | Default | Validation |
|---|---|---|---|
| `replicas` | the Deployment's `replicas` | `--replicas` (the chart's `managed.replicas`, 1) | 1 to `policy.maxReplicas` (10 by default). Not 0 (delete the Gateway to stop it) |
| `podDisruptionBudget` | the PDB `rproxy-<id>` (one of `minAvailable`, `maxUnavailable`) | `maxUnavailable: 1` with 2 or more replicas, none with 1 (as in v0.4.1) | one of them (CEL in the CRD). `minAvailable` of replicas or more (`100%`) or `maxUnavailable` 0 (`0%`) is refused (a drain would block) |
| `pod.labels`, `pod.annotations` | the pod template | none | keys with the controller's prefixes (`rproxy.max3584.net/`, `app.kubernetes.io/`, `gateway.networking.k8s.io/`) are refused |
| `pod.resources.rproxy`, `.certsync` | each container | none (as in v0.4.1) | Kubernetes ResourceRequirements |
| `pod.topologySpreadConstraints` | the pod | with 2 or more replicas, `kubernetes.io/hostname`, `ScheduleAnyway` (as in v0.4.1) | replaces the default when set. Without `labelSelector`, the Gateway's pod selector is filled in |
| `pod.nodeSelector`, `tolerations`, `affinity` | the pod | none | Kubernetes shapes |
| `pod.priorityClassName` | the pod | none | from a Gateway's reference, one of `policy.allowedPriorityClasses` |
| `service.type` | the Service | `--service-type` (`LoadBalancer`) | `LoadBalancer`, `NodePort`, `ClusterIP` |
| `service.externalTrafficPolicy` | the Service | `--external-traffic-policy`, else `Local` for `LoadBalancer` and `Cluster` for `NodePort` (as in v0.4.1) | `Local`, `Cluster` |
| `service.loadBalancerClass` | the Service | none | from a Gateway's reference, one of `policy.allowedLoadBalancerClasses`. Cannot change once made (2.4) |
| `service.loadBalancerSourceRanges`, `ipFamilyPolicy` | the Service | none | CIDRs (`loadBalancerSourceRanges` only on a LoadBalancer Service); `SingleStack`, `PreferDualStack`, `RequireDualStack` |
| `service.labels`, `service.annotations` | the Service | none | labels as `pod.labels`. Annotations from a Gateway's reference go through the allow list of `spec.infrastructure.annotations` (2.5) |
| `rproxy.image` | the rproxy container | `--rproxy-image` | an image reference (`repo:tag` or `repo@sha256:...`) |
| `rproxy.logLevel` | `RPROXY_LOG_LEVEL` | none | `error`, `warn`, `info`, `debug`, `trace` |
| `rproxy.performance` | `RPROXY_WORKERS`, `RPROXY_UDP_SHARDS`, `RPROXY_CPU_AFFINITY`, `RPROXY_BUSY_POLL_USECS`, `RPROXY_SPLICE`, `RPROXY_SPLICE_AFTER`, `RPROXY_SPLICE_FULL_READS`, `RPROXY_SPLICE_PIPE_SIZE` | none | the ranges of rproxy's `global.performance` (these have environment variables, so they are passed so) |
| `rproxy.shutdown.delay`, `.drain` | `RPROXY_SHUTDOWN_DELAY`, `RPROXY_SHUTDOWN_DRAIN` and the grace period (6.) | `--shutdown-delay` (15 s), `--shutdown-drain` (25 s) | `0s` to `10m`. Not put on rproxy without `features.graceful_shutdown` (it keeps the preStop) |
| `rproxy.http` | rproxy's settings file (`global.http.timeouts`): `config.json` in the control API Secret and `RPROXY_CONFIG` (16.2) | none (rproxy's defaults, no settings file) | durations up to 365 days (`0s` no limit, not for `http2PingTimeout`), `http2MaxStreams` 1 to 10000. Written only when every pod and the image they roll to are known to have `features.http_stream_limits` (16.2) |
| `rproxy.tlsClient.keyExchange` | `RPROXY_TLS_CLIENT_KEY_EXCHANGE` (18.) | none (rproxy's default `post_quantum`) | `PostQuantum`, `Classic` (the CRD's enum), passed in rproxy's names (`post_quantum`, `classic`). Replaced as a whole |
| `rproxy.extraEnv` | the rproxy container | none | `RPROXY_*` only. Names the controller sets (`RPROXY_API_*`, `RPROXY_TOKEN_FILE`, `RPROXY_TLS_*`, `RPROXY_FILES_*`, `RPROXY_CONFIG`, `RPROXY_DATABASE_URL`, `RPROXY_UPDATE*`, `RPROXY_HANDOFF*`, `RPROXY_STATIC_RULES`, `RPROXY_SHUTDOWN_*`, and those of the fields above) are refused |
| `ui.visible` | whether C's discovery Secret lists the Gateway | the class's value, else `true` | a Gateway cannot make it `true` when the class says `false` (v0.4.3; only with `ui.namespace`) |
| `proxyProtocol` | `proxy_protocol` of the rule set's tcp rules (14.) | none (no header read) | `from` not empty, at most 64, CIDRs or IPs, no `/0`; `required` defaults to `true`. Replaced as a whole (the Gateway's when both have one) |

### 2.3 References and merging

- Order (later wins): the controller's flags → the GatewayClass's reference → the Gateway's reference → the Gateway's `spec.infrastructure.labels` and `annotations` → the controller's labels (the selector).
- Merging: scalars replace. Maps (`labels`, `annotations`, `nodeSelector`) merge by key. Lists (`tolerations`, `topologySpreadConstraints`, `loadBalancerSourceRanges`, `extraEnv`) and objects (`affinity`, `resources.rproxy`, `podDisruptionBudget`, `performance`, ...) replace as a whole (as in Gateway API's GEP-1867: no partial merge rules to learn).
- A GatewayClass's `parametersRef`: `group: rproxy.max3584.net`, `kind: RproxyGatewayParameters`, `namespace` **only the controller's namespace** (anything else: the GatewayClass is `Accepted: False`, `InvalidParameters`). The class's reference belongs to the administrator and may have `policy`.
- A Gateway's `infrastructure.parametersRef`: by Gateway API, in the same namespace (`LocalParametersReference`). Other namespaces cannot be named (not even with a ReferenceGrant).
- When a referenced object changes, its GatewayClass and Gateways are rendered again (watched). A changed pod template rolls the pods (`maxUnavailable: 0`, the readiness gate and preStop keep traffic flowing).
- fleet: a Gateway's reference is `Accepted: False` (`InvalidParameters`, "not used in fleet mode"). A class's reference is validated but does not touch the fleet's DaemonSet (the chart or Kustomize does: B).

### 2.4 Validation and status

- The CRD's OpenAPI schema and CEL refuse shapes first (one of `minAvailable` and `maxUnavailable`, enumerations, the minimum of `replicas`). Fields of Kubernetes shapes (`resources`, `tolerations`, `affinity`, `topologySpreadConstraints`, `extraEnv`) are not constrained in the CRD, to keep it small; the controller checks it can read them. The controller also checks the relations (the range of `policy`, the allow lists).
- A reference that is missing, of another kind, invalid, or sets a field the Gateway may not: the Gateway is `Accepted: False`, reason `InvalidParameters`, the message names the field (e.g. `spec.pod.tolerations: not allowed by the GatewayClass (policy.gatewayOverrides)`). An invalid GatewayClass reference makes the GatewayClass `Accepted: False` (`InvalidParameters`) and its Gateways get the same reason.
- **A Gateway that ran before is not stopped** (10. Q2): up to v0.4.1, the Deployment and Service of a Gateway that is not accepted are collected as garbage (`collect_garbage`). So that one mistyped reference does not stop traffic, a Gateway whose Deployment exists keeps its last good shape (its Deployment, Service and PDB are left alone; the certificate Secret and the rule set PUTs go on). Its status is `Accepted: False` (`InvalidParameters`) and `Programmed: True` (message "the previous parameters are kept"). A Gateway without a Deployment yet gets none. Fixing the reference brings the new shape at the next pass.
- Fields that cannot change: changing `service.loadBalancerClass` is `InvalidParameters` ("create the Gateway again") and the old Service stays. Changing `service.type` goes through (documented: the load balancer address changes).
- The referenced CR gets no `status` (v1alpha1; the Gateways' status tells which use it).

### 2.5 Who decides what

| Field | From a Gateway's reference (tenant) | Why |
|---|---|---|
| replicas, PDB, resources, pod labels and annotations, topology spread, externalTrafficPolicy, source ranges, ipFamilyPolicy, Service labels, logLevel, performance, shutdown, `rproxy.http`, `rproxy.tlsClient`, ui | allowed by default | stays in their namespace; amounts are bounded by ResourceQuota, LimitRange and `maxReplicas` |
| Service annotations | allowed, but prefixes that pick load balancer addresses (`metallb.universe.tf/`, ...) only through the allow lists (`--service-annotation-prefix`, the class's `policy.serviceAnnotationPrefixes`); others are `InvalidParameters` | the same line as v0.4's `spec.infrastructure.annotations` (the CVE-2020-8554 pattern). A reference gets an error instead of a silent drop |
| `service.type`, `loadBalancerClass` | not by default | can take outside addresses (the class's `policy` opens them) |
| nodeSelector, tolerations, affinity, priorityClassName | not by default | dedicated nodes, the control plane, evicting others (the class's `policy` opens them) |
| `proxyProtocol` | not by default | decides which peers can claim to be any client through the header (tenants must not make rproxy believe others' headers; the class's `policy` opens it) |
| `rproxy.image`, `extraEnv` | never (not even through `policy`) | would run any image or setting in a pod holding the Gateway's control API credentials |
| `policy` | never | the class's reference's |

- `policy.gatewayOverrides` opens and closes fields (left out: "allowed by default" above). `rproxy.image`, `rproxy.extraEnv`, `policy` and unknown names cannot be listed (the class's reference is then invalid).
- Values in the class's reference (the administrator's) are not bound by `allowedPriorityClasses` and the like.

### 2.6 RBAC

- The controller: get, list, watch on `rproxygatewayparameters` (Roles with `watchNamespaces`). It has the PDB permissions since v0.4.1. Garbage collection is that of v0.4.1 (PDBs included) but spares Gateways kept in their last good shape (2.4).
- Tenants: the chart makes a ClusterRole `rproxy-gateway-parameters-edit` (read and write `rproxygatewayparameters`) with `rbac.authorization.k8s.io/aggregate-to-admin: "true"` (namespace admins get it; edit does not). `rbac.aggregateToAdmin: false` turns it off.
- managed pods' permissions do not change (no token, no RBAC).

### 2.7 The chart and compatibility

- The chart value `managed.parameters` (`{}` by default): when not empty, the chart renders the class's default `RproxyGatewayParameters` (`rproxy-default`, in the release namespace) and names it in the GatewayClass's `parametersRef`. **When empty, nothing is rendered and the GatewayClass is that of v0.4.1** (no `parametersRef`).
  - Not rendered by default because `helm upgrade` does not install new CRDs from the chart's `crds/`: a cluster upgraded from v0.4.1 has no `RproxyGatewayParameters` CRD, and rendering one would fail the upgrade. Apply the CRDs first to use it (`kubectl apply --server-side -f https://github.com/max3584/rproxy-gateway/releases/download/v0.4.2/rproxy.max3584.net.yaml`). A new `helm install` installs them from `crds/`.
- The flags (`--replicas`, `--service-type`, ...) stay and become "the default of fields no reference sets".
- Gateways and GatewayClasses without a reference get the pods and Services of v0.4.1.
- The controller runs without the CRD (as with the other CRDs, installing it later is picked up without a restart). A Gateway referring to it meanwhile is `InvalidParameters` (not found).

### 2.8 Tests

- Unit: merging (order, maps, lists), what `policy` allows, the annotation allow list, the names refused in `extraEnv`, the PDB against replicas, `InvalidParameters` messages. The `render` test (`InvalidParameters` in `src/render/tests.rs`) split into "a reference that works" and "an invalid reference".
- Keeping the last good shape: changing a valid reference to an invalid one leaves a Gateway with a Deployment alone (not re-rendered, not collected).
- e2e (kind): a reference changes replicas, resources and the topology spread, and the Deployment follows. With a namespace admin's permissions (the aggregated ClusterRole), writing tolerations gives `InvalidParameters` while the old pods stay and traffic goes on.
- conformance: `GatewayInfrastructurePropagation` passes as before (Gateways without a reference do not change).
- Acceptance: scenarios h and i (8.).

## 3. B. Install with Kustomize

### 3.1 What ships

| What | Contents | Made by |
|---|---|---|
| `install.yaml` on releases | managed (the chart's defaults): the Namespace `rproxy-gateway-system`, rproxy's CRDs, RBAC, the controller, the GatewayClass | `helm template` |
| `install-fleet.yaml` on releases | the same in fleet mode (`fleet.enabled=true`) | `helm template` |
| `crds.yaml` on releases | rproxy's CRDs only (for GitOps that applies CRDs first; Gateway API's CRDs are not included, as today) | `rproxy-gateway crds` |
| `config/` in the repository | `config/crd/` (CRDs), `config/default/` (the managed base: `kustomization.yaml` and the rendered `rproxy-gateway.yaml`), `config/fleet/` (the fleet base), `config/samples/` (overlay examples: image digests, `watchNamespaces`, resources, one replica, the class's default parameters) | `scripts/render-config.sh` (`helm template` → files) |

- Use: `kubectl apply --server-side -f https://github.com/max3584/rproxy-gateway/releases/download/v0.4.2/install.yaml`, or `resources: [github.com/max3584/rproxy-gateway//config/default?ref=v0.4.2]`.
- The rendered files carry no Helm labels (`helm.sh/chart`, `app.kubernetes.io/managed-by: Helm`): a chart value `rendered: true` drops them in `_helpers.tpl`.
- Only fixed values are rendered (the chart uses no randomness; secrets are made by the controller on its first start), so the same chart gives the same files.

### 3.2 Keeping them in step

- `config/` is not edited by hand. A CI job `config (kustomize)` (Alpine, `apk add helm kustomize`): `scripts/render-config.sh` → `git diff --exit-code config/`, `kustomize build` of `config/default`, `config/fleet`, `config/samples/*`, kubeconform (with Gateway API's CRD schemas). The same shape as today's CRD check (compared with `cargo run -- crds`).
- It becomes a required check only after the job is on main.
- A PR that changes the chart renders `config/` again (CI finds the drift).
- The release workflow (`release.yml`) makes `install.yaml`, `install-fleet.yaml` and `crds.yaml` and attaches them (next to today's chart `.tgz` and CRDs).

### 3.3 Controller settings that Kustomize can change

- The chart passes the controller's settings as `args`, so with Kustomize one would JSON-patch the n-th element of the list. Every flag can also be read from an environment variable (`RPROXY_GATEWAY_*`, clap's `env`), so the chart puts the settings in a ConfigMap `rproxy-gateway-config` passed with `envFrom`, and `args` is `[controller]` alone. Kustomize changes it with `configMapGenerator` (`behavior: merge`). **The chart's values do not change** (existing values keep working).
- Note: in clap, arguments win over environment variables. The chart's `controller.extraArgs` is appended to the args as it is (stronger than the environment).
- A changed ConfigMap rolls the pods (Helm: a hash annotation on the template; Kustomize: `configMapGenerator`'s hashed name).

### 3.4 What to change where

| To change | Helm | Kustomize |
|---|---|---|
| The controller (replicas, resources, nodeSelector, flags) | `controller.*`, `managed.*` | a patch on `config/default`, `configMapGenerator` |
| The fleet's DaemonSet | `fleet.*` | a patch on `config/fleet` |
| managed pods and Services (every Gateway's default) | `managed.parameters` (2.7) | add an `RproxyGatewayParameters` `rproxy-default` and patch the GatewayClass's `parametersRef` (an example in `config/samples/`) |
| managed pods and Services (one Gateway) | the tenant writes an `RproxyGatewayParameters` in the Gateway's namespace and names it in `infrastructure.parametersRef` (A) | the same |

### 3.5 Tests

- The CI job `config (kustomize)` (above).
- Acceptance (`acceptance.yml`) gets an input `install: helm | kustomize`. `kustomize` installs `config/default` with an overlay (replicas, images) and runs the same scenarios (after B's PR).

## 4. C. The UI on Kubernetes (the gateway side)

The UI's image, chart (`oci://ghcr.io/max3584/charts/rproxy-ui`), migration Job and usage collection are in the UI repository's design. The UI's chart is not a subchart of rproxy-gateway's (separate versions; the UI also works with VM rproxy alone). rproxy-gateway's chart only gets the values that connect it to the UI.

### 4.1 The UI watching rproxy on Kubernetes

Today's credentials: managed rproxy has a token per Gateway (derived from the master token with HMAC, scopes `rules:read`, `rules:write`, `acme:write`) and a control API certificate issued by the CA. Both are the controller's; given to the UI, they could write.

**The controller makes read-only credentials for the UI and hands them over in one Secret in the UI's namespace** (both sides must opt in).

1. The administrator sets `ui.namespace: rproxy-ui` (`--ui-namespace`) and `ui.podSelector` (default `app.kubernetes.io/name: rproxy-ui`, `app.kubernetes.io/component: ui`) in rproxy-gateway's chart. Unset, nothing is made (as today).
2. Each Gateway's `tokens.yaml` gets a second token `rproxy-ui`: derived as `HMAC(master, "rproxy-gateway-ui/<id>")` (a value different from the controller's), scopes **`rules:read` and `metrics:read` only**. rproxy refuses writes with `403`, so this does not rely on the UI. (Found while building it: rproxy v0.4.1 reads its token file only at start and on SIGHUP, so the pods roll once; 4.2.)
3. The controller writes a Secret `rproxy-ui-discovery` in the UI's namespace: `nodes.yaml` (a group `k8s:<ns>/<name>` per Gateway and a node per pod, `url: https://<pod IP>:9443`, `tls_server_name: <id>.rproxy-api.rproxy-gateway.internal`, `readonly: true`), `ca.crt` (the CA certificate only, no key), `token-<id>`. Gateways whose parameters say `ui.visible: false` are left out. In fleet mode, every fleet pod (the token is added to `rproxy-gateway-token`). Only pods that take the UI's token are listed: Ready (with the readiness gate `ruleset-applied` True), not being deleted, and made from the pod template with the current token file (the `rproxy.max3584.net/api` hash) (decided in v0.4.3: repeated 401s from old pods would make rproxy lock the UI out; the last interval of a stopping pod's usage is not collected, Q16).
4. NetworkPolicy: each managed Gateway's NetworkPolicy also lets `ui.podSelector` in the UI's namespace reach 9443 (only Gateways with `ui.visible`). Not certsync (9444).
5. The UI reads `RPROXY_UI_K8S_DISCOVERY=/etc/rproxy-ui/k8s` (the Secret's volume) and reads it again when the files change.

- Delay: the kubelet updates Secret volumes within 1-2 minutes. Right after a pod IP changes, the UI asks the old IP, fails, and recovers at the next reload (acceptable for read-only pages and usage).
- Boundary: whoever can read Secrets in the UI's namespace can read the rules (targets, labels) and statistics of every Gateway shown to the UI. Not write, no keys, no other Gateway's rproxy. Written in SECURITY.md.
- Not chosen:

| Option | Why not |
|---|---|
| The UI reads pods and Gateway Secrets through the Kubernetes API | the UI would need to read Secrets cluster-wide (`resourceNames` cannot narrow list and watch) |
| The UI asks the controller, which relays to rproxy | the controller becomes the UI's data path and needs a new entry point with UI authentication, for the same read-only data. Considered if the pod IP delay hurts |
| Give the UI the controller's token | it writes (`rules:write`); the rule set owner would be the same and `409 owned` would no longer protect |

### 4.2 As built in v0.4.3

As in 4.1. Details:

- The nodes of `nodes.yaml` are `k8s:<ns>/<gateway>/<pod name>` (fleet: `k8s:fleet/<pod name>`), each with `url`, `tls_server_name`, `tls_ca: ca.crt`, `token_file: token-<id>` and `readonly: true`; the groups have `readonly: true` too. Groups by name, pods by name; written only when the content changes. A Gateway without a pod gets no group.
- When no Gateway is shown, the Secret is deleted (the UI's chart mounts the Secret volume with `optional: true`). When `ui.namespace` is unset, delete the Secret in the former namespace by hand.
- Only Gateways with valid parameters are shown (one kept in its last good shape with `InvalidParameters` is not listed and loses the UI's token).
- Fleet pods are listed only when every Gateway they serve is shown (fleet pods hold every Gateway's rules).
- The UI's token is in the token file, which is part of the pod template's hash (`rproxy.max3584.net/api`). rproxy v0.4.1 reads its token file only at start and on SIGHUP (rproxy-api docs/API.md), so setting `ui.namespace` and showing or hiding a Gateway roll that Gateway's pods once (`maxUnavailable: 0`, readiness gate, graceful shutdown). With `ui.namespace` empty the Secrets and Deployments are as before. The fleet's DaemonSet is the chart's: `rollout restart` it by hand after the UI's token is added. Avoiding the roll needs rproxy to read its token file again when it changes (like `RPROXY_CERT_CHECK_SECS` for certificates): max3584/rproxy-api#253; once it ships, rproxy that reports it in `features` is not rolled (a TODO in the code). With 2 or more replicas the roll's gap is under a second (the same as the acceptance test's d. rollout restart).
- v0.4.4 (rproxy v0.4.2, max3584/rproxy-api#253): rproxy reads a changed token file again (`features.tokens_reload`, `RPROXY_TOKENS_CHECK_SECS`, 10 s by default). With such an rproxy (the shipped image, or an image a pod said so of) the UI's token is left out of the hash and the pods do not roll; the fleet needs no `rollout restart` either. Instead the controller asks `GET /rules` with the UI's token (every 15 s per pod until it is taken; rproxy locks out a source refused 20 times in a minute) and lists only the pods that take it in the discovery Secret.

### 4.3 Tests (the gateway side)

- Unit: how the UI token is derived and its scopes, the discovery Secret (no keys, `ui.visible: false` not listed), the NetworkPolicy.
- Acceptance: an input `ui: true` also installs the UI's chart: the discovery Secret's pods show in the UI, the UI's token gets `403` on `PUT /rulesets`.

## 5. rproxy-api #240 and #241 (not used by rproxy-gateway)

- #240 the certificate API (`PUT /certs/{name}`): keys cross the control API. rproxy-gateway keeps mounted Secrets and certsync (rproxy-api's design 3.3; "Designs not chosen" in [DESIGN.md](DESIGN.md)). managed pods have a read-only root and nowhere to write.
- #241 rule set persistence: the source of truth is etcd; after an rproxy restart the controller waits for `/readyz` and PUTs again. Persisting would bring back the rules of Gateways deleted while rproxy was down. The controller's token has no `persist`, so nothing is persisted without doing anything.

## 6. E. Stopping on SIGTERM (the gateway side)

rproxy-api adds `--shutdown-delay` / `RPROXY_SHUTDOWN_DELAY` (after SIGTERM, `/readyz` says `draining` and rproxy keeps accepting) and `--shutdown-drain` / `RPROXY_SHUTDOWN_DRAIN` (stop listening and wait for the open connections) (both 0 by default in the binary; `features.graceful_shutdown`).

### 6.1 When to wire them

- rproxy-api v0.4.1 has them. The chart's rproxy image (`rproxy.image.tag`, the default of `--rproxy-image`, `RPROXY_VERSION` in release.yml) moved to 0.4.1.
- An older rproxy image through `rproxy.image` ignores `RPROXY_SHUTDOWN_*` and stops at once on SIGTERM. So the new shape (no preStop, `/readyz`) is used only once the pod's rproxy is known to have `features.graceful_shutdown`: the image the controller ships (`--rproxy-image`'s default) at once, another image once a pod running it answers in `/capabilities` (its pods roll once more; the controller remembers such images while it runs). While unknown, v0.4.1's shape (preStop, `/healthz`, no `RPROXY_SHUTDOWN_*`).
- The token file's `allow_freebind: true` (rproxy v0.4.20's `features.control_limits`, #105) is decided more carefully: only once every pod there is (Pending ones too) has itself answered in `/capabilities` (per rproxy container of the pod: asked again after a restart or a changed `imageID`, #112), and an image remembered by name is not trusted (a tag pushed again, other contents per node; v0.4.19 and earlier refuse a token file with the field, and such a pod cannot start again). Managed also needs the image the pods roll to be known (the shipped image, or one a pod running it answered for). See [SECURITY.md](SECURITY.md), "Owners of rproxy's rule sets". Because the rproxy has `tokens_reload`, adding it does not roll the pods (it is not part of the hash).

### 6.2 Shape

- managed (rproxy with `features.graceful_shutdown`): `RPROXY_SHUTDOWN_DELAY` and `RPROXY_SHUTDOWN_DRAIN` from A's `rproxy.shutdown`, else the controller's `--shutdown-delay` (15 s by default) and `--shutdown-drain` (25 s by default) (the chart's `managed.shutdown`). No preStop; `terminationGracePeriodSeconds` is delay + drain + 5 (45 by default). Readiness on `/readyz` (6.3).
- `managed.preStopSeconds` / `--pre-stop-secs` is unset by default now (no preStop for a new rproxy, 15 s for an older one). An install that sets it (a value written for 0.4.1) keeps it, as a preStop on every pod (the grace period is preStop + delay + drain + 5).
- fleet: the chart's `fleet.shutdown` (delay 5 s and drain 25 s by default; the grace period is delay + drain + 5). It is hostNetwork without Service endpoints, so point the outside load balancer's or VIP's health check at `https://<node>:9443/readyz` and make the delay longer than it takes to let go (interval x failures) (README and values say so).
- The controller does not PUT to pods being deleted (`deletionTimestamp`; as before. rproxy also refuses changes with `503 shutting_down` during the delay and drain).

#### Acceptance comparison

rproxy v0.4.1, 2 replicas, l2-local (MetalLB L2 + `Local`) and l2-cluster (MetalLB L2 + `Cluster`), six combinations, one run each. Values are the scenarios' longest time without a 200 (seconds): b1/b2 a pod deleted (not on / on the announcing node), c a drain, d a rollout restart, h a parameters change, f the controllers and rproxy restarted together (no limit). Failed: the failed requests of b1 to h together.

| shape | l2-local b1/b2/c/d/h | failed | f | l2-cluster b1/b2/c/d/h | failed |
|---|---|---|---|---|---|
| A. preStop 15, delay 0, drain 0, `/healthz` (v0.4.1) | 0.3/1.2/1.2/0.1/1.2 | 9 | 1.3 | 0.1/0.1/0.1/0.2/0.2 | 0 |
| B. preStop 15, delay 0, drain 25, `/healthz` | 0.2/**4.7**/0.2/0.2/0.2 | 122 | 6.1 | 0.2/0.2/0.2/0.2/0.2 | 0 |
| C. preStop 0, delay 15, drain 25, `/healthz` | 0.1/**6.1**/1.2/0.2/1.2 | 140 | 5.8 | 0.2/0.2/0.3/1.2/0.2 | 1 |
| **D. preStop 0, delay 15, drain 25, `/readyz` (chosen)** | 1.2/0.2/1.2/1.2/1.2 | 12 | 0.2 | 0.1/0.2/0.2/0.2/0.2 | 0 |
| E. preStop 15, delay 0, drain 25, `/readyz` | 0.2/**4.0**/0.2/1.2/0.2 | 104 | 2.6 | 0.2/0.2/0.2/0.2/0.2 | 0 |
| F. preStop 10, delay 5, drain 25, `/healthz` | 0.1/**6.0**/1.2/1.2/0.2 | 139 | 4.6 | 0.1/0.1/0.2/0.1/1.2 | 1 |

- The shapes that add a drain without taking the endpoint out before the listeners close (B, C, E, F) lost 4–6 s in l2-local's b2 (deleting the pod on the announcing node), over `GAP_LIMIT` (3 s). From the moment the listeners close until the pod is gone (the few seconds connections take to end), the endpoint stays `serving`, and MetalLB does not move until the pod is gone. E uses `/readyz` but with no delay, the listeners close before readiness fails (up to 4 s).
- With D, `/readyz` says `draining` on SIGTERM, and during the delay (rproxy still accepting) the endpoint goes and MetalLB moves. Gaps are like v0.4.1's (A) (one request, 1.2 s at most in l2-local), and open connections get to finish in the drain. In l2-cluster no shape differs.
- A 5 s delay (the design's first idea) was not measured. Readiness takes up to 4 s to fail (2 s x 2), so the default is 15 s, like v0.4.1's preStop.

### 6.3 Readiness on `/readyz`? (10. Q4)

**`/readyz` for rproxy with `features.graceful_shutdown`** (`managed.readinessProbe.path` / `--readiness-path` can set `/healthz`). Older rproxy stays on `/healthz`.

- At design time, `/readyz` `draining` dropping the endpoint's `serving` first looked like v0.4.1's rejected shape (a stopping pod's gate set to `False` first), which made MetalLB L2 + `Local` gaps longer. Measured, rproxy keeps accepting during the delay, so D (`/readyz`) was like A and shorter than the shapes adding a drain on `/healthz` (B, C) (6.2's table).
- Liveness stays on `/healthz` (a `draining` rproxy is not restarted).
- At start the readiness gate (rule set applied) is a stronger condition than `/readyz`, so start-up is no faster or slower.
- bgp and nodeport-lb were not compared (bgp is recorded only). If needed, `managed.readinessProbe.path` sets `/healthz` back.

### 6.4 Tests

- Unit: the environment variables and the grace period (flags, parameters, rounding); without `features.graceful_shutdown` the preStop and `/healthz` stay and no `RPROXY_SHUTDOWN_*` is passed; how an image becomes known (the shipped image, pods' `/capabilities`, remembered).
- e2e: `rproxy:e2e` (rproxy-api's master) is not the shipped image, so its pods roll to the new shape (no preStop, `/readyz`, `RPROXY_SHUTDOWN_*`, a 45 s grace period) once they answer `graceful_shutdown`.
- Acceptance: failed requests have been in the summary already. Input `strict` (false by default): the scenarios `GAP_LIMIT` applies to (b, c, d, h, i) fail on any failed request (bgp stays record-only). With `source=checkout`, if the chart's rproxy image is not published yet, it is built from rproxy-api's release binary of the same version.

## 7. F. VIPs held by rproxy pods (dropped)

v0.4.4 added the fleet's `vip` sidecar (`rproxy-gateway vip`, the chart's `fleet.vip`: a Lease per VIP picks the holder, which adds the VIP to its node's interface and sends gratuitous ARP / unsolicited NA); v0.4.5 removed it.

- Why: providing addresses (VIPs) and moving them is the platform's job (MetalLB, kube-vip, Cilium LB IPAM, cloud load balancers, keepalived on the nodes), and each has a well-used implementation. Owning it in rproxy-gateway meant a NET_ADMIN / NET_RAW container, Lease RBAC, ARP / NDP handling and network failure tests. rproxy can listen on several addresses (`--listen-addr`, a Gateway's `spec.addresses`), so rproxy-gateway only makes rproxy listen on the right addresses, and [PLATFORM.md](PLATFORM.md) describes how to provide them.
- `fleet.vip` existed in v0.4.4 for one day and was off by default (opt-in), so it was removed in a patch. `helm upgrade` with `fleet.vip` still in the values fails (the chart's `fail`). Cleaning up the leftover Leases, RBAC and node addresses: "Moving off v0.4.4's `fleet.vip`" in [PLATFORM.md](PLATFORM.md).
- v0.4.4's acceptance values (kind, one VIP, 3 s Lease): planned moves (deleting the holder pod, rollout restart, drain) 0.1-1.2 s, losing the node (`docker pause`, `docker kill`) 5.7-6.4 s. kube-vip (ARP, Leases) and keepalived (VRRP) give the same shape; their settings decide the numbers.

## 8. Changes to the acceptance test (`acceptance.yml`)

| Input | Default | What | PR |
|---|---|---|---|
| `managed_replicas` | `2` | as today (`managed.replicas`) | — |
| `install` | `helm` | `kustomize` installs `config/default` with an overlay | after B |
| `ui` | `false` | also installs the UI's chart and checks 4.3 | C |
| `strict` | `false` | fails if E's checks see any failed request | E |

The gap limit (`GAP_LIMIT`) fails a run only for what rproxy-gateway controls: pod deletions, drains, rollouts and parameters changes measured in l2-local, l2-cluster and nodeport-lb. `bgp` gaps (route withdrawal, BFD) and lost nodes are the CNI's, the load balancer's or the network's time, so they are recorded only (`info (network-dependent)`).

Scenarios added (A), run after today's a-g; SKIP when the `RproxyGatewayParameters` CRD is not installed (an older published chart).

- h. Change a Gateway's parameters: with a namespace admin's permissions, write an `RproxyGatewayParameters` and name it in the Gateway's `infrastructure.parametersRef` (one more replica, resources). The pods are replaced under traffic, `Accepted` stays True, the longest gap stays within `GAP_LIMIT`.
- i. Invalid parameters: with the same permissions, write tolerations → the Gateway is `InvalidParameters` and `Programmed: True`, the Deployment does not change and traffic goes on (gap within `GAP_LIMIT`). Fixing it brings `Accepted: True` back.

## 9. Order

1. This document (a docs PR).
2. A: `RproxyGatewayParameters` (v0.4.2).
3. B: the chart's ConfigMap, `config/`, `install.yaml` on releases (v0.4.2). A and B both change the chart; whichever goes in second renders `config/` again with `scripts/render-config.sh`.
4. E: wire rproxy-api v0.4.1's `RPROXY_SHUTDOWN_*` (6.).
5. C: after the UI's chart, the discovery Secret and the UI token.
6. F: the fleet VIP; large, so a patch of its own (v0.4.4). Dropped in v0.4.5 (7.).
7. Acceptance (8.) is run by hand on each PR's branch to check nothing regresses from v0.4.1.

## 10. Decisions

| # | Question | Decision |
|---|---|---|
| Q1 | One CRD for A, or a separate cluster-scoped kind for classes | **One** (namespaced; the class's reference only in the controller's namespace; `policy` only from the class's reference) |
| Q2 | What happens to a Gateway that ran when its reference becomes invalid | **It keeps its last good shape** (`Accepted: False`, `Programmed: True`). A Gateway's rproxy with a Deployment is never deleted because of an invalid reference |
| Q3 | The default `drain` of the rproxy binary | decided in rproxy-api's design (0 in the binary). The managed default is delay `15s` and drain `25s` (decided with the acceptance test; 6.) |
| Q4 | Defaults that change: the PDB with 2+ replicas, `externalTrafficPolicy: Local` for NodePort, readiness on `/readyz`, the grace period | the PDB was done in v0.4.1. NodePort stays `Cluster` (v0.4.1's measurements). readiness is on `/readyz` (decided with E's acceptance test; 6.3). The grace period is delay + drain + 5 (6.2) |
| Q5 | What tenants may set by default | the table of 2.5. `service.type`, `loadBalancerClass`, nodeSelector, tolerations, affinity, priorityClass open through the class's `policy`. `image` and `extraEnv` never open to tenants |
| Q6 | Move the chart's controller settings from args to a ConfigMap (`envFrom`) | **Yes** (chart values unchanged) |
| Q7 | The UI's chart as a subchart of rproxy-gateway's | **No** (separate chart and versions). rproxy-gateway's chart only gets values such as `ui.namespace` |
| Q8 | How the UI watches rproxy on Kubernetes | **The controller writes read-only tokens and a discovery Secret into the UI's namespace** (the administrator's `ui.namespace` and the Gateway's `ui.visible`) |
| Q9 | Show Kubernetes rules to UI users who are not administrators | **Administrators only**; mapping namespaces to Keycloak groups later |
| Q17 | F's approach | v0.4.4: 1b (fleet + our own `rproxy-gateway vip`; Leases, gratuitous ARP / NA). **Dropped in v0.4.5; addresses are left to the platform** (7., [PLATFORM.md](PLATFORM.md)) |
| Q19 | Separate listeners per VIP | **No** in v0.4.4 (`0.0.0.0` as is). v0.4.5 adds `fleet.listen: addresses` (listening on the Gateway's `spec.addresses`; rproxy-api v0.4.3's `listen_freebind`; the default stays `wildcard`; 12.) |
| — | Versions | **No v0.5.0**; patches from v0.4.2 on |
| — | The class's default parameters in the chart | **Rendered only when `managed.parameters` is not empty** (`helm upgrade` does not install new CRDs; 2.7) |

Q10-Q16 (the UI's migrations and MariaDB, rproxy-api #240 and #241, usage) are in the UI's and rproxy-api's designs.

## 11. The rest of the Gateway API (v0.4.5, rproxy v0.4.3)

Closing "Not claimed" of docs/en/CONFORMANCE.md (requested by the owner, 2026-10-08). What rproxy needs is in rproxy-api's docs/en/DESIGN-v0.4.x.md, 7. Each is told by rproxy's `features`; with an rproxy without it things stay as before (routes using the feature are `UnsupportedValue`, no 421).

### 11.1 421 Misdirected Request (`GatewayHTTPSListenerDetectMisdirectedRequests`)

- With two or more `HTTPS` listeners on a port, the rule's `tls.misdirected.groups` gets one group per listener (the host name in rproxy's form, `*.example.com` → `**.example.com`; `*` for a listener without a host name). rproxy answers 421 when the SNI and the Host fall in different groups. A Host of no listener (no `*` listener) is routed as before: 404.
- With one listener there is nothing to tell apart, so none is written. `TLS` (Terminate) listeners do not speak HTTP and are left out.
- Not written for rproxies without `misdirected` in `http_options` (rproxy v0.4.3): requests reach another listener's routes, as before.

### 11.2 `CORS`, `RequestRedirect` and `RequestMirror` filters on a backendRef

- That backend's `servers[].middlewares` get middlewares shaped as for the rule's filters (`cors`, `redirect_regex`, `mirror` with the mirror's service). Only when rproxy v0.4.3's `server_middleware_kinds` has `cors`, `redirect_regex` and `mirror` (with other rproxies the route is `UnsupportedValue`).
- ReplacePrefixMatch of `RequestRedirect`, as of `URLRewrite`, only when the rule has one path prefix (a server serves all of the rule's matches).
- A mirror copies only the requests that land on that backend (rproxy copies once per request). A mirror whose backend is not found is dropped with `ResolvedRefs: False`, as for the rule's filter.
- `ExtensionRef` on a backendRef is still refused (there is no check of the `RproxyMiddleware`'s kind per server).

### 11.3 `ExternalAuth` (HTTP and gRPC)

- The `ExternalAuth` filter becomes rproxy's `forward_auth` (with `service`, `client_request`, `allow_status`, `response_headers: ["*"]`, `forward_body` and `protocol: grpc` added in v0.4.3). It asks a service of the backendRef's Service pod IPs (from EndpointSlices, as other backends; BackendTLSPolicy applies the same way).
- HTTP: Host, method, path and Content-Length, which the Gateway API says are always sent, go with `client_request`. `Authorization` is always in `request_headers` (the Gateway API's "only the fixed ones when `allowedHeaders` is empty"; rproxy's `request_headers` sends all when empty). An empty `allowedResponseHeaders` is `["*"]` (headers describing the answer itself are not copied). Only 200 allows (`allow_status`).
- gRPC: an empty `allowedHeaders` is all headers (the same meaning in the Gateway API and rproxy). The service is h2c (h2 and `tls` under a BackendTLSPolicy).
- `forwardBody.maxSize` (0 sends no body). Larger bodies get 413 (the filter's description and Envoy's default, "reject", rather than the type's "truncate"; rproxy-api's design 7.3).
- When the auth backend cannot be used (not found, no ReferenceGrant, no ready pod, no usable CA in its BackendTLSPolicy), the rule answers 500 (`ResolvedRefs: False`) so that nothing goes through unchecked. For `ExternalAuth` on a backendRef, only that backend's share gets 500 (`servers[].status`; with rproxies without it the backend is left out).
- Claimed features: `HTTPRouteExternalAuth`, `HTTPRouteExternalAuthHTTP`, `HTTPRouteExternalAuthGRPC`, `HTTPRouteExternalAuthForwardBody` (GatewayClass `supportedFeatures`). Gateway API v1.6.3's conformance has neither these feature names nor tests (not in `pkg/features`), so the tests are `tests/rproxy.rs` (a real rproxy), unit tests, and rproxy-api's `tests/ext_authz.rs`.

### 11.4 rproxy's CRDs to `v1beta1`

- The four CRDs (`RproxyRule`, `RproxyMiddleware`, `RproxyPolicy`, `RproxyGatewayParameters`) serve `v1beta1` (the stored version) and `v1alpha1` (`deprecated: true`, with a `deprecationWarning`). The schema is the same, so there is no conversion webhook: `conversion.strategy: None` (the API server only rewrites `apiVersion`). `rproxy-gateway crds` makes the `v1alpha1` entry from the `v1beta1` types (a unit test checks the schemas are equal).
- The controller watches the CRDs at discovery's preferred version (as before): `v1beta1` with the new CRDs, and `v1alpha1` when `helm upgrade` left the old CRDs (`v1alpha1` only). Status (`RproxyRule`'s `status`) is written at the same version.
- When the chart renders the class's default `RproxyGatewayParameters`, it uses `v1beta1` if the cluster serves it, else `v1alpha1` (Helm's `.Capabilities`; `helm install` looks after installing `crds/`). `config/`, examples and e2e use `v1beta1`. e2e writes one `RproxyRule` as `v1alpha1` and checks it reads as `v1beta1` and that the stored version is `v1beta1`. The acceptance test writes the CRDs' stored version (it works with an older published chart too).
- **Upgrading from v0.4.4**:
  1. `kubectl apply --server-side -f https://github.com/max3584/rproxy-gateway/releases/download/v0.4.5/rproxy.max3584.net.yaml` (`helm upgrade` does not update CRDs; Kustomize's `config/crd` is applied along).
  2. Upgrade the controller. Existing `v1alpha1` objects read as `v1beta1` as they are (nothing to rewrite). A controller upgraded before the CRDs keeps working on `v1alpha1`.
  3. Change your manifests' `apiVersion` to `rproxy.max3584.net/v1beta1` when convenient (`v1alpha1` only warns).
- **Stored versions**: existing objects stay stored as `v1alpha1` in etcd until they are next written (the CRDs' `status.storedVersions` is `["v1alpha1", "v1beta1"]`); with one schema nothing behaves differently. Before a future (minor) version stops serving `v1alpha1`, rewrite every object (`kubectl get rproxyrules,rproxymiddlewares,rproxypolicies,rproxygatewayparameters -A -o json | kubectl replace -f -`, or kube-storage-version-migrator) and then set `status.storedVersions` to `["v1beta1"]` (`kubectl patch crd <name> --subresource=status --type=merge -p '{"status":{"storedVersions":["v1beta1"]}}'`). v0.4.x keeps serving `v1alpha1` (patches do not break).

### 11.5 Mesh (GAMMA): an assessment (not built)

The Gateway API's Mesh support (GAMMA; conformance profiles `MESH-HTTP` and `MESH-GRPC`, features `Mesh`, `MeshClusterIPMatching`, `MeshConsumerRoute` and others) puts a **Service** in the `parentRefs` of HTTPRoutes and GRPCRoutes, applying routes to traffic from pods to Services inside the cluster (east-west). As the owner asked, it is not built; this is the assessment (2026-10-08).

**What it takes**

| Part | What | rproxy-gateway / rproxy today |
|---|---|---|
| Capturing traffic | Send every pod's outgoing traffic to rproxy: inject a sidecar per pod (a mutating webhook plus an init container or CNI plugin writing iptables / nftables rules), or a proxy per node (Istio ambient's ztunnel, Cilium's way; eBPF or TPROXY catching all pods of the node) | None. The fleet's hostNetwork DaemonSet exists but does not intercept pod traffic |
| Routing by the original destination | Read a captured connection's original destination (`SO_ORIGINAL_DST` or the TPROXY destination) and pick L7 routes per Service ClusterIP:port, as a "virtual listener" (`MeshClusterIPMatching`). Services without routes must behave like kube-proxy (spread over pod IPs) | rproxy's rules are keyed by the listening (address, port). Choosing by the original destination is a large rproxy-api change (a new kind of listener, as many rules as the cluster has Services) |
| Every Service's settings | Every Service and EndpointSlice of the cluster, routed or not, goes to every proxy (thousands of Services, busy EndpointSlices). Today's "one Gateway = one rule set PUT" replaces everything each time and would be heavy | Rule set PUTs replace the whole set (with an etag); there is no incremental distribution (like incremental xDS) |
| Consumer routes | `MeshConsumerRoute`: a route that applies only when pods of the route's namespace send. The sender (which pod) must be known | A table from source IP to pod and namespace would be needed |
| Identity and mTLS | Meshes usually do mutual TLS with workload certificates (SPIFFE) (the Gateway API conformance does not ask for it, but a mesh is used for it): a CA, issuing and rotating certificates, a key per pod | rproxy terminates TLS, does TLS to backends and checks client certificates, but issues no per-pod certificates |
| The conformance setup | The mesh tests (22 in v1.6.3) exec into echo pods of the `gateway-conformance-mesh` namespace and curl Services; namespace labels (`--namespace-labels`) turn injection on | Without injection not a single test can run |

**Estimate**: in rproxy-api, listeners choosing by the original destination and incremental application of large rule sets; in rproxy-gateway, an injection webhook and an iptables init (or CNI), rendering all Services, the sender table, and (if used) mTLS certificates. Several times all of this section 11, and it sits in the path of all pod traffic, so a failure spreads over the whole cluster (today: Gateway traffic only). The acceptance tests and the security lines ("rproxy pods do not use the Kubernetes API", "tenants stay in their namespace") would need redoing too.

**Recommendation: do not build it.** rproxy-gateway stays north-south (Gateway). Where in-cluster traffic needs policies or mTLS, run a mesh (Istio ambient, Linkerd, Cilium) next to it (rproxy-gateway is the entrance, the mesh is between pods; whether the Gateway's rproxy pods join the mesh is the mesh's setting). If demand becomes clear, consider it in the next minor (a big change of shape), not a v0.4.x patch, starting from a per-node proxy (close to ambient; the fleet DaemonSet could carry it). docs/en/CONFORMANCE.md keeps Mesh under "Not claimed".

## 12. Listening on each Gateway's addresses in fleet (v0.4.5)

The fleet's rules listen on `0.0.0.0` (`--listen-addr`), so rproxy refuses (`409`) a second Gateway on the same port, even on another address. With rproxy-api v0.4.3's `listen_freebind` (listening on an address not on the node yet, `IP_FREEBIND`), each Gateway can listen on its own addresses. Putting the addresses on the nodes (announcing, moving them) is the platform's job (MetalLB, kube-vip, Cilium LB IPAM, a cloud LB, keepalived on the hosts...); rproxy-gateway only listens (it does not rely on the VIP sidecar; the owner's decision). Revisits 10. Q19.

- Value: the chart's `fleet.listen: wildcard | addresses` (default `wildcard`, as before). `addresses` gives the controller `RPROXY_GATEWAY_FLEET_LISTEN=addresses` and `RPROXY_GATEWAY_ADDRESS_CIDR` (`managed.addressCIDRs`).
- Addresses listened on: the Gateway's `spec.addresses` (when every one is inside `--address-cidr`; IPv4 as `listen_addr`, the rest `extra_listen_addrs`). Not changed by which node has the address (with `listen_freebind` every fleet pod listens with the same rule, and traffic arrives on the node the address is on; a moving address does not change the rules). Rule keys become `tcp/<address>:443`. Gateways without `spec.addresses` keep the wildcard. The Gateway's `status.addresses` are its `spec.addresses`.
- rproxy version: only while every fleet pod's rproxy has `features.listen_freebind` (if a pod that answered lacks it, back to the wildcard, logged; a new pod that has not answered yet does not switch it back). The fleet's pods need not be re-created (a per-rule mark).
- Conflicts: in fleet every Gateway's rules go to the same rproxy. When two Gateways use the same port on the same address (or a wildcard covering it), the **older Gateway** (creation time, then namespace and name) keeps it; the newer one's rule is left out of its set and its listener is `Accepted: False` (`PortUnavailable`, "tcp/192.0.2.10:443 is used by Gateway ns/name"). The same with `wildcard` (before, whichever was applied first won and the other showed rproxy's `409` in `Programmed: False`). rproxy's `409` stays as a backstop.
- UDP: the rule listens on the address itself, so replies leave from it (no `IP_PKTINFO` needed).
- Guard: traffic to an address reaches only that address's Gateways. Addresses are limited to the administrator's `managed.addressCIDRs` (the same guard as `spec.addresses` before; [SECURITY.md](SECURITY.md)).
- Acceptance: `mode=fleet` (no VIPs, `fleet.listen=addresses`) and the input `rproxy_ref` (rproxy built from an rproxy-api branch or tag). Scenario q: two addresses of kind's docker network are put on one worker with `ip addr add`, standing in for the platform (the network part is recorded only), and two Gateways (one per address) on the same ports 8080, 8443 and UDP 9002. Both Programmed (before the addresses are on a node), each address reaching its own backend; a third Gateway asking for 8080 on the first address gets `PortUnavailable`, and the wildcard `acc` (80, 443, 9000) and the first are undisturbed (`GAP_LIMIT`).

## 13. Lost nodes and backends (v0.4.5)

When a node stops, its backend pods stay among the destinations until the node turns NotReady and the EndpointSlice says `ready: false` (node-monitor-grace-period, 40–60 s), and rproxy keeps sending to them. A pod on a stopped node does not answer SYNs, so a connection fails only after rproxy's connect time (L7: 5 s; L4: 5 s with several destinations, else the OS's retries, about 2 minutes). Detecting the lost node itself (the CNI's, the load balancer's, node monitoring) is out of scope (recorded only; 8.). What rproxy-gateway decides:

| Item | Shape | Default |
|---|---|---|
| a. EndpointSlice conditions | Only `ready` endpoints (unset: true). `terminating` ones are not used, except the `serving` terminating ones when no endpoint is ready (KEP-1669, as kube-proxy: a Service whose every pod is stopping still answers while they drain). `ready: true` with `terminating: true` is not taken as ready | Always (before, only `ready` was read, and serving terminating endpoints were dropped too) |
| b. Passive health checks | rproxy's `outlier_detection` on every backend the controller renders. HTTP (services of HTTPRoutes, GRPCRoutes): `consecutive_gateway_failures: 3` (502, 503, 504, no connection, a response timeout), `consecutive_5xx: 0` (the app's own 5xx do not eject), `ejection_time: 10s`, `max_ejection_time: 1m`, `max_ejected_percent: 50`. L4 (TCP, TLS, UDP rules): `consecutive_failures: 1`, `ejection_time: 10s`, `max_ejection_time: 1m` (rproxy's default of 1 failure for 10 s, plus doubling up to a limit when it keeps failing) | On (the chart's `backends.outlierDetection`; `null` turns it off) |
| c. Connect timeouts | `timeouts.connect: 1s` for HTTP services, `connect_timeout: 1s` for L4 tcp rules (rproxy v0.4.3; then the next destination; with one destination the client's connection is closed) | On (the chart's `backends.connectTimeout`; `""` for rproxy's own) |

- Overrides: an RproxyPolicy's `outlierDetection` (Gateway, listener, Service) is used as it is and the default is not added. To turn ejection off: `outlierDetection: {max_ejected_percent: 0}`. Connect and response timeouts: RproxyPolicy's `connectTimeout` and `responseTimeout` (added in v0.4.5; d. below).
- Controller flags: `--backend-outlier-http`, `--backend-outlier-l4` (`key=value,...`, empty for none), `--backend-connect-timeout-http`, `--backend-connect-timeout-l4` (empty for rproxy's own); `RPROXY_GATEWAY_BACKEND_*`.
- rproxy version: `connect_timeout` is sent only to rproxy with `features.connect_timeout` (v0.4.3). `outlier_detection` and `timeouts.connect` exist since v0.4.0.
- A changed default: existing Gateways' rules get them too (the owner's request; the rules change in place, connections are not cut).
- Acceptance: scenario p (record-only, managed): a node with an echo pod and no rproxy in the path is `docker kill`ed (`P_HOW=pause`: `docker pause`d); measured are how long requests keep failing (the last failure), when the EndpointSlice says NotReady, and when 10 s pass without a failure. The input `rproxy_ref` builds rproxy from an rproxy-api branch.

#### Values from the acceptance test

Measured with v0.4.4's `mode=fleet-vip` (the VIP sidecar is gone in v0.4.5; the VIP plays no part in backend failures), scenario p: of the nodes with an echo pod (3, one per worker), one that holds neither the VIP nor the controller's leader is stopped. Probes: HTTP, HTTPS and TCP every 0.1 s, a new connection each (`--max-time 2`). Recorded only.

| How | Version | Failed (HTTP/HTTPS/TCP) | Longest gap | Failing for (last failure) | NotReady |
|---|---|---|---|---|---|
| `docker kill` | before (chart 0.4.4, rproxy 0.4.2; run 37881266745) | 29/30/4 (781) | 2.3 s | 47.1 s (until NotReady) | 47.0 s |
| `docker kill` | after (this version, rproxy v0.4.3, HTTP connect 1 s; run 37882953598) | 9/9/0 (1146) | 1.2 s | 37.5 s (only at 0–1 s, 11–14 s, 35–37 s) | 44.9 s |
| `docker kill` | after (HTTP connect 2 s; run 37881273245) | 10/18/0 (1055) | 2.2 s | 44.9 s | 44.9 s |
| `docker pause` | before (run 37878937573) | 30/30/30 | 2.3 s | 68.4 s | 49.2 s |
| `docker pause` | after (HTTP connect 2 s; run 37880239529) | 21/21/21 (411) | 2.2 s | 46.9 s | 46.5 s |

- `docker kill` (a node that lost power: nothing answers): before, a connection to the dead pod was given up by the client (2 s) before rproxy's connect time (5 s), so rproxy never counted a failure and never ejected it; about one request in four failed until NotReady. After, rproxy gives up the connection after 1 s and ejects the pod (L7 after 3, L4 after 1), and only re-tries when the ejection time (10 s, then 20 s) ends cost a few requests. TCP moves to the next destination: no failures.
- With HTTP connect at 2 s, HTTPS (whose client has less time left after TLS) gave up before rproxy's 2 s, so the pod was not ejected. Hence the 1 s default (pods in the cluster answer within milliseconds).
- `docker pause` (the kernel runs, so a TCP connection to a frozen pod succeeds and only the answer never comes: a failing node, a hung app): connect timeouts do not help, and without a response timeout (`timeouts.response`) it is no gateway failure, so both fail until NotReady. Response times are per application, so no default (HTTPRoute's `timeouts.backendRequest` sets one).

### 13.1 Added after the decisions (the owner's, 2026-10-09)

- Connect timeouts stay 1 s for HTTP and L4 by default; on by default, existing Gateways included. No retry by default.
- **d. RproxyPolicy `connectTimeout` and `responseTimeout`** (the same schema in `v1beta1` and `v1alpha1`):
  - `connectTimeout` (100ms-10m): an L4 tcp rule's `connect_timeout`, an `http` service's `timeouts.connect`.
  - `responseTimeout` (up to 1h): an `http` service's `timeouts.response`.
  - They replace the controller's defaults for what targetRefs reach (a Gateway, a listener by `sectionName`, a Service). The oldest policy wins, as for the other fields. Services of an HTTPRoute rule with its own `timeouts` (`request`, `backendRequest`) get no `responseTimeout` (the route wins).
  - A malformed duration makes the policy unused and `Accepted: False` (`Invalid`).
  - v0.4.21 adds the L4 relay `idleTimeout` and `halfCloseTimeout` (16.1).
- **e. A default response timeout of 30 s** (`--backend-response-timeout`, the chart's `backends.responseTimeout`; `""` for rproxy's 60 s): `timeouts.response: 30s` on the services of HTTPRoute rules without `timeouts`.
  - rproxy's `timeouts.response` runs from the end of the request body to the response headers. Response bodies (large downloads, SSE, long-polling bodies) and a WebSocket after its 101 are not cut. A request still sending its body (uploads, streams) does not start the clock until it ends.
  - A timeout is a 504 and counts as a gateway failure for `outlier_detection` (ejected after 3).
  - Not for GRPCRoutes: a server stream may hold its headers back until its first message (grpc-go's default), so a watch without events would be cut at 30 s. gRPC deadlines come from `grpc-timeout`. Use RproxyPolicy's `responseTimeout` if needed.
  - What makes the headers wait longer than 30 s (long polling that waits before the headers, heavy work) needs HTTPRoute's `timeouts.backendRequest` or RproxyPolicy's `responseTimeout`.

## 14. PROXY protocol from the front end (v0.4.13, #85)

When the load balancer in front of a Gateway (a cloud NLB, HAProxy in front of node ports, another rproxy) sends PROXY protocol (v1 / v2), rproxy reads the header and uses the real client's address. `proxyProtocol` in `RproxyGatewayParameters` is rendered as rproxy-api v0.4.13's rule `proxy_protocol: {from, required}` (rproxy-api #296, `features.proxy_protocol_in`). How to make each platform's front end send it and how to choose `from`: [PLATFORM.md](PLATFORM.md).

```yaml
spec:
  proxyProtocol:
    from: [10.0.0.0/16]   # peers whose headers are believed (required; not empty, no /0, at most 64)
    required: true        # default true
    listeners: [https]    # default: every TCP listener (HTTP, HTTPS, TLS, TCP)
```

- Which rules: without `listeners`, every tcp rule of the Gateway's rule set (ListenerSets' listeners and migrated Ingress / Traefik ports too: load balancers add the header to the Service port, whichever listener it is for). With `listeners`, the rules of the Gateway's own listeners of those names. RproxyRules stay as written (nothing added).
- One port is one rproxy rule (listeners on one port go into one rule). Listeners sharing a port with one in `listeners` read headers too (ports are the only unit there is).
- UDP rules never get it (rproxy takes no PROXY v2 over UDP). A UDP listener or an unknown name in `listeners` is reported in the Gateway's condition and the other listeners still get it (the Gateway stays accepted: a class's defaults naming listeners meet Gateways without those names, so it is not an error).
- Status: only while `proxyProtocol` is set, the Gateway gets the condition `rproxy.max3584.net/ProxyProtocol` (implementation-specific in Gateway API, so a domain-prefixed type): `True`, `Applied` (the ports and `from`); `False`, `InvalidListeners` (unknown or UDP names; the message names them and the ports reading headers); `False`, `UnsupportedRproxy` (below). Removing `proxyProtocol` removes the condition.
- An rproxy without `features.proxy_protocol_in` (before v0.4.13) gets nothing (it would refuse the whole set); the condition is `False`, `UnsupportedRproxy`. `Programmed` is left alone (everything else works).
- Who decides: the peers believed can claim to be any client through the header, so it is the cluster administrator's call. The class's reference can always set it; a Gateway's only with `proxyProtocol` in `policy.gatewayOverrides` (not in the default list; 2.5).
- Validation (`InvalidParameters`, as 2.4): `from` empty or over 64 entries (the CRD refuses those too), not a CIDR or IP, a `/0` (`0.0.0.0/0`, `::/0` and the like, as rproxy), an empty name in `listeners`.
- A Gateway whose parameters became invalid (including 2.4's "keeps its last good shape") uses the class reference's `proxyProtocol` (its rule set is still applied: rproxy keeps reading headers behind a front end that keeps sending them; the Gateway's own reference's `proxyProtocol` is not used).
- fleet: Gateways' references are not used (2.3), but the class reference's `proxyProtocol` goes onto every Gateway's rules.
- The managed rproxy's pods and Service do not change (the rule set only).
- Tests: unit (`src/render/tests.rs`: every tcp rule by default, port sharing with names, the condition for UDP and unknown names, an rproxy without `features.proxy_protocol_in`, the `policy` for Gateways' references, the class's on invalid parameters; `src/render/params.rs`: validation and merging), a real rproxy (`tests/rproxy.rs`: the rendered set is taken, the client of a v1 header from `from` reaches `X-Forwarded-For`, no header is refused, a TCP listener not listed reads no header), e2e (kind: another GatewayClass's defaults with the pod range as `from`; the spoofed client a client pod sends with curl's `--haproxy-protocol` reaches the backend's `X-Forwarded-For`).

## 15. What tenants' middlewares reach (v0.4.17, #94)

On a shared Gateway one port's rproxy rule holds every tenant's services and middlewares on that port, and service names are predictable (`{namespace}/{route}/r{i}`). RproxyMiddleware JSON went to rproxy as it was, so a tenant writing another tenant's service name in `errors.service`, `mirror.service` or `forward_auth.service` could send requests to that tenant's backends from the Gateway's pods and read the answers (around ReferenceGrants and the victim's NetworkPolicies). `forward_auth.address` and `oidc.issuer` gave requests from the Gateway's pods to any URL (SSRF).

- **Services of the own route only**: fields of an RproxyMiddleware naming a service can only point at the rules of the HTTPRoute (GRPCRoute) using it through `ExtensionRef`: a rule's `name`, `r<i>` (the rule's index), or the route's rproxy name `<namespace>/<route>/r<i>` (the earlier way; for the own route only). The controller rewrites them to that route's rproxy service names (`grpc:`-prefixed for a GRPCRoute). Any other name never reaches rproxy: the route gets `Accepted: False` (`UnsupportedValue`, the message naming the field and the name) and is left out (the other routes on the port are rendered, #92). One RproxyMiddleware used by several routes names each route's own rules. A rule's `name` is looked at before indices: with a rule named like `r1`, `r1` is that rule (not the rule of index 1). A GRPCRoute also takes `grpc:<namespace>/<route>/r<i>` as its own.
- When the named rule has no usable backend (no pod, an invalid backendRef), rproxy would refuse a set naming a service it does not have, so the name becomes a service answering 500 (`servers[].status`, `features.http_options` `server_status`): `forward_auth` lets nothing through, `errors` pages and `mirror` get 500. On an rproxy without `server_status` the route gets `Accepted: False`.
- The standard filters (`RequestMirror`, `ExternalAuth`) and migrated Traefik `errors` name services the controller builds from Kubernetes Services after checking ReferenceGrants, so they were already the route's own.
- **URLs out only where the class allows them**: `policy.middlewares.outboundHosts` in the GatewayClass's parameters (default empty: none). Entries: `*` (anywhere), a host name (`auth.example.com`), `*.example.com` (names under it, not `example.com` itself), an IP range (`10.0.0.0/8`, `fd00::/8`; it only matches URLs whose host is an IP address, never a host name, which may resolve anywhere). It covers `forward_auth.address` and `oidc.issuer`. URLs are read as strictly as rproxy reads the URLs it connects to (rproxy-api's `net::url`, #324), and what does not pass is refused whatever the list says (the controller gives the error, not rproxy): visible ASCII only; no `\`, `#`, user info `@` or `%`; host names of letters, digits, `-`, `_` and `.` (no empty label, none starting or ending with `-`); IPv4 as `a.b.c.d` only (not `127.1` or `010.0.0.1`); IPv6 without a zone; ports 1-65535; no query in `oidc.issuer`. Only `oidc.issuer` is checked: the `token_endpoint`, `jwks_uri` and other endpoints its discovery returns are connected to as the IdP says (rproxy only requires them to be https when the issuer is). Opening an issuer means trusting that IdP. Host names are compared as written; take care before opening in-cluster names (`*.svc` and the like).
- **Kinds allow list**: `policy.middlewares.allowedKinds` (rproxy's kind names; omitted: all). An unknown name makes the class's parameters invalid (`InvalidParameters`).
- **Middlewares migrated from Traefik (from IngressRoutes) work as before by default** (the owner's decision, 2026-10-25): migration (`migration.migrateTo`) is set up by the cluster administrator, so it is treated as the administrator's setting and neither its URLs out (`forwardAuth.address`) nor its kinds are bounded (as in Traefik). In clusters where tenants write Traefik Middlewares, `policy.middlewares.applyToMigrated: true` (default false) applies `outboundHosts` and `allowedKinds` to them too; routes that fail are left out with a note (never served without their auth), and the middlewares of routes left out do not go into the rule.
- `policy` belongs to the class's reference only (a Gateway's reference cannot set it), so tenants cannot open it themselves. In fleet mode the class reference's `policy.middlewares` applies too.
- **While the class's parameters are invalid**: Gateways keep running (2.4), but so that a mistake elsewhere does not drop `policy` back to its open default, no RproxyMiddleware, migrated Traefik Middleware or RproxyRule is used (`Accepted: False`, the message saying the GatewayClass's parameters are invalid). Fixing them brings them back on the next reconcile.
- **RproxyRules are outside `policy.middlewares`**: an RproxyRule is a whole rproxy rule (any backend URL, `forward_auth.address`, L4 destination), so whoever may write one is fully trusted as the Gateway's owner. A class that does not trust them sets `policy.rproxyRules: false` (default true; `Accepted: False`, `NotAllowed`). Fleet mode still does not read them by default.
- Where: `src/render/tenant.rs` (rewriting names, URLs, kinds), `src/render/http.rs` (ExtensionRef, rules without a backend), `src/render/migrate.rs` (migration).
- For existing users: RproxyMiddlewares naming another route's or a missing service, and RproxyMiddlewares using `forward_auth.address` or `oidc` make their routes `Accepted: False` until the class opens them. Migrated Traefik `forwardAuth` keeps working (bounded only with `applyToMigrated: true`). The own route's `<namespace>/<route>/r<i>` (with `grpc:` for a GRPCRoute too) keeps working. While the class's parameters are invalid, routes with RproxyMiddlewares or migrated middlewares, and RproxyRules, are left out (before, they ran as with the defaults).
- Tests: unit (`src/render/tenant.rs`; `rproxy_middleware_services_stay_in_the_route`, `middleware_urls_out_follow_the_class`, `grpc_route_middlewares_name_their_own_rules`, `invalid_class_parameters_refuse_tenant_middlewares` and RproxyRules' `policy.rproxyRules` in `src/render/tests.rs`), real rproxy (`rproxy_middleware_services_on_a_real_rproxy` in `tests/rproxy.rs`: rproxy takes the rewritten names, asks the own rule's auth server, and lets nothing through for a rule without a backend).

## 16. L4 relay timeouts and limits of HTTP connections (v0.4.21, #108, #109)

rproxy v0.4.20 gives L4 `tcp` rules an `idle_timeout` of 1 hour and a `half_close_timeout` of 1 minute by default (rproxy-api #353), and adds `write_stall`, `upgraded_idle` and `http2_max_streams` (128 by default, 200 before) to HTTP client connections (rproxy-api #356). The gateway had no way to change either, so they are CRD fields (the owner's decision: CRD fields, not annotations or controller flags).

### 16.1 RproxyPolicy `idleTimeout` and `halfCloseTimeout` (#108)

```yaml
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: db, namespace: default}
spec:
  targetRefs: [{group: "", kind: Service, name: postgres}]
  idleTimeout: 8h          # until a connection moving nothing is closed (rproxy's default 1h)
  halfCloseTimeout: 0s     # after one side has finished sending (default 1m); 0s: none (idleTimeout only)
```

- Where they go: `idle_timeout` and `half_close_timeout` of L4 tcp rules (TCPRoute, passthrough TLSRoute, TLSRoute rproxy terminates, migrated IngressRouteTCP: every tcp rule without `http`). Not on `http` rules (HTTP, HTTPS, passthrough on an HTTPS port) nor UDP (rproxy refuses them there; HTTP connections have 16.2's `global.http.timeouts`, UDP `udp_idle_secs`).
- targetRefs (Gateway, a listener with `sectionName`, Service) work as for `connectTimeout` (13.1 d.); the oldest policy wins as for the other fields. RproxyRules stay as written.
- Checked as `connectTimeout` is: a wrong value makes the policy unused (`Accepted: False`, `Invalid`). Values: `0s` (no limit) or 1 second to 365 days (rproxy's `validate_relay_timeout`). Sent to rproxy in one unit (`8h` → `28800s`; rproxy does not read `1h30m`).
- rproxy version: sent only when every pod of the Gateway has `features.tcp_idle_timeout` (v0.4.20; older rproxy refuses the whole set). Otherwise they are left out and the rest of the policy (`allowFrom` and the like) still applies. The policy's status gets the condition `rproxy.max3584.net/RelayTimeouts`: `True`, `Applied`, or `False`, `UnsupportedRproxy` (`Accepted` is not changed: the policy is not made invalid, so `allowFrom` and the like do not drop off in the middle of a rollout). The condition is there only when the policy sets one of the two and reaches an L4 tcp rule.
- Tests: unit (`policy_relay_timeouts` in `src/render/tests.rs`: on tcp and passthrough, not on http or UDP, Service targets, older rproxy, wrong values), real rproxy (`relay_timeouts_and_http_settings_on_a_real_rproxy` in `tests/rproxy.rs`: the set is taken, a silent connection on the `idleTimeout: 1s` listener is closed, the other listener keeps the default).

### 16.2 RproxyGatewayParameters `rproxy.http` (#109)

```yaml
spec:
  rproxy:
    http:
      http2MaxStreams: 1000            # streams at once on one HTTP/2 connection (1 to 10000, rproxy's default 128)
      timeouts:                        # rproxy's global.http.timeouts (fields left out: rproxy's defaults)
        writeStall: 2m                 # a write to a client that does not read (default 60s)
        upgradedIdle: 0s               # nothing moving on a WebSocket and the like (default 1h, 0s: none)
        idle: 180s                     # also tlsHandshake, firstByte, requestHeaders, requestBodyIdle, http2PingInterval, http2PingTimeout
```

- **How: rproxy's settings file** (`RPROXY_CONFIG`). The controller writes `{"version": 1, "global": {"http": {"timeouts": {...}}}}` as `config.json` into the Gateway's control API Secret (`rproxy-<id>-api`), and gives the pods that key and `RPROXY_CONFIG=/etc/rproxy-gateway/api/config.json`. Values use rproxy's names (`write_stall` and so on) and durations in one unit.
  - Why not `PATCH /config/global` (rproxy-api #342, `features.global_api`):
    - That API needs the `admin` scope. The controller's token is narrowed to `rules:read`, `rules:write`, `acme:write` and its own rule set names (`allow_rulesets`) (docs/SECURITY.md); `admin` would let one token change everything in rproxy (updates, reloading the settings, other owners' rules).
    - API values are lost on a restart without a database, so they would have to be sent again each time a pod starts, running on the defaults meanwhile (a few seconds after readiness). A settings file is in force from the start.
    - Managed rproxy's settings have come with the pod (environment variables, `rproxy.performance` in 2.2). `global.http.timeouts` has no environment variable, so a settings file, which the pod also carries, is used.
  - What the file sets wins (the UI's `PATCH /config/global` gets `409 static`). That is wanted: the UI does not silently change what the Gateway's owner set in the CRD.
  - A Secret rather than a ConfigMap: the admission policy (`rbac.admissionPolicy`) allows only Secret volumes on managed pods, and the controller cannot write ConfigMaps (its permissions are not widened).
- Changes: `config.json` is not in the pod template's hash (`api_hash`). rproxy v0.4.20 reads its settings file again when it changes (every 10 s), so changing a value does not roll the pods (the kubelet takes about a minute to update the Secret's files). Setting `rproxy.http` for the first time, or removing all of it, changes the pod template (`RPROXY_CONFIG` and the key) and rolls them. Either way new connections get the values.
- Removing it: the Secret's `config.json` is kept (as it is). Pods of the template before name the key in their volume's `items`; without it the kubelet stops updating that volume (tokens, certificate), and pods the old ReplicaSet makes again cannot mount it. The new template has no `RPROXY_CONFIG`, so it does not read the file, and the file is not in the hash, so nothing rolls.
- rproxy version: `features.http_stream_limits` (v0.4.20) is decided as `allow_freebind` is (SECURITY.md). rproxy v0.4.17 to v0.4.19 refuse a settings file with names they do not know and do not start (the same kind of problem as #112), so an image remembered by its name (`image_feature`) is not trusted:
  - Every pod there is answered `/capabilities` itself, from the container it runs now, and the image the pods roll to is the shipped one (`SHIPPED_FEATURES`) or one a current pod running it answered: written (`Applied`).
  - Not known (the controller just started and a pod of a custom image is not reachable yet, and the like), but the current pods of that image already read a file (`RPROXY_CONFIG`) and no pod answered without the feature: the current form is kept and the file still written (`True`, `Kept`). Removing it would roll the pods back to the defaults and again once known (two rollouts, and silently back to the defaults).
  - A pod answered without it (an older rproxy under a tag pushed again), or not known for a form that reads no file yet: not written (`UnsupportedRproxy`, rproxy's defaults).
  - Trade-off: while the current form is kept, a new pod pulling older contents (v0.4.17 to v0.4.19) under the same tag does not start because of the file, and so never answers `/capabilities`. It is never known not to have the feature, `Kept` goes on, and that pod keeps failing to start (the other pods keep the current form). To fix it, correct the tag to the right image or remove `rproxy.http`. A pod that once answered without the feature is never written for. Pods of an older image (a rollout's old ReplicaSet) have no `RPROXY_CONFIG` and do not read the file even when the Secret has it.
- Status: while `rproxy.http` sets anything, the Gateway gets the condition `rproxy.max3584.net/HTTPSettings`: `True`, `Applied`; `True`, `Kept` (the current form kept until known, and while invalid parameters keep the form before); or `False`, `UnsupportedRproxy` (the image is unknown or older; rproxy's defaults apply). `Programmed` is not changed. Removing it removes the condition.
- Who decides: it affects only the Gateway's own pods, so like `rproxy.performance` a Gateway's parameters may set it by default (`rproxy.http` is in the default `policy.gatewayOverrides`). Replaced as a whole (with both the class's and the Gateway's, the Gateway's).
- Checked (`InvalidParameters`, as in 2.4): durations up to 365 days, no `http2PingTimeout: 0s`, `http2MaxStreams` 1 to 10000 (in the CRD too). The same as rproxy's `HttpTimeoutsSpec::check`.
- A Gateway whose parameters became invalid (kept as it was, 2.4) keeps the Secret's `config.json` as it was too (as in "Removing it" above), and while its pods read the file the Gateway's condition `rproxy.max3584.net/HTTPSettings` is `True`, `Kept`.
- **fleet**: one rproxy process serves every Gateway, so process-wide settings are the chart's, not a per-Gateway CRD's. The chart's `fleet.http` (rproxy's `global.http` shape as it is; `{}` by default) becomes `config.json` of the ConfigMap `rproxy-fleet-config`, and the DaemonSet gets `RPROXY_CONFIG` (nothing is rendered for `{}`). The fleet's DaemonSet is the chart's, not the controller's, so there is no reason to render it in the controller.
  - The same settings managed and fleet (managed in Kubernetes' camelCase, fleet in rproxy's names):

    ```yaml
    # managed: RproxyGatewayParameters
    spec: {rproxy: {http: {http2MaxStreams: 1000, timeouts: {writeStall: 2m}}}}
    # fleet: the chart's values
    fleet: {http: {timeouts: {http2_max_streams: 1000, write_stall: 2m}}}
    ```

  - The chart's `values.schema.json` checks the names and shapes of `fleet.http` (durations like `10s`, `500ms`, `5m`, `2h`; `http2_ping_timeout` not `0s`; `http2_max_streams` 1 to 10000), so helm refuses a mistake like `writeStall` (with a value rproxy refuses, that node's rproxy does not start and the DaemonSet's rollout stops). The rest (the 365-day limit and so on) is rproxy's to check. The version cannot be checked either: use rproxy v0.4.20 or later, and run `rproxy-api --check-config config.json` with the same image first (the `config.json` of the ConfigMap from `helm template`, as a file).
- Tests: unit (`http_settings` in `src/render/params.rs`: the file's shape, units, checks, merging, `policy`; `rproxy_settings_file` in `src/controller/provision.rs`: the Secret's key, `RPROXY_CONFIG`, kept out of the hash, kept when removed, the pods' current form; `the_settings_file_needs_every_pod_or_keeps_the_current_form` in `src/controller/tests.rs`: each pod's answer, nothing by name, kept while unknown, a tag pushed again), real rproxy (`tests/rproxy.rs`: rproxy starts with the file the controller writes, `firstByte: 1s` is in force on the HTTP listener, a rewritten file takes effect without a restart), CI's `helm template` (`fleet.http`, and what `values.schema.json` refuses).

## 17. Listener filters (GEP-5224, `GatewayListenerFilters`, v0.4.22, #79)

A listener's `filters.requests` (Gateway API v1.7, experimental) become rproxy v0.4.22's `http.pre_routing` (rproxy-api #386, #391: middlewares that run, in the order written, on every request a rule receives, before a route is chosen).

- Mapping: each filter is one rproxy middleware (named `listener:f<i>`), listed in `pre_routing` in the listener's order.
  - `ExternalAuth`: the same `forward_auth` as an HTTPRoute's `ExternalAuth` (`http::external_auth`); the auth server's service is `listener:f<i>/extauth`. ReferenceGrants are from the Gateway (from the ListenerSet for its listeners).
  - `ExtensionRef`: an RproxyMiddleware of the listener's namespace (the Gateway's or the ListenerSet's). Its kind must be in rproxy's `features.pre_routing_kinds` (rproxy refuses `retry`, `mirror`, `cache` and `replace_host` there), and it gets the same checks as an HTTPRoute's ExtensionRef (shape, the pods' features, the GatewayClass's `policy.middlewares`, no file but the Gateway's certificates). Kinds naming a `service` (`errors`, `mirror`, `forward_auth`'s `service`) are refused: only a route's own rules can be named, and a listener has none (use `forward_auth`'s `address`, or ExternalAuth). A `headers` that changes `Host` or `:authority` (or `Host` in `forward_auth`'s `response_headers`) is refused too (GEP-5224: the listener is never chosen again; rproxy puts the client's value back, but refusing beats silently not doing it).
  - A filter that cannot be used (any of the above, or a type other than `ExternalAuth` and `ExtensionRef`): the listener gets `Accepted: False` (`UnsupportedValue`, the message `filters.requests[i] (<type>): ...`).
  - A reference that does not resolve (no such RproxyMiddleware; the ExternalAuth Service missing, without a ready pod, without a ReferenceGrant, or with a BackendTLSPolicy that cannot be used): `ResolvedRefs: False` (`InvalidListenerFilterRef`, or `RefNotPermitted` without a ReferenceGrant; the message names the filter. The name is GEP-5224's, Conformance "Unresolvable filter reference"; the v1.7.0 API has no constant for it yet). The listener stays accepted, and that filter answers 500 in its place (`respond`; without `respond` in rproxy's `pre_routing_kinds` the listener is not accepted): nothing passes with the filter skipped.
- Order: one filter is one middleware and rproxy runs `pre_routing` in the order written, so the order is always kept; `InvalidListenerFilterOrder` is never used.
- One middleware runs once: rproxy skips a `pre_routing` name in a route's `middlewares` (not in `servers[].middlewares`). Listener names (`listener:`) never equal route names (`<ns>/<route>/r<i>/...`), so the same RproxyMiddleware on a listener and on a route runs twice, as two independent instances (GEP-5224: both execute).
- One port is one rule: listeners on the same port share one rproxy rule, and `pre_routing` applies to every request of the rule; it cannot be split by host name. So:
  - When the served listeners of a port (accepted, with their certificates) all have the same filters as built (the middlewares and the auth servers' services; none with none), that list is the rule's `pre_routing` (for every host name, and for requests no route takes). The same list written on a Gateway and a ListenerSet is not the same when their ReferenceGrants resolve differently.
  - Otherwise the listeners with filters get `Accepted: False` (`UnsupportedValue`, "the listeners on port N do not all have the same filters.requests"), and the ones without filters are served as they are. A listener with filters keeps its host name out of the port's other listeners (`*.example.com` and the like), accepted or not (`exclusions`): its requests get no route (404), never another listener's routes without its filters, and never another listener's filters.
  - Routes migrated from Ingress or Traefik into the same port's rule go through the listener's filters too (a migration note says so). While the listener is not accepted (waiting for rproxy's answer, or refused), the port's rule has no `pre_routing`, so the migrated routes are served without the filters (they were never the listener's routes; only its host name is kept out).
- Caches: with authentication (`basic_auth`, `forward_auth`, `oidc`) in `pre_routing`, rproxy requires `share_after_auth: true` on every route's `cache`. rproxy-gateway makes no `cache` today (RproxyMiddleware has no `cache` kind); should it, a route on such a port using a `cache` without `share_after_auth: true` gets `Accepted: False` instead of rproxy refusing the rule.
- rproxy's version (decided like `allow_freebind` and `rproxy.http`, `every_pod_has`; `render::PreRouting`):
  - Known: **every** pod there is answered `pre_routing` in `http_options` of `/capabilities` from the container it runs now, and the image the pods roll to (the parameters' `rproxy.image`, else `--rproxy-image`; the fleet: at least one pod) is known to have it. The kinds are those every pod lists in `pre_routing_kinds`.
  - Lacking: a pod answered without `pre_routing`, or the pods roll to the bundled image and it lacks it (`SHIPPED_FEATURES`; the bundled v0.4.25 has it, so this does not happen today). A listener with filters gets `Accepted: False` as before (`UnsupportedValue`, "the Gateway's rproxy lacks it") and its host name stays excluded.
    - Only when the pods roll to the bundled image lacking it is nothing placed for the listener (with no other accepted listener the Gateway is `Accepted: False` too, with no Deployment or Service).
    - When a pod answered without it (an image of another name: an older custom build, the bundled image mirrored into another registry), the Gateway stays placed as while unknown (`Lacking { place: true }`): removing it would leave no pod to answer, so it would be unknown and placed again, in a loop (its load balancer recreated each time).
  - Unknown: a pod has not answered yet, the image the pods roll to is not known, and the like. The listener gets `Accepted: False` (`UnsupportedValue`, "not known (yet)") and its host name stays excluded: never served without its filters. But pods cannot answer before they run, so a Gateway whose listeners only wait is still placed (`Accepted: True`, `ListenersNotValid`), and those listeners' ports are on its Service from the start (nothing changes in the Service or the pods once they are accepted). A new Gateway is in this state until its pods answer; so is a Gateway whose parameters are invalid (kept in its previous form), as the image the pods roll to is not known.
  - Kept (as `rproxy.http`'s `Kept`, `kept_pre_routing`): when the only gap is a pod that has not answered yet (a scale-up, a restarted pod, a rollout to another image), dropping the listener would turn it `Accepted: False` and its host name into 404 on every pod meanwhile. That is worse than what the check guards against (an older rproxy refusing the whole rule set: it neither crashes nor serves without the filters), so translation goes on when all of these hold:
    - no pod answered without `pre_routing` (one that did refuses at once);
    - every pod that answered has it (at least one; the kinds are those they all list), and every pod of another image than the target (an old pod of a rollout) has answered;
    - every pod that has not answered yet (Pending ones too, by their spec) runs the image the pods roll to, and that image is known to have it (the bundled image with it in `SHIPPED_FEATURES`, an image remembered from a Gateway's pods' answers (`FEATURE_IMAGES`), or one a pod running it answered with it; the fleet has no image to compare);
    - the current rule sets of the pods that answered already have `pre_routing` (all of them are read; the ports where any has it).

    Only the listeners on those ports are kept: filters not yet in force are never started on a pod not known (listeners on other ports wait for every pod). It stays fail-closed: a new pod of an older rproxy under the target's name has no rule set before and refuses the whole set (`pre_routing` is a field it does not know). A pod of an older image under a retagged name that is sent `pre_routing` while kept serves nothing for the Gateway until it answers (fail-closed; once it answers, the Gateway is `Lacking`).
- Claim: `GatewayListenerFilters` is in the GatewayClass's `supportedFeatures` only when, managed, the default image (`--rproxy-image`) is the bundled one with `pre_routing` or one whose Gateway's pods all answered so (remembered), and, fleet, every fleet pod answered so. The bundled rproxy has it from v0.4.22 (`http_options.pre_routing` is in `SHIPPED_FEATURES`), so managed with the default image claims it from the start, and a new Gateway translates its filters with the kinds rproxy-api documents (`DOCUMENTED_KINDS`) before its pods answer.
- Tests: unit (`listener_filters_*` in `src/render/tests.rs`: mapping and order; what cannot be used, Host, services; references that do not resolve; the per-port rule; comparing filters as built; unknown and lacking; the kept ports; `listener_filters_are_kept_while_a_new_pod_is_not_known` in `src/controller/tests.rs`: a scale-up, a rollout, a pod lacking it, the bundled image, nothing in force; `a_gateway_on_an_image_lacking_listener_filters_stays_placed`: an image of another name lacking it stays placed), a real rproxy (`listener_filters_on_a_real_rproxy` in `tests/rproxy.rs`: the rule set shows `pre_routing`; an ExternalAuth refuses before routing, 403 even for a path no route has; the route is chosen by the header an RproxyMiddleware set; skipped, after checking the listener is not accepted and has no rule (the Gateway stays placed), on an rproxy without `pre_routing`), and `scripts/listener-filters.sh` in the conformance job (Gateway API v1.7.0's suite has no `GatewayListenerFilters` test yet: on kind, a route is chosen by the header set after a listener's ExternalAuth and ExtensionRef, the GatewayClass claims the feature, and with the ExternalAuth's Service gone the listener reports `InvalidListenerFilterRef` and its requests get 500; skipped with CRDs without `listeners[].filters` or an rproxy without `pre_routing`).

## 18. The key exchange of TLS where rproxy is the client (v0.4.26, #139)

The bundled rproxy v0.4.25 offers the post-quantum key exchange X25519MLKEM768 first where it is the TLS client (backends, ACME, OIDC and more), which makes the ClientHello about 1.2 KB bigger (rproxy-api #439). Old devices, load balancers and TLS-inspecting boxes that cannot handle a big ClientHello may then fail to connect. rproxy can leave it out with `key_exchange: classic` (per target: `tls.upstream`, `tls.routes[].upstream`, a service's `tls`; process-wide: `global.tls_client.key_exchange`, the environment variable `RPROXY_TLS_CLIENT_KEY_EXCHANGE`), but the gateway could set neither (BackendTLSPolicy had no place for it, and `rproxy.extraEnv` refuses `RPROXY_TLS_*`). Both get a place.

### 18.1 Per backend: BackendTLSPolicy `options`

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {name: legacy, namespace: default}
spec:
  targetRefs: [{group: "", kind: Service, name: legacy}]
  validation: {hostname: legacy.default.svc, wellKnownCACertificates: System}
  options:
    rproxy.max3584.net/key-exchange: classic    # classic | post-quantum
```

- Where: Gateway API's `spec.options` (from v1.2; implementation-specific key/value pairs, implementations' keys carry a domain prefix). Not an annotation or an RproxyPolicy: TLS towards backends belongs to BackendTLSPolicy, and Gateway API gives it this place.
- What it becomes: `key_exchange` of the services' `tls` made from the policy (backends of HTTPRoutes, GRPCRoutes, ExternalAuth and listener filters) and of `tls.routes[].upstream` of TLSRoutes rproxy terminates and encrypts again (made from the service's `tls`, so the same value), in rproxy's names (`post-quantum` → `post_quantum`). The value uses a hyphen, as Kubernetes annotation values do.
- Reading: only keys starting with `rproxy.max3584.net/`. Other implementations' keys are not read (a policy can be shared with other implementations).
- Mistakes: another value of `rproxy.max3584.net/key-exchange`, or another `rproxy.max3584.net/` key (a typo), makes the policy `Accepted: False` (reason `Invalid`, Gateway API's `PolicyReasonInvalid`), and nothing is sent to its backends (500, as without a usable CA). Silently sending with other settings than written (the default key exchange) would hide why an old backend cannot connect. `ResolvedRefs` is about references only and is not changed.
- rproxy's version: `key_exchange` is written only when every pod of the Gateway has `features.tls_key_exchange` (v0.4.25; `render::Features`, assumed while unknown, like the other features). An older rproxy refuses a whole set with `key_exchange`, so without it nothing is written and the policy's status gets the condition `rproxy.max3584.net/KeyExchange`: `True`, `Applied`; or `False`, `UnsupportedRproxy` (rproxy's default is used; `Accepted` is not changed, so TLS to the backends does not stop in the middle of a rollout). The condition is there only while the policy sets this key and has a usable CA.
- A policy's value wins over the process-wide one (18.2; rproxy's rule): with `post-quantum`, one backend stays post-quantum even when the process is `Classic`.

### 18.2 Process-wide: RproxyGatewayParameters `rproxy.tlsClient`

```yaml
spec:
  rproxy:
    tlsClient:
      keyExchange: Classic      # PostQuantum | Classic
```

- What it becomes: the rproxy container's environment variable `RPROXY_TLS_CLIENT_KEY_EXCHANGE` (`post_quantum`, `classic`). rproxy reads `global.tls_client` only when it starts (`restart`), so it is an environment variable like `rproxy.performance` rather than the settings file (`config.json` of 16.2): it is in the pod template, and a change takes effect through a rolling update. rproxy v0.4.17 to v0.4.24 does not start with an unknown key in its settings file (16.2), but merely ignores an unknown environment variable, so it is passed without checking the version (no effect on an older rproxy; the CRD's description and the GUIDE say so).
- Scope: all TLS where that Gateway's rproxy is the client and that sets no `key_exchange` of its own (BackendTLSPolicy backends, ACME, OIDC, CrowdSec and more).
- `RPROXY_TLS_*` stays refused in `rproxy.extraEnv` (the same prefix as the control API's certificate `RPROXY_TLS_CERT`, `RPROXY_TLS_KEY`; opening one name would add exceptions, so a field was added instead).
- Who decides: it affects only the outgoing TLS of the Gateway's own pods, so like `rproxy.http` a Gateway's parameters may set it by default (`rproxy.tlsClient` is in the default `policy.gatewayOverrides`). Per backend, tenants could decide it anyway with BackendTLSPolicy `options`. Replaced as a whole (with both the class's and the Gateway's, the Gateway's).
- Validation: the CRD's enum (`PostQuantum`, `Classic`).
- **fleet**: the chart's `fleet.tlsClient` (in the shape of rproxy's `global.tls_client`, `{key_exchange: classic}`; default `{}`) becomes `RPROXY_TLS_CLIENT_KEY_EXCHANGE` of the DaemonSet. `values.schema.json` checks the name and the value (`post_quantum`, `classic`). `RPROXY_TLS_*` in `fleet.extraEnv` stays refused.

### 18.3 Tests

- Unit: `backend_tls_key_exchange` in `src/render/tests.rs` (`classic` and `post-quantum`, other implementations' keys not read, a wrong key or value giving `Invalid` and 500, an older rproxy getting nothing and `UnsupportedRproxy`) and `tls_route_terminated_with_a_backend_tls_policy` (on `tls.routes[].upstream` too); `tls_client_key_exchange` in `src/render/params.rs` (the variable, merging, `policy`, refused in `extraEnv`); the pod's environment in `src/controller/provision.rs`.
- Real rproxy: `backend_tls_key_exchange_on_a_real_rproxy` in `tests/rproxy.rs`. rproxy starts with the environment made from the parameters' `Classic`; a backend without `options` gets a small ClientHello (X25519 only) and the backend of a `post-quantum` policy a big one carrying X25519MLKEM768, checked by the ClientHello's length at the backends (skipped on an rproxy without `features.tls_key_exchange`).
- CI's `helm template`: `fleet.tlsClient`'s variable and what `values.schema.json` refuses.
