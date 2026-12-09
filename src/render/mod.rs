//! Rendering: one Gateway (and what attaches to it) → one rproxy rule set, plus
//! the status to write back. Pure: everything comes from a `World` snapshot.
//!
//! - One (protocol, address, port) is one rproxy rule; listeners on the same
//!   port merge into it (different host names).
//! - The set is named `k8s/<Gateway namespace>/<Gateway name>`.
//! - Certificates (`certificateRefs` Secrets) become files on the rproxy host
//!   (written by `certsync`), named by a hash of their content; key material is
//!   never sent over the control API.

pub mod backend_tls;
pub mod backends;
pub mod hostname;
pub mod http;
pub mod l4;
pub mod listener_filters;
pub mod migrate;
pub mod params;
pub mod policy;
pub mod proxy_protocol;
pub mod routability;
pub mod status;
pub mod tenant;
pub mod traefik_mw;
pub mod validate;
pub mod world;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::k8s::gateway::{GROUP, Gateway, HttpRoute, Listener, ParentReference, RouteGroupKind};
use crate::rproxy::model as rp;
use status::Cond;
use world::World;

/// How rules are written.
#[derive(Clone, Debug)]
pub struct Options {
	/// The listen addresses: the first is `listen_addr`, the rest `extra_listen_addrs`.
	pub listen_addrs: Vec<String>,
	/// Rules listen with `listen_freebind` (fleet VIPs not on every node).
	pub listen_freebind: bool,
	/// Where certsync writes certificate files on the rproxy host.
	pub cert_dir: String,
	/// Whether rproxy takes `labels` (`features.labels`).
	pub labels: bool,
	/// Ingress / Traefik resources go into this Gateway's set.
	pub migration: Option<migrate::Settings>,
	/// What the Gateway's rproxy pods take.
	pub features: Features,
	/// The ranges `spec.addresses` may take (managed mode: the Service's `externalIPs`).
	/// Empty: static addresses are off (a tenant could otherwise take any IP in the cluster).
	pub address_cidrs: Vec<Cidr>,
	/// Whether RproxyRules are read (fleet mode: off unless the controller is told so).
	pub raw_rules: bool,
	/// Whether certificateRefs may name Secrets of other namespaces (with a ReferenceGrant).
	/// In managed mode their keys are copied into the Gateway's namespace.
	pub cross_namespace_secrets: bool,
	/// How GatewayClasses' and Gateways' RproxyGatewayParameters are found and checked.
	pub params: params::ParamsOptions,
	/// What every backend gets unless an RproxyPolicy sets it (passive health checks, connect timeouts).
	pub backends: BackendDefaults,
	/// Whether the Gateway's rproxy runs listener filters (`http.pre_routing`, rproxy v0.4.22).
	pub pre_routing: PreRouting,
}

/// Whether the rproxy pods of a Gateway run middlewares before route matching (`http.pre_routing`,
/// rproxy v0.4.22: `features.http_options` `pre_routing`). Otherwise a listener with `filters.requests`
/// is not accepted (never served without its filters).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PreRouting {
	/// Not known yet (a pod has not answered): the listener waits, and the Gateway is still placed so
	/// that its pods start and answer (`awaits_rproxy`).
	#[default]
	Unknown,
	/// Known not to: the listener is refused ("lacks it"). `place`: a pod answered without it (an image
	/// of another name: an older custom build, the bundled image mirrored elsewhere): the Gateway stays
	/// placed as while unknown (`awaits_rproxy`), else it would be removed and placed again in a loop
	/// (no pod, unknown, placed, a pod answers, lacking, removed). Not placed (`false`) only when the pods
	/// roll to the bundled image and it is known to lack it (`SHIPPED_FEATURES`; the bundled rproxy v0.4.25 has it).
	Lacking { place: bool },
	/// The kinds rproxy runs there (`features.pre_routing_kinds`). `ports`: `None` when every pod and the
	/// image they roll to are known to run it; `Some` while it is only kept (`controller::kept_pre_routing`:
	/// a pod not known yet), and then only the listeners on these ports (where the filters are already in
	/// force) are translated, the others wait.
	Known { kinds: Vec<String>, ports: Option<BTreeSet<u16>> },
}

impl PreRouting {
	/// The kinds, when listener filters on `port` are translated.
	pub fn kinds(&self, port: u16) -> Option<&[String]> {
		match self {
			PreRouting::Known { kinds, ports } if ports.as_ref().is_none_or(|p| p.contains(&port)) => Some(kinds),
			_ => None,
		}
	}
}

/// What the controller gives every backend it renders unless an RproxyPolicy sets it (v0.4.5,
/// docs/DESIGN-v0.4.x.md 13.): rproxy's passive health checks (`outlier_detection`), so a pod on
/// a node that died is left out after a few failed connections instead of until its EndpointSlice
/// says NotReady (40-60 s), and connect timeouts short enough to notice it. `None`: rproxy's own.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BackendDefaults {
	/// `outlier_detection` of `http` services (rproxy's L7 shape).
	pub http_outlier: Option<Value>,
	/// `outlier_detection` of L4 rules (TCP, TLS passthrough, UDP).
	pub l4_outlier: Option<Value>,
	/// `timeouts.connect` of `http` services.
	pub http_connect_timeout: Option<String>,
	/// `connect_timeout` of L4 tcp rules (rproxy v0.4.3).
	pub l4_connect_timeout: Option<String>,
	/// `timeouts.response` of the services of HTTPRoute rules without `timeouts` (time from the end of
	/// the request body to the response headers: streamed bodies, SSE, WebSocket after its 101 and
	/// requests still sending are not cut).
	pub http_response_timeout: Option<String>,
}

/// Sets `timeouts.<key>` of a service unless it has one.
pub fn set_timeout(svc: &mut rp::Service, key: &str, value: &str) {
	match svc.timeouts.as_mut().and_then(Value::as_object_mut) {
		Some(o) => {
			o.entry(key).or_insert_with(|| Value::String(value.to_string()));
		}
		None => svc.timeouts = Some(serde_json::json!({ key: value })),
	}
}

impl BackendDefaults {
	/// The controller's defaults (`--backend-*`): eject a server after 3 gateway failures in a row
	/// (502/503/504, no connection, `timeouts.response`; not the app's own 5xx) for 10 s, doubling
	/// up to 1 m, at most half of a service's servers; an L4 target after a failed connection (as
	/// rproxy does), doubling up to 1 m; connect within 1 s (a pod in the cluster answers in
	/// milliseconds; a client that gives up first is not counted as the backend's failure); response
	/// headers within 30 s for HTTPRoute backends (rproxy's own is 60 s; a timeout is a gateway failure,
	/// counted by the passive health checks).
	pub fn standard() -> BackendDefaults {
		BackendDefaults {
			http_outlier: Some(serde_json::json!({
				"consecutive_gateway_failures": 3, "consecutive_5xx": 0, "ejection_time": "10s", "max_ejection_time": "1m",
				"max_ejected_percent": 50
			})),
			l4_outlier: Some(serde_json::json!({"consecutive_failures": 1, "ejection_time": "10s", "max_ejection_time": "1m"})),
			http_connect_timeout: Some("1s".into()),
			l4_connect_timeout: Some("1s".into()),
			http_response_timeout: Some("30s".into()),
		}
	}

	/// Fills in what the rules do not have (an RproxyPolicy's `outlierDetection` wins).
	pub fn apply(&self, rules: &mut [rp::Rule], features: &Features) {
		for r in rules {
			match r.http.as_mut() {
				Some(http) => {
					for svc in http.services.values_mut() {
						// a service of fixed statuses only has nothing to check
						if svc.servers.iter().all(|s| s.url.is_empty()) {
							continue;
						}
						if svc.outlier_detection.is_none() {
							svc.outlier_detection = self.http_outlier.clone();
						}
						if let Some(t) = &self.http_connect_timeout {
							set_timeout(svc, "connect", t);
						}
						if let (true, Some(t)) = (svc.default_response, &self.http_response_timeout) {
							set_timeout(svc, "response", t);
						}
					}
				}
				None => {
					if let Some(o) = &self.l4_outlier {
						r.extra.entry("outlier_detection").or_insert_with(|| o.clone());
					}
					if let (rp::Protocol::Tcp, true, Some(t)) = (r.protocol, features.connect_timeout, &self.l4_connect_timeout) {
						r.extra.entry("connect_timeout").or_insert_with(|| Value::String(t.clone()));
					}
				}
			}
		}
	}
}

/// An IP range (`10.0.0.0/24`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cidr {
	pub addr: std::net::IpAddr,
	pub len: u8,
}

impl std::str::FromStr for Cidr {
	type Err = String;
	fn from_str(s: &str) -> Result<Cidr, String> {
		let (a, l) = s.split_once('/').unwrap_or((s, ""));
		let addr: std::net::IpAddr = a.trim().parse().map_err(|_| format!("{s:?}: not an IP range"))?;
		let max = if addr.is_ipv4() { 32 } else { 128 };
		let len = if l.is_empty() { max } else { l.trim().parse::<u8>().map_err(|_| format!("{s:?}: not an IP range"))? };
		if len > max {
			return Err(format!("{s:?}: prefix length over {max}"));
		}
		Ok(Cidr { addr, len })
	}
}

impl Cidr {
	pub fn contains(&self, ip: std::net::IpAddr) -> bool {
		match (self.addr, ip) {
			(std::net::IpAddr::V4(a), std::net::IpAddr::V4(b)) => {
				let mask = if self.len == 0 { 0 } else { u32::MAX << (32 - u32::from(self.len)) };
				u32::from(a) & mask == u32::from(b) & mask
			}
			(std::net::IpAddr::V6(a), std::net::IpAddr::V6(b)) => {
				let mask = if self.len == 0 { 0 } else { u128::MAX << (128 - u32::from(self.len)) };
				u128::from(a) & mask == u128::from(b) & mask
			}
			_ => false,
		}
	}
}

impl Default for Options {
	fn default() -> Self {
		Options {
			listen_addrs: vec!["0.0.0.0".into()],
			listen_freebind: false,
			cert_dir: "/var/run/rproxy-gateway/certs".into(),
			labels: true,
			migration: None,
			features: Features::default(),
			address_cidrs: vec![],
			raw_rules: true,
			cross_namespace_secrets: true,
			params: params::ParamsOptions::default(),
			backends: BackendDefaults::default(),
			pre_routing: PreRouting::Unknown,
		}
	}
}

/// The newer rproxy settings Gateway API needs (rproxy-api docs/API.md, "Gateway
/// API 向けの L7・TLS"), from `GET /capabilities` `features`. A setting is used
/// only when every pod of the Gateway takes it; a route that needs a missing one
/// is not accepted (`UnsupportedValue`, naming what is missing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Features {
	pub headers_add: bool,
	pub redirect_status: bool,
	pub route_timeouts: bool,
	pub server_middlewares: bool,
	pub retry_status: bool,
	pub server_status: bool,
	pub cors: bool,
	pub mirror: bool,
	pub replace_host: bool,
	pub service_protocol: bool,
	pub service_tls: bool,
	pub tls_route_targets: bool,
	/// `tls.client_auth` mode `optional_no_verify` (`features.client_auth_modes`).
	pub client_auth_no_verify: bool,
	/// `tls.misdirected` (`http_options` `misdirected`, rproxy v0.4.3).
	pub misdirected: bool,
	/// `tls.routes[].upstream` (rproxy v0.4.7): a BackendTLSPolicy on a TLSRoute rproxy terminates.
	pub tls_route_upstream: bool,
	/// `cors`, `redirect_regex` and `mirror` in `servers[].middlewares`
	/// (`server_middleware_kinds`, rproxy v0.4.3).
	pub server_cors: bool,
	pub server_redirect: bool,
	pub server_mirror: bool,
	/// `forward_auth` per server (`server_middleware_kinds`, rproxy v0.4.3).
	pub server_forward_auth: bool,
	/// The ExternalAuth filter over HTTP: `forward_auth` with `service`, `client_request`,
	/// `allow_status`, `all_response_headers` (`features.forward_auth`, rproxy v0.4.3).
	pub ext_auth_http: bool,
	/// ... over gRPC: `forward_auth` with `service`, `grpc`.
	pub ext_auth_grpc: bool,
	/// ... with the body: `forward_body`.
	pub ext_auth_body: bool,
	/// Each field of `forward_auth` rproxy takes (`features.forward_auth`, rproxy v0.4.3), for an
	/// RproxyMiddleware: `service` (and `path`), `grpc`, `client_request`, `allow_status`,
	/// `all_response_headers` (`response_headers: ["*"]`).
	pub fa_service: bool,
	pub fa_grpc: bool,
	pub fa_client_request: bool,
	pub fa_allow_status: bool,
	pub fa_all_response_headers: bool,
	/// `connect_timeout` of L4 tcp rules (rproxy v0.4.3, `features.connect_timeout`).
	pub connect_timeout: bool,
	/// `proxy_protocol` of tcp rules: PROXY headers from the front ends (rproxy v0.4.13, `features.proxy_protocol_in`).
	pub proxy_protocol_in: bool,
	/// `idle_timeout` and `half_close_timeout` of L4 tcp rules (rproxy v0.4.20, `features.tcp_idle_timeout`).
	pub tcp_idle_timeout: bool,
	/// `key_exchange` of the TLS towards the backends (rproxy v0.4.25, `features.tls_key_exchange`).
	pub tls_key_exchange: bool,
}

