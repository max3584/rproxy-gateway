//! `RproxyGatewayParameters` (`rproxy.max3584.net/v1alpha1`): how a managed Gateway's
//! rproxy Deployment, Service and pods are made (docs/DESIGN-v0.4.x.md, A).
//!
//! Named by a GatewayClass's `spec.parametersRef` (the class's defaults, in the
//! controller's namespace; it may carry `policy`) and by a Gateway's
//! `spec.infrastructure.parametersRef` (that Gateway's overrides, in its namespace).
//! Fields of Kubernetes shapes (resources, tolerations, affinity, topology spread
//! constraints, environment variables) are kept free-form in the CRD (to keep it
//! small) and read by the controller (`render::params`).

use std::borrow::Cow;
use std::collections::BTreeMap;

use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::CustomResource;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::k8s::crd::FreeForm;

/// An integer or a string (`x-kubernetes-int-or-string`): `1`, `"25%"`, `"auto"`, `"64KiB"`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct IntOrStr(pub IntOrString);

impl Default for IntOrStr {
	fn default() -> Self {
		IntOrStr(IntOrString::Int(0))
	}
}

impl JsonSchema for IntOrStr {
	fn schema_name() -> Cow<'static, str> {
		"IntOrStr".into()
	}

	fn inline_schema() -> bool {
		true
	}

	fn json_schema(_: &mut SchemaGenerator) -> Schema {
		json_schema!({"x-kubernetes-int-or-string": true})
	}
}

/// How a managed Gateway's rproxy is made: replicas, the PodDisruptionBudget, the pods, the
/// Service and rproxy's settings. Every field may be left out (the controller's flags then).
#[derive(CustomResource, Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[kube(
	group = "rproxy.max3584.net",
	version = "v1beta1",
	kind = "RproxyGatewayParameters",
	plural = "rproxygatewayparameters",
	namespaced,
	shortname = "rpgwp"
)]
#[kube(
	doc = "How a managed Gateway's rproxy Deployment, Service and pods are made; named by a GatewayClass's parametersRef (in the controller's namespace) or a Gateway's spec.infrastructure.parametersRef"
)]
#[kube(printcolumn = r#"{"name":"Replicas","type":"integer","jsonPath":".spec.replicas"}"#)]
#[serde(rename_all = "camelCase")]
pub struct RproxyGatewayParametersSpec {
	/// rproxy pods per Gateway (1 to policy.maxReplicas, 10 by default).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(range(min = 1))]
	pub replicas: Option<i32>,
	/// The Gateway's PodDisruptionBudget (default: maxUnavailable 1 with 2 or more replicas, none with 1).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pod_disruption_budget: Option<PdbParams>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pod: Option<PodParams>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub service: Option<ServiceParams>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rproxy: Option<RproxyParams>,
	/// What the UI is shown (docs/DESIGN-v0.4.x.md, C).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ui: Option<UiParams>,
	/// PROXY protocol (v1 / v2) headers from the load balancer in front, read on TCP listeners
	/// (rproxy's proxy_protocol, v0.4.13). A Gateway's own parameters may set it only when the
	/// GatewayClass's policy.gatewayOverrides lists proxyProtocol.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub proxy_protocol: Option<ProxyProtocolParams>,
	/// What Gateways' own parameters may set: only in the GatewayClass's parameters.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub policy: Option<ParamsPolicy>,
}

/// One of `minAvailable` and `maxUnavailable`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(extend("x-kubernetes-validations" = [{"rule": "!(has(self.minAvailable) && has(self.maxUnavailable))", "message": "one of minAvailable and maxUnavailable"}]))]
pub struct PdbParams {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub min_available: Option<IntOrStr>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_unavailable: Option<IntOrStr>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodParams {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub labels: Option<BTreeMap<String, String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub annotations: Option<BTreeMap<String, String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub resources: Option<ContainerResources>,
	/// Kubernetes TopologySpreadConstraints; without a labelSelector, the Gateway's pods are selected.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub topology_spread_constraints: Option<Vec<FreeForm>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node_selector: Option<BTreeMap<String, String>>,
	/// Kubernetes Tolerations.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tolerations: Option<Vec<FreeForm>>,
	/// A Kubernetes Affinity.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub affinity: Option<FreeForm>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub priority_class_name: Option<String>,
}

/// Kubernetes ResourceRequirements of each container.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContainerResources {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rproxy: Option<FreeForm>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub certsync: Option<FreeForm>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub enum ServiceType {
	LoadBalancer,
	NodePort,
	ClusterIP,
}

impl ServiceType {
	pub fn as_str(self) -> &'static str {
		match self {
			ServiceType::LoadBalancer => "LoadBalancer",
			ServiceType::NodePort => "NodePort",
			ServiceType::ClusterIP => "ClusterIP",
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub enum TrafficPolicy {
	Local,
	Cluster,
}

impl TrafficPolicy {
	pub fn as_str(self) -> &'static str {
		match self {
			TrafficPolicy::Local => "Local",
			TrafficPolicy::Cluster => "Cluster",
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub enum IpFamilyPolicy {
	SingleStack,
	PreferDualStack,
	RequireDualStack,
}

impl IpFamilyPolicy {
	pub fn as_str(self) -> &'static str {
		match self {
			IpFamilyPolicy::SingleStack => "SingleStack",
			IpFamilyPolicy::PreferDualStack => "PreferDualStack",
			IpFamilyPolicy::RequireDualStack => "RequireDualStack",
		}
	}
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServiceParams {
	#[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
	pub type_: Option<ServiceType>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub external_traffic_policy: Option<TrafficPolicy>,
	/// Cannot change once the Service exists (create the Gateway again).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub load_balancer_class: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub load_balancer_source_ranges: Option<Vec<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ip_family_policy: Option<IpFamilyPolicy>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub labels: Option<BTreeMap<String, String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub annotations: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
	Error,
	Warn,
	Info,
	Debug,
	Trace,
}

impl LogLevel {
	pub fn as_str(self) -> &'static str {
		match self {
			LogLevel::Error => "error",
			LogLevel::Warn => "warn",
			LogLevel::Info => "info",
			LogLevel::Debug => "debug",
			LogLevel::Trace => "trace",
		}
	}
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RproxyParams {
	/// The rproxy image (`repo:tag` or `repo@sha256:...`): only in the GatewayClass's parameters.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub log_level: Option<LogLevel>,
	/// rproxy's global.performance, passed as environment variables.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub performance: Option<Performance>,
	/// How rproxy stops on SIGTERM (RPROXY_SHUTDOWN_DELAY, RPROXY_SHUTDOWN_DRAIN; terminationGracePeriodSeconds
	/// is both and 5 s more): keep accepting for `delay` while /readyz says draining, then let
	/// connections end for up to `drain`. Default: the controller's (15s, 25s). Only for rproxy with
	/// features.graceful_shutdown (v0.4.1); older rproxy keeps a preStop (docs/DESIGN-v0.4.x.md, E).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub shutdown: Option<Shutdown>,
	/// rproxy's global.http: limits of the client connections of the Gateway's HTTP, HTTPS and GRPC
	/// listeners (rproxy v0.4.20, features.http_stream_limits), written to rproxy's settings file.
	/// Replaced as a whole when a Gateway's parameters set it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub http: Option<HttpParams>,
	/// rproxy's global.tls_client: the TLS where rproxy is the client (rproxy v0.4.25): the backends
	/// of BackendTLSPolicies, TLSRoutes rproxy terminates and encrypts again, ACME, OIDC and the rest.
	/// Passed as environment variables (read when rproxy starts: a change rolls the pods). Replaced
	/// as a whole when a Gateway's parameters set it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tls_client: Option<TlsClientParams>,
	/// More RPROXY_* environment variables of the rproxy container (Kubernetes EnvVars): only in
	/// the GatewayClass's parameters; names the controller sets are refused.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub extra_env: Option<Vec<FreeForm>>,
}

/// rproxy's `global.tls_client` (rproxy-api docs/API.md, #439).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TlsClientParams {
	/// The key exchange rproxy offers where it is the TLS client, unless a target sets its own
	/// (a BackendTLSPolicy's option rproxy.max3584.net/key-exchange): PostQuantum (X25519MLKEM768
	/// first, rproxy's default) or Classic (X25519, P-256, P-384 only: for old backends, load
	/// balancers and TLS-inspecting boxes that fail on the bigger ClientHello).
	/// RPROXY_TLS_CLIENT_KEY_EXCHANGE; an rproxy older than v0.4.25 ignores it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub key_exchange: Option<KeyExchange>,
}

// rproxy's `key_exchange` (`post_quantum` / `classic`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub enum KeyExchange {
	PostQuantum,
	Classic,
}

impl KeyExchange {
	/// rproxy's name.
	pub fn as_str(self) -> &'static str {
		match self {
			KeyExchange::PostQuantum => "post_quantum",
			KeyExchange::Classic => "classic",
		}
	}
}

/// rproxy's `global.http` (rproxy-api docs/API.md, `global.http.timeouts`): one process, so every
/// listener of the Gateway. Left out: rproxy's defaults.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HttpParams {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeouts: Option<HttpTimeouts>,
	/// Streams at once on one HTTP/2 client connection (1 to 10000; rproxy's default 128). Raise it
	/// for gRPC clients that keep many long streams on one channel (GRPCRoute).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(range(min = 1, max = 10000))]
	pub http2_max_streams: Option<u32>,
}