impl Default for Features {
	/// Everything (pods not asked yet; rproxy v0.4.0 has all of them).
	fn default() -> Self {
		Features {
			headers_add: true,
			redirect_status: true,
			route_timeouts: true,
			server_middlewares: true,
			retry_status: true,
			server_status: true,
			cors: true,
			mirror: true,
			replace_host: true,
			service_protocol: true,
			service_tls: true,
			tls_route_targets: true,
			client_auth_no_verify: true,
			misdirected: true,
			tls_route_upstream: true,
			server_cors: true,
			server_redirect: true,
			server_mirror: true,
			server_forward_auth: true,
			ext_auth_http: true,
			ext_auth_grpc: true,
			ext_auth_body: true,
			fa_service: true,
			fa_grpc: true,
			fa_client_request: true,
			fa_allow_status: true,
			fa_all_response_headers: true,
			connect_timeout: true,
			proxy_protocol_in: true,
			tcp_idle_timeout: true,
			tls_key_exchange: true,
		}
	}
}

impl Features {
	pub fn of(c: &rp::Capabilities) -> Features {
		let opt = |n: &str| c.lists("http_options", n);
		Features {
			headers_add: opt("headers_add"),
			redirect_status: opt("redirect_status"),
			route_timeouts: opt("route_timeouts"),
			server_middlewares: opt("server_middlewares"),
			retry_status: opt("retry_status"),
			server_status: opt("server_status"),
			cors: c.lists("middlewares", "cors"),
			mirror: c.lists("middlewares", "mirror"),
			replace_host: c.lists("middlewares", "replace_host"),
			service_protocol: c.lists("services", "protocol"),
			service_tls: c.lists("services", "tls"),
			tls_route_targets: c.feature("tls_route_targets"),
			client_auth_no_verify: c.lists("client_auth_modes", "optional_no_verify"),
			misdirected: opt("misdirected"),
			tls_route_upstream: c.feature("tls_route_upstream"),
			server_cors: c.lists("server_middleware_kinds", "cors"),
			server_redirect: c.lists("server_middleware_kinds", "redirect_regex"),
			server_mirror: c.lists("server_middleware_kinds", "mirror"),
			server_forward_auth: c.lists("server_middleware_kinds", "forward_auth"),
			ext_auth_http: ["service", "client_request", "allow_status", "all_response_headers"].iter().all(|n| c.lists("forward_auth", n)),
			ext_auth_grpc: ["service", "grpc"].iter().all(|n| c.lists("forward_auth", n)),
			ext_auth_body: c.lists("forward_auth", "forward_body"),
			fa_service: c.lists("forward_auth", "service"),
			fa_grpc: c.lists("forward_auth", "grpc"),
			fa_client_request: c.lists("forward_auth", "client_request"),
			fa_allow_status: c.lists("forward_auth", "allow_status"),
			fa_all_response_headers: c.lists("forward_auth", "all_response_headers"),
			connect_timeout: c.feature("connect_timeout"),
			proxy_protocol_in: c.feature("proxy_protocol_in"),
			tcp_idle_timeout: c.feature("tcp_idle_timeout"),
			tls_key_exchange: c.feature("tls_key_exchange"),
		}
	}

	/// What both take.
	pub fn and(&self, o: &Features) -> Features {
		Features {
			headers_add: self.headers_add && o.headers_add,
			redirect_status: self.redirect_status && o.redirect_status,
			route_timeouts: self.route_timeouts && o.route_timeouts,
			server_middlewares: self.server_middlewares && o.server_middlewares,
			retry_status: self.retry_status && o.retry_status,
			server_status: self.server_status && o.server_status,
			cors: self.cors && o.cors,
			mirror: self.mirror && o.mirror,
			replace_host: self.replace_host && o.replace_host,
			service_protocol: self.service_protocol && o.service_protocol,
			service_tls: self.service_tls && o.service_tls,
			tls_route_targets: self.tls_route_targets && o.tls_route_targets,
			client_auth_no_verify: self.client_auth_no_verify && o.client_auth_no_verify,
			misdirected: self.misdirected && o.misdirected,
			tls_route_upstream: self.tls_route_upstream && o.tls_route_upstream,
			server_cors: self.server_cors && o.server_cors,
			server_redirect: self.server_redirect && o.server_redirect,
			server_mirror: self.server_mirror && o.server_mirror,
			server_forward_auth: self.server_forward_auth && o.server_forward_auth,
			ext_auth_http: self.ext_auth_http && o.ext_auth_http,
			ext_auth_grpc: self.ext_auth_grpc && o.ext_auth_grpc,
			ext_auth_body: self.ext_auth_body && o.ext_auth_body,
			fa_service: self.fa_service && o.fa_service,
			fa_grpc: self.fa_grpc && o.fa_grpc,
			fa_client_request: self.fa_client_request && o.fa_client_request,
			fa_allow_status: self.fa_allow_status && o.fa_allow_status,
			fa_all_response_headers: self.fa_all_response_headers && o.fa_all_response_headers,
			connect_timeout: self.connect_timeout && o.connect_timeout,
			proxy_protocol_in: self.proxy_protocol_in && o.proxy_protocol_in,
			tcp_idle_timeout: self.tcp_idle_timeout && o.tcp_idle_timeout,
			tls_key_exchange: self.tls_key_exchange && o.tls_key_exchange,
		}
	}
}

/// `Err` naming the rproxy feature a setting needs when the pods lack it.
pub fn needs(have: bool, what: &str, feature: &str) -> Result<(), String> {
	if have { Ok(()) } else { Err(format!("{what} needs a newer rproxy (GET /capabilities: {feature})")) }
}

/// The kinds of route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteKind {
	Http,
	Grpc,
	Tls,
	Tcp,
	Udp,
}

impl RouteKind {
	pub fn kind(self) -> &'static str {
		match self {
			RouteKind::Http => "HTTPRoute",
			RouteKind::Grpc => "GRPCRoute",
			RouteKind::Tls => "TLSRoute",
			RouteKind::Tcp => "TCPRoute",
			RouteKind::Udp => "UDPRoute",
		}
	}
}

/// A route's status for one parent reference (`status.parents[]`).
#[derive(Clone, Debug)]
pub struct ParentStatus {
	pub kind: RouteKind,
	pub namespace: String,
	pub name: String,
	pub generation: i64,
	pub parent_ref: ParentReference,
	pub conds: Vec<Cond>,
	/// The rules carrying this route (their rproxy conditions are added).
	pub rule_keys: BTreeSet<String>,
}

/// A listener's status (`status.listeners[]`), before rproxy's answer.
#[derive(Clone, Debug)]
pub struct ListenerPlan {
	pub name: String,
	pub supported_kinds: Vec<RouteGroupKind>,
	pub attached: i32,
	/// `Accepted`, `ResolvedRefs`, `Conflicted` (`Programmed` comes from rproxy).
	pub conds: Vec<Cond>,
	/// The rule serving the listener (none when it is not accepted).
	pub rule_key: Option<String>,
	/// Accepted and with what it needs (certificates) to be programmed.
	pub servable: bool,
}

/// A ListenerSet's status (for the Gateway it names).
#[derive(Clone, Debug)]
pub struct ListenerSetPlan {
	pub namespace: String,
	pub name: String,
	pub generation: i64,
	/// `Accepted` (`Programmed` comes from rproxy's answer).
	pub accepted: Cond,
	pub listeners: Vec<ListenerPlan>,
}

/// Everything about one Gateway.
#[derive(Clone, Debug, Default)]
pub struct GatewayPlan {
	pub namespace: String,
	pub name: String,
	/// The Gateway's uid.
	pub uid: String,
	pub generation: i64,
	/// `k8s/<namespace>/<name>`
	pub ruleset: String,
	pub rules: Vec<rp::Rule>,
	/// Certificate files: name in the certificate directory → content.
	pub files: BTreeMap<String, Vec<u8>>,
	pub listeners: Vec<ListenerPlan>,
	pub parents: Vec<ParentStatus>,
	/// The Gateway's `Accepted` (and why not).
	pub conds: Vec<Cond>,
	/// RproxyRules added to the set (verbatim).
	pub raw: Vec<Value>,
	pub raw_status: Vec<policy::RawStatus>,
	/// RproxyPolicy status for this Gateway.
	pub policies: Vec<policy::PolicyStatus>,
	/// What migration could not convert.
	pub notes: Vec<String>,
	/// The (protocol, port) of listeners that can be served (Service ports).
	pub listener_ports: BTreeSet<(rp::Protocol, u16)>,
	/// `spec.addresses`: the IP addresses asked for with the default routability (the Service's
	/// `externalIPs`; empty: whatever the Service gets).
	pub addresses: Vec<String>,
	/// `spec.addresses` (IP addresses), each with its routability (GEP-5093, `routability`).
	pub address_requests: Vec<routability::Request>,
	/// Why an address of `spec.addresses` cannot be used (`Programmed: False`, `AddressNotUsable`).
	pub address_error: Option<String>,
	/// The ListenerSets naming this Gateway (attached or not).
	pub listener_sets: Vec<ListenerSetPlan>,
	/// Why traffic does not reach rproxy yet though it is applied (`Programmed: False`, `Pending`).
	pub serving_pending: Option<String>,
	/// `status.attachedListenerSets`.
	pub attached_listener_sets: i32,
	/// BackendTLSPolicy status for this Gateway (the policies of the backends its routes send to).
	pub backend_tls: Vec<policy::PolicyStatus>,
	/// The GatewayClass's and the Gateway's RproxyGatewayParameters, merged (`None`: neither).
	pub parameters: Option<crate::k8s::params::RproxyGatewayParametersSpec>,
	/// Why the parameters cannot be used (`Accepted: False`, `InvalidParameters`).
	pub parameters_error: Option<String>,
	/// A Gateway whose parameters became invalid keeps its last good rproxy: why
	/// (`Programmed` stays `True`, the Deployment and Service are left alone).
	pub kept: Option<String>,
}

impl GatewayPlan {
	/// Whether the Gateway is accepted (else nothing is deployed or applied for it).
	pub fn accepted(&self) -> bool {
		status::get(&self.conds, "Accepted").is_none_or(|c| c.status)
	}
}

/// Whether an IP address can be a Gateway's address: a unicast address that
/// is not unspecified, loopback or link-local (Kubernetes refuses those as a
/// Service's `externalIPs` too).
pub fn usable_ip(ip: std::net::IpAddr) -> bool {
	match ip {
		std::net::IpAddr::V4(v4) => {
			!(v4.is_unspecified() || v4.is_loopback() || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast())
		}
		std::net::IpAddr::V6(v6) => !(v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() || v6.is_unicast_link_local()),
	}
}

/// The first file path in `v` (`*_file`, `file`, `*_path`) that is not one of `names` in
/// `cert_dir`: tenant-written settings (RproxyRule, RproxyMiddleware) may not read other
/// files of the rproxy host, such as another Gateway's keys.
pub fn foreign_file(v: &Value, cert_dir: &str, names: &BTreeSet<String>) -> Option<String> {
	match v {
		Value::Object(m) => m.iter().find_map(|(k, x)| match x {
			Value::String(path) if k.ends_with("_file") || k == "file" || k.ends_with("_path") => {
				let ok = path.strip_prefix(cert_dir).and_then(|p| p.strip_prefix('/')).is_some_and(|n| names.contains(n));
				(!ok).then(|| path.clone())
			}
			_ => foreign_file(x, cert_dir, names),
		}),
		Value::Array(a) => a.iter().find_map(|x| foreign_file(x, cert_dir, names)),
		_ => None,
	}
}