/// rproxy's `global.http.timeouts`: durations such as `30s`, `5m`, `2h`; `0s` is no limit (not for
/// http2PingTimeout). Each applies to new client connections.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HttpTimeouts {
	/// The TLS handshake of HTTPS listeners (default 10s).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tls_handshake: Option<String>,
	/// From the connection to its first byte (default 10s).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub first_byte: Option<String>,
	/// From the connection to the first request's headers; on HTTP/1.1 each later request's too (default 30s).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub request_headers: Option<String>,
	/// A connection with no request in progress is closed (default 180s).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub idle: Option<String>,
	/// Silence while reading a request body (default 60s; not for gRPC).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub request_body_idle: Option<String>,
	/// An HTTP/2 PING after this long without reads (default 60s; 0s: none).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub http2_ping_interval: Option<String>,
	/// How long a PING's answer may take (default 20s; not 0s).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub http2_ping_timeout: Option<String>,
	/// A write to a client that takes nothing for this long closes the connection (default 60s).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub write_stall: Option<String>,
	/// An upgraded connection (WebSocket) with nothing either way for this long is closed (default 1h).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub upgraded_idle: Option<String>,
}

/// rproxy's `global.performance` (rproxy-api docs/DESIGN-v0.4.md 12.).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Performance {
	/// RPROXY_WORKERS: tokio worker threads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(range(min = 1, max = 1024))]
	pub workers: Option<u32>,
	/// RPROXY_UDP_SHARDS: 1 to 64, or auto.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub udp_shards: Option<IntOrStr>,
	/// RPROXY_CPU_AFFINITY: none, auto or a CPU list (0-3,6).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cpu_affinity: Option<String>,
	/// RPROXY_BUSY_POLL_USECS: 0 (off) to 1000.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(range(max = 1000))]
	pub busy_poll_usecs: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub splice: Option<Splice>,
}

/// splice(2) for plain L4 TCP (RPROXY_SPLICE*).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Splice {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub enabled: Option<bool>,
	/// Bytes relayed in user space first (a number or "64KiB").
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub after: Option<IntOrStr>,
	/// 0 to 64.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(range(max = 64))]
	pub full_reads: Option<u32>,
	/// 0 (the kernel's) or 4KiB to 16MiB.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pipe_size: Option<IntOrStr>,
}

/// Durations such as `5s`, `250ms`, `1m` (0s to 10m).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Shutdown {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub delay: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub drain: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UiParams {
	/// Listed for the UI (a Gateway can only turn the class's true into false).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub visible: Option<bool>,
}

/// rproxy's `proxy_protocol` on the Gateway's TCP rules (docs/DESIGN-v0.4.x.md, A).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProxyProtocolParams {
	/// The front ends (CIDRs or single IPs, as rproxy sees the TCP peer) whose headers are believed.
	/// Not empty, at most 64; a /0 (0.0.0.0/0, ::/0) is refused.
	#[schemars(length(min = 1, max = 64))]
	pub from: Vec<String>,
	/// Refuse a connection from a front end in `from` without a header (default true). false: the
	/// peer's own address is used then.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub required: Option<bool>,
	/// The Gateway's listeners (by name) whose ports read the headers (default: every HTTP, HTTPS,
	/// TLS and TCP port of the Gateway). One port is one rproxy rule: the other listeners on a
	/// listed listener's port read them too. UDP listeners never do.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub listeners: Option<Vec<String>>,
}