/// Why an address asked for may not be taken: outside `--address-cidr` (static
/// addresses are off without it), or an address another Service already has
/// (taking a ClusterIP as an external IP would capture that Service's traffic).
fn address_policy(world: &World, gw: &Gateway, ips: &[String], opts: &Options) -> Option<String> {
	let gw_name = gw.metadata.name.clone().unwrap_or_default();
	let gw_ns = gw.metadata.namespace.clone().unwrap_or_default();
	// the label's value, as the managed objects carry it (a hash for a name over 63 characters)
	let label = gateway_name_label(&gw_name);
	for a in ips {
		let Ok(ip) = a.parse::<std::net::IpAddr>() else { continue };
		if !opts.address_cidrs.iter().any(|c| c.contains(ip)) {
			return Some(if opts.address_cidrs.is_empty() {
				format!("{a}: static addresses are off (the controller's --address-cidr)")
			} else {
				format!("{a}: outside the ranges the controller allows (--address-cidr)")
			});
		}
		let ours = |ns: &str, svc: &k8s_openapi::api::core::v1::Service| {
			ns == gw_ns && svc.metadata.labels.as_ref().and_then(|l| l.get("gateway.networking.k8s.io/gateway-name")) == Some(&label)
		};
		if let Some((ns, name)) = service_with(world, ip, ours) {
			return Some(format!("{a}: Service {ns}/{name} has that address"));
		}
	}
	None
}

/// The most characters a label value has (Kubernetes).
pub const LABEL_VALUE_MAX: usize = 63;

/// The value of `gateway.networking.k8s.io/gateway-name` for a Gateway named `name`: the name
/// itself when it fits a label value (63 characters), else its first 20 characters, `-` and the SHA-1
/// (hex) of the rest — 61 characters. That is the form proposed for GEP-1762
/// (kubernetes-sigs/gateway-api#3070, for #2592); the GEP itself says nothing about long names.
/// Gateway names are DNS subdomains (lowercase letters, digits, `-`, `.`), so the value is a valid label value.
pub fn gateway_name_label(name: &str) -> String {
	if name.chars().count() <= LABEL_VALUE_MAX {
		return name.to_string();
	}
	let head: String = name.chars().take(20).collect();
	let rest = &name[head.len()..];
	let sum = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, rest.as_bytes());
	format!("{head}-{}", crate::pem::hex(sum.as_ref()))
}

/// A Service (not `skip`) with `ip` as its cluster, external or load balancer address.
pub fn service_with(
	world: &World,
	ip: std::net::IpAddr,
	skip: impl Fn(&str, &k8s_openapi::api::core::v1::Service) -> bool,
) -> Option<(String, String)> {
	for ((ns, name), svc) in &world.services {
		if skip(ns, svc) {
			continue;
		}
		let spec = svc.spec.clone().unwrap_or_default();
		let mut taken: Vec<String> = spec.cluster_ips.unwrap_or_default();
		taken.extend(spec.cluster_ip);
		taken.extend(spec.external_ips.unwrap_or_default());
		for i in svc.status.as_ref().and_then(|s| s.load_balancer.as_ref()).and_then(|l| l.ingress.as_ref()).into_iter().flatten() {
			taken.extend(i.ip.clone());
		}
		if taken.iter().any(|t| t.parse::<std::net::IpAddr>().ok() == Some(ip)) {
			return Some((ns.clone(), name.clone()));
		}
	}
	None
}

/// `gateway_addresses`: (static IPs with the default routability, why one cannot be used, every entry).
pub type GatewayAddresses = (Vec<String>, Option<String>, Vec<routability::Request>);

/// The IP addresses of `spec.addresses` → (the static ones with the default routability (the
/// Service's `externalIPs`), why one cannot be used, every entry with its routability); `Err`: an
/// address type that is not supported (`Accepted: False`, `UnsupportedAddress`).
pub fn gateway_addresses(gw: &Gateway) -> Result<GatewayAddresses, String> {
	let mut ips = vec![];
	let mut unusable = None;
	let mut requests = vec![];
	for a in &gw.spec.addresses {
		let kind = a.kind.as_deref().unwrap_or("IPAddress");
		if kind != "IPAddress" {
			return Err(format!("address type {kind} is not supported (IPAddress only)"));
		}
		let r = routability::Request { value: a.value.clone(), routability: a.routability.clone().unwrap_or_default(), refused: None };
		if a.value.is_empty() {
			// an address of this type, any value: the Service's
			requests.push(r);
			continue;
		}
		match a.value.parse::<std::net::IpAddr>() {
			// a ClusterIP (Cluster) is the API server's to give: not an external IP
			Ok(ip) if usable_ip(ip) && !r.routability.is_empty() => requests.push(routability::Request { value: ip.to_string(), ..r }),
			Ok(ip) if usable_ip(ip) => {
				ips.push(ip.to_string());
				requests.push(routability::Request { value: ip.to_string(), ..r });
			}
			Ok(_) => {
				let why = format!("{} cannot be used (unspecified, loopback, link-local or multicast)", a.value);
				if r.routability.is_empty() {
					// a static address: the Gateway is not programmed (AddressNotUsable)
					unusable.get_or_insert(why);
					requests.push(r);
				} else {
					requests.push(routability::Request { refused: Some(why), ..r });
				}
			}
			Err(_) => return Err(format!("{:?} is not an IP address", a.value)),
		}
	}
	Ok((ips, unusable, requests))
}

impl GatewayPlan {
	/// The rules as the JSON sent to rproxy.
	pub fn rules_json(&self) -> Vec<Value> {
		self.rules.iter().map(|r| serde_json::to_value(r).expect("a rule serializes")).chain(self.raw.iter().cloned()).collect()
	}

	/// The (protocol, port) pairs rproxy listens on (for the Service), ranges of RproxyRules included.
	pub fn ports(&self) -> BTreeSet<(rp::Protocol, u16)> {
		let mut out: BTreeSet<_> = self.rules.iter().map(|r| (r.protocol, r.listen_port)).collect();
		out.extend(self.listener_ports.iter().copied());
		for r in &self.raw {
			let protocol =
				if r["protocol"].as_str().is_some_and(|p| p.eq_ignore_ascii_case("udp")) { rp::Protocol::Udp } else { rp::Protocol::Tcp };
			let Some(start) = r["listen_port"].as_u64().and_then(|p| u16::try_from(p).ok()) else { continue };
			let end = r["listen_port_end"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(start).max(start);
			// a Service holds a limited number of ports
			for port in (start..=end).take(100) {
				out.insert((protocol, port));
			}
		}
		out
	}
}

/// A Gateway API duration (`1h`, `30s`, `500ms`, `1m30s`) in milliseconds.
pub fn duration_ms(s: &str) -> Option<u64> {
	let mut total = 0u64;
	let mut rest = s;
	if rest.is_empty() {
		return None;
	}
	while !rest.is_empty() {
		let digits = rest.find(|c: char| !c.is_ascii_digit())?;
		if digits == 0 {
			return None;
		}
		let n: u64 = rest[..digits].parse().ok()?;
		rest = &rest[digits..];
		let (unit, len) = if rest.starts_with("ms") {
			(1, 2)
		} else if rest.starts_with('h') {
			(3_600_000, 1)
		} else if rest.starts_with('m') {
			(60_000, 1)
		} else if rest.starts_with('s') {
			(1000, 1)
		} else {
			return None;
		};
		total = total.checked_add(n.checked_mul(unit)?)?;
		rest = &rest[len..];
	}
	Some(total)
}

/// What a listener carries, once validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
	Http,
	Https,
	TlsPassthrough,
	TlsTerminate,
	Tcp,
	Udp,
}

impl Family {
	fn route_kinds(self) -> &'static [&'static str] {
		match self {
			Family::Http | Family::Https => &["HTTPRoute", "GRPCRoute"],
			Family::TlsPassthrough | Family::TlsTerminate => &["TLSRoute"],
			Family::Tcp => &["TCPRoute"],
			Family::Udp => &["UDPRoute"],
		}
	}

	fn protocol(self) -> rp::Protocol {
		if self == Family::Udp { rp::Protocol::Udp } else { rp::Protocol::Tcp }
	}

	/// Whether listeners of the two families can share a port (one rproxy rule).
	fn shares_with(self, other: Family) -> bool {
		use Family::*;
		self.protocol() != other.protocol()
			|| self == other
			|| matches!(
				(self, other),
				(Https, TlsPassthrough) | (TlsPassthrough, Https) | (TlsTerminate, TlsPassthrough) | (TlsPassthrough, TlsTerminate)
			)
	}

	/// Whether listeners of this family are told apart by host name.
	fn by_hostname(self) -> bool {
		!matches!(self, Family::Tcp | Family::Udp)
	}
}

/// Whose listener: the Gateway's own, or a ListenerSet's (index into the Gateway's attached sets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
	Gateway,
	Set(usize),
}

struct ListenerState<'a> {
	l: &'a Listener,
	owner: Owner,
	/// The owner's namespace (references and `allowedRoutes` `Same` are relative to it).
	ns: String,
	/// A name unique across the Gateway and its ListenerSets (rproxy route names).
	label: String,
	port: u16,
	family: Option<Family>,
	conds: Vec<Cond>,
	supported_kinds: Vec<RouteGroupKind>,
	/// Certificate files (cert, key) for HTTPS and terminating TLS listeners.
	certs: Vec<(String, String)>,
	/// The CA file client certificates are validated against (frontend validation).
	/// rproxy's `tls.client_auth` for the listener's port (frontend validation).
	client_auth: Option<Value>,
	accepted: bool,
	/// It has pre-routing filters (GEP-5224): its host name always stays out of the port's other
	/// listeners (`exclusions`), accepted or not, so its traffic is never served by a wildcard
	/// sibling without the filters (an ExternalAuth skipped), even when it is not accepted (filters
	/// rproxy cannot run, another listener of the port with other filters) or has no usable
	/// certificate (`unservable`).
	filtered: bool,
	/// `Gateway` or `ListenerSet` (ReferenceGrants of an ExternalAuth filter are from it).
	from_kind: &'static str,
	/// Not accepted only because whether the rproxy pods run listener filters is not known (yet): the
	/// Gateway is still deployed (its pods must start to answer `/capabilities`) and the listener's port
	/// stays on the Service, so the pods and the Service do not change once it is accepted.
	awaits_rproxy: bool,
	/// Accepted but with nothing to serve with (no usable certificate): routes
	/// attach, but no rule is made.
	unservable: bool,
	attached: i32,
}

/// rproxy's longest route, middleware or service name (rproxy-api v0.4.20, `l7::MAX_NAME`): it
/// refuses a longer one sent to the control API (`400 invalid`).
pub const MAX_NAME: usize = 512;

/// A route's name on one of several listeners of its port (`<name>@<listener>`). A ListenerSet's
/// listener is `<set>/<listener>`, so a long set and route name (253 bytes each) go past `MAX_NAME`:
/// then the listener is its hash (still apart per listener; `isolate::owner` reads up to the `@`).
pub fn on_listener(name: &str, label: &str) -> String {
	let full = format!("{name}@{label}");
	if full.len() <= MAX_NAME { full } else { format!("{name}@{}", crate::pem::short_hash(label.as_bytes())) }
}

/// rproxy's longest rule set name (rproxy-api v0.4.0, `core::ruleset::MAX_NAME`): it refuses a longer
/// one (`400 invalid`).
pub const MAX_RULESET_NAME: usize = 253;

/// The ruleset name of a Gateway: `k8s/<namespace>/<name>`. A Gateway name may be 253 bytes, so past
/// `MAX_RULESET_NAME` the name's tail is cut and `_<hash>` (16 digits, of `<namespace>/<name>`) put in
/// its place: still under `k8s/<namespace>/` (`allow_rulesets` and the fleet's clean-up go by that), and
/// never a short Gateway's name (Kubernetes names have no `_`). Shorter names stay as they are.
pub fn ruleset_name(namespace: &str, name: &str) -> String {
	let full = format!("k8s/{namespace}/{name}");
	if full.len() <= MAX_RULESET_NAME {
		return full;
	}
	let hash = crate::pem::short_hash(format!("{namespace}/{name}").as_bytes());
	let mut keep = MAX_RULESET_NAME.saturating_sub("k8s/".len() + namespace.len() + "/_".len() + hash.len()).min(name.len());
	while !name.is_char_boundary(keep) {
		keep -= 1;
	}
	format!("k8s/{namespace}/{}_{hash}", &name[..keep])
}

/// Whether `parent` refers to the Gateway `gw` (from a route in `route_ns`).
pub fn refers_to(parent: &ParentReference, route_ns: &str, gw_ns: &str, gw_name: &str) -> bool {
	parent.group.as_deref().unwrap_or(GROUP) == GROUP
		&& parent.kind.as_deref().unwrap_or("Gateway") == "Gateway"
		&& parent.namespace.as_deref().unwrap_or(route_ns) == gw_ns
		&& parent.name == gw_name
}

/// Whether a ListenerSet names the Gateway `gw_ns/gw_name` as its parent.
fn set_refers_to(ls: &crate::k8s::gateway::ListenerSet, gw_ns: &str, gw_name: &str) -> bool {
	let p = &ls.spec.parent_ref;
	let ls_ns = ls.metadata.namespace.as_deref().unwrap_or_default();
	p.group.as_deref().unwrap_or(GROUP) == GROUP
		&& p.kind.as_deref().unwrap_or("Gateway") == "Gateway"
		&& p.namespace.as_deref().unwrap_or(ls_ns) == gw_ns
		&& p.name == gw_name
}

/// Whether the Gateway's `allowedListeners` lets a ListenerSet in `ns` attach (none by default).
fn set_allowed(world: &World, gw: &Gateway, ns: &str) -> bool {
	let n = gw.spec.allowed_listeners.as_ref().and_then(|a| a.namespaces.as_ref());
	match n.and_then(|n| n.from.as_deref()).unwrap_or("None") {
		"All" => true,
		"Same" => gw.metadata.namespace.as_deref() == Some(ns),
		"Selector" => n.and_then(|n| n.selector.as_ref()).is_some_and(|s| world.namespace_matches(ns, s)),
		_ => false,
	}
}

/// What a route's parent reference names: the Gateway, one of its attached ListenerSets, or neither.
fn parent_owner(
	p: &ParentReference,
	route_ns: &str,
	gw_ns: &str,
	gw_name: &str,
	sets: &[&crate::k8s::gateway::ListenerSet],
) -> Option<Owner> {
	if refers_to(p, route_ns, gw_ns, gw_name) {
		return Some(Owner::Gateway);
	}
	if p.group.as_deref().unwrap_or(GROUP) != GROUP || p.kind.as_deref() != Some("ListenerSet") {
		return None;
	}
	let ns = p.namespace.as_deref().unwrap_or(route_ns);
	sets.iter()
		.position(|ls| ls.metadata.namespace.as_deref() == Some(ns) && ls.metadata.name.as_deref() == Some(p.name.as_str()))
		.map(Owner::Set)
}

/// A certificate Secret → files, or why not.
fn certificate(
	world: &World,
	from: (&str, &str),
	r: &crate::k8s::gateway::SecretObjectReference,
	files: &mut BTreeMap<String, Vec<u8>>,
	opts: &Options,
) -> Result<(String, String), Cond> {
	let bad = |reason: &str, message: String| Cond::new("ResolvedRefs", false, reason, message);
	let group = r.group.as_deref().unwrap_or("");
	let kind = r.kind.as_deref().unwrap_or("Secret");
	if !group.is_empty() || kind != "Secret" {
		return Err(bad("InvalidCertificateRef", format!("certificateRef {group}/{kind} {}: only Secrets are supported", r.name)));
	}
	let (from_kind, from_ns) = from;
	let ns = r.namespace.as_deref().unwrap_or(from_ns);
	if !world.granted((GROUP, from_kind, from_ns), ("", "Secret", ns, &r.name)) {
		return Err(bad("RefNotPermitted", format!("Secret {ns}/{}: no ReferenceGrant allows the reference", r.name)));
	}
	// managed mode copies the key into the Gateway's namespace: an operator may forbid that
	if ns != from_ns && !opts.cross_namespace_secrets {
		return Err(bad(
			"RefNotPermitted",
			format!("Secret {ns}/{}: keys from other namespaces are off (the controller's --cross-namespace-secrets)", r.name),
		));
	}
	let Some(secret) = world.secrets.get(&(ns.to_string(), r.name.clone())) else {
		return Err(bad("InvalidCertificateRef", format!("Secret {ns}/{} not found", r.name)));
	};
	let data = secret.data.clone().unwrap_or_default();
	let (Some(crt), Some(key)) = (data.get("tls.crt"), data.get("tls.key")) else {
		return Err(bad("InvalidCertificateRef", format!("Secret {ns}/{} has no tls.crt and tls.key", r.name)));
	};
	crate::pem::check_pair(&crt.0, &key.0).map_err(|e| bad("InvalidCertificateRef", format!("Secret {ns}/{}: {e}", r.name)))?;
	Ok(cert_files(&crt.0, &key.0, files, opts))
}

/// Adds a certificate and key to `files` (named by their hash); returns their paths.
pub fn cert_files(crt: &[u8], key: &[u8], files: &mut BTreeMap<String, Vec<u8>>, opts: &Options) -> (String, String) {
	let mut both = crt.to_vec();
	both.extend_from_slice(key);
	let id = crate::pem::short_hash(&both);
	files.insert(format!("{id}.crt"), crt.to_vec());
	files.insert(format!("{id}.key"), key.to_vec());
	(format!("{}/{id}.crt", opts.cert_dir), format!("{}/{id}.key", opts.cert_dir))
}

/// Where a listener comes from: its owner, the owner's kind and namespace (for
/// ReferenceGrants), and its unique label.
struct Origin {
	owner: Owner,
	kind: &'static str,
	ns: String,
	label: String,
}

fn validate_listener<'a>(
	world: &World,
	gw: &Gateway,
	l: &'a Listener,
	origin: Origin,
	files: &mut BTreeMap<String, Vec<u8>>,
	opts: &Options,
) -> ListenerState<'a> {
	let gw_ns = gw.metadata.namespace.as_deref().unwrap_or_default();
	let from = (origin.kind, origin.ns.clone());
	let mut st = ListenerState {
		l,
		owner: origin.owner,
		ns: origin.ns,
		label: origin.label,
		port: u16::try_from(l.port).unwrap_or(0),
		family: None,
		conds: vec![],
		supported_kinds: vec![],
		certs: vec![],
		client_auth: None,
		accepted: true,
		filtered: false,
		from_kind: origin.kind,
		awaits_rproxy: false,
		unservable: false,
		attached: 0,
	};
	let tls_mode = l.tls.as_ref().and_then(|t| t.mode.clone()).unwrap_or_else(|| "Terminate".into());
	let family = match l.protocol.as_str() {
		"HTTP" => Some(Family::Http),
		"HTTPS" => Some(Family::Https),
		"TLS" if tls_mode == "Passthrough" => Some(Family::TlsPassthrough),
		"TLS" => Some(Family::TlsTerminate),
		"TCP" => Some(Family::Tcp),
		"UDP" => Some(Family::Udp),
		_ => None,
	};
	let Some(family) = family else {
		st.accepted = false;
		st.conds.push(Cond::new("Accepted", false, "UnsupportedProtocol", format!("protocol {} is not supported", l.protocol)));
		st.conds.push(Cond::ok("ResolvedRefs", "ResolvedRefs"));
		return st;
	};
	st.family = Some(family);
	// route kinds
	let defaults = family.route_kinds();
	let mut invalid_kinds = vec![];
	match l.allowed_routes.as_ref().and_then(|a| a.kinds.as_ref()) {
		Some(kinds) => {
			for k in kinds {
				let group = k.group.as_deref().unwrap_or(GROUP);
				if group == GROUP && defaults.contains(&k.kind.as_str()) {
					let rk = RouteGroupKind { group: Some(GROUP.into()), kind: k.kind.clone() };
					if !st.supported_kinds.contains(&rk) {
						st.supported_kinds.push(rk);
					}
				} else {
					invalid_kinds.push(format!("{group}/{}", k.kind));
				}
			}
		}
		None => st.supported_kinds = defaults.iter().map(|k| RouteGroupKind { group: Some(GROUP.into()), kind: (*k).into() }).collect(),
	}
	let mut resolved = Cond::ok("ResolvedRefs", "ResolvedRefs");
	if !invalid_kinds.is_empty() {
		resolved =
			Cond::new("ResolvedRefs", false, "InvalidRouteKinds", format!("route kinds not supported: {}", invalid_kinds.join(", ")));
	}
	// listener filters run before route matching (GEP-5224): rproxy's `http.pre_routing` when every pod
	// runs it (`opts.pre_routing`, translated once all listeners are known: `listener_filters`); served
	// without them, an ExternalAuth would be skipped, so otherwise the listener is not accepted
	if let Some(reqs) = listener_filters::requests(l) {
		st.filtered = true;
		// GEP-5224: the message names the filters
		let named: Vec<String> = reqs.iter().enumerate().map(|(i, f)| listener_filters::label(i, f)).collect();
		let http = matches!(family, Family::Http | Family::Https);
		let why = if !http {
			Some("listener filters apply to HTTP and HTTPS listeners only")
		} else if matches!(opts.pre_routing, PreRouting::Lacking { .. }) {
			Some(
				"listener filters need rproxy to run middlewares before route matching (GET /capabilities: http_options pre_routing, rproxy v0.4.22); the Gateway's rproxy lacks it",
			)
		} else if opts.pre_routing.kinds(st.port).is_none() {
			Some(
				"listener filters need every rproxy pod of the Gateway, and the image they roll to, to run middlewares before route matching (GET /capabilities: http_options pre_routing, rproxy v0.4.22); not known (yet)",
			)
		} else {
			None
		};
		if let Some(why) = why {
			st.accepted = false;
			st.awaits_rproxy = http && opts.pre_routing != PreRouting::Lacking { place: false };
			st.conds.push(Cond::new("Accepted", false, "UnsupportedValue", format!("{}: {why}", named.join(", "))));
		}
	}
	if family == Family::Https && tls_mode != "Terminate" {
		st.accepted = false;
		st.conds.push(Cond::new("Accepted", false, "UnsupportedValue", "HTTPS listeners terminate TLS (tls.mode Terminate)"));
	}
	if matches!(family, Family::Https | Family::TlsTerminate) {
		let tls = l.tls.clone().unwrap_or_default();
		for r in &tls.certificate_refs {
			match certificate(world, (from.0, &from.1), r, files, opts) {
				Ok(pair) => {
					if !st.certs.contains(&pair) {
						st.certs.push(pair);
					}
				}
				Err(e) => {
					if resolved.status {
						resolved = e;
					}
				}
			}
		}
		if tls.certificate_refs.is_empty() && resolved.status {
			resolved = Cond::new("ResolvedRefs", false, "InvalidCertificateRef", "the listener terminates TLS and needs certificateRefs");
		}
		if st.certs.is_empty() {
			// nothing to serve with: routes still attach, the listener is not programmed
			st.unservable = true;
		}
		// client certificates (spec.tls.frontend: the port's configuration, else the default)
		if let Some(v) = frontend_validation(gw, st.port) {
			// AllowInsecureFallback: certificates are asked for and checked, the result goes to the
			// backend, and connections are accepted either way (rproxy's `optional_no_verify`);
			// an rproxy without that mode does not ask for certificates at all
			let insecure = v.mode.as_deref() == Some("AllowInsecureFallback");
			if !insecure || opts.features.client_auth_no_verify {
				let mode = if insecure { "optional_no_verify" } else { "required" };
				match client_ca(world, gw_ns, v, files, opts) {
					(Some(ca), problem) => {
						st.client_auth = Some(serde_json::json!({"mode": mode, "ca_file": ca}));
						if let Some(p) = problem {
							if resolved.status {
								resolved = p;
							}
						}
					}
					(None, problem) => {
						let p = problem.unwrap_or_else(|| Cond::new("ResolvedRefs", false, "InvalidCACertificateRef", "no CA certificate"));
						st.accepted = false;
						st.conds.push(Cond::new(
							"Accepted",
							false,
							"NoValidCACertificate",
							format!("no usable CA certificate: {}", p.message),
						));
						if resolved.status {
							resolved = p;
						}
					}
				}
			}
		}
	}
	if st.conds.iter().all(|c| c.kind != "Accepted") {
		st.conds.push(Cond::ok("Accepted", "Accepted"));
	}
	// waiting for rproxy only when nothing else refuses the listener
	st.awaits_rproxy &= st.conds.iter().filter(|c| c.kind == "Accepted" && !c.status).count() == 1;
	st.conds.push(resolved);
	st
}