/// What Gateways' own parameters may set (the GatewayClass's parameters only).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ParamsPolicy {
	/// The fields a Gateway's parameters may set (default: replicas, podDisruptionBudget,
	/// pod.labels, pod.annotations, pod.resources, pod.topologySpreadConstraints,
	/// service.externalTrafficPolicy, service.loadBalancerSourceRanges, service.ipFamilyPolicy,
	/// service.labels, service.annotations, rproxy.logLevel, rproxy.performance, rproxy.shutdown,
	/// rproxy.http, rproxy.tlsClient, ui).
	/// Also: service.type, service.loadBalancerClass, pod.nodeSelector, pod.tolerations, pod.affinity,
	/// pod.priorityClassName, proxyProtocol. rproxy.image, rproxy.extraEnv and policy cannot be listed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub gateway_overrides: Option<Vec<String>>,
	/// The most replicas a Gateway's parameters may ask for (10 by default).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(range(min = 1))]
	pub max_replicas: Option<i32>,
	/// priorityClassName values a Gateway's parameters may use (with pod.priorityClassName allowed).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allowed_priority_classes: Option<Vec<String>>,
	/// loadBalancerClass values a Gateway's parameters may use (with service.loadBalancerClass allowed).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allowed_load_balancer_classes: Option<Vec<String>>,
	/// What the RproxyMiddlewares of routes on the class's Gateways (and middlewares migrated from
	/// Traefik) may use (#94).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub middlewares: Option<MiddlewarePolicy>,
	/// Whether RproxyRules may attach to the class's Gateways (default true). An RproxyRule is a whole
	/// rproxy rule (any backend URL, forward_auth address, L4 destination): `policy.middlewares` does
	/// not bound it, so it fully trusts whoever may write one; false turns them off.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rproxy_rules: Option<bool>,
	/// Annotation prefixes this class's Gateways may put on their Service though they pick load balancer
	/// addresses or DNS names (kept off by default: metallb.io/, external-dns.alpha.kubernetes.io/, ...),
	/// besides the controller's --service-annotation-prefix. For classes whose tenants are trusted with them.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub service_annotation_prefixes: Option<Vec<String>>,
	/// Whether the class's Gateways may ask for a given ClusterIP (`spec.addresses` with `routability: Cluster`
	/// and a `value`, GEP-5093; default false). The controller makes a Service with that `clusterIP` in the
	/// Gateway's namespace: with it a tenant can take any free ClusterIP, which the platform may hand out
	/// elsewhere. A `Cluster` entry without a value (any ClusterIP) is always allowed.
	#[serde(default, rename = "clusterIPs", skip_serializing_if = "Option::is_none")]
	pub cluster_ips: Option<bool>,
}

/// What tenants' middlewares may use (the GatewayClass's `policy.middlewares`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MiddlewarePolicy {
	/// rproxy's middleware kinds they may use (e.g. headers, rate_limit, forward_auth; default: all).
	/// Another kind makes the route `Accepted: False`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allowed_kinds: Option<Vec<String>>,
	/// Where URLs that rproxy calls out to (`forward_auth.address`, `oidc.issuer`) may point: `*`
	/// (anywhere), a host name (`auth.example.com`), `*.example.com` (its subdomains), or an IP
	/// range (`10.0.0.0/8`, for URLs whose host is an IP address). Default: none (such URLs make
	/// the route `Accepted: False`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outbound_hosts: Option<Vec<String>>,
	/// Apply this policy (outboundHosts, allowedKinds) to middlewares migrated from Traefik too
	/// (default false: migration is set up by the cluster administrator, and its middlewares keep
	/// their URLs out as in Traefik).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub apply_to_migrated: Option<bool>,
}

impl MiddlewarePolicy {
	/// The default: every kind, no URL out (migrated middlewares unbounded).
	pub const DEFAULT: MiddlewarePolicy = MiddlewarePolicy { allowed_kinds: None, outbound_hosts: None, apply_to_migrated: None };
}