/// The listeners' filters (GEP-5224) as rproxy middlewares, by listener index, for the accepted
/// listeners that have them (`opts.pre_routing` known). A filter that cannot be used refuses its
/// listener (`Accepted: False`, `UnsupportedValue`). rproxy runs `pre_routing` for every request of a
/// rule, and the listeners of one port share one rule: where the served listeners of a port do not all
/// have the same filters (same namespace, same list), the ones with filters are refused (their host
/// names stay out of the others: `exclusions`), so no request goes without its listener's filters or
/// through another listener's.
fn listener_chains(
	world: &World,
	listeners: &mut [ListenerState],
	opts: &Options,
	tls: &backend_tls::Index,
	files: &BTreeSet<String>,
	middleware_policy: Option<&crate::k8s::params::MiddlewarePolicy>,
) -> BTreeMap<usize, listener_filters::Chain> {
	let mut chains = BTreeMap::new();
	for (i, st) in listeners.iter_mut().enumerate() {
		let Some(reqs) = listener_filters::requests(st.l).filter(|_| st.accepted) else { continue };
		let Some(kinds) = opts.pre_routing.kinds(st.port) else { continue };
		let ctx = http::Ctx {
			world,
			scheme: if st.family == Some(Family::Https) { "https" } else { "http" },
			port: st.port,
			features: &opts.features,
			kind: st.from_kind,
			grpc: false,
			backend_tls: Some(tls),
			files: Some((&opts.cert_dir, files)),
			middleware_policy,
		};
		match listener_filters::build(&ctx, &st.ns, reqs, kinds) {
			Ok(built) => {
				if let Some(c) = built.resolved {
					if status::get(&st.conds, "ResolvedRefs").is_none_or(|r| r.status) {
						status::set(&mut st.conds, c);
					}
				}
				chains.insert(i, built.chain);
			}
			Err(e) => {
				st.accepted = false;
				status::set(&mut st.conds, Cond::new("Accepted", false, "UnsupportedValue", e));
			}
		}
	}
	// one rule per port: the served listeners there must agree
	let mut ports: BTreeMap<(rp::Protocol, u16), Vec<usize>> = BTreeMap::new();
	for (i, st) in listeners.iter().enumerate() {
		if let (true, false, Some(f @ (Family::Http | Family::Https))) = (st.accepted, st.unservable, st.family) {
			ports.entry((f.protocol(), st.port)).or_default().push(i);
		}
	}
	for ((_, port), members) in ports {
		// the filters as built (a Gateway's and a ListenerSet's listener with the same list can resolve
		// differently: ReferenceGrants, namespaces)
		let keys: Vec<Option<listener_filters::Chain>> = members.iter().map(|i| chains.get(i).cloned()).collect();
		if keys.iter().all(|k| *k == keys[0]) {
			continue;
		}
		for (i, k) in members.into_iter().zip(keys) {
			if k.is_none() {
				continue;
			}
			chains.remove(&i);
			let st = &mut listeners[i];
			st.accepted = false;
			status::set(
				&mut st.conds,
				Cond::new(
					"Accepted",
					false,
					"UnsupportedValue",
					format!(
						"the listeners on port {port} do not all have the same filters.requests: rproxy runs listener filters for every request of a port (one rule per port); give every listener on the port the same filters, or this one a port of its own"
					),
				),
			);
		}
	}
	chains
}

/// The frontend validation of a port: `spec.tls.frontend.perPort`, else its `default`.
fn frontend_validation(gw: &Gateway, port: u16) -> Option<&crate::k8s::gateway::FrontendTlsValidation> {
	let f = gw.spec.tls.as_ref()?.frontend.as_ref()?;
	match f.per_port.iter().find(|p| p.port == i32::from(port)) {
		Some(p) => p.tls.validation.as_ref(),
		None => f.default.validation.as_ref(),
	}
}

/// The CA bundle of `caCertificateRefs` as a file (the usable ones), and the
/// first reference that is not usable (`ResolvedRefs: False`).
fn client_ca(
	world: &World,
	gw_ns: &str,
	v: &crate::k8s::gateway::FrontendTlsValidation,
	files: &mut BTreeMap<String, Vec<u8>>,
	opts: &Options,
) -> (Option<String>, Option<Cond>) {
	let mut bundle: Vec<u8> = vec![];
	let mut problem: Option<Cond> = None;
	let bad = |reason: &str, message: String| Cond::new("ResolvedRefs", false, reason, message);
	for r in &v.ca_certificate_refs {
		let group = r.group.as_deref().unwrap_or("");
		let kind = r.kind.as_deref().unwrap_or("ConfigMap");
		let ns = r.namespace.as_deref().unwrap_or(gw_ns);
		let p = if group == crate::manifests::CTB_GROUP && kind == "ClusterTrustBundle" {
			// cluster-scoped: by name, no ReferenceGrant (GEP-5075)
			if r.namespace.is_some() {
				Some(bad("InvalidCACertificateRef", format!("ClusterTrustBundle {}: a cluster-scoped reference has no namespace", r.name)))
			} else {
				match cluster_trust_bundle(world, &r.name) {
					Ok(pem) => {
						bundle.extend_from_slice(pem.trim_end().as_bytes());
						bundle.push(b'\n');
						None
					}
					Err(e) => Some(e.cond(&r.name, "InvalidCACertificateKind")),
				}
			}
		} else if !group.is_empty() || kind != "ConfigMap" {
			Some(bad(
				"InvalidCACertificateKind",
				format!("caCertificateRef {group}/{kind} {}: only ConfigMaps and ClusterTrustBundles are supported", r.name),
			))
		} else if !world.granted((GROUP, "Gateway", gw_ns), ("", "ConfigMap", ns, &r.name)) {
			Some(bad("RefNotPermitted", format!("ConfigMap {ns}/{}: no ReferenceGrant allows the reference", r.name)))
		} else {
			match world.config_maps.get(&(ns.to_string(), r.name.clone())).and_then(|c| c.data.as_ref()).and_then(|d| d.get("ca.crt")) {
				None => Some(bad("InvalidCACertificateRef", format!("ConfigMap {ns}/{} not found or without ca.crt", r.name))),
				Some(pem) => match crate::pem::check_certs(pem.as_bytes()) {
					Ok(_) => {
						bundle.extend_from_slice(pem.trim_end().as_bytes());
						bundle.push(b'\n');
						None
					}
					Err(e) => Some(bad("InvalidCACertificateRef", format!("ConfigMap {ns}/{} ca.crt: {e}", r.name))),
				},
			}
		};
		if problem.is_none() {
			problem = p;
		}
	}
	if bundle.is_empty() {
		return (None, problem);
	}
	(Some(ca_file(&bundle, files, opts)), problem)
}

/// Why a ClusterTrustBundle reference cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtbError {
	/// The API server does not serve ClusterTrustBundles (or they cannot be read): an unknown kind.
	Unserved,
	/// Served, but not listed yet (`ResolvedRefs: False`, `Pending`).
	Pending,
	/// Missing, empty or not PEM (`InvalidCACertificateRef`).
	Invalid(String),
}

impl CtbError {
	/// `ResolvedRefs: False` for it; `unknown`: the reason for an unknown kind where it is referred to.
	pub fn cond(&self, name: &str, unknown: &str) -> Cond {
		match self {
			CtbError::Unserved => Cond::new(
				"ResolvedRefs",
				false,
				unknown,
				format!("caCertificateRef ClusterTrustBundle {name}: the API server does not serve ClusterTrustBundles"),
			),
			CtbError::Pending => {
				Cond::new("ResolvedRefs", false, "Pending", format!("caCertificateRef ClusterTrustBundle {name}: not read yet"))
			}
			CtbError::Invalid(e) => Cond::new("ResolvedRefs", false, "InvalidCACertificateRef", e.clone()),
		}
	}
}

/// The PEM of the ClusterTrustBundle `name` (`spec.trustBundle`).
pub fn cluster_trust_bundle(world: &World, name: &str) -> Result<String, CtbError> {
	if world.cluster_trust_bundles_pending {
		return Err(CtbError::Pending);
	}
	let bundles = world.cluster_trust_bundles.as_ref().ok_or(CtbError::Unserved)?;
	let pem = bundles.get(name).ok_or_else(|| CtbError::Invalid(format!("ClusterTrustBundle {name} not found")))?;
	if pem.trim().is_empty() {
		return Err(CtbError::Invalid(format!("ClusterTrustBundle {name}: trustBundle is empty")));
	}
	crate::pem::check_certs(pem.as_bytes()).map_err(|e| CtbError::Invalid(format!("ClusterTrustBundle {name} trustBundle: {e}")))?;
	Ok(pem.clone())
}

/// Adds a CA bundle to `files` (named by its hash); returns its path.
pub fn ca_file(pem: &[u8], files: &mut BTreeMap<String, Vec<u8>>, opts: &Options) -> String {
	let name = format!("{}.ca.crt", crate::pem::short_hash(pem));
	files.insert(name.clone(), pem.to_vec());
	format!("{}/{name}", opts.cert_dir)
}

/// Marks conflicting listeners (same port, protocols that cannot share it, or the same host name).
fn conflicts(listeners: &mut [ListenerState]) {
	for i in 0..listeners.len() {
		let Some(b) = listeners[i].family else { continue };
		for j in 0..i {
			let Some(a) = listeners[j].family else { continue };
			// a listener that lost a conflict itself takes nothing
			if status::get(&listeners[j].conds, "Conflicted").is_some_and(|c| c.status) {
				continue;
			}
			if listeners[j].port != listeners[i].port || a.protocol() != b.protocol() {
				continue;
			}
			let same_host = listeners[j].l.hostname.as_deref().map(str::to_ascii_lowercase)
				== listeners[i].l.hostname.as_deref().map(str::to_ascii_lowercase);
			let reason = if !a.shares_with(b) {
				Some("ProtocolConflict")
			} else if (same_host || !b.by_hostname()) && a == b {
				Some("HostnameConflict")
			} else {
				None
			};
			if let Some(reason) = reason {
				let st = &mut listeners[i];
				st.accepted = false;
				st.awaits_rproxy = false;
				status::set(&mut st.conds, Cond::new("Conflicted", true, reason, "another listener on this port takes it"));
				status::set(&mut st.conds, Cond::new("Accepted", false, reason, "conflicts with another listener"));
				break;
			}
		}
		if listeners[i].conds.iter().all(|c| c.kind != "Conflicted") {
			listeners[i].conds.push(Cond::new("Conflicted", false, "NoConflicts", ""));
		}
	}
}

/// Whether a route of `kind` in `route_ns` may attach to `st`: `Err(reason)` if not.
fn allowed(world: &World, st: &ListenerState, kind: RouteKind, route_ns: &str) -> Result<(), &'static str> {
	if !st.supported_kinds.iter().any(|k| k.kind == kind.kind()) {
		return Err("NotAllowedByListeners");
	}
	let ns = st.l.allowed_routes.as_ref().and_then(|a| a.namespaces.as_ref());
	let ok = match ns.and_then(|n| n.from.as_deref()).unwrap_or("Same") {
		"All" => true,
		"Selector" => ns.and_then(|n| n.selector.as_ref()).is_some_and(|s| world.namespace_matches(route_ns, s)),
		_ => route_ns == st.ns,
	};
	if ok { Ok(()) } else { Err("NotAllowedByListeners") }
}

/// Host names more specific listeners on the same port take from listener `i`.
fn exclusions(listeners: &[ListenerState], i: usize) -> Vec<String> {
	let me = listeners[i].l.hostname.as_deref();
	listeners
		.iter()
		.enumerate()
		.filter(|(j, o)| {
			*j != i && (o.filtered || (o.accepted && !o.unservable)) && o.port == listeners[i].port && o.family == listeners[i].family
		})
		.filter_map(|(_, o)| o.l.hostname.clone())
		.filter(|h| match me {
			None => true,
			Some(m) => m.starts_with("*.") && !m.eq_ignore_ascii_case(h) && hostname::covers(m, h),
		})
		.collect()
}

/// `tls.misdirected` of an HTTPS port (GatewayHTTPSListenerDetectMisdirectedRequests): one group of
/// names per HTTPS listener (`*` for one without a host name), so that a request on a connection
/// made for one listener's name (SNI) for another listener's host name gets 421. None with fewer
/// than two listeners (nothing to tell apart).
fn misdirected_groups(listeners: &[ListenerState], members: &[usize]) -> Option<rp::Misdirected> {
	let mut groups: Vec<Vec<String>> = vec![];
	for i in members {
		let l = &listeners[*i];
		if l.family != Some(Family::Https) {
			continue;
		}
		let pattern = match l.l.hostname.as_deref() {
			Some(h) => hostname::to_rproxy(h).to_ascii_lowercase(),
			None => "*".to_string(),
		};
		if !groups.iter().any(|g| g[0] == pattern) {
			groups.push(vec![pattern]);
		}
	}
	(groups.len() > 1).then_some(rp::Misdirected { groups })
}

/// One route attached to a listener.
struct Attachment {
	kind: RouteKind,
	route: usize,
	listener: usize,
	hosts: Option<Vec<String>>,
}

/// The parts of a route attachment needs.
struct RouteInfo<'a> {
	kind: RouteKind,
	index: usize,
	meta: &'a k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta,
	parent_refs: &'a [ParentReference],
	hostnames: &'a [String],
}

fn routes(world: &World) -> Vec<RouteInfo<'_>> {
	let mut out = vec![];
	for (kind, list) in [(RouteKind::Http, &world.http_routes), (RouteKind::Grpc, &world.grpc_routes)] {
		for (i, r) in list.iter().enumerate() {
			out.push(RouteInfo { kind, index: i, meta: &r.metadata, parent_refs: &r.spec.parent_refs, hostnames: &r.spec.hostnames });
		}
	}
	for (kind, list) in [(RouteKind::Tls, &world.tls_routes), (RouteKind::Tcp, &world.tcp_routes), (RouteKind::Udp, &world.udp_routes)] {
		for (i, r) in list.iter().enumerate() {
			out.push(RouteInfo { kind, index: i, meta: &r.metadata, parent_refs: &r.spec.parent_refs, hostnames: &r.spec.hostnames });
		}
	}
	out
}

/// An HTTPRoute, or a GRPCRoute as the HTTPRoute it amounts to.
fn http_route(world: &World, kind: RouteKind, index: usize) -> &HttpRoute {
	if kind == RouteKind::Grpc { &world.grpc_routes[index] } else { &world.http_routes[index] }
}

/// What a Gateway's HTTP routes are built with.
#[derive(Clone, Copy)]
struct HttpInputs<'a> {
	tls: &'a backend_tls::Index,
	/// The Gateway's certificate files.
	files: &'a BTreeSet<String>,
	/// The GatewayClass's `policy.middlewares`.
	middleware_policy: Option<&'a crate::k8s::params::MiddlewarePolicy>,
}

/// What `http::build` needs for a route of `kind`.
fn http_ctx<'a>(
	world: &'a World,
	opts: &'a Options,
	inputs: &HttpInputs<'a>,
	scheme: &'static str,
	port: u16,
	kind: RouteKind,
) -> http::Ctx<'a> {
	let HttpInputs { tls, files, middleware_policy } = *inputs;
	http::Ctx {
		world,
		scheme,
		port,
		features: &opts.features,
		kind: kind.kind(),
		grpc: kind == RouteKind::Grpc,
		backend_tls: Some(tls),
		files: Some((&opts.cert_dir, files)),
		middleware_policy,
	}
}

/// The BackendTLSPolicy of a TLSRoute's backends (the first backend that has one), as a `tls.routes[].upstream`;
/// an error when the policy cannot be used. The policies naming its Services get status for this Gateway.
fn route_backend_tls(
	world: &World,
	route: &crate::k8s::gateway::L4Route,
	index: &backend_tls::Index,
	used: &mut BTreeSet<world::Key>,
) -> Option<Result<serde_json::Value, String>> {
	let ns = route.metadata.namespace.clone().unwrap_or_default();
	let mut found = None;
	for b in route.spec.rules.iter().flat_map(|r| &r.backend_refs) {
		let svc_ns = b.namespace.clone().unwrap_or_else(|| ns.clone());
		// no ReferenceGrant to the Service: neither its policy nor status for it (#101)
		if !backends::referable(world, "TLSRoute", &ns, b) {
			continue;
		}
		used.extend(index.naming(&svc_ns, &b.name).cloned());
		if found.is_some() {
			continue;
		}
		let Some(port) = backends::port_name(world, &ns, b) else { continue };
		found = match index.get(&svc_ns, &b.name, port.as_deref()) {
			Some((_, backend_tls::Tls::Use(tls))) => Some(route_upstream(tls)),
			Some((key, backend_tls::Tls::Invalid)) => Some(Err(format!("BackendTLSPolicy {}/{} cannot be used", key.0, key.1))),
			None => None,
		};
	}
	found
}

/// A service's `tls` (what a BackendTLSPolicy becomes for HTTP backends) as a `tls.routes[].upstream`: the same
/// fields but `subject_alt_names`, which rproxy checks for HTTP services only.
fn route_upstream(tls: &serde_json::Value) -> Result<serde_json::Value, String> {
	if tls.get("subject_alt_names").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty()) {
		return Err("subjectAltNames of a BackendTLSPolicy are not supported for TLSRoute backends".into());
	}
	let mut up = serde_json::Map::new();
	up.insert("tls".into(), true.into());
	for (k, v) in tls.as_object().into_iter().flatten() {
		if k != "subject_alt_names" {
			up.insert(k.clone(), v.clone());
		}
	}
	Ok(serde_json::Value::Object(up))
}

fn l4_route(world: &World, kind: RouteKind, index: usize) -> &crate::k8s::gateway::L4Route {
	match kind {
		RouteKind::Tls => &world.tls_routes[index],
		RouteKind::Tcp => &world.tcp_routes[index],
		_ => &world.udp_routes[index],
	}
}

/// Renders one Gateway.
pub fn render_gateway(world: &World, gw: &Gateway, opts: &Options) -> GatewayPlan {
	let gw_ns = gw.metadata.namespace.clone().unwrap_or_default();
	let gw_name = gw.metadata.name.clone().unwrap_or_default();
	let mut plan = GatewayPlan {
		namespace: gw_ns.clone(),
		name: gw_name.clone(),
		uid: gw.metadata.uid.clone().unwrap_or_default(),
		generation: gw.metadata.generation.unwrap_or(0),
		ruleset: ruleset_name(&gw_ns, &gw_name),
		..Default::default()
	};
	let mut files = BTreeMap::new();
	// ListenerSets naming this Gateway, in precedence order (oldest, then namespace/name)
	let mut named: Vec<&crate::k8s::gateway::ListenerSet> =
		world.listener_sets.iter().filter(|ls| set_refers_to(ls, &gw_ns, &gw_name)).collect();
	named.sort_by_key(|ls| {
		(ls.metadata.creation_timestamp.as_ref().map(|t| t.0.to_string()), ls.metadata.namespace.clone(), ls.metadata.name.clone())
	});
	let (sets, refused): (Vec<_>, Vec<_>) =
		named.into_iter().partition(|ls| set_allowed(world, gw, ls.metadata.namespace.as_deref().unwrap_or_default()));
	for ls in refused {
		plan.listener_sets.push(ListenerSetPlan {
			namespace: ls.metadata.namespace.clone().unwrap_or_default(),
			name: ls.metadata.name.clone().unwrap_or_default(),
			generation: ls.metadata.generation.unwrap_or(0),
			accepted: Cond::new("Accepted", false, "NotAllowed", "the Gateway's allowedListeners does not allow this ListenerSet"),
			listeners: vec![],
		});
	}
	// TLS to backends: the Gateway's client certificate, the BackendTLSPolicies
	let client_cert = backend_tls::client_certificate(world, gw, &mut files, opts);
	let client_files = client_cert.as_ref().and_then(|r| r.as_ref().ok()).cloned();
	let tls_index = backend_tls::index(world, client_files.as_ref(), &mut files, opts);
	let mut tls_used: BTreeSet<world::Key> = BTreeSet::new();
	// the Gateway's listeners first, then the ListenerSets' (earlier ones win conflicts)
	let mut listeners: Vec<ListenerState> = gw
		.spec
		.listeners
		.iter()
		.map(|l| {
			let origin = Origin { owner: Owner::Gateway, kind: "Gateway", ns: gw_ns.clone(), label: l.name.clone() };
			validate_listener(world, gw, l, origin, &mut files, opts)
		})
		.collect();
	for (si, ls) in sets.iter().enumerate() {
		let ls_ns = ls.metadata.namespace.clone().unwrap_or_default();
		let ls_name = ls.metadata.name.clone().unwrap_or_default();
		for l in &ls.spec.listeners {
			let origin = Origin { owner: Owner::Set(si), kind: "ListenerSet", ns: ls_ns.clone(), label: format!("{ls_name}/{}", l.name) };
			listeners.push(validate_listener(world, gw, l, origin, &mut files, opts));
		}
	}
	conflicts(&mut listeners);

	// the files the Gateway's tenant-written settings may name (its own certificates)
	let own_files: BTreeSet<String> = files.keys().cloned().collect();
	let middleware_policy = params::class_middleware_policy(world, gw, &opts.params);
	// listener filters (GEP-5224) → `http.pre_routing`, before routes attach (a listener refused here
	// takes no route)
	let chains = listener_chains(world, &mut listeners, opts, &tls_index, &own_files, middleware_policy.as_ref());

	// attach routes
	let mut attachments: Vec<Attachment> = vec![];
	// the owner each entry of plan.parents names
	let mut owners: Vec<Owner> = vec![];
	for r in routes(world) {
		let rns = r.meta.namespace.clone().unwrap_or_default();
		for p in r.parent_refs {
			let Some(owner) = parent_owner(p, &rns, &gw_ns, &gw_name, &sets) else { continue };
			let accepted = attach(world, &mut listeners, owner, p, r.kind, &rns, r.hostnames, |li, hosts| {
				attachments.push(Attachment { kind: r.kind, route: r.index, listener: li, hosts })
			});
			owners.push(owner);
			plan.parents.push(ParentStatus {
				kind: r.kind,
				namespace: rns.clone(),
				name: r.meta.name.clone().unwrap_or_default(),
				generation: r.meta.generation.unwrap_or(0),
				parent_ref: p.clone(),
				conds: vec![accepted],
				rule_keys: BTreeSet::new(),
			});
		}
	}
	for (i, st) in listeners.iter_mut().enumerate() {
		st.attached = attachments.iter().filter(|a| a.listener == i).map(|a| (a.kind, a.route)).collect::<BTreeSet<_>>().len() as i32;
	}

	let inputs = HttpInputs { tls: &tls_index, files: &own_files, middleware_policy: middleware_policy.as_ref() };
	// one rule per (protocol, port)
	let mut groups: BTreeMap<(rp::Protocol, u16), Vec<usize>> = BTreeMap::new();
	for (i, st) in listeners.iter().enumerate() {
		if let (true, false, Some(f)) = (st.accepted, st.unservable, st.family) {
			groups.entry((f.protocol(), st.port)).or_default().push(i);
		}
	}
	// per route: (ResolvedRefs, unsupported)
	let mut results: BTreeMap<(RouteKind, usize), (Option<Cond>, Option<String>)> = BTreeMap::new();
	let mut listener_keys: BTreeMap<usize, String> = BTreeMap::new();
	let mut l4_services: BTreeMap<String, Vec<world::Key>> = BTreeMap::new();
	let mut http_services: BTreeMap<(String, String), Vec<world::Key>> = BTreeMap::new();
	for ((protocol, port), members) in &groups {
		let key = rp::rule_key(*protocol, &opts.listen_addrs[0], *port);
		let has = |f: Family| members.iter().any(|i| listeners[*i].family == Some(f));
		let mine = |a: &Attachment| members.contains(&a.listener);
		let mut rule = new_rule(*protocol, *port, opts);
		let mut carried: Vec<(RouteKind, usize, usize)> = vec![];
		let mut certificates: Vec<rp::Certificate> = vec![];
		for i in members {
			for (crt, k) in &listeners[*i].certs {
				let c = rp::Certificate { cert_file: Some(crt.clone()), key_file: Some(k.clone()), ..Default::default() };
				if !certificates.contains(&c) {
					certificates.push(c);
				}
			}
		}
		// client certificates: the port's CA (validation is per port)
		let client_auth = members.iter().find_map(|i| listeners[*i].client_auth.clone());
		// TLS routes by server name (passthrough, or terminated on a TLS listener)
		// (how specific the listener's name is, narrowed by the listener, how specific the route's own name is,
		// (created, namespace, name)), the route
		type Spec = std::cmp::Reverse<(u8, usize)>;
		type TlsOrder = (Spec, bool, Spec, (Option<String>, Option<String>, Option<String>));
		let mut tls_routes: Vec<(TlsOrder, rp::TlsRoute)> = vec![];
		for a in attachments.iter().filter(|a| a.kind == RouteKind::Tls && mine(a)) {
			let route = l4_route(world, RouteKind::Tls, a.route);
			// every pod of every backend (weights spread over them) where rproxy takes several
			// destinations per name (`tls_route_targets`); else the Service's ClusterIP
			let (targets, resolved) = if opts.features.tls_route_targets {
				let out = l4::targets(world, "TLSRoute", route);
				(out.targets, out.resolved)
			} else {
				let (dest, resolved) = l4::destination(world, route);
				(dest.map(|d| vec![rp::Target { addr: d.addr, port: d.port, weight: None }]).unwrap_or_default(), resolved)
			};
			let entry = results.entry((RouteKind::Tls, a.route)).or_insert((None, None));
			if entry.0.is_none() {
				entry.0 = resolved;
			}
			let hosts = a.hosts.clone().unwrap_or_default();
			if hosts.is_empty() {
				continue;
			}
			let passthrough =
				listeners[a.listener].family == Some(Family::TlsPassthrough) && (has(Family::Https) || has(Family::TlsTerminate));
			let mut tr = rp::TlsRoute { passthrough, ..Default::default() };
			// a TLSRoute rproxy terminates: TLS again to a backend with a BackendTLSPolicy
			let mut refused = false;
			if listeners[a.listener].family == Some(Family::TlsTerminate) && !passthrough {
				let policy = route_backend_tls(world, route, &tls_index, &mut tls_used);
				match policy {
					Some(Ok(up)) if opts.features.tls_route_upstream => tr.upstream = Some(up),
					Some(Ok(_)) => {
						let e = crate::render::needs(false, "TLS to a TLSRoute's backend (BackendTLSPolicy)", "tls_route_upstream")
							.unwrap_err();
						entry.1.get_or_insert(e);
						refused = true;
					}
					// a policy that cannot be used (no CA, unsupported validation): nothing may be sent in plain text, and the
					// policy's own status says why (as for an HTTPRoute's backend)
					Some(Err(_)) => refused = true,
					None => {}
				}
			}
			let targets = if refused { vec![] } else { targets };
			match targets.as_slice() {
				// no usable backend: connections for its names are accepted and closed (Gateway API
				// expects a reset, not a refused connection), through a port nothing listens on
				[] => (tr.remote_addr, tr.remote_port) = ("127.0.0.1".into(), 1),
				[one] if one.weight.is_none() && !opts.features.tls_route_targets => {
					(tr.remote_addr, tr.remote_port) = (one.addr.clone(), one.port);
				}
				_ => tr.targets = targets,
			}
			// rproxy takes the most specific matching name, and of the same name the route written first
			// (docs/API.md `tls.routes`): a route on a more specific listener first (the listener the name
			// goes to), then the names the route names itself (or a route naming none: the listener's)
			// before a name only the listener narrows it to, which goes by how specific the route's own
			// name is (GatewayRouteHostnameIntersectionPrecedence), then the oldest route
			let listener_spec = std::cmp::Reverse(hostname::specificity(listeners[a.listener].l.hostname.as_deref()));
			let meta = &route.metadata;
			let age = (meta.creation_timestamp.as_ref().map(|t| t.0.to_string()), meta.namespace.clone(), meta.name.clone());
			let (own, narrowed): (Vec<&String>, Vec<&String>) =
				hosts.iter().partition(|h| hostname::original(h, &route.spec.hostnames).is_some_and(|o| o.eq_ignore_ascii_case(h)));
			if !own.is_empty() {
				let server_names = own.iter().map(|h| hostname::to_rproxy(h)).collect();
				tls_routes
					.push(((listener_spec, false, std::cmp::Reverse((0, 0)), age.clone()), rp::TlsRoute { server_names, ..tr.clone() }));
			}
			for h in narrowed {
				let spec = hostname::specificity(hostname::original(h, &route.spec.hostnames));
				let server_names = vec![hostname::to_rproxy(h)];
				tls_routes.push(((listener_spec, true, std::cmp::Reverse(spec), age.clone()), rp::TlsRoute { server_names, ..tr.clone() }));
			}
			carried.push((RouteKind::Tls, a.route, a.listener));
		}
		tls_routes.sort_by(|a, b| a.0.cmp(&b.0));
		let tls_routes: Vec<rp::TlsRoute> = tls_routes.into_iter().map(|(_, r)| r).collect();
		if has(Family::Http) || has(Family::Https) {
			let https = has(Family::Https);
			// the listeners' filters: the same on every listener of the port (`listener_chains`)
			let chain = members.iter().find_map(|i| chains.get(i));
			let authenticates = chain.is_some_and(listener_filters::Chain::authenticates);
			let mut entries = vec![];
			let mut services = BTreeMap::new();
			let mut middlewares = BTreeMap::new();
			for a in attachments.iter().filter(|a| matches!(a.kind, RouteKind::Http | RouteKind::Grpc) && mine(a)) {
				let ctx = http_ctx(world, opts, &inputs, if https { "https" } else { "http" }, *port, a.kind);
				let route: &HttpRoute = http_route(world, a.kind, a.route);
				let mut out = http::build(&ctx, route, a.hosts.as_deref(), &exclusions(&listeners, a.listener));
				if a.kind == RouteKind::Grpc {
					// names apart from an HTTPRoute of the same namespace and name
					out.prefix_names("grpc:");
				}
				let several = attachments.iter().filter(|b| b.kind == a.kind && b.route == a.route && mine(b)).count() > 1;
				if several {
					// one rproxy route per listener: names stay unique
					for e in &mut out.entries {
						e.route.name = on_listener(&e.route.name, &listeners[a.listener].label);
					}
				}
				// rproxy refuses a `cache` without `share_after_auth` behind an authenticating listener filter
				if authenticates && out.unsupported.is_none() && out.middlewares.values().any(listener_filters::unshared_cache) {
					out.unsupported = Some(format!(
						"a cache needs share_after_auth: true on port {port}: a listener filter decides who the user is before routing"
					));
				}
				let entry = results.entry((a.kind, a.route)).or_insert((None, None));
				if entry.0.is_none() {
					entry.0 = out.resolved.clone();
				}
				if entry.1.is_none() {
					entry.1 = out.unsupported.clone();
				}
				if out.unsupported.is_some() {
					continue;
				}
				tls_used.extend(out.tls_policies.iter().cloned());
				entries.extend(out.entries);
				services.extend(out.services);
				middlewares.extend(out.middlewares);
				for (svc, b) in out.backends {
					http_services.insert((key.clone(), svc), b);
				}
				carried.push((a.kind, a.route, a.listener));
			}
			let routes = http::assign_priorities(&mut entries);
			let mut h = rp::Http { routes, default: None, services, middlewares, ..Default::default() };
			if let Some(c) = chain {
				h.pre_routing = c.names.clone();
				h.middlewares.extend(c.middlewares.clone());
				h.services.extend(c.services.clone());
				tls_used.extend(c.tls_policies.iter().cloned());
			}
			rule.http = Some(h);
			if https {
				let passthrough: Vec<rp::TlsRoute> = tls_routes.into_iter().filter(|r| r.passthrough).collect();
				let misdirected = if opts.features.misdirected { misdirected_groups(&listeners, members) } else { None };
				rule.tls =
					Some(rp::Tls { mode: "terminate", certificates, routes: passthrough, client_auth, misdirected, ..Default::default() });
			}
		} else if has(Family::TlsPassthrough) || has(Family::TlsTerminate) {
			if tls_routes.is_empty() {
				// nothing to send to: no rule (the port stays closed)
				continue;
			}
			let first = &tls_routes[0];
			rule.targets = if first.targets.is_empty() {
				vec![rp::Target { addr: first.remote_addr.clone(), port: first.remote_port, weight: None }]
			} else {
				first.targets.clone()
			};
			let terminate = has(Family::TlsTerminate);
			rule.tls = Some(rp::Tls {
				mode: if terminate { "terminate" } else { "sni" },
				routes: tls_routes,
				certificates: if terminate { certificates } else { vec![] },
				client_auth: if terminate { client_auth } else { None },
				unmatched: Some("reject"),
				..Default::default()
			});
		} else {
			// TCP or UDP: the routes' backends together
			let kind = if has(Family::Udp) { RouteKind::Udp } else { RouteKind::Tcp };
			let mut targets: Vec<rp::Target> = vec![];
			// several routes on one TCP / UDP listener: the oldest gets the traffic (all are accepted)
			let oldest = attachments
				.iter()
				.filter(|a| a.kind == kind && mine(a))
				.min_by_key(|a| {
					let m = &l4_route(world, kind, a.route).metadata;
					(m.creation_timestamp.as_ref().map(|t| t.0.to_string()), m.namespace.clone(), m.name.clone())
				})
				.map(|a| a.route);
			for a in attachments.iter().filter(|a| a.kind == kind && mine(a)) {
				if Some(a.route) != oldest {
					continue;
				}
				let out = l4::targets(world, kind.kind(), l4_route(world, kind, a.route));
				let entry = results.entry((kind, a.route)).or_insert((None, None));
				if entry.0.is_none() {
					entry.0 = out.resolved.clone();
				}
				l4_services.entry(key.clone()).or_default().extend(out.services);
				for t in out.targets {
					if !targets.iter().any(|x| x.addr == t.addr && x.port == t.port) {
						targets.push(t);
					}
				}
				carried.push((kind, a.route, a.listener));
			}
			if targets.is_empty() {
				continue;
			}
			rule.targets = targets;
		}
		for (kind, ri, li) in carried {
			let route_meta = match kind {
				RouteKind::Http | RouteKind::Grpc => &http_route(world, kind, ri).metadata,
				k => &l4_route(world, k, ri).metadata,
			};
			for (p, owner) in plan.parents.iter_mut().zip(&owners).filter(|(p, _)| {
				p.kind == kind && Some(&p.namespace) == route_meta.namespace.as_ref() && Some(&p.name) == route_meta.name.as_ref()
			}) {
				if listeners_for(&listeners, *owner, &p.parent_ref).contains(&li) {
					p.rule_keys.insert(key.clone());
				}
			}
		}
		for i in members {
			listener_keys.insert(*i, key.clone());
		}
		plan.rules.push(rule);
	}

	// route conditions: ResolvedRefs, unsupported values
	for p in plan.parents.iter_mut() {
		let index = match p.kind {
			RouteKind::Http | RouteKind::Grpc => {
				let list = if p.kind == RouteKind::Grpc { &world.grpc_routes } else { &world.http_routes };
				list.iter().position(|r| {
					r.metadata.namespace.as_deref() == Some(p.namespace.as_str()) && r.metadata.name.as_deref() == Some(p.name.as_str())
				})
			}
			k => {
				let list = match k {
					RouteKind::Tls => &world.tls_routes,
					RouteKind::Tcp => &world.tcp_routes,
					_ => &world.udp_routes,
				};
				list.iter().position(|r| {
					r.metadata.namespace.as_deref() == Some(p.namespace.as_str()) && r.metadata.name.as_deref() == Some(p.name.as_str())
				})
			}
		};
		let (resolved, unsupported) = index.and_then(|i| results.get(&(p.kind, i)).cloned()).unwrap_or_else(|| {
			// not carried by any rule: still check its references
			let resolved = index.and_then(|i| match p.kind {
				RouteKind::Http | RouteKind::Grpc => {
					let ctx = http_ctx(world, opts, &inputs, "http", 80, p.kind);
					http::build(&ctx, http_route(world, p.kind, i), None, &[]).resolved
				}
				RouteKind::Tls => l4::destination(world, &world.tls_routes[i]).1,
				k => l4::targets(world, k.kind(), l4_route(world, k, i)).resolved,
			});
			(resolved, None)
		});
		if let Some(u) = unsupported {
			if status::get(&p.conds, "Accepted").is_some_and(|c| c.status) {
				status::set(&mut p.conds, Cond::new("Accepted", false, "UnsupportedValue", u));
			}
		}
		p.conds.push(resolved.unwrap_or_else(|| Cond::ok("ResolvedRefs", "ResolvedRefs")));
	}

	// Ingress and Traefik resources
	if let Some(m) = opts.migration.as_ref().filter(|m| m.gateway == (gw_ns.clone(), gw_name.clone())) {
		let out = migrate::render(world, m, opts);
		for (key, add) in out.ports {
			let rkey = rp::rule_key(key.0, &opts.listen_addrs[0], key.1);
			let existing = plan.rules.iter_mut().find(|r| r.key() == rkey);
			let (rule, notes) = migrate::apply_port(key, add, existing, new_rule(key.0, key.1, opts));
			plan.notes.extend(notes);
			if let Some(r) = rule {
				plan.rules.push(r);
			}
		}
		files.extend(out.files);
		plan.notes.extend(out.notes);
	}

	// rproxy's own resources
	let by_name: BTreeMap<String, String> = listener_keys
		.iter()
		.filter(|(i, _)| listeners[**i].owner == Owner::Gateway)
		.map(|(i, k)| (listeners[*i].l.name.clone(), k.clone()))
		.collect();
	plan.policies = policy::apply(
		world,
		gw,
		&mut plan.rules,
		&policy::Targets { listeners: &by_name, l4_services: &l4_services, http_services: &http_services },
		&opts.features,
	);
	opts.backends.apply(&mut plan.rules, &opts.features);
	let taken: Vec<String> = plan.rules.iter().map(|r| r.key()).collect();
	let file_names: BTreeSet<String> = files.keys().cloned().collect();
	let off = if !opts.raw_rules {
		Some("RproxyRules are off for this Gateway (fleet mode: --fleet-rproxy-rules)".to_string())
	} else {
		match params::class_policy(world, gw, &opts.params) {
			None => Some("the GatewayClass's parameters are invalid: RproxyRules are refused until they are fixed".to_string()),
			Some(p) if p.rproxy_rules == Some(false) => {
				Some("RproxyRules are off for this GatewayClass (its parameters' policy.rproxyRules: false)".to_string())
			}
			Some(_) => None,
		}
	};
	let limits = policy::RawLimits { off, cert_dir: &opts.cert_dir, files: &file_names };
	let (raw, raw_status) = policy::raw_rules(world, gw, &taken, &limits);
	plan.raw = raw;
	plan.raw_status = raw_status;

	let listener_plan = |(i, st): (usize, &ListenerState)| ListenerPlan {
		name: st.l.name.clone(),
		supported_kinds: st.supported_kinds.clone(),
		attached: st.attached,
		conds: st.conds.clone(),
		rule_key: listener_keys.get(&i).cloned(),
		servable: st.accepted && !st.unservable,
	};
	plan.listeners = listeners.iter().enumerate().filter(|(_, st)| st.owner == Owner::Gateway).map(listener_plan).collect();
	for (si, ls) in sets.iter().enumerate() {
		let mine: Vec<ListenerPlan> =
			listeners.iter().enumerate().filter(|(_, st)| st.owner == Owner::Set(si)).map(listener_plan).collect();
		// accepted with at least one valid listener (accepted, with what it needs to be served)
		let accepted = if mine.iter().any(|l| l.servable) {
			Cond::ok("Accepted", "Accepted")
		} else {
			Cond::new("Accepted", false, "ListenersNotValid", "no listener of the ListenerSet is valid")
		};
		plan.listener_sets.push(ListenerSetPlan {
			namespace: ls.metadata.namespace.clone().unwrap_or_default(),
			name: ls.metadata.name.clone().unwrap_or_default(),
			generation: ls.metadata.generation.unwrap_or(0),
			accepted,
			listeners: mine,
		});
	}
	// Service ports: every listener that can be served, with or without a rule yet
	// (and the ones waiting for the rproxy pods to answer whether they run listener filters)
	plan.listener_ports = listeners
		.iter()
		.filter(|l| (l.accepted || l.awaits_rproxy) && !l.unservable)
		.filter_map(|l| l.family.map(|f| (f.protocol(), l.port)))
		.collect();
	let own: Vec<&ListenerState> = listeners.iter().filter(|l| l.owner == Owner::Gateway).collect();
	// a Gateway whose listeners wait for its rproxy pods is deployed (they answer once they run)
	let any = own.iter().any(|l| l.accepted || l.awaits_rproxy);
	let all = own.iter().all(|l| l.accepted);
	let addresses = gateway_addresses(gw);
	match params::gateway_parameters(world, gw, &opts.params) {
		Ok(p) => plan.parameters = p,
		Err(e) => plan.parameters_error = Some(e),
	}
	plan.conds.push(if let Some(e) = &plan.parameters_error {
		Cond::new("Accepted", false, "InvalidParameters", e.clone())
	} else if let Err(e) = &addresses {
		Cond::new("Accepted", false, "UnsupportedAddress", e.clone())
	} else if own.is_empty() || all {
		Cond::ok("Accepted", "Accepted")
	} else if any {
		Cond::new("Accepted", true, "ListenersNotValid", "some listeners are not valid")
	} else {
		Cond::new("Accepted", false, "ListenersNotValid", "no listener is valid")
	});
	// PROXY headers from the load balancer in front: with parameters that cannot be used, the class's
	// (a Gateway that keeps its rproxy still gets its rule set; its front end keeps sending headers)
	let pp = match &plan.parameters_error {
		None => plan.parameters.as_ref().and_then(|p| p.proxy_protocol.clone()),
		Some(_) => params::class_proxy_protocol(world, gw, &opts.params),
	};
	if let Some(pp) = pp {
		let own: Vec<proxy_protocol::ListenerInfo> = listeners
			.iter()
			.enumerate()
			.filter(|(_, st)| st.owner == Owner::Gateway)
			.map(|(i, st)| proxy_protocol::ListenerInfo {
				name: &st.l.name,
				udp: st.family == Some(Family::Udp),
				rule_key: listener_keys.get(&i).map(String::as_str),
			})
			.collect();
		plan.conds.push(proxy_protocol::apply(&mut plan.rules, &own, &pp, opts.features.proxy_protocol_in));
	}
	if let Ok((ips, unusable, mut requests)) = addresses {
		// a given ClusterIP: a Service with that clusterIP in the Gateway's namespace, only where the class allows it
		let cluster_ips = params::class_policy(world, gw, &opts.params).is_some_and(|p| p.cluster_ips == Some(true));
		for r in requests.iter_mut().filter(|r| !r.routability.is_empty() && !r.value.is_empty() && r.refused.is_none()) {
			if !cluster_ips {
				r.refused =
					Some("a given ClusterIP is off for this GatewayClass (its parameters' policy.clusterIPs: true allows it)".into());
			}
		}
		plan.addresses = ips;
		plan.address_requests = requests;
		plan.address_error = unusable;
		if plan.address_error.is_none() {
			plan.address_error = address_policy(world, gw, &plan.addresses, opts);
		}
	}
	if !plan.accepted() {
		for ls in plan.listener_sets.iter_mut().filter(|ls| ls.accepted.status) {
			ls.accepted = Cond::new("Accepted", false, "ParentNotAccepted", "the Gateway is not accepted");
		}
	}
	plan.attached_listener_sets = plan.listener_sets.iter().filter(|ls| ls.accepted.status).count() as i32;
	match client_cert {
		Some(Ok(_)) => plan.conds.push(Cond::ok("ResolvedRefs", "ResolvedRefs")),
		Some(Err(c)) => plan.conds.push(c),
		None => {}
	}
	let ancestor = serde_json::json!({"group": GROUP, "kind": "Gateway", "namespace": gw_ns, "name": gw_name});
	for key in &tls_used {
		if let Some(st) = tls_index.states.get(key) {
			plan.backend_tls.push(policy::PolicyStatus {
				namespace: key.0.clone(),
				name: key.1.clone(),
				generation: st.generation,
				ancestor: ancestor.clone(),
				conds: st.conds.clone(),
			});
		}
	}
	// client certificates not enforced somewhere (rproxy does not ask for them then)
	let frontend = gw.spec.tls.as_ref().and_then(|t| t.frontend.as_ref());
	let insecure = frontend.is_some_and(|f| {
		f.default
			.validation
			.iter()
			.chain(f.per_port.iter().filter_map(|p| p.tls.validation.as_ref()))
			.any(|v| v.mode.as_deref() == Some("AllowInsecureFallback"))
	});
	if insecure {
		plan.conds.push(Cond::new(
			"InsecureFrontendValidationMode",
			true,
			"ConfigurationChanged",
			"AllowInsecureFallback: connections without a valid client certificate are accepted (the result is passed to the backend in X-Client-Verify)",
		));
	}
	if opts.labels {
		let labels: BTreeMap<String, String> = [
			("gateway.networking.k8s.io/gateway-name".to_string(), gw_name.clone()),
			("gateway.networking.k8s.io/gateway-namespace".to_string(), gw_ns.clone()),
			("app.kubernetes.io/managed-by".to_string(), "rproxy-gateway".to_string()),
		]
		.into();
		for r in &mut plan.rules {
			r.labels.extend(labels.clone());
		}
		for r in &mut plan.raw {
			if let Some(o) = r.as_object_mut() {
				let l = o.entry("labels").or_insert_with(|| Value::Object(Default::default()));
				if let Some(l) = l.as_object_mut() {
					for (k, v) in &labels {
						l.entry(k.clone()).or_insert_with(|| Value::String(v.clone()));
					}
				}
			}
		}
	}
	plan.files = files;
	plan
}

fn new_rule(protocol: rp::Protocol, port: u16, opts: &Options) -> rp::Rule {
	rp::Rule {
		protocol,
		listen_addr: opts.listen_addrs[0].clone(),
		listen_port: port,
		extra_listen_addrs: opts.listen_addrs[1..].to_vec(),
		listen_freebind: opts.listen_freebind,
		..Default::default()
	}
}

/// The listeners a parent reference names (by section name and port).
fn listeners_for(listeners: &[ListenerState], owner: Owner, p: &ParentReference) -> Vec<usize> {
	listeners
		.iter()
		.enumerate()
		.filter(|(_, st)| st.owner == owner)
		.filter(|(_, st)| p.section_name.as_deref().is_none_or(|s| s == st.l.name) && p.port.is_none_or(|port| i32::from(st.port) == port))
		.map(|(i, _)| i)
		.collect()
}

/// Attaches a route through one parent reference; returns its `Accepted`.
#[allow(clippy::too_many_arguments)]
fn attach(
	world: &World,
	listeners: &mut [ListenerState],
	owner: Owner,
	p: &ParentReference,
	kind: RouteKind,
	route_ns: &str,
	hostnames: &[String],
	mut add: impl FnMut(usize, Option<Vec<String>>),
) -> Cond {
	let candidates = listeners_for(listeners, owner, p);
	if candidates.is_empty() {
		return Cond::new("Accepted", false, "NoMatchingParent", "no listener matches the parentRef's sectionName and port");
	}
	let mut reason = "NotAllowedByListeners";
	let mut attached = false;
	for i in candidates {
		let st = &listeners[i];
		if !st.accepted {
			continue;
		}
		if let Err(r) = allowed(world, st, kind, route_ns) {
			reason = r;
			continue;
		}
		let listener_host = if matches!(kind, RouteKind::Tcp | RouteKind::Udp) { None } else { st.l.hostname.as_deref() };
		match hostname::effective(listener_host, hostnames) {
			Ok(hosts) => {
				attached = true;
				add(i, hosts);
			}
			Err(hostname::NoMatch) => {
				if reason == "NotAllowedByListeners" {
					reason = "NoMatchingListenerHostname";
				}
			}
		}
	}
	if attached {
		Cond::ok("Accepted", "Accepted")
	} else {
		let message = match reason {
			"NoMatchingListenerHostname" => "no listener host name intersects the route's host names",
			_ => "no listener allows this route (kind or namespace)",
		};
		Cond::new("Accepted", false, reason, message)
	}
}

#[cfg(test)]
mod tests;
