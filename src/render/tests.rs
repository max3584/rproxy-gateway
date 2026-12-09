use serde_json::json;

use super::*;

pub fn world(yaml: &str) -> World {
	let mut w = World::default();
	w.read_manifests(yaml).unwrap();
	w
}

pub const BASE: &str = r#"
apiVersion: v1
kind: Namespace
metadata: {name: default}
---
apiVersion: v1
kind: Namespace
metadata: {name: other, labels: {team: a}}
---
apiVersion: v1
kind: Service
metadata: {name: web, namespace: default}
spec:
  ports: [{name: http, port: 80, targetPort: 8080}]
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: web-abc, namespace: default, labels: {kubernetes.io/service-name: web}}
addressType: IPv4
ports: [{name: http, port: 8080}]
endpoints:
  - addresses: [10.0.0.1]
    conditions: {ready: true}
  - addresses: [10.0.0.2]
  - addresses: [10.0.0.3]
    conditions: {ready: false}
---
apiVersion: v1
kind: Service
metadata: {name: api, namespace: other}
spec:
  ports: [{port: 8000}]
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: api-1, namespace: other, labels: {kubernetes.io/service-name: api}}
addressType: IPv4
ports: [{port: 9000}]
endpoints:
  - addresses: [10.1.0.1]
"#;

fn gw(listeners: &str) -> String {
	format!(
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 2}}
spec:
  gatewayClassName: rproxy
  listeners:
{listeners}
"#
	)
}

fn plan(yaml: &str) -> GatewayPlan {
	let w = world(yaml);
	render_gateway(&w, &w.gateways[0], &Options::default())
}

fn cond<'a>(conds: &'a [Cond], kind: &str) -> &'a Cond {
	status::get(conds, kind).unwrap_or_else(|| panic!("no {kind} in {conds:?}"))
}

#[test]
fn http_route_to_endpoints() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: web, namespace: default, generation: 5}
spec:
  parentRefs: [{name: gw}]
  hostnames: [web.example.com]
  rules:
    - matches: [{path: {type: PathPrefix, value: /app}}]
      backendRefs: [{name: web, port: 80}]
"#
	);
	let p = plan(&yaml);
	assert_eq!(p.ruleset, "k8s/default/gw");
	assert_eq!(p.generation, 2);
	let rules = p.rules_json();
	assert_eq!(rules.len(), 1);
	let r = &rules[0];
	assert_eq!(r["protocol"], "tcp");
	assert_eq!(r["listen_port"], 80);
	assert_eq!(r["labels"]["gateway.networking.k8s.io/gateway-name"], "gw");
	assert_eq!(
		r["http"]["routes"],
		json!([{
			"name": "default/web/r0/m0/h0",
			"match": "Host(`web.example.com`) && (Path(`/app`) || PathPrefix(`/app/`))",
			"priority": 1,
			"service": "default/web/r0"
		}])
	);
	assert_eq!(
		r["http"]["services"]["default/web/r0"],
		json!({"servers": [{"url": "http://10.0.0.1:8080"}, {"url": "http://10.0.0.2:8080"}]})
	);
	assert_eq!(p.listeners[0].attached, 1);
	assert_eq!(p.listeners[0].rule_key.as_deref(), Some("tcp/0.0.0.0:80"));
	assert!(cond(&p.listeners[0].conds, "Accepted").status);
	let parent = &p.parents[0];
	assert!(cond(&parent.conds, "Accepted").status);
	assert!(cond(&parent.conds, "ResolvedRefs").status);
	assert_eq!(parent.generation, 5);
	assert!(parent.rule_keys.contains("tcp/0.0.0.0:80"));
}

#[test]
fn cross_namespace_needs_grants() {
	let route = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: api, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - backendRefs: [{name: api, namespace: other, port: 8000}]
"#;
	let yaml = format!("{BASE}{}{route}", gw("  - {name: http, port: 80, protocol: HTTP}"));
	let p = plan(&yaml);
	let rc = cond(&p.parents[0].conds, "ResolvedRefs");
	assert_eq!((rc.status, rc.reason.as_str()), (false, "RefNotPermitted"));
	// the rule answers 500
	let r = &p.rules_json()[0];
	assert_eq!(r["http"]["routes"][0]["middlewares"], json!([http::RESPOND_500]));
	assert!(r["http"]["routes"][0].get("service").is_none());

	let grant = r#"
---
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {name: allow, namespace: other}
spec:
  from: [{group: gateway.networking.k8s.io, kind: HTTPRoute, namespace: default}]
  to: [{group: "", kind: Service}]
"#;
	let p = plan(&format!("{yaml}{grant}"));
	assert!(cond(&p.parents[0].conds, "ResolvedRefs").status);
	assert_eq!(p.rules_json()[0]["http"]["services"]["default/api/r0"]["servers"], json!([{"url": "http://10.1.0.1:9000"}]));
}

#[test]
fn route_namespaces_and_hostnames() {
	let yaml = format!(
		"{BASE}{}{}",
		gw(r#"  - {name: same, port: 80, protocol: HTTP, hostname: "*.example.com"}
  - name: team
    port: 8080
    protocol: HTTP
    allowedRoutes: {namespaces: {from: Selector, selector: {matchLabels: {team: a}}}}"#),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: r1, namespace: other}
spec:
  parentRefs: [{name: gw, namespace: default}]
  rules: [{backendRefs: [{name: api, port: 8000}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: r2, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: same}]
  hostnames: [other.net]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: r3, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: nope}]
"#
	);
	let p = plan(&yaml);
	let by = |n: &str| p.parents.iter().find(|x| x.name == n).unwrap();
	assert!(cond(&by("r1").conds, "Accepted").status, "{:?}", by("r1").conds);
	assert_eq!(by("r1").rule_keys.iter().collect::<Vec<_>>(), ["tcp/0.0.0.0:8080"]);
	assert_eq!(cond(&by("r2").conds, "Accepted").reason, "NoMatchingListenerHostname");
	assert_eq!(cond(&by("r3").conds, "Accepted").reason, "NoMatchingParent");
	assert_eq!(p.listeners[0].attached, 0);
	assert_eq!(p.listeners[1].attached, 1);
}

#[test]
fn listener_isolation_and_precedence() {
	let yaml = format!(
		"{BASE}{}{}",
		gw(r#"  - {name: wild, port: 80, protocol: HTTP, hostname: "*.example.com"}
  - {name: foo, port: 80, protocol: HTTP, hostname: foo.example.com}
  - {name: any, port: 80, protocol: HTTP}"#),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: wild, namespace: default, creationTimestamp: "2026-01-01T00:00:00Z"}
spec:
  parentRefs: [{name: gw, sectionName: wild}]
  rules:
    - matches: [{path: {type: Exact, value: /x}}, {path: {type: PathPrefix, value: /}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: foo, namespace: default, creationTimestamp: "2026-01-02T00:00:00Z"}
spec:
  parentRefs: [{name: gw, sectionName: foo}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: any, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: any}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#
	);
	let p = plan(&yaml);
	assert_eq!(p.rules.len(), 1);
	let routes = &p.rules_json()[0]["http"]["routes"];
	let got: Vec<(String, String)> =
		routes.as_array().unwrap().iter().map(|r| (r["name"].as_str().unwrap().into(), r["match"].as_str().unwrap().into())).collect();
	assert_eq!(
		got,
		vec![
			("default/foo/r0/m0/h0".into(), "Host(`foo.example.com`)".into()),
			("default/wild/r0/m0/h0".into(), "Host(`**.example.com`) && !Host(`foo.example.com`) && Path(`/x`)".into()),
			("default/wild/r0/m1/h0".into(), "Host(`**.example.com`) && !Host(`foo.example.com`)".into()),
			("default/any/r0/m0/h0".into(), "!Host(`**.example.com`) && !Host(`foo.example.com`)".into()),
		]
	);
	let prio: Vec<i64> = routes.as_array().unwrap().iter().map(|r| r["priority"].as_i64().unwrap()).collect();
	assert_eq!(prio, vec![4, 3, 2, 1]);
}

#[test]
fn https_listeners_merge_and_check_certificates() {
	let (crt, key) = crate::pem::tests::pair("example.com");
	let secret = format!(
		r#"
---
apiVersion: v1
kind: Secret
metadata: {{name: cert, namespace: default}}
type: kubernetes.io/tls
stringData:
  tls.crt: |
{}
  tls.key: |
{}
---
apiVersion: v1
kind: Secret
metadata: {{name: broken, namespace: default}}
stringData: {{tls.crt: nope, tls.key: nope}}
"#,
		indent(&crt),
		indent(&key)
	);
	let yaml = format!(
		"{BASE}{secret}{}",
		gw(r#"  - {name: a, port: 443, protocol: HTTPS, tls: {certificateRefs: [{name: cert}]}}
  - {name: b, port: 443, protocol: HTTPS, hostname: b.example.com, tls: {certificateRefs: [{name: cert}]}}
  - {name: c, port: 8443, protocol: HTTPS, tls: {certificateRefs: [{name: broken}]}}
  - {name: d, port: 9443, protocol: HTTPS, tls: {certificateRefs: [{name: cert, namespace: other}]}}
  - {name: e, port: 80, protocol: HTTP, allowedRoutes: {kinds: [{kind: TCPRoute}]}}
  - {name: f, port: 81, protocol: SCTP}
  - {name: g, port: 443, protocol: HTTP}"#)
	);
	let p = plan(&yaml);
	let rules = p.rules_json();
	assert_eq!(rules.len(), 2, "{rules:#?}");
	let tls = &rules.iter().find(|r| r["listen_port"] == 443).unwrap()["tls"];
	assert_eq!(tls["mode"], "terminate");
	assert_eq!(tls["certificates"].as_array().unwrap().len(), 1);
	// a request for b.example.com on a connection made for another name (and the reverse) gets 421
	assert_eq!(tls["misdirected"], json!({"groups": [["*"], ["b.example.com"]]}));
	let w = world(&yaml);
	let old = Options { features: Features { misdirected: false, ..Default::default() }, ..Default::default() };
	let rules = render_gateway(&w, &w.gateways[0], &old).rules_json();
	assert!(rules.iter().find(|r| r["listen_port"] == 443).unwrap()["tls"].get("misdirected").is_none(), "an older rproxy");
	let rules = p.rules_json();
	let tls = &rules.iter().find(|r| r["listen_port"] == 443).unwrap()["tls"];
	let file = tls["certificates"][0]["cert_file"].as_str().unwrap();
	let name = file.rsplit('/').next().unwrap();
	assert_eq!(p.files[name], crt.as_bytes());
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	assert_eq!(cond(&l("c").conds, "ResolvedRefs").reason, "InvalidCertificateRef");
	assert!(cond(&l("c").conds, "Accepted").status && !l("c").servable, "routes attach, nothing is served");
	let gc = cond(&p.conds, "Accepted");
	assert_eq!((gc.status, gc.reason.as_str()), (true, "ListenersNotValid"));
	assert_eq!(cond(&l("d").conds, "ResolvedRefs").reason, "RefNotPermitted");
	assert_eq!(cond(&l("e").conds, "ResolvedRefs").reason, "InvalidRouteKinds");
	assert!(l("e").supported_kinds.is_empty());
	assert_eq!(cond(&l("f").conds, "Accepted").reason, "UnsupportedProtocol");
	assert_eq!(cond(&l("g").conds, "Conflicted").reason, "ProtocolConflict");
	assert!(!cond(&l("a").conds, "Conflicted").status);
}

fn indent(s: &str) -> String {
	s.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")
}

#[test]
fn filters_and_weights() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 8080, protocol: HTTP}"),
		r#"
---
apiVersion: v1
kind: Service
metadata: {name: web2, namespace: default}
spec: {ports: [{name: http, port: 80}]}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: web2-1, namespace: default, labels: {kubernetes.io/service-name: web2}}
addressType: IPv4
ports: [{name: http, port: 8081}]
endpoints: [{addresses: [10.0.1.1]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: f, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{path: {value: /redirect}}]
      filters:
        - type: RequestRedirect
          requestRedirect: {hostname: example.org, statusCode: 301}
    - matches: [{path: {value: /rewrite}}]
      filters:
        - type: URLRewrite
          urlRewrite: {path: {type: ReplacePrefixMatch, replacePrefixMatch: /new}}
        - type: RequestHeaderModifier
          requestHeaderModifier:
            set: [{name: X-A, value: a}]
            add: [{name: X-B, value: b}]
            remove: [X-C]
      backendRefs:
        - {name: web, port: 80, weight: 3}
        - {name: web2, port: 80, weight: 1}
    - matches: [{path: {value: /missing}}]
      backendRefs: [{name: nothing, port: 80}]
"#
	);
	let p = plan(&yaml);
	let http = &p.rules_json()[0]["http"];
	let route = |n: &str| http["routes"].as_array().unwrap().iter().find(|r| r["name"] == n).unwrap().clone();
	let redirect = route("default/f/r0/m0/h0");
	assert!(redirect.get("service").is_none());
	let mw = &http["middlewares"][redirect["middlewares"][0].as_str().unwrap()];
	assert_eq!(mw["redirect_regex"]["replacement"], "http://example.org:8080${2}${3}");
	assert_eq!(mw["redirect_regex"]["permanent"], true);
	let rewrite = route("default/f/r1/m0/h0");
	assert_eq!(rewrite["middlewares"].as_array().unwrap().len(), 2);
	assert_eq!(
		http["middlewares"][rewrite["middlewares"][1].as_str().unwrap()],
		json!({"headers": {"request": {"set": {"X-A": "a"}, "add": {"X-B": "b"}, "remove": ["X-C"]}}})
	);
	assert_eq!(
		http["services"]["default/f/r1"]["servers"],
		json!([{"url": "http://10.0.0.1:8080", "weight": 3}, {"url": "http://10.0.0.2:8080", "weight": 3}, {"url": "http://10.0.1.1:8081", "weight": 2}])
	);
	assert_eq!(route("default/f/r2/m0/h0")["middlewares"], json!([http::RESPOND_500]));
	assert_eq!(cond(&p.parents[0].conds, "ResolvedRefs").reason, "BackendNotFound");
}

#[test]
fn filters_on_backend_refs() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 8080, protocol: HTTP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: b, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{path: {value: /b}}]
      backendRefs:
        - name: web
          port: 80
          filters:
            - type: CORS
              cors: {allowOrigins: ["https://www.foo.com"], allowMethods: [GET]}
            - type: RequestMirror
              requestMirror: {backendRef: {name: api, namespace: other, port: 8000}, percent: 50}
        - name: web
          port: 80
          filters:
            - type: RequestRedirect
              requestRedirect: {scheme: https, statusCode: 302}
---
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {name: g, namespace: other}
spec:
  from: [{group: gateway.networking.k8s.io, kind: HTTPRoute, namespace: default}]
  to: [{group: "", kind: Service}]
"#
	);
	let p = plan(&yaml);
	assert!(cond(&p.parents[0].conds, "Accepted").status, "{:?}", p.parents[0].conds);
	let http = &p.rules_json()[0]["http"];
	let servers = http["services"]["default/b/r0"]["servers"].as_array().unwrap().clone();
	let mws = |s: &serde_json::Value| -> Vec<serde_json::Value> {
		s["middlewares"].as_array().unwrap().iter().map(|n| http["middlewares"][n.as_str().unwrap()].clone()).collect()
	};
	let first = mws(&servers[0]);
	assert_eq!(first[0]["cors"]["allow_origins"], json!(["https://www.foo.com"]));
	let mirror = first[1]["mirror"].clone();
	assert_eq!(mirror["percent"], 50);
	assert_eq!(http["services"][mirror["service"].as_str().unwrap()]["servers"], json!([{"url": "http://10.1.0.1:9000"}]));
	let last = mws(servers.last().unwrap());
	assert_eq!(last[0]["redirect_regex"]["replacement"], "https://${1}${2}${3}");
	assert_eq!(last[0]["redirect_regex"]["status"], 302);
	// an rproxy that runs only rewrites per server
	let w = world(&yaml);
	for features in [
		Features { server_cors: false, ..Default::default() },
		Features { server_mirror: false, ..Default::default() },
		Features { server_redirect: false, ..Default::default() },
	] {
		let p = render_gateway(&w, &w.gateways[0], &Options { features, ..Default::default() });
		let c = cond(&p.parents[0].conds, "Accepted");
		assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedValue"));
		assert!(c.message.contains("server_middleware_kinds"), "{}", c.message);
	}
}

/// HTTPRouteBackendURLRewrite (Gateway API v1.7): the suite's manifest
/// (conformance/tests/httproute-backend-url-rewrite.yaml), a URLRewrite on a backendRef.
#[test]
fn url_rewrite_on_backend_refs() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 8080, protocol: HTTP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: u, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{path: {type: PathPrefix, value: /full}}]
      backendRefs:
        - name: web
          port: 80
          filters:
            - type: URLRewrite
              urlRewrite: {path: {type: ReplaceFullPath, replaceFullPath: /rewritten-full}}
    - matches: [{path: {type: PathPrefix, value: /prefix}}]
      backendRefs:
        - name: web
          port: 80
          filters:
            - type: URLRewrite
              urlRewrite: {path: {type: ReplacePrefixMatch, replacePrefixMatch: /rewritten-prefix}}
"#
	);
	let p = plan(&yaml);
	assert!(cond(&p.parents[0].conds, "Accepted").status, "{:?}", p.parents[0].conds);
	assert!(cond(&p.parents[0].conds, "ResolvedRefs").status, "{:?}", p.parents[0].conds);
	let http = &p.rules_json()[0]["http"];
	let mws = |svc: &str| -> Vec<serde_json::Value> {
		let servers = http["services"][svc]["servers"].as_array().unwrap().clone();
		assert!(!servers.is_empty());
		// every server of the backendRef carries the rewrite
		let first = servers[0]["middlewares"].clone();
		assert!(servers.iter().all(|s| s["middlewares"] == first), "{servers:?}");
		first.as_array().unwrap().iter().map(|n| http["middlewares"][n.as_str().unwrap()].clone()).collect()
	};
	assert_eq!(mws("default/u/r0"), vec![json!({"replace_path": {"path": "/rewritten-full"}})]);
	let prefix = mws("default/u/r1");
	assert_eq!(prefix.len(), 1);
	let r = &prefix[0]["replace_path_regex"];
	assert_eq!(r["regex"], "^/prefix(/.*)?$");
	assert_eq!(r["replacement"], "/rewritten-prefix${1}");
	// the routes themselves rewrite nothing
	for route in http["routes"].as_array().unwrap() {
		assert!(route.get("middlewares").is_none_or(|m| m.as_array().unwrap().is_empty()), "{route:?}");
	}
}

/// Listener filters (GEP-5224) run before route matching; rproxy cannot yet, so such a listener
/// is not accepted (an ExternalAuth there must not be skipped silently).
#[test]
fn listener_filters_not_accepted() {
	let yaml = format!(
		"{BASE}{}",
		gw(r#"  - {name: plain, port: 8080, protocol: HTTP}
  - name: auth
    port: 8081
    protocol: HTTP
    filters:
      requests:
        - type: ExternalAuth
          externalAuth: {protocol: HTTP, backendRef: {name: api, namespace: other, port: 8000}, http: {}}
  - {name: empty, port: 8082, protocol: HTTP, filters: {requests: []}}"#),
	);
	let p = plan(&yaml);
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	let c = cond(&l("auth").conds, "Accepted");
	assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedValue"));
	assert!(c.message.contains("filters.requests[0] (ExternalAuth)"), "{}", c.message);
	assert!(cond(&l("plain").conds, "Accepted").status);
	assert!(cond(&l("empty").conds, "Accepted").status);
}

/// A listener not accepted for its filters keeps its host name out of a wildcard listener on the same
/// port: its requests get no route (404), not the wildcard's routes without the ExternalAuth.
#[test]
fn listener_filters_do_not_fall_through_to_a_wildcard() {
	let yaml = format!(
		"{BASE}{}{}",
		gw(r#"  - {name: wild, port: 8080, protocol: HTTP, hostname: "*.example.com"}
  - name: secure
    port: 8080
    protocol: HTTP
    hostname: secure.example.com
    filters:
      requests:
        - type: ExternalAuth
          externalAuth: {protocol: HTTP, backendRef: {name: api, namespace: other, port: 8000}, http: {}}"#),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: r, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#
	);
	let p = plan(&yaml);
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	assert!(!cond(&l("secure").conds, "Accepted").status);
	assert!(cond(&l("wild").conds, "Accepted").status);
	let http = &p.rules_json()[0]["http"];
	let routes = http["routes"].as_array().unwrap();
	assert!(!routes.is_empty());
	for r in routes {
		let m = r["match"].as_str().unwrap();
		assert!(m.contains("!Host(`secure.example.com`)"), "{m}");
	}
}

/// The same with HTTPS, the filtered listener's certificate missing too (`unservable`): its host name
/// still stays out of the wildcard listener (no fail-open through a broken certificate).
#[test]
fn listener_filters_without_a_certificate_do_not_fall_through() {
	let (crt, key) = crate::pem::tests::pair("*.example.com");
	let yaml = format!(
		r#"{BASE}
---
apiVersion: v1
kind: Secret
metadata: {{name: cert, namespace: default}}
stringData:
  tls.crt: |
{}
  tls.key: |
{}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  listeners:
    - {{name: wild, port: 443, protocol: HTTPS, hostname: "*.example.com", tls: {{certificateRefs: [{{name: cert}}]}}}}
    - name: secure
      port: 443
      protocol: HTTPS
      hostname: secure.example.com
      tls: {{certificateRefs: [{{name: missing}}]}}
      filters:
        requests:
          - type: ExternalAuth
            externalAuth: {{protocol: HTTP, backendRef: {{name: api, namespace: other, port: 8000}}, http: {{}}}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: r, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules: [{{backendRefs: [{{name: web, port: 80}}]}}]
"#,
		indent(&crt),
		indent(&key)
	);
	let p = plan(&yaml);
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	assert!(!cond(&l("secure").conds, "Accepted").status);
	assert!(cond(&l("wild").conds, "Accepted").status);
	let rules = p.rules_json();
	let rule = rules.iter().find(|r| r["listen_port"] == 443).expect("the wildcard listener is served");
	let routes = rule["http"]["routes"].as_array().unwrap();
	assert!(!routes.is_empty());
	for r in routes {
		let m = r["match"].as_str().unwrap();
		assert!(m.contains("!Host(`secure.example.com`)"), "{m}");
	}
}

/// Listener filters with rproxy's `http.pre_routing` (`Options::pre_routing`).
fn plan_pre_routing(yaml: &str) -> GatewayPlan {
	let w = world(yaml);
	let kinds = listener_filters::DOCUMENTED_KINDS.iter().map(|k| k.to_string()).collect();
	render_gateway(&w, &w.gateways[0], &Options { pre_routing: PreRouting::Known { kinds, ports: None }, ..Default::default() })
}

const FILTER_MIDDLEWARES: &str = r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: tag, namespace: default}
spec: {headers: {request: {set: {x-tag: one}}}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: again, namespace: default}
spec: {retry: {attempts: 2}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: host, namespace: default}
spec: {headers: {request: {set: {Host: elsewhere.example.com}}}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: pages, namespace: default}
spec: {errors: {status: ["500"], service: r0, path: /e}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: r, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules: [{matches: [{headers: [{name: x-tag, value: one}]}], backendRefs: [{name: web, port: 80}]}]
"#;

/// GEP-5224 with rproxy's `pre_routing`: ExternalAuth and an RproxyMiddleware in the listener's order,
/// before every route of the port.
#[test]
fn listener_filters_become_pre_routing() {
	let yaml = format!(
		"{BASE}{}{FILTER_MIDDLEWARES}",
		gw(r#"  - name: auth
    port: 8080
    protocol: HTTP
    filters:
      requests:
        - type: ExternalAuth
          externalAuth: {protocol: HTTP, backendRef: {name: web, port: 80}, http: {path: /check}}
        - type: ExtensionRef
          extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: tag}"#),
	);
	let p = plan_pre_routing(&yaml);
	let l = &p.listeners[0];
	assert!(cond(&l.conds, "Accepted").status, "{:?}", l.conds);
	assert!(cond(&l.conds, "ResolvedRefs").status, "{:?}", l.conds);
	let rules = p.rules_json();
	let http = &rules[0]["http"];
	assert_eq!(http["pre_routing"], json!(["listener:f0", "listener:f1"]));
	assert_eq!(http["middlewares"]["listener:f0"]["forward_auth"]["service"], "listener:f0/extauth");
	assert_eq!(http["middlewares"]["listener:f0"]["forward_auth"]["path"], "/check");
	assert_eq!(http["middlewares"]["listener:f1"], json!({"headers": {"request": {"set": {"x-tag": "one"}}}}));
	assert!(http["services"]["listener:f0/extauth"]["servers"].as_array().is_some_and(|s| !s.is_empty()));
	// the route matches what the filters left (rproxy matches after them)
	assert!(http["routes"].as_array().unwrap().iter().any(|r| r["match"].as_str().unwrap().contains("Header(`x-tag`, `one`)")));
	// without pre_routing on every pod: not accepted, as before
	let old = plan(&yaml);
	assert!(!cond(&old.listeners[0].conds, "Accepted").status);
	assert!(old.rules_json().iter().all(|r| r["http"].get("pre_routing").is_none()));
	// ... but the Gateway is deployed, with the port on its Service: its pods have to start to answer
	// whether they run listener filters
	assert!(old.accepted(), "{:?}", old.conds);
	assert!(old.ports().contains(&(rp::Protocol::Tcp, 8080)));
	// known to lack it: refused ("lacks it"); placed still when a pod answered so (else no pod would
	// be left, and it would be placed again), not when the pods roll to a bundled rproxy known to lack it
	let w = world(&yaml);
	for (place, placed) in [(true, true), (false, false)] {
		let lacking = render_gateway(&w, &w.gateways[0], &Options { pre_routing: PreRouting::Lacking { place }, ..Default::default() });
		let c = cond(&lacking.listeners[0].conds, "Accepted");
		assert!(!c.status && c.message.contains("the Gateway's rproxy lacks it"), "{}", c.message);
		assert!(lacking.rules_json().is_empty());
		assert_eq!(lacking.accepted(), placed, "{:?}", lacking.conds);
		assert_eq!(lacking.ports().contains(&(rp::Protocol::Tcp, 8080)), placed);
	}
}

/// A filter rproxy cannot run before routing, one that changes Host, one naming a service, a filter
/// of another kind than RproxyMiddleware: the listener is not accepted, the message names the filter.
#[test]
fn listener_filters_rproxy_cannot_run() {
	for (name, want) in [
		("again", "the middleware kind retry cannot run before route matching"),
		("host", "cannot change Host"),
		("pages", "errors.service names a service"),
	] {
		let yaml = format!(
			"{BASE}{}{FILTER_MIDDLEWARES}",
			gw(&format!(
				r#"  - name: f
    port: 8080
    protocol: HTTP
    filters:
      requests:
        - type: ExtensionRef
          extensionRef: {{group: rproxy.max3584.net, kind: RproxyMiddleware, name: tag}}
        - type: ExtensionRef
          extensionRef: {{group: rproxy.max3584.net, kind: RproxyMiddleware, name: {name}}}"#
			)),
		);
		let p = plan_pre_routing(&yaml);
		let c = cond(&p.listeners[0].conds, "Accepted");
		assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedValue"), "{name}");
		assert!(c.message.starts_with("filters.requests[1] (ExtensionRef): ") && c.message.contains(want), "{name}: {}", c.message);
		assert!(p.rules_json().is_empty(), "{name}: nothing served without the filters");
	}
	let yaml = format!(
		"{BASE}{}",
		gw(r#"  - name: f
    port: 8080
    protocol: HTTP
    filters: {requests: [{type: ExtensionRef, extensionRef: {group: example.com, kind: Thing, name: x}}]}"#),
	);
	let c = cond(&plan_pre_routing(&yaml).listeners[0].conds, "Accepted").clone();
	assert!(!c.status && c.message.contains("RproxyMiddleware only"), "{}", c.message);
}

/// A reference that does not resolve: `ResolvedRefs: False` (InvalidListenerFilterRef, RefNotPermitted
/// across namespaces without a ReferenceGrant), and the filter answers 500 in its place.
#[test]
fn listener_filter_refs_that_do_not_resolve() {
	for (filter, reason) in [
		(
			"{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: missing}}",
			"InvalidListenerFilterRef",
		),
		("{type: ExternalAuth, externalAuth: {protocol: HTTP, backendRef: {name: nope, port: 80}, http: {}}}", "InvalidListenerFilterRef"),
		(
			"{type: ExternalAuth, externalAuth: {protocol: HTTP, backendRef: {name: api, namespace: other, port: 8000}, http: {}}}",
			"RefNotPermitted",
		),
	] {
		let yaml = format!(
			"{BASE}{}{FILTER_MIDDLEWARES}",
			gw(&format!("  - {{name: f, port: 8080, protocol: HTTP, filters: {{requests: [{filter}]}}}}")),
		);
		let p = plan_pre_routing(&yaml);
		let l = &p.listeners[0];
		assert!(cond(&l.conds, "Accepted").status, "{filter}: {:?}", l.conds);
		let r = cond(&l.conds, "ResolvedRefs");
		assert_eq!((r.status, r.reason.as_str()), (false, reason), "{filter}");
		assert!(r.message.starts_with("filters.requests[0] ("), "{}", r.message);
		let http = &p.rules_json()[0]["http"];
		assert_eq!(http["pre_routing"], json!(["listener:f0"]));
		assert_eq!(http["middlewares"]["listener:f0"]["respond"]["status"], 500, "{filter}");
	}
}

/// One rule per port: listeners of a port with different filters cannot be told apart by rproxy's
/// `pre_routing`, so the ones with filters are refused (their names stay out of the others); with
/// the same filters, all are served.
#[test]
fn listener_filters_per_port() {
	let f = "filters: {requests: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: tag}}]}";
	let yaml = format!(
		"{BASE}{}{FILTER_MIDDLEWARES}",
		gw(&format!(
			r#"  - {{name: wild, port: 8080, protocol: HTTP, hostname: "*.example.com"}}
  - {{name: secure, port: 8080, protocol: HTTP, hostname: secure.example.com, {f}}}
  - {{name: a, port: 8081, protocol: HTTP, hostname: a.example.com, {f}}}
  - {{name: b, port: 8081, protocol: HTTP, hostname: b.example.com, {f}}}"#
		)),
	);
	let p = plan_pre_routing(&yaml);
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	let c = cond(&l("secure").conds, "Accepted");
	assert!(!c.status && c.message.contains("do not all have the same filters.requests"), "{}", c.message);
	assert!(cond(&l("wild").conds, "Accepted").status);
	assert!(cond(&l("a").conds, "Accepted").status && cond(&l("b").conds, "Accepted").status);
	let rules = p.rules_json();
	let on = |port: u16| rules.iter().find(|r| r["listen_port"] == port).unwrap();
	assert!(on(8080)["http"].get("pre_routing").is_none());
	for r in on(8080)["http"]["routes"].as_array().unwrap() {
		assert!(r["match"].as_str().unwrap().contains("!Host(`secure.example.com`)"), "{r}");
	}
	assert_eq!(on(8081)["http"]["pre_routing"], json!(["listener:f0"]));
}

/// Kept (`Options::pre_routing_ports`, a pod not known yet): only the listeners on the ports where the
/// filters are already in force are translated; the others wait for every pod.
#[test]
fn listener_filters_kept_on_their_ports() {
	let f = "filters: {requests: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: tag}}]}";
	let yaml = format!(
		"{BASE}{}{FILTER_MIDDLEWARES}",
		gw(&format!(
			r#"  - {{name: kept, port: 8080, protocol: HTTP, {f}}}
  - {{name: new, port: 8081, protocol: HTTP, {f}}}"#
		)),
	);
	let w = world(&yaml);
	let opts = Options {
		pre_routing: PreRouting::Known {
			kinds: listener_filters::DOCUMENTED_KINDS.iter().map(|k| k.to_string()).collect(),
			ports: Some([8080].into()),
		},
		..Default::default()
	};
	let p = render_gateway(&w, &w.gateways[0], &opts);
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	assert!(cond(&l("kept").conds, "Accepted").status);
	let c = cond(&l("new").conds, "Accepted");
	assert!(!c.status && c.message.contains("http_options pre_routing"), "{}", c.message);
	let rules = p.rules_json();
	assert_eq!(rules.iter().find(|r| r["listen_port"] == 8080).unwrap()["http"]["pre_routing"], json!(["listener:f0"]));
	assert!(rules.iter().all(|r| r["listen_port"] != 8081));
}

#[test]
fn external_auth() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 8080, protocol: HTTP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: ea, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{path: {value: /http}}]
      filters:
        - type: ExternalAuth
          externalAuth:
            protocol: HTTP
            backendRef: {name: api, namespace: other, port: 8000}
            http: {path: auth, allowedHeaders: [X-Tenant, authorization]}
            forwardBody: {maxSize: 1024}
      backendRefs: [{name: web, port: 80}]
    - matches: [{path: {value: /grpc}}]
      filters:
        - type: ExternalAuth
          externalAuth: {protocol: GRPC, backendRef: {name: api, namespace: other, port: 8000}, grpc: {}}
      backendRefs: [{name: web, port: 80}]
    - matches: [{path: {value: /gone}}]
      filters:
        - type: ExternalAuth
          externalAuth: {protocol: HTTP, backendRef: {name: nothing, port: 80}}
      backendRefs: [{name: web, port: 80}]
    - matches: [{path: {value: /per-backend}}]
      backendRefs:
        - name: web
          port: 80
          filters:
            - type: ExternalAuth
              externalAuth: {protocol: GRPC, backendRef: {name: api, namespace: other, port: 8000}, grpc: {allowedHeaders: [Authorization]}}
---
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {name: g, namespace: other}
spec:
  from: [{group: gateway.networking.k8s.io, kind: HTTPRoute, namespace: default}]
  to: [{group: "", kind: Service}]
"#
	);
	let p = plan(&yaml);
	assert!(cond(&p.parents[0].conds, "Accepted").status, "{:?}", p.parents[0].conds);
	assert_eq!(cond(&p.parents[0].conds, "ResolvedRefs").reason, "BackendNotFound", "the /gone auth server");
	let http = &p.rules_json()[0]["http"];
	let route = |n: &str| http["routes"].as_array().unwrap().iter().find(|r| r["name"] == n).unwrap().clone();
	let mw = |r: &serde_json::Value, i: usize| http["middlewares"][r["middlewares"][i].as_str().unwrap()].clone();
	let fa = mw(&route("default/ea/r0/m0/h0"), 0)["forward_auth"].clone();
	assert_eq!(
		fa,
		json!({"service": "default/ea/r0/f0/extauth", "path": "/auth", "client_request": true, "allow_status": ["200"],
			"request_headers": ["authorization", "x-tenant"], "response_headers": ["*"], "forward_body": {"max_size": 1024}})
	);
	assert_eq!(http["services"]["default/ea/r0/f0/extauth"]["servers"], json!([{"url": "http://10.1.0.1:9000"}]));
	let g = mw(&route("default/ea/r1/m0/h0"), 0)["forward_auth"].clone();
	assert_eq!(g, json!({"service": "default/ea/r1/f0/extauth", "protocol": "grpc"}), "no headers listed: all");
	assert_eq!(http["services"]["default/ea/r1/f0/extauth"]["protocol"], "h2c");
	// an auth server that cannot be asked: the rule answers 500 instead of letting requests through
	let gone = route("default/ea/r2/m0/h0");
	assert!(gone.get("service").is_none());
	assert_eq!(gone["middlewares"], json!([http::RESPOND_500]));
	// on a backendRef: that server's middlewares
	let server = &http["services"]["default/ea/r3"]["servers"][0];
	let per = &http["middlewares"][server["middlewares"][0].as_str().unwrap()]["forward_auth"];
	assert_eq!((per["protocol"].as_str(), per["request_headers"].clone()), (Some("grpc"), json!(["authorization"])));
	// an rproxy without these
	let w = world(&yaml);
	for features in [
		Features { ext_auth_http: false, ..Default::default() },
		Features { ext_auth_grpc: false, ..Default::default() },
		Features { ext_auth_body: false, ..Default::default() },
		Features { server_forward_auth: false, ..Default::default() },
	] {
		let p = render_gateway(&w, &w.gateways[0], &Options { features: features.clone(), ..Default::default() });
		let c = cond(&p.parents[0].conds, "Accepted");
		assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedValue"), "{features:?}");
		assert!(c.message.contains("forward_auth"), "{}", c.message);
	}
}

#[test]
fn unsupported_filters_are_not_accepted() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: m, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - filters: [{type: RequestMirror, requestMirror: {backendRef: {name: web, port: 80}}}]
      backendRefs: [{name: web, port: 80}]
"#
	);
	// an rproxy without mirrors
	let w = world(&yaml);
	let opts = Options { features: Features { mirror: false, ..Default::default() }, ..Default::default() };
	let p = render_gateway(&w, &w.gateways[0], &opts);
	let c = cond(&p.parents[0].conds, "Accepted");
	assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedValue"));
	assert!(c.message.contains("middlewares mirror"), "{}", c.message);
	assert!(p.rules_json()[0]["http"]["routes"].as_array().unwrap().is_empty());
	// a newer one
	let p = plan(&yaml);
	assert!(cond(&p.parents[0].conds, "Accepted").status);
}

#[test]
fn newer_rproxy_settings() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: v1
kind: Service
metadata: {name: grpc, namespace: default}
spec: {ports: [{name: grpc, port: 50051, appProtocol: kubernetes.io/h2c}]}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: grpc-1, namespace: default, labels: {kubernetes.io/service-name: grpc}}
addressType: IPv4
ports: [{name: grpc, port: 50051}]
endpoints: [{addresses: [10.0.2.1]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: nr, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{path: {value: /mirror}}]
      filters:
        - {type: RequestMirror, requestMirror: {backendRef: {name: web, port: 80}, percent: 20}}
        - type: CORS
          cors: {allowOrigins: ["https://www.foo.com"], allowMethods: [GET], allowCredentials: true, maxAge: 3600}
        - {type: URLRewrite, urlRewrite: {hostname: one.example.org}}
      timeouts: {request: 10s, backendRequest: 2s}
      retry: {codes: [500, 502], attempts: 3, backoff: 100ms}
      backendRefs:
        - name: web
          port: 80
          weight: 1
          filters: [{type: RequestHeaderModifier, requestHeaderModifier: {set: [{name: Backend, value: v1}]}}]
        - {name: nothing, port: 80, weight: 1}
    - matches: [{path: {value: /grpc}}]
      backendRefs: [{name: grpc, port: 50051}]
"#
	);
	let p = plan(&yaml);
	assert!(cond(&p.parents[0].conds, "Accepted").status, "{:?}", p.parents[0].conds);
	assert_eq!(cond(&p.parents[0].conds, "ResolvedRefs").reason, "BackendNotFound", "the missing Service");
	let http = &p.rules_json()[0]["http"];
	let route = http["routes"].as_array().unwrap().iter().find(|r| r["name"] == "default/nr/r0/m0/h0").unwrap().clone();
	assert_eq!(route["timeouts"], json!({"request": "10000ms", "backend_request": "2000ms"}));
	let mws: Vec<Value> =
		route["middlewares"].as_array().unwrap().iter().map(|n| http["middlewares"][n.as_str().unwrap()].clone()).collect();
	assert_eq!(mws[0], json!({"mirror": {"service": "default/nr/r0/f0/mirror", "percent": 20}}));
	assert_eq!(mws[1]["cors"]["allow_origins"], json!(["https://www.foo.com"]));
	assert_eq!(mws[1]["cors"]["allow_credentials"], true);
	assert_eq!(mws[1]["cors"]["max_age"], 3600);
	assert_eq!(mws[2], json!({"replace_host": {"host": "one.example.org"}}));
	assert_eq!(mws[3], json!({"retry": {"attempts": 4, "status": ["500", "502"], "initial_interval": "100ms"}}), "retries last");
	assert!(http["services"]["default/nr/r0/f0/mirror"]["servers"].as_array().is_some_and(|s| !s.is_empty()));
	// the web share goes to its pods with the backendRef's middleware, the missing Service's share is answered with 500
	let servers = http["services"]["default/nr/r0"]["servers"].as_array().unwrap().clone();
	assert_eq!(servers.len(), 3);
	assert_eq!(servers[0]["middlewares"], json!(["default/nr/r0/b0/f0.0"]));
	assert_eq!(http["middlewares"]["default/nr/r0/b0/f0.0"], json!({"headers": {"request": {"set": {"Backend": "v1"}}}}));
	assert_eq!(servers[2], json!({"status": 500, "weight": 2}));
	assert_eq!((servers[0]["weight"].clone(), servers[1]["weight"].clone()), (json!(1), json!(1)));
	assert!(http["services"]["default/nr/r0"].get("timeouts").is_none(), "route timeouts, not the service's");
	// appProtocol kubernetes.io/h2c: HTTP/2 without TLS to the backend
	assert_eq!(http["services"]["default/nr/r1"]["protocol"], "h2c");

	// an older rproxy: the backend request timeout as the service's response timeout, no 500 servers
	let w = world(&yaml);
	let old = Features { route_timeouts: false, server_status: false, ..Default::default() };
	let p = render_gateway(&w, &w.gateways[0], &Options { features: old, ..Default::default() });
	let http = &p.rules_json()[0]["http"];
	assert_eq!(http["services"]["default/nr/r0"]["timeouts"], json!({"response": "2000ms"}));
	assert_eq!(http["services"]["default/nr/r0"]["servers"].as_array().unwrap().len(), 2);
}

#[test]
fn durations() {
	assert_eq!(duration_ms("1h30m"), Some(5_400_000));
	assert_eq!(duration_ms("500ms"), Some(500));
	assert_eq!(duration_ms("10s"), Some(10_000));
	assert_eq!(duration_ms(""), None);
	assert_eq!(duration_ms("5x"), None);
}

const L4_BASE: &str = r#"
---
apiVersion: v1
kind: Service
metadata: {name: db, namespace: default}
spec: {clusterIP: 10.96.0.20, ports: [{port: 5432}]}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: db-1, namespace: default, labels: {kubernetes.io/service-name: db}}
addressType: IPv4
ports: [{port: 5432}]
endpoints: [{addresses: [10.0.2.1]}, {addresses: [10.0.2.2]}]
---
apiVersion: v1
kind: Service
metadata: {name: tls, namespace: default}
spec: {clusterIP: 10.96.0.30, ports: [{port: 443}]}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: tls-1, namespace: default, labels: {kubernetes.io/service-name: tls}}
addressType: IPv4
ports: [{port: 8443}]
endpoints: [{addresses: [10.0.3.1]}]
"#;

#[test]
fn tcp_udp_and_tls_routes() {
	let yaml = format!(
		"{BASE}{L4_BASE}{}{}",
		gw(r#"  - {name: pg, port: 5432, protocol: TCP}
  - {name: dns, port: 53, protocol: UDP}
  - {name: dnstcp, port: 53, protocol: TCP}
  - {name: sni, port: 8443, protocol: TLS, hostname: "*.example.com", tls: {mode: Passthrough}}
  - {name: empty, port: 9000, protocol: TCP}"#),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: pg, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: UDPRoute
metadata: {name: dns, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: dns}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TLSRoute
metadata: {name: t, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: sni}]
  hostnames: [a.example.com, "*.b.example.com", other.net]
  rules: [{backendRefs: [{name: tls, port: 443}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: wrong, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: sni}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
"#
	);
	let p = plan(&yaml);
	let rules = p.rules_json();
	let rule = |proto: &str, port: u16| rules.iter().find(|r| r["protocol"] == proto && r["listen_port"] == port).cloned();
	assert_eq!(rule("tcp", 5432).unwrap()["targets"], json!([{"addr": "10.0.2.1", "port": 5432}, {"addr": "10.0.2.2", "port": 5432}]));
	assert_eq!(rule("udp", 53).unwrap()["targets"].as_array().unwrap().len(), 2);
	assert!(rule("tcp", 53).is_none(), "a TCP listener without routes has no rule");
	let sni = rule("tcp", 8443).unwrap();
	assert_eq!(sni["tls"]["mode"], "sni");
	assert_eq!(sni["tls"]["unmatched"], "reject");
	assert_eq!(
		sni["tls"]["routes"],
		json!([{"server_names": ["a.example.com", "**.b.example.com"], "targets": [{"addr": "10.0.3.1", "port": 8443}]}]),
		"the pods (tls_route_targets)"
	);
	assert_eq!(sni["targets"], json!([{"addr": "10.0.3.1", "port": 8443}]));
	// an older rproxy: one destination per name, the Service's ClusterIP
	let w = world(&yaml);
	let old = render_gateway(
		&w,
		&w.gateways[0],
		&Options { features: Features { tls_route_targets: false, ..Default::default() }, ..Default::default() },
	);
	let old_rules = old.rules_json();
	let old_sni = old_rules.iter().find(|r| r["protocol"] == "tcp" && r["listen_port"] == 8443).unwrap();
	assert_eq!(
		old_sni["tls"]["routes"],
		json!([{"server_names": ["a.example.com", "**.b.example.com"], "remote_addr": "10.96.0.30", "remote_port": 443}])
	);
	let wrong = p.parents.iter().find(|x| x.name == "wrong").unwrap();
	assert_eq!(cond(&wrong.conds, "Accepted").reason, "NotAllowedByListeners");
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	assert_eq!(l("pg").rule_key.as_deref(), Some("tcp/0.0.0.0:5432"));
	assert_eq!(l("dns").rule_key.as_deref(), Some("udp/0.0.0.0:53"));
	assert!(!cond(&l("dnstcp").conds, "Conflicted").status, "TCP and UDP share a port");
	assert_eq!(l("empty").rule_key, None);
	assert_eq!(l("sni").supported_kinds[0].kind, "TLSRoute");
	assert_eq!(p.ports().len(), 5, "listeners without a rule still get a Service port");
}

#[test]
fn tls_passthrough_next_to_https() {
	let (crt, key) = crate::pem::tests::pair("example.com");
	let yaml = format!(
		"{BASE}{L4_BASE}\n---\napiVersion: v1\nkind: Secret\nmetadata: {{name: cert, namespace: default}}\nstringData:\n  tls.crt: |\n{}\n  tls.key: |\n{}\n{}{}",
		indent(&crt),
		indent(&key),
		gw(r#"  - {name: https, port: 443, protocol: HTTPS, hostname: www.example.com, tls: {certificateRefs: [{name: cert}]}}
  - {name: pass, port: 443, protocol: TLS, hostname: registry.example.com, tls: {mode: Passthrough}}"#),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: TLSRoute
metadata: {name: reg, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: pass}]
  rules: [{backendRefs: [{name: tls, port: 443}]}]
"#
	);
	let p = plan(&yaml);
	let rules = p.rules_json();
	assert_eq!(rules.len(), 1);
	let tls = &rules[0]["tls"];
	assert_eq!(tls["mode"], "terminate");
	assert_eq!(
		tls["routes"],
		json!([{"server_names": ["registry.example.com"], "targets": [{"addr": "10.0.3.1", "port": 8443}], "passthrough": true}])
	);
	assert!(rules[0]["http"].is_object());
	assert!(p.listeners.iter().all(|l| !cond(&l.conds, "Conflicted").status));
}

/// A TLSRoute rproxy terminates, with a BackendTLSPolicy on its backend: TLS again to the backend with the
/// policy's name and CA (`tls.routes[].upstream`; the Gateway API's BackendTLSPolicyTLSRouteTerminate).
#[test]
fn tls_route_terminated_with_a_backend_tls_policy() {
	let (crt, key) = crate::pem::tests::pair("tls.example.com");
	let (ca, _) = crate::pem::tests::pair("ca");
	let yaml = |validation: &str| {
		let objects = format!(
			r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: TLSRoute
metadata: {{name: term, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules: [{{backendRefs: [{{name: tls, port: 443}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: btls, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: tls}}]
  validation: {validation}
"#
		);
		format!(
			"{BASE}{L4_BASE}\n---\napiVersion: v1\nkind: Secret\nmetadata: {{name: cert, namespace: default}}\nstringData:\n  tls.crt: |\n{}\n  tls.key: |\n{}\n---\napiVersion: v1\nkind: ConfigMap\nmetadata: {{name: ca, namespace: default}}\ndata:\n  ca.crt: |\n{}\n{}{}",
			indent(&crt),
			indent(&key),
			indent(&ca),
			gw(
				r#"  - {name: tls, port: 8443, protocol: TLS, hostname: tls.example.com, tls: {mode: Terminate, certificateRefs: [{name: cert}]}}"#
			),
			objects
		)
	};
	let p = plan(&yaml("{caCertificateRefs: [{group: \"\", kind: ConfigMap, name: ca}], hostname: abc.example.com}"));
	let rules = p.rules_json();
	let route = &rules[0]["tls"]["routes"][0];
	assert_eq!(rules[0]["tls"]["mode"], "terminate");
	assert_eq!(route["upstream"]["tls"], true, "{route}");
	assert_eq!(route["upstream"]["server_name"], "abc.example.com");
	assert!(route["upstream"]["ca_file"].as_str().is_some(), "{route}");
	assert!(route["upstream"].get("subject_alt_names").is_none());
	assert_eq!(route["targets"][0]["addr"], "10.0.3.1");
	// the policy gets status for this Gateway
	assert_eq!(p.backend_tls.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["btls"]);
	assert!(cond(&p.backend_tls[0].conds, "Accepted").status);

	// an rproxy without tls.routes[].upstream: the route is not served in plain text
	let w = world(&yaml("{caCertificateRefs: [{group: \"\", kind: ConfigMap, name: ca}], hostname: abc.example.com}"));
	let old = render_gateway(
		&w,
		&w.gateways[0],
		&Options { features: Features { tls_route_upstream: false, ..Default::default() }, ..Default::default() },
	);
	let route = &old.rules_json()[0]["tls"]["routes"][0];
	assert!(route.get("upstream").is_none());
	assert_eq!((route["remote_addr"].as_str(), route["remote_port"].as_u64()), (Some("127.0.0.1"), Some(1)), "{route}");

	// the key exchange towards the backend (#139): on tls.routes[].upstream too
	let p = plan(&yaml(
		"{caCertificateRefs: [{group: \"\", kind: ConfigMap, name: ca}], hostname: abc.example.com}\n  options: {rproxy.max3584.net/key-exchange: classic}",
	));
	let route = &p.rules_json()[0]["tls"]["routes"][0];
	assert_eq!(route["upstream"]["key_exchange"], "classic", "{route}");

	// subjectAltNames are not checked for L4 backends: refused rather than half verified
	let p = plan(&yaml(
		"{caCertificateRefs: [{group: \"\", kind: ConfigMap, name: ca}], hostname: abc.example.com, subjectAltNames: [{type: Hostname, hostname: abc.example.com}]}",
	));
	let route = &p.rules_json()[0]["tls"]["routes"][0];
	assert_eq!((route["remote_addr"].as_str(), route["remote_port"].as_u64()), (Some("127.0.0.1"), Some(1)), "{route}");
}

#[test]
fn policies_and_raw_rules() {
	let yaml = format!(
		"{BASE}{L4_BASE}{}{}",
		gw(r#"  - {name: http, port: 80, protocol: HTTP}
  - {name: pg, port: 5432, protocol: TCP}"#),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: pg, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: web, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: http}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyPolicy
metadata: {name: old, namespace: default, creationTimestamp: "2026-01-01T00:00:00Z"}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gw, sectionName: pg}]
  limits: {max_connections: 100}
  allowFrom: [10.0.0.0/8]
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyPolicy
metadata: {name: new, namespace: default, creationTimestamp: "2026-02-01T00:00:00Z"}
spec:
  targetRefs:
    - {group: gateway.networking.k8s.io, kind: Gateway, name: gw}
    - {group: "", kind: Service, name: web}
  limits: {max_connections: 5}
  crowdsec: true
  outlierDetection: {consecutive_5xx: 5}
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyPolicy
metadata: {name: missing, namespace: default}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gw, sectionName: nope}]
  crowdsec: true
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyRule
metadata: {name: smtp, namespace: default, generation: 2}
spec:
  parentRef: {name: gw}
  rule: {protocol: tcp, listen_addr: 0.0.0.0, listen_port: 25, remote_addr: mail.internal, remote_port: 25, starttls: smtp}
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyRule
metadata: {name: clash, namespace: default}
spec:
  parentRef: {name: gw}
  rule: {protocol: tcp, listen_addr: 0.0.0.0, listen_port: 80, remote_addr: x, remote_port: 1}
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyRule
metadata: {name: foreign, namespace: other}
spec:
  parentRef: {name: gw, namespace: default}
  rule: {protocol: udp, listen_addr: 0.0.0.0, listen_port: 9999, remote_addr: x, remote_port: 1}
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyMiddleware
metadata: {name: limit, namespace: default}
spec: {rate_limit: {average: 10}}
"#
	);
	let p = plan(&yaml);
	let rules = p.rules_json();
	let rule = |port: u16| rules.iter().find(|r| r["listen_port"] == port).unwrap().clone();
	let pg = rule(5432);
	assert_eq!(pg["limits"], json!({"max_connections": 100}), "the oldest policy wins");
	assert_eq!(pg["allow_from"], json!(["10.0.0.0/8"]));
	assert_eq!(pg["crowdsec"], true);
	assert_eq!(pg["outlier_detection"], json!({"consecutive_5xx": 5}));
	let web = rule(80);
	assert_eq!(web["limits"], json!({"max_connections": 5}));
	assert!(web.get("outlier_detection").is_none());
	assert_eq!(web["http"]["services"]["default/web/r0"]["outlier_detection"], json!({"consecutive_5xx": 5}));
	let smtp = rule(25);
	assert_eq!(smtp["starttls"], "smtp");
	assert_eq!(smtp["labels"]["gateway.networking.k8s.io/gateway-name"], "gw");
	let raw = |n: &str| p.raw_status.iter().find(|s| s.name == n).unwrap();
	assert_eq!(raw("smtp").rule_key.as_deref(), Some("tcp/0.0.0.0:25"));
	assert_eq!(cond(&raw("clash").conds, "Accepted").reason, "Conflicted");
	assert_eq!(cond(&raw("foreign").conds, "Accepted").reason, "RefNotPermitted");
	let pol = |n: &str| p.policies.iter().find(|s| s.name == n).unwrap();
	assert!(pol("old").conds[0].status);
	assert_eq!(pol("missing").conds[0].reason, "TargetNotFound");
	assert!(p.ports().contains(&(rp::Protocol::Tcp, 25)));
}

#[test]
fn extension_ref_middlewares() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyMiddleware
metadata: {name: limit, namespace: default}
spec: {rate_limit: {average: 10}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: web, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: limit}}]
      backendRefs: [{name: web, port: 80}]
    - matches: [{path: {value: /x}}]
      filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: nope}}]
      backendRefs: [{name: web, port: 80}]
"#
	);
	let p = plan(&yaml);
	let http = &p.rules_json()[0]["http"];
	let r0 = http["routes"].as_array().unwrap().iter().find(|r| r["name"] == "default/web/r0/m0/h0").unwrap().clone();
	assert_eq!(http["middlewares"][r0["middlewares"][0].as_str().unwrap()], json!({"rate_limit": {"average": 10}}));
	let r1 = http["routes"].as_array().unwrap().iter().find(|r| r["name"] == "default/web/r1/m0/h0").unwrap().clone();
	assert_eq!(r1["middlewares"], json!([http::RESPOND_500]));
	assert_eq!(cond(&p.parents[0].conds, "ResolvedRefs").reason, "BackendNotFound");
}

fn migrate_opts() -> Options {
	let mut eps = migrate::Settings::default_entry_points();
	eps.insert("pg".into(), (rp::Protocol::Tcp, 5432));
	eps.insert("dns".into(), (rp::Protocol::Udp, 53));
	Options {
		migration: Some(migrate::Settings {
			gateway: ("default".into(), "gw".into()),
			entry_points: eps,
			ingress_class: "rproxy".into(),
			allow_cross_namespace: false,
		}),
		..Default::default()
	}
}

#[test]
fn traefik_and_ingress_migration() {
	let (crt, key) = crate::pem::tests::pair("app.example.com");
	let yaml = format!(
		"{BASE}{L4_BASE}\n---\napiVersion: v1\nkind: Secret\nmetadata: {{name: cert, namespace: default}}\nstringData:\n  tls.crt: |\n{}\n  tls.key: |\n{}\n---\napiVersion: v1\nkind: Secret\nmetadata: {{name: users, namespace: default}}\nstringData: {{users: \"admin:$apr1$x$y\"}}\n{}{}",
		indent(&crt),
		indent(&key),
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: native, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [native.example.com]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: traefik.io/v1alpha1
kind: Middleware
metadata: {name: secure, namespace: default}
spec:
  chain:
    middlewares: [{name: hsts}, {name: auth}]
---
apiVersion: traefik.io/v1alpha1
kind: Middleware
metadata: {name: hsts, namespace: default}
spec: {headers: {stsSeconds: 300}}
---
apiVersion: traefik.io/v1alpha1
kind: Middleware
metadata: {name: auth, namespace: default}
spec: {basicAuth: {secret: users}}
---
apiVersion: traefik.io/v1alpha1
kind: Middleware
metadata: {name: to-https, namespace: default}
spec: {redirectScheme: {scheme: https, permanent: true}}
---
apiVersion: traefik.io/v1alpha1
kind: TLSOption
metadata: {name: modern, namespace: default}
spec: {minVersion: VersionTLS13, sniStrict: true}
---
apiVersion: traefik.io/v1alpha1
kind: IngressRoute
metadata: {name: app, namespace: default}
spec:
  entryPoints: [websecure]
  routes:
    - match: Host(`app.example.com`) && PathPrefix(`/api`)
      kind: Rule
      middlewares: [{name: secure}]
      services: [{name: web, port: 80}]
    - match: HostRegexp(`{sub:[a-z]+}.example.com`) || Headers(`X-A`, `1`)
      services: [{name: web, port: http}]
    - match: Weird(`x`)
      services: [{name: web, port: 80}]
  tls:
    secretName: cert
    options: {name: modern}
---
apiVersion: traefik.io/v1alpha1
kind: IngressRoute
metadata: {name: redirect, namespace: default}
spec:
  entryPoints: [web]
  routes:
    - match: Host(`app.example.com`)
      middlewares: [{name: to-https}]
---
apiVersion: traefik.io/v1alpha1
kind: IngressRouteTCP
metadata: {name: pg, namespace: default}
spec:
  entryPoints: [pg]
  routes: [{match: HostSNI(`*`), services: [{name: db, port: 5432, proxyProtocol: {version: 2}}]}]
---
apiVersion: traefik.io/v1alpha1
kind: IngressRouteTCP
metadata: {name: reg, namespace: default}
spec:
  entryPoints: [websecure]
  routes: [{match: HostSNI(`registry.example.com`), services: [{name: tls, port: 443}]}]
  tls: {passthrough: true}
---
apiVersion: traefik.io/v1alpha1
kind: IngressRouteUDP
metadata: {name: dns, namespace: default}
spec:
  entryPoints: [dns]
  routes: [{services: [{name: db, port: 5432}]}]
---
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata: {name: legacy, namespace: default}
spec:
  ingressClassName: rproxy
  rules:
    - host: legacy.example.com
      http:
        paths:
          - {path: /, pathType: Prefix, backend: {service: {name: web, port: {number: 80}}}}
          - {path: /exact, pathType: Exact, backend: {service: {name: web, port: {name: http}}}}
---
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata: {name: other-class, namespace: default}
spec:
  ingressClassName: nginx
  rules: [{host: x.example.com, http: {paths: [{path: /, pathType: Prefix, backend: {service: {name: web, port: {number: 80}}}}]}}]
"#
	);
	let w = world(&yaml);
	let p = render_gateway(&w, &w.gateways[0], &migrate_opts());
	let rules = p.rules_json();
	let rule = |proto: &str, port: u16| {
		rules
			.iter()
			.find(|r| r["protocol"] == proto && r["listen_port"] == port)
			.cloned()
			.unwrap_or_else(|| panic!("no {proto}/{port}: {rules:#?}"))
	};
	// port 80: the Gateway's HTTPRoute, the redirect IngressRoute and the Ingress together
	let web = rule("tcp", 80);
	let names: Vec<&str> = web["http"]["routes"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
	assert!(names.contains(&"default/native/r0/m0/h0"), "{names:?}");
	assert!(names.contains(&"traefik/default/redirect/r0"), "{names:?}");
	assert!(names.contains(&"ingress/default/legacy/r0/p0"), "{names:?}");
	assert!(!names.iter().any(|n| n.contains("other-class")));
	assert_eq!(web["http"]["middlewares"]["traefik/default/to-https"], json!({"redirect_scheme": {"scheme": "https", "permanent": true}}));
	let exact = web["http"]["routes"].as_array().unwrap().iter().find(|r| r["name"] == "ingress/default/legacy/r0/p1").unwrap().clone();
	assert_eq!(exact["match"], "Host(`legacy.example.com`) && Path(`/exact`)");
	// port 443: TLS IngressRoute with a chain, TLSOption, the passthrough IngressRouteTCP
	let secure = rule("tcp", 443);
	assert_eq!(secure["tls"]["mode"], "terminate");
	assert_eq!(secure["tls"]["options"], json!({"min_version": "1.3"}));
	assert_eq!(
		secure["tls"]["routes"],
		json!([{"server_names": ["registry.example.com"], "remote_addr": "10.96.0.30", "remote_port": 443, "passthrough": true}])
	);
	let api = secure["http"]["routes"].as_array().unwrap().iter().find(|r| r["name"] == "traefik/default/app/r0").unwrap().clone();
	assert_eq!(api["middlewares"], json!(["traefik/default/hsts", "traefik/default/auth"]));
	let auth = &secure["http"]["middlewares"]["traefik/default/auth"]["basic_auth"];
	let file = auth["users_file"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
	assert_eq!(p.files[&file], b"admin:$apr1$x$y");
	// v2 placeholders become a HostRegexp (rproxy-traefik)
	let second = secure["http"]["routes"].as_array().unwrap().iter().find(|r| r["name"] == "traefik/default/app/r1").unwrap().clone();
	assert_eq!(second["match"], "HostRegexp(`^(?:(?:[a-z]+)\\.example\\.com)$`) || Header(`X-A`, `1`)");
	assert!(p.notes.iter().any(|n| n.contains("Weird")), "{:?}", p.notes);
	assert!(p.notes.iter().any(|n| n.contains("sniStrict")), "{:?}", p.notes);
	// L4
	let pg = rule("tcp", 5432);
	assert_eq!(pg["targets"].as_array().unwrap().len(), 2);
	assert_eq!(pg["source_ip"], "proxy_v2");
	assert_eq!(rule("udp", 53)["targets"].as_array().unwrap().len(), 2);
}

#[test]
fn traefik_rules() {
	// the translation is rproxy-traefik's (tested there); what migration relies on
	let tr = |rule: &str| rproxy_traefik::translate_http_rule(rule, "", &mut rproxy_traefik::Notes::default());
	assert_eq!(tr("Host(`a`) && Headers(`X`, `1`)").unwrap(), "Host(`a`) && Header(`X`, `1`)");
	assert_eq!(tr("Query(`a=b`) || HostHeader(\"x\")").unwrap(), "Query(`a`, `b`) || Host(`x`)");
	assert_eq!(tr("Host(`{x:.+}`)").unwrap(), "HostRegexp(`^(?:(?:.+))$`)");
	assert!(tr("Foo(`x`)").is_none());
	assert_eq!(tr("!ClientIP(`10.0.0.0/8`)").unwrap(), "!ClientIP(`10.0.0.0/8`)");
	assert_eq!(
		migrate::Settings::parse_entry_points(&["web=8080".into(), "dns=53/udp".into()]).unwrap(),
		[("dns".to_string(), (rp::Protocol::Udp, 53)), ("web".to_string(), (rp::Protocol::Tcp, 8080))].into()
	);
}

#[test]
fn a_route_on_two_listeners_of_one_port_and_the_oldest_tcp_route() {
	let yaml = format!(
		"{BASE}{L4_BASE}{}{}",
		gw(r#"  - {name: a, port: 80, protocol: HTTP, hostname: a.example.com}
  - {name: b, port: 80, protocol: HTTP, hostname: b.example.com}
  - {name: pg, port: 5432, protocol: TCP}"#),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: both, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: newer, namespace: default, creationTimestamp: "2026-02-01T00:00:00Z"}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: tls, port: 443}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: older, namespace: default, creationTimestamp: "2026-01-01T00:00:00Z"}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
"#
	);
	let p = plan(&yaml);
	let rules = p.rules_json();
	let web = rules.iter().find(|r| r["listen_port"] == 80).unwrap();
	let names: Vec<&str> = web["http"]["routes"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
	assert_eq!(names.len(), 2);
	assert_ne!(names[0], names[1]);
	let pg = rules.iter().find(|r| r["listen_port"] == 5432).unwrap();
	assert_eq!(pg["targets"][0]["addr"], "10.0.2.1", "the oldest route");
	assert!(p.parents.iter().all(|x| cond(&x.conds, "Accepted").status));
	assert_eq!(p.listeners.iter().find(|l| l.name == "pg").unwrap().attached, 2);
}

#[test]
fn ingress_status_and_handled_ingresses() {
	let w = world(
		r#"
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata: {name: mine, namespace: default}
spec: {ingressClassName: rproxy}
---
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata: {name: theirs, namespace: default}
spec: {ingressClassName: nginx}
"#,
	);
	let m = migrate_opts().migration.unwrap();
	let names: Vec<_> = migrate::handled_ingresses(&w, &m).iter().map(|i| i.metadata.name.clone().unwrap()).collect();
	assert_eq!(names, ["mine"]);
	let v = migrate::ingress_status(&[("IPAddress".into(), "10.0.0.1".into()), ("Hostname".into(), "lb.example.com".into())]);
	assert_eq!(v, json!({"loadBalancer": {"ingress": [{"ip": "10.0.0.1"}, {"hostname": "lb.example.com"}]}}));
}

#[test]
fn gateway_addresses_and_parameters() {
	let yaml_with =
		|extra: &str| format!("{BASE}{}", gw("  - {name: http, port: 80, protocol: HTTP}").replace("spec:\n", &format!("spec:\n{extra}")));
	let allowed = Options { address_cidrs: vec!["192.0.2.0/24".parse().unwrap(), "2001:db8::/32".parse().unwrap()], ..Default::default() };
	let with_opts = |extra: &str, opts: &Options| {
		let w = world(&yaml_with(extra));
		render_gateway(&w, &w.gateways[0], opts)
	};
	let with = |extra: &str| with_opts(extra, &allowed);
	let p = with("  addresses: [{type: IPAddress, value: 192.0.2.10}, {value: \"2001:db8::1\"}, {type: IPAddress}]\n");
	assert!(p.accepted());
	assert_eq!(p.addresses, ["192.0.2.10", "2001:db8::1"]);
	assert_eq!(p.address_error, None);
	// static addresses are off by default; outside the ranges; another Service's address
	let p = with_opts("  addresses: [{value: 192.0.2.10}]\n", &Options::default());
	assert!(p.address_error.as_deref().is_some_and(|e| e.contains("static addresses are off")));
	let p = with("  addresses: [{value: 10.96.0.10}]\n");
	assert!(p.address_error.as_deref().is_some_and(|e| e.contains("outside")));
	let taken = yaml_with("  addresses: [{value: 192.0.2.53}]\n")
		+ "\n---\napiVersion: v1\nkind: Service\nmetadata: {name: dns, namespace: kube-system}\nspec: {clusterIP: 192.0.2.53, ports: [{port: 53}]}\n";
	let w = world(&taken);
	let p = render_gateway(&w, &w.gateways[0], &allowed);
	assert!(p.address_error.as_deref().is_some_and(|e| e.contains("kube-system/dns")), "{:?}", p.address_error);
	// the Gateway's own Service has the address: a long-named Gateway's Service carries the hashed label
	let long = "g".repeat(80);
	let own = |label: &str| {
		yaml_with("  addresses: [{value: 192.0.2.54}]\n").replace("name: gw,", &format!("name: {long},"))
			+ &format!(
				"\n---\napiVersion: v1\nkind: Service\nmetadata: {{name: rproxy-x, namespace: default, labels: {{gateway.networking.k8s.io/gateway-name: {label}}}}}\nspec: {{clusterIP: 10.96.0.9, externalIPs: [192.0.2.54], ports: [{{port: 80}}]}}\n"
			)
	};
	let w = world(&own(&crate::render::gateway_name_label(&long)));
	assert_eq!(w.gateways[0].metadata.name.as_deref(), Some(long.as_str()));
	assert_eq!(render_gateway(&w, &w.gateways[0], &allowed).address_error, None, "its own Service");
	let w = world(&own("other"));
	assert!(render_gateway(&w, &w.gateways[0], &allowed).address_error.is_some_and(|e| e.contains("default/rproxy-x")));
	// routability (GEP-5093): a Cluster value is the API server's ClusterIP to give, not an external IP
	// (neither --address-cidr nor another Service's address applies); every entry kept in order
	let p = with_opts(
		"  addresses: [{value: 10.96.7.7, routability: Cluster}, {routability: Cluster}, {}, {routability: testing.x-k8s.io/sentinel}, {routability: example.com/Wan}]\n",
		&Options::default(),
	);
	assert!(p.accepted());
	assert!(p.addresses.is_empty() && p.address_error.is_none(), "{:?} {:?}", p.addresses, p.address_error);
	let r: Vec<(&str, &str)> = p.address_requests.iter().map(|r| (r.value.as_str(), r.routability.as_str())).collect();
	assert_eq!(r, [("10.96.7.7", "Cluster"), ("", "Cluster"), ("", ""), ("", "testing.x-k8s.io/sentinel"), ("", "example.com/Wan")]);
	assert!(
		p.address_requests[0].refused.as_deref().is_some_and(|e| e.contains("policy.clusterIPs")),
		"a given ClusterIP is off by default"
	);
	assert!(p.address_requests[1].refused.is_none(), "any ClusterIP is allowed");
	// the class allows a given ClusterIP (policy.clusterIPs, as the CRD names it)
	let w = world(&format!(
		"{}{}",
		yaml_with("  addresses: [{value: 10.96.7.7, routability: Cluster}]\n"),
		class_with("{policy: {clusterIPs: true}}")
	));
	let p = render_gateway(&w, &w.gateways[0], &allowed);
	assert!(p.address_requests[0].refused.is_none(), "{:?}", p.address_requests);
	let p = with("  addresses: [{value: 192.0.2.10}, {value: 10.96.7.7, routability: Cluster}]\n");
	assert_eq!(p.addresses, ["192.0.2.10"]);
	assert_eq!(p.address_requests.len(), 2);
	let p = with("  addresses: [{type: test/fake-invalid-type, value: x}, {value: 192.0.2.10}]\n");
	assert_eq!(cond(&p.conds, "Accepted").reason, "UnsupportedAddress");
	assert!(!p.accepted());
	let p = with("  addresses: [{type: Hostname, value: gw.example.com}]\n");
	assert_eq!(cond(&p.conds, "Accepted").reason, "UnsupportedAddress");
	let p = with("  addresses: [{value: 0.0.0.0}, {value: 192.0.2.10}]\n");
	assert!(p.accepted(), "accepted, but not programmed");
	assert!(p.address_error.as_deref().is_some_and(|e| e.contains("0.0.0.0")));
	// parameters: another kind (Gateway API's conformance uses this one), missing, invalid, working
	let p = with("  infrastructure: {parametersRef: {group: invalid.io, kind: InvalidParameters, name: invalid}}\n");
	assert_eq!((cond(&p.conds, "Accepted").status, cond(&p.conds, "Accepted").reason.as_str()), (false, "InvalidParameters"));
	assert!(p.parameters_error.is_some() && p.parameters.is_none());
	let reference = "  infrastructure: {parametersRef: {group: rproxy.max3584.net, kind: RproxyGatewayParameters, name: web}}\n";
	let p = with(reference);
	assert_eq!(cond(&p.conds, "Accepted").reason, "InvalidParameters");
	assert!(cond(&p.conds, "Accepted").message.contains("default/web: not found"));
	let params = |spec: &str| {
		format!(
			"\n---\napiVersion: rproxy.max3584.net/v1alpha1\nkind: RproxyGatewayParameters\nmetadata: {{name: web, namespace: default}}\nspec: {spec}\n"
		)
	};
	let w = world(&(yaml_with(reference) + &params("{replicas: 3, pod: {tolerations: [{operator: Exists}]}}")));
	let p = render_gateway(&w, &w.gateways[0], &allowed);
	assert!(!p.accepted());
	assert!(cond(&p.conds, "Accepted").message.contains("spec.pod.tolerations: not allowed by the GatewayClass"));
	let w = world(&(yaml_with(reference) + &params("{replicas: 3, pod: {labels: {team: a}}}")));
	let p = render_gateway(&w, &w.gateways[0], &allowed);
	assert!(p.accepted(), "{:?}", p.conds);
	assert_eq!(p.parameters.as_ref().and_then(|s| s.replicas), Some(3));
	assert!(!p.rules.is_empty());
	let p = with("  infrastructure: {labels: {a: b}, annotations: {c: d}}\n");
	assert!(p.accepted());
}

#[test]
fn frontend_client_certificate_validation() {
	let (crt, key) = crate::pem::tests::pair("example.com");
	let (ca, _) = crate::pem::tests::pair("clients");
	let yaml = format!(
		r#"{BASE}
---
apiVersion: v1
kind: Secret
metadata: {{name: cert, namespace: default}}
stringData:
  tls.crt: |
{}
  tls.key: |
{}
---
apiVersion: v1
kind: ConfigMap
metadata: {{name: ca, namespace: default}}
data:
  ca.crt: |
{}
---
apiVersion: v1
kind: ConfigMap
metadata: {{name: ca, namespace: other}}
data:
  ca.crt: |
{}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  tls:
    frontend:
      default:
        validation: {{caCertificateRefs: [{{kind: ConfigMap, group: "", name: ca}}]}}
      perPort:
        - {{port: 8443, tls: {{validation: {{caCertificateRefs: [{{kind: ConfigMap, name: missing}}]}}}}}}
        - {{port: 9443, tls: {{validation: {{caCertificateRefs: [{{kind: Service, group: "", name: web}}]}}}}}}
        - {{port: 10443, tls: {{validation: {{caCertificateRefs: [{{kind: ConfigMap, name: ca, namespace: other}}]}}}}}}
        - {{port: 11443, tls: {{validation: {{caCertificateRefs: [{{kind: ConfigMap, name: ca}}], mode: AllowInsecureFallback}}}}}}
  listeners:
    - {{name: a, port: 443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: b, port: 8443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: c, port: 9443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: d, port: 10443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: e, port: 11443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: f, port: 80, protocol: HTTP}}
"#,
		indent(&crt),
		indent(&key),
		indent(&ca),
		indent(&ca)
	);
	let p = plan(&yaml);
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap();
	let rules = p.rules_json();
	let rule = |port: u16| rules.iter().find(|r| r["listen_port"] == port);
	let auth = &rule(443).unwrap()["tls"]["client_auth"];
	assert_eq!(auth["mode"], "required");
	let file = auth["ca_file"].as_str().unwrap().rsplit('/').next().unwrap();
	assert_eq!(String::from_utf8_lossy(&p.files[file]).trim(), ca.trim());
	for (n, reason) in [("b", "InvalidCACertificateRef"), ("c", "InvalidCACertificateKind"), ("d", "RefNotPermitted")] {
		assert_eq!(cond(&l(n).conds, "ResolvedRefs").reason, reason, "{n}");
		let a = cond(&l(n).conds, "Accepted");
		assert_eq!((a.status, a.reason.as_str()), (false, "NoValidCACertificate"), "{n}");
	}
	assert!(rule(8443).is_none() && rule(9443).is_none() && rule(10443).is_none());
	// insecure fallback: asked for and checked, accepted either way (optional_no_verify), a condition on the Gateway
	assert_eq!(rule(11443).unwrap()["tls"]["client_auth"]["mode"], "optional_no_verify");
	assert!(rule(11443).unwrap()["tls"]["client_auth"]["ca_file"].is_string());
	assert!(cond(&p.conds, "InsecureFrontendValidationMode").status);
	// an rproxy without that mode: no client certificate asked for
	let w = world(&yaml);
	let old = render_gateway(
		&w,
		&w.gateways[0],
		&Options { features: Features { client_auth_no_verify: false, ..Default::default() }, ..Default::default() },
	);
	let old_rules = old.rules_json();
	let old_rule = old_rules.iter().find(|r| r["listen_port"] == 11443).unwrap();
	assert!(old_rule["tls"].get("client_auth").is_none());
	assert_eq!(rule(443).unwrap()["tls"]["client_auth"]["mode"], "required");
	assert!(cond(&l("f").conds, "Accepted").status, "HTTP listeners are not affected");
	assert!(cond(&l("a").conds, "ResolvedRefs").status);
}

#[test]
fn listener_sets() {
	let yaml = format!(
		r#"{BASE}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  allowedListeners: {{namespaces: {{from: Same}}}}
  listeners:
    - {{name: main, port: 80, protocol: HTTP, hostname: gw.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: ListenerSet
metadata: {{name: ls1, namespace: default, creationTimestamp: "2026-01-01T00:00:00Z"}}
spec:
  parentRef: {{name: gw}}
  listeners:
    - {{name: main, port: 80, protocol: HTTP, hostname: one.example.com}}
    - {{name: clash, port: 80, protocol: HTTP, hostname: gw.example.com}}
    - {{name: tcp, port: 80, protocol: TCP}}
    - {{name: after-tcp, port: 80, protocol: HTTP, hostname: two.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: ListenerSet
metadata: {{name: ls2, namespace: default, creationTimestamp: "2026-01-02T00:00:00Z"}}
spec:
  parentRef: {{name: gw}}
  listeners:
    - {{name: only, port: 80, protocol: HTTP, hostname: one.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: ListenerSet
metadata: {{name: far, namespace: other}}
spec:
  parentRef: {{name: gw, namespace: default}}
  listeners: [{{name: x, port: 8080, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: to-set, namespace: default}}
spec:
  parentRefs:
    - {{kind: ListenerSet, group: gateway.networking.k8s.io, name: ls1, sectionName: main}}
    - {{kind: ListenerSet, group: gateway.networking.k8s.io, name: ls1, sectionName: missing}}
  rules: [{{backendRefs: [{{name: web, port: 80}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: to-gateway, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules: [{{backendRefs: [{{name: web, port: 80}}]}}]
"#
	);
	let p = plan(&yaml);
	assert_eq!(p.listeners.len(), 1, "the Gateway's status has its own listeners only");
	assert_eq!(p.attached_listener_sets, 1, "ls1 (ls2 has no valid listener, far is not allowed)");
	let set = |n: &str| p.listener_sets.iter().find(|s| s.name == n).unwrap();
	assert_eq!(set("far").accepted.reason, "NotAllowed");
	assert!(set("ls1").accepted.status);
	let l = |s: &str, n: &str| set(s).listeners.iter().find(|x| x.name == n).unwrap().clone();
	assert_eq!(cond(&l("ls1", "clash").conds, "Conflicted").reason, "HostnameConflict", "the Gateway's listener wins");
	assert_eq!(cond(&l("ls1", "tcp").conds, "Conflicted").reason, "ProtocolConflict");
	assert!(cond(&l("ls1", "main").conds, "Accepted").status);
	assert!(cond(&l("ls1", "after-tcp").conds, "Accepted").status, "a listener that lost a conflict takes nothing");
	assert_eq!(cond(&l("ls2", "only").conds, "Conflicted").reason, "HostnameConflict", "the older ListenerSet wins");
	assert_eq!((set("ls2").accepted.status, set("ls2").accepted.reason.as_str()), (false, "ListenersNotValid"));
	// routes: through the ListenerSet to its listener only; through the Gateway to the Gateway's
	assert_eq!(l("ls1", "main").attached, 1);
	assert_eq!(p.listeners[0].attached, 1);
	let parents: Vec<_> = p.parents.iter().filter(|x| x.name == "to-set").collect();
	assert_eq!(parents.len(), 2);
	assert!(cond(&parents[0].conds, "Accepted").status);
	assert_eq!(cond(&parents[1].conds, "Accepted").reason, "NoMatchingParent");
	let http = &p.rules_json()[0]["http"];
	let rules: Vec<String> = http["routes"].as_array().unwrap().iter().map(|r| r["match"].as_str().unwrap().to_string()).collect();
	assert!(rules.iter().any(|r| r.contains("Host(`one.example.com`)")), "{rules:?}");
	assert!(rules.iter().any(|r| r.contains("Host(`gw.example.com`)")), "{rules:?}");
}

/// rproxy v0.4.20 refuses route, middleware and service names past 512 bytes or with white space,
/// quotes, backslashes, backticks or braces (`400 invalid`). The longest Kubernetes names (a 253-byte
/// route on a 253-byte ListenerSet's listener and on the Gateway's) stay within it.
#[test]
fn names_stay_within_rproxys_rules() {
	let set = "l".repeat(253);
	let route = "r".repeat(253);
	let yaml = format!(
		r#"{BASE}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  allowedListeners: {{namespaces: {{from: Same}}}}
  listeners:
    - {{name: main, port: 80, protocol: HTTP, hostname: gw.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: ListenerSet
metadata: {{name: {set}, namespace: default}}
spec:
  parentRef: {{name: gw}}
  listeners:
    - {{name: main, port: 80, protocol: HTTP, hostname: one.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: {route}, namespace: default}}
spec:
  parentRefs:
    - {{name: gw, sectionName: main}}
    - {{kind: ListenerSet, group: gateway.networking.k8s.io, name: {set}, sectionName: main}}
  rules:
    - filters: [{{type: RequestHeaderModifier, requestHeaderModifier: {{set: [{{name: x-a, value: b}}]}}}}]
      backendRefs: [{{name: web, port: 80}}]
"#
	);
	let p = plan(&yaml);
	let http = &p.rules_json()[0]["http"];
	let routes: Vec<&str> = http["routes"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
	assert_eq!(routes.len(), 2, "one per listener: {routes:?}");
	assert_ne!(routes[0], routes[1]);
	let ok = |n: &str| {
		!n.is_empty()
			&& n.len() <= crate::render::MAX_NAME
			&& !n.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\\' | '`' | '{' | '}'))
	};
	let services = http["services"].as_object().unwrap().keys();
	let middlewares = http["middlewares"].as_object().unwrap().keys();
	for n in routes.iter().copied().chain(services.map(String::as_str)).chain(middlewares.map(String::as_str)) {
		assert!(ok(n), "{} bytes: {n}", n.len());
	}
	// the owner is still known from the name (rproxy's refusal of one route leaves out that route only)
	for n in &routes {
		assert_eq!(crate::controller::isolate::owner(n).as_deref(), Some(format!("default/{route}").as_str()), "{n}");
	}
	assert!(routes.iter().any(|n| n.ends_with("@main")), "a short listener stays as it is: {routes:?}");
}

/// rproxy's rule set names (rproxy-api `core::ruleset::validate_name`): `[a-z0-9]([a-z0-9._/-]{0,251}[a-z0-9])?`.
fn rproxy_takes_set_name(n: &str) -> bool {
	let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
	let inner = n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '/' | '-'));
	!n.is_empty() && n.len() <= crate::render::MAX_RULESET_NAME && inner && edge(n.chars().next()) && edge(n.chars().last())
}

/// A Gateway's rule set is `k8s/<namespace>/<name>`, which goes past rproxy's 253 bytes with a long
/// Gateway name (#111): the tail is a hash then, under the same `k8s/<namespace>/` prefix.
#[test]
fn long_gateway_names_fit_rproxys_rule_set_names() {
	use crate::render::ruleset_name;
	// short names as before (existing sets keep their names)
	assert_eq!(ruleset_name("default", "web"), "k8s/default/web");
	let ns = "n".repeat(63);
	let fits = "g".repeat(253 - "k8s/".len() - ns.len() - 1);
	assert_eq!(ruleset_name(&ns, &fits), format!("k8s/{ns}/{fits}"), "exactly 253 bytes: as it is");
	let longest = "g".repeat(253);
	for (ns, name) in [(ns.as_str(), format!("{fits}g")), (ns.as_str(), longest.clone()), ("default", longest.clone())] {
		let n = ruleset_name(ns, &name);
		assert!(rproxy_takes_set_name(&n), "{} bytes: {n}", n.len());
		assert!(n.starts_with(&format!("k8s/{ns}/g")), "{n}");
		assert!(n.contains('_'), "never a Kubernetes name: {n}");
		assert_eq!(n, ruleset_name(ns, &name), "the same every time");
	}
	// names that differ only past the cut stay apart, and so do namespaces
	assert_ne!(ruleset_name(&ns, &longest), ruleset_name(&ns, &format!("{}h", &longest[..252])));
	assert_ne!(ruleset_name("a", &longest), ruleset_name("b", &longest));
	// a managed Gateway's token takes its own set only (`allow_rulesets` is a prefix): another long
	// Gateway in the namespace does not start with it
	let mine = ruleset_name(&ns, &longest);
	assert!(!ruleset_name(&ns, &format!("{}x", &longest[..252])).starts_with(&mine));
	// the plan's set
	let yaml = format!(
		r#"{BASE}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: {longest}, namespace: {ns}}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: 80, protocol: HTTP}}]
"#
	);
	let p = plan(&yaml);
	assert_eq!(p.ruleset, mine);
	assert_eq!((p.namespace.as_str(), p.name.as_str()), (ns.as_str(), longest.as_str()), "status goes to the Gateway itself");
}

#[test]
fn grpc_routes() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: GRPCRoute
metadata: {name: grpc, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [grpc.example.com]
  rules:
    - matches: [{method: {service: echo.Echo, method: Hello}}]
      filters: [{type: RequestHeaderModifier, requestHeaderModifier: {set: [{name: X-A, value: a}], add: [{name: X-B, value: b}], remove: [X-C]}}]
      backendRefs: [{name: web, port: 80}]
    - matches: [{method: {service: echo.Echo}}, {method: {method: Bye}}, {method: {type: RegularExpression, service: "echo\\..*"}, headers: [{name: v, value: "2"}]}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: grpc, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [web.example.com]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#
	);
	let p = plan(&yaml);
	let grpc = p.parents.iter().find(|x| x.kind == RouteKind::Grpc).unwrap();
	assert!(cond(&grpc.conds, "Accepted").status, "{:?}", grpc.conds);
	assert_eq!(p.listeners[0].attached, 2);
	let http = &p.rules_json()[0]["http"];
	let routes = http["routes"].as_array().unwrap();
	let m = |n: &str| routes.iter().find(|r| r["name"] == n).unwrap_or_else(|| panic!("{n}: {routes:#?}"))["match"].clone();
	assert_eq!(m("grpc:default/grpc/r0/m0/h0"), "Host(`grpc.example.com`) && Path(`/echo.Echo/Hello`)");
	assert_eq!(m("grpc:default/grpc/r1/m0/h0"), "Host(`grpc.example.com`) && (Path(`/echo.Echo`) || PathPrefix(`/echo.Echo/`))");
	assert_eq!(m("grpc:default/grpc/r1/m1/h0"), "Host(`grpc.example.com`) && PathRegexp(`^(?:/[^/]+/Bye)$`)");
	assert_eq!(
		m("grpc:default/grpc/r1/m2/h0"),
		"Host(`grpc.example.com`) && PathRegexp(`^(?:/(?:echo\\..*)/(?:[^/]+))$`) && Header(`v`, `2`)"
	);
	assert!(routes.iter().any(|r| r["name"] == "default/grpc/r0/m0/h0"), "the HTTPRoute of the same name stays apart");
	// gRPC backends: HTTP/2 without TLS
	assert_eq!(http["services"]["grpc:default/grpc/r0"]["protocol"], "h2c");
	assert!(http["services"]["default/grpc/r0"].get("protocol").is_none());
	let r0 = routes.iter().find(|r| r["name"] == "grpc:default/grpc/r0/m0/h0").unwrap();
	// GRPCRouteRequestHeaderModifier (Gateway API v1.7): set, add and remove, as for an HTTPRoute
	assert_eq!(
		http["middlewares"][r0["middlewares"][0].as_str().unwrap()]["headers"]["request"],
		json!({"set": {"X-A": "a"}, "add": {"X-B": "b"}, "remove": ["X-C"]})
	);
}

#[test]
fn backend_tls_policies() {
	let (ca, _) = crate::pem::tests::pair("ca");
	let (crt, key) = crate::pem::tests::pair("client");
	let yaml = format!(
		r#"{BASE}
---
apiVersion: v1
kind: Secret
metadata: {{name: client, namespace: default}}
stringData:
  tls.crt: |
{}
  tls.key: |
{}
---
apiVersion: v1
kind: ConfigMap
metadata: {{name: ca, namespace: default}}
data:
  ca.crt: |
{}
---
apiVersion: v1
kind: Service
metadata: {{name: secure, namespace: default}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: secure-1, namespace: default, labels: {{kubernetes.io/service-name: secure}}}}
addressType: IPv4
ports: [{{name: https, port: 8443}}]
endpoints: [{{addresses: [10.0.5.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: broken, namespace: default}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: broken-1, namespace: default, labels: {{kubernetes.io/service-name: broken}}}}
addressType: IPv4
ports: [{{name: https, port: 8443}}]
endpoints: [{{addresses: [10.0.6.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: old, namespace: default, creationTimestamp: "2026-01-01T00:00:00Z"}}
spec:
  targetRefs: [{{group: "", kind: Service, name: secure}}]
  validation:
    caCertificateRefs: [{{group: "", kind: ConfigMap, name: ca}}]
    hostname: abc.example.com
    subjectAltNames: [{{type: URI, uri: "spiffe://abc.example.com/x"}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: newer, namespace: default, creationTimestamp: "2026-01-02T00:00:00Z"}}
spec:
  targetRefs: [{{group: "", kind: Service, name: secure}}]
  validation: {{wellKnownCACertificates: System, hostname: other.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: no-ca, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: broken, sectionName: https}}]
  validation: {{caCertificateRefs: [{{group: "", kind: Secret, name: ca}}], hostname: abc.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  tls: {{backend: {{clientCertificateRef: {{name: client}}}}}}
  listeners: [{{name: http, port: 80, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: tls, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules:
    - matches: [{{path: {{value: /secure}}}}]
      backendRefs: [{{name: secure, port: 443}}]
    - matches: [{{path: {{value: /broken}}}}]
      backendRefs: [{{name: broken, port: 443}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: GRPCRoute
metadata: {{name: rpc, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  hostnames: [rpc.example.com]
  rules: [{{backendRefs: [{{name: secure, port: 443}}]}}]
"#,
		indent(&crt),
		indent(&key),
		indent(&ca)
	);
	let p = plan(&yaml);
	assert!(cond(&p.conds, "ResolvedRefs").status, "the Gateway's client certificate");
	let http = &p.rules_json()[0]["http"];
	let svc = &http["services"]["default/tls/r0"];
	assert_eq!(svc["servers"][0]["url"], "https://10.0.5.1:8443");
	assert_eq!(svc["tls"]["server_name"], "abc.example.com", "the older policy wins");
	assert_eq!(svc["tls"]["subject_alt_names"], json!(["spiffe://abc.example.com/x"]));
	let ca_name = svc["tls"]["ca_file"].as_str().unwrap().rsplit('/').next().unwrap();
	assert_eq!(String::from_utf8_lossy(&p.files[ca_name]).trim(), ca.trim());
	assert!(svc["tls"]["cert_file"].as_str().is_some() && svc["tls"]["key_file"].as_str().is_some());
	// no usable CA: nothing is sent to that backend
	let broken = http["routes"].as_array().unwrap().iter().find(|r| r["name"] == "default/tls/r1/m0/h0").unwrap();
	assert_eq!(broken["middlewares"], json!([http::RESPOND_500]));
	let st = |n: &str| p.backend_tls.iter().find(|s| s.name == n).cloned();
	assert!(cond(&st("old").unwrap().conds, "Accepted").status);
	assert_eq!(st("old").unwrap().ancestor["name"], "gw");
	assert_eq!(cond(&st("newer").unwrap().conds, "Accepted").reason, "Conflicted");
	let no_ca = st("no-ca").unwrap();
	assert_eq!(cond(&no_ca.conds, "Accepted").reason, "NoValidCACertificate");
	assert_eq!(cond(&no_ca.conds, "ResolvedRefs").reason, "InvalidKind");
	assert!(cond(&p.parents[0].conds, "ResolvedRefs").status, "the route's references are fine");
	// gRPC to a backend with a BackendTLSPolicy: HTTP/2 over TLS (h2), not h2c (BackendTLSPolicyGRPCRoute)
	let rpc = &http["services"]["grpc:default/rpc/r0"];
	assert_eq!(rpc["protocol"], "h2", "{rpc}");
	assert_eq!(rpc["servers"][0]["url"], "https://10.0.5.1:8443");
}

/// #139: a BackendTLSPolicy's `options` key `rproxy.max3584.net/key-exchange` becomes rproxy's `key_exchange`
/// (rproxy's spelling) on the service's `tls`, only for an rproxy with `features.tls_key_exchange`; another
/// key or value of ours makes the policy `Accepted: False` (`Invalid`, the backend answered with 500), keys
/// of other implementations are left alone.
#[test]
fn backend_tls_key_exchange() {
	let (ca, _) = crate::pem::tests::pair("ca");
	let yaml = |options: &str| {
		format!(
			r#"{BASE}
---
apiVersion: v1
kind: ConfigMap
metadata: {{name: ca, namespace: default}}
data:
  ca.crt: |
{}
---
apiVersion: v1
kind: Service
metadata: {{name: secure, namespace: default}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: secure-1, namespace: default, labels: {{kubernetes.io/service-name: secure}}}}
addressType: IPv4
ports: [{{name: https, port: 8443}}]
endpoints: [{{addresses: [10.0.5.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: btls, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: secure}}]
  validation: {{caCertificateRefs: [{{group: "", kind: ConfigMap, name: ca}}], hostname: abc.example.com}}
  options: {options}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: 80, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: tls, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules: [{{backendRefs: [{{name: secure, port: 443}}]}}]
"#,
			indent(&ca)
		)
	};
	let tls = |p: &GatewayPlan| p.rules_json()[0]["http"]["services"]["default/tls/r0"]["tls"].clone();
	let kx = |p: &GatewayPlan| p.backend_tls[0].conds.iter().find(|c| c.kind == backend_tls::KEY_EXCHANGE_CONDITION).cloned();
	let served = |p: &GatewayPlan| {
		let routes = p.rules_json()[0]["http"]["routes"].clone();
		let r = routes.as_array().unwrap().iter().find(|r| r["name"] == "default/tls/r0/m0/h0").unwrap().clone();
		r["middlewares"] != json!([http::RESPOND_500])
	};

	let p = plan(&yaml("{rproxy.max3584.net/key-exchange: classic}"));
	assert_eq!(tls(&p)["key_exchange"], "classic", "{}", tls(&p));
	assert_eq!(tls(&p)["server_name"], "abc.example.com");
	assert!(cond(&p.backend_tls[0].conds, "Accepted").status);
	let c = kx(&p).unwrap();
	assert_eq!((c.status, c.reason.as_str()), (true, "Applied"));
	assert!(served(&p));
	let p = plan(&yaml("{rproxy.max3584.net/key-exchange: post-quantum}"));
	assert_eq!(tls(&p)["key_exchange"], "post_quantum", "rproxy's spelling");

	// no option, or only other implementations' keys: as before, no condition
	for options in ["{}", "{example.com/min-version: '1.3'}"] {
		let p = plan(&yaml(options));
		assert!(tls(&p).get("key_exchange").is_none(), "{options}: {}", tls(&p));
		assert!(cond(&p.backend_tls[0].conds, "Accepted").status, "{options}");
		assert!(kx(&p).is_none(), "{options}");
		assert!(served(&p), "{options}");
	}

	// our key with another value, or another key of ours: not accepted, nothing sent to the backend
	for (options, says) in [
		("{rproxy.max3584.net/key-exchange: hybrid}", "classic or post-quantum"),
		("{rproxy.max3584.net/key-exchange: post_quantum}", "classic or post-quantum"),
		("{rproxy.max3584.net/min-version: '1.3'}", "not an option of rproxy-gateway"),
	] {
		let p = plan(&yaml(options));
		let a = cond(&p.backend_tls[0].conds, "Accepted");
		assert_eq!((a.status, a.reason.as_str()), (false, "Invalid"), "{options}");
		assert!(a.message.contains(says), "{options}: {}", a.message);
		assert!(cond(&p.backend_tls[0].conds, "ResolvedRefs").status, "{options}: the references are fine");
		assert!(!served(&p), "{options}: answered with 500");
	}

	// a newer policy with the same target is Conflicted: it sets nothing, so no KeyExchange condition (#140)
	let p = plan(&format!(
		"{}\n---\napiVersion: gateway.networking.k8s.io/v1\nkind: BackendTLSPolicy\nmetadata: {{name: newer, namespace: default, creationTimestamp: \"2026-01-02T00:00:00Z\"}}\nspec:\n  targetRefs: [{{group: \"\", kind: Service, name: secure}}]\n  validation: {{wellKnownCACertificates: System, hostname: other.example.com}}\n  options: {{rproxy.max3584.net/key-exchange: classic}}\n",
		yaml("{rproxy.max3584.net/key-exchange: post-quantum}")
	));
	let st = |n: &str| p.backend_tls.iter().find(|s| s.name == n).unwrap().conds.clone();
	assert_eq!(cond(&st("newer"), "Accepted").reason, "Conflicted");
	assert!(st("newer").iter().all(|c| c.kind != backend_tls::KEY_EXCHANGE_CONDITION), "{:?}", st("newer"));
	assert!(cond(&st("btls"), backend_tls::KEY_EXCHANGE_CONDITION).status);
	assert_eq!(tls(&p)["key_exchange"], "post_quantum", "the older policy's");

	// an rproxy without features.tls_key_exchange: not written (it would refuse the rule set), the policy says so
	let w = world(&yaml("{rproxy.max3584.net/key-exchange: classic}"));
	let old = render_gateway(
		&w,
		&w.gateways[0],
		&Options { features: Features { tls_key_exchange: false, ..Default::default() }, ..Default::default() },
	);
	let t = old.rules_json()[0]["http"]["services"]["default/tls/r0"]["tls"].clone();
	assert!(t.get("key_exchange").is_none(), "{t}");
	assert_eq!(t["server_name"], "abc.example.com", "the rest of the policy stays");
	assert!(cond(&old.backend_tls[0].conds, "Accepted").status, "still accepted");
	let c = kx(&old).unwrap();
	assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedRproxy"));
	assert!(c.message.contains("tls_key_exchange"), "{}", c.message);
	assert!(served(&old));
}

/// `wellKnownCACertificates: System` (the field's name has `CA` in capitals): rproxy's default roots, no
/// CA file; another value is no CA.
#[test]
fn backend_tls_well_known_ca_certificates() {
	let yaml = |validation: &str| {
		format!(
			r#"{BASE}
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: btls, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: web}}]
  validation: {validation}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: 80, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: r, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules: [{{backendRefs: [{{name: web, port: 80}}]}}]
"#
		)
	};
	let p = plan(&yaml("{wellKnownCACertificates: System, hostname: web.example.com}"));
	assert!(cond(&p.backend_tls[0].conds, "Accepted").status, "{:?}", p.backend_tls[0].conds);
	let tls = &p.rules_json()[0]["http"]["services"]["default/r/r0"]["tls"];
	assert_eq!(tls["server_name"], "web.example.com", "{tls}");
	assert!(tls.get("ca_file").is_none(), "rproxy's default roots: {tls}");
	// an unknown set: Accepted: False, Invalid (the Gateway API's MUST); no reference was given, so ResolvedRefs stays
	let p = plan(&yaml("{wellKnownCACertificates: Other, hostname: web.example.com}"));
	let a = cond(&p.backend_tls[0].conds, "Accepted");
	assert_eq!((a.status, a.reason.as_str()), (false, "Invalid"), "{a:?}");
	assert!(a.message.contains("wellKnownCACertificates"), "{}", a.message);
	assert!(cond(&p.backend_tls[0].conds, "ResolvedRefs").status, "{:?}", p.backend_tls[0].conds);
	let routes = p.rules_json()[0]["http"]["routes"].clone();
	assert!(routes.as_array().unwrap().iter().all(|r| r["middlewares"] == json!([http::RESPOND_500])), "nothing sent: {routes}");
	// neither a reference nor a set: no CA (as before)
	let p = plan(&yaml("{hostname: web.example.com}"));
	assert_eq!(cond(&p.backend_tls[0].conds, "Accepted").reason, "NoValidCACertificate");
	assert_eq!(cond(&p.backend_tls[0].conds, "ResolvedRefs").reason, "InvalidCACertificateRef");
}

/// ClusterTrustBundles in `caCertificateRefs` (GEP-5075): by name, no ReferenceGrant, for
/// BackendTLSPolicy and the Gateway's client certificate validation; missing or not PEM:
/// `InvalidCACertificateRef`; the API not served: an unknown kind.
#[test]
fn cluster_trust_bundles() {
	let (crt, key) = crate::pem::tests::pair("example.com");
	let (ca, _) = crate::pem::tests::pair("corp-ca");
	let base = format!(
		r#"{BASE}
---
apiVersion: v1
kind: Secret
metadata: {{name: cert, namespace: default}}
stringData:
  tls.crt: |
{}
  tls.key: |
{}
---
apiVersion: v1
kind: Service
metadata: {{name: secure, namespace: default}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: secure-1, namespace: default, labels: {{kubernetes.io/service-name: secure}}}}
addressType: IPv4
ports: [{{name: https, port: 8443}}]
endpoints: [{{addresses: [10.0.5.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: broken, namespace: default}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: broken-1, namespace: default, labels: {{kubernetes.io/service-name: broken}}}}
addressType: IPv4
ports: [{{name: https, port: 8443}}]
endpoints: [{{addresses: [10.0.6.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: ctb, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: secure}}]
  validation:
    caCertificateRefs: [{{group: certificates.k8s.io, kind: ClusterTrustBundle, name: corp}}]
    hostname: abc.example.com
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: missing, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: broken}}]
  validation:
    caCertificateRefs: [{{group: certificates.k8s.io, kind: ClusterTrustBundle, name: nothing}}]
    hostname: abc.example.com
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  tls:
    frontend:
      default:
        validation: {{caCertificateRefs: [{{group: certificates.k8s.io, kind: ClusterTrustBundle, name: corp}}]}}
      perPort:
        - {{port: 8443, tls: {{validation: {{caCertificateRefs: [{{group: certificates.k8s.io, kind: ClusterTrustBundle, name: empty}}]}}}}}}
        - {{port: 9443, tls: {{validation: {{caCertificateRefs: [{{group: certificates.k8s.io, kind: ClusterTrustBundle, name: corp, namespace: default}}]}}}}}}
  listeners:
    - {{name: a, port: 443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: b, port: 8443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: c, port: 9443, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: http, port: 80, protocol: HTTP}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: tls, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: http}}]
  rules:
    - matches: [{{path: {{value: /secure}}}}]
      backendRefs: [{{name: secure, port: 443}}]
    - matches: [{{path: {{value: /broken}}}}]
      backendRefs: [{{name: broken, port: 443}}]
"#,
		indent(&crt),
		indent(&key),
	);
	let bundles = format!(
		r#"
---
apiVersion: certificates.k8s.io/v1
kind: ClusterTrustBundle
metadata: {{name: corp}}
spec:
  trustBundle: |
{}
---
apiVersion: certificates.k8s.io/v1
kind: ClusterTrustBundle
metadata: {{name: empty}}
spec: {{trustBundle: ""}}
"#,
		indent(&ca)
	);
	let p = plan(&format!("{base}{bundles}"));
	// BackendTLSPolicy: the bundle is the CA file
	let http = &p.rules_json().iter().find(|r| r["listen_port"] == 80).unwrap()["http"].clone();
	let svc = &http["services"]["default/tls/r0"];
	let ca_name = svc["tls"]["ca_file"].as_str().unwrap().rsplit('/').next().unwrap();
	assert_eq!(String::from_utf8_lossy(&p.files[ca_name]).trim(), ca.trim());
	let st = |n: &str| p.backend_tls.iter().find(|s| s.name == n).cloned().unwrap();
	assert!(cond(&st("ctb").conds, "Accepted").status);
	assert!(cond(&st("ctb").conds, "ResolvedRefs").status);
	assert_eq!(cond(&st("missing").conds, "ResolvedRefs").reason, "InvalidCACertificateRef");
	assert_eq!(cond(&st("missing").conds, "Accepted").reason, "NoValidCACertificate");
	let broken = http["routes"].as_array().unwrap().iter().find(|r| r["name"] == "default/tls/r1/m0/h0").unwrap();
	assert_eq!(broken["middlewares"], json!([http::RESPOND_500]));
	// frontend validation
	let rules = p.rules_json();
	let rule = |port: u16| rules.iter().find(|r| r["listen_port"] == port);
	let auth = &rule(443).unwrap()["tls"]["client_auth"];
	assert_eq!(auth["mode"], "required");
	let file = auth["ca_file"].as_str().unwrap().rsplit('/').next().unwrap();
	assert_eq!(String::from_utf8_lossy(&p.files[file]).trim(), ca.trim());
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap().clone();
	assert!(cond(&l("a").conds, "ResolvedRefs").status);
	for n in ["b", "c"] {
		assert_eq!(cond(&l(n).conds, "ResolvedRefs").reason, "InvalidCACertificateRef", "{n}");
		assert_eq!(cond(&l(n).conds, "Accepted").reason, "NoValidCACertificate", "{n}");
	}
	assert!(rule(8443).is_none() && rule(9443).is_none());

	// the API server does not serve ClusterTrustBundles: an unknown kind
	let p = plan(&base);
	let st = |n: &str| p.backend_tls.iter().find(|s| s.name == n).cloned().unwrap();
	assert_eq!(cond(&st("ctb").conds, "ResolvedRefs").reason, "InvalidKind");
	assert_eq!(cond(&st("ctb").conds, "Accepted").reason, "NoValidCACertificate");
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap().clone();
	assert_eq!(cond(&l("a").conds, "ResolvedRefs").reason, "InvalidCACertificateKind");
	assert!(cond(&l("http").conds, "Accepted").status, "the rest is served");

	// served but not listed yet: Pending, not an unknown kind
	let mut w = world(&base);
	w.cluster_trust_bundles = Some(Default::default());
	w.cluster_trust_bundles_pending = true;
	let p = render_gateway(&w, &w.gateways[0], &Options::default());
	let st = |n: &str| p.backend_tls.iter().find(|s| s.name == n).cloned().unwrap();
	assert_eq!(cond(&st("ctb").conds, "ResolvedRefs").reason, "Pending");
	let l = |n: &str| p.listeners.iter().find(|x| x.name == n).unwrap().clone();
	assert_eq!(cond(&l("a").conds, "ResolvedRefs").reason, "Pending");
}

/// A route naming another namespace's Service without a ReferenceGrant does not get that Service's
/// BackendTLSPolicy status written for the Gateway (#101); with a grant it does.
#[test]
fn backend_tls_status_needs_a_reference_grant() {
	let base = format!(
		r#"{BASE}
---
apiVersion: v1
kind: Namespace
metadata: {{name: other}}
---
apiVersion: v1
kind: Service
metadata: {{name: secure, namespace: other}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: secure-1, namespace: other, labels: {{kubernetes.io/service-name: secure}}}}
addressType: IPv4
ports: [{{name: https, port: 8443}}]
endpoints: [{{addresses: [10.0.5.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: theirs, namespace: other}}
spec:
  targetRefs: [{{group: "", kind: Service, name: secure}}]
  validation: {{wellKnownCACertificates: System, hostname: secure.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: 80, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: r, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules: [{{backendRefs: [{{name: secure, namespace: other, port: 443}}]}}]
"#
	);
	let p = plan(&base);
	assert!(p.backend_tls.is_empty(), "{:?}", p.backend_tls);
	assert_eq!(cond(&p.parents[0].conds, "ResolvedRefs").reason, "RefNotPermitted");
	let granted = format!(
		r#"{base}
---
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {{name: g, namespace: other}}
spec:
  from: [{{group: gateway.networking.k8s.io, kind: HTTPRoute, namespace: default}}]
  to: [{{group: "", kind: Service}}]
"#
	);
	let p = plan(&granted);
	assert_eq!(p.backend_tls.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["theirs"]);
}

#[test]
fn migration_respects_namespaces() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: traefik.io/v1alpha1
kind: IngressRoute
metadata: {name: sneaky, namespace: default}
spec:
  entryPoints: [web]
  routes:
    - match: Host(`a.example.com`)
      kind: Rule
      services: [{name: api, namespace: other, port: 8000}]
      middlewares: [{name: strip, namespace: other}]
---
apiVersion: traefik.io/v1alpha1
kind: Middleware
metadata: {name: strip, namespace: other}
spec: {stripPrefix: {prefixes: [/x]}}
---
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata: {name: evil, namespace: other}
spec:
  ingressClassName: rproxy
  defaultBackend: {service: {name: api, port: {number: 8000}}}
  rules:
    - http:
        paths: [{path: "/`) || PathPrefix(`/", pathType: ImplementationSpecific, backend: {service: {name: api, port: {number: 8000}}}}]
"#
	);
	let w = world(&yaml);
	let p = render_gateway(&w, &w.gateways[0], &migrate_opts());
	let text = serde_json::to_string(&p.rules_json()).unwrap();
	assert!(!text.contains("10.1.0.1"), "no cross-namespace service without a grant: {text}");
	assert!(!text.contains("traefik/other/strip"), "no cross-namespace middleware");
	assert!(p.notes.iter().any(|n| n.contains("without a ReferenceGrant")), "{:?}", p.notes);
	assert!(p.notes.iter().any(|n| n.contains("not a plain path")), "{:?}", p.notes);
	assert!(p.rules_json()[0]["http"].get("default").is_none(), "no default backend from another namespace: {text}");
	// a ReferenceGrant from Traefik's kinds allows it
	let granted = format!(
		"{yaml}\n---\napiVersion: gateway.networking.k8s.io/v1beta1\nkind: ReferenceGrant\nmetadata: {{name: g, namespace: other}}\nspec:\n  from: [{{group: traefik.io, kind: IngressRoute, namespace: default}}]\n  to: [{{group: \"\", kind: Service}}]\n"
	);
	let w = world(&granted);
	let p = render_gateway(&w, &w.gateways[0], &migrate_opts());
	assert!(serde_json::to_string(&p.rules_json()).unwrap().contains("10.1.0.1"));
	// and so does --migration-allow-cross-namespace
	let w = world(&yaml);
	let mut opts = migrate_opts();
	opts.migration.as_mut().unwrap().allow_cross_namespace = true;
	let p = render_gateway(&w, &w.gateways[0], &opts);
	let text = serde_json::to_string(&p.rules_json()).unwrap();
	assert!(text.contains("10.1.0.1") && text.contains("traefik/other/strip"));
}

#[test]
fn tenant_settings_cannot_reach_other_files_or_names() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyRule
metadata: {name: steal, namespace: default}
spec:
  parentRef: {name: gw}
  rule:
    protocol: tcp
    listen_addr: 0.0.0.0
    listen_port: 8443
    targets: [{addr: 10.0.0.1, port: 443}]
    tls: {mode: terminate, certificates: [{cert_file: /var/run/rproxy-gateway/certs/0123456789abcdef.crt, key_file: /var/run/rproxy-gateway/certs/0123456789abcdef.key}]}
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyRule
metadata: {name: plain, namespace: default}
spec:
  parentRef: {name: gw}
  rule: {protocol: tcp, listen_addr: 0.0.0.0, listen_port: 9000, targets: [{addr: 10.0.0.1, port: 9000}]}
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyMiddleware
metadata: {name: auth, namespace: default}
spec: {basic_auth: {users_file: /etc/shadow}}
---
apiVersion: v1
kind: Service
metadata: {name: outside, namespace: default}
spec: {type: ExternalName, externalName: kubernetes.default.svc.cluster.local, ports: [{port: 443}]}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: mw, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{path: {value: /mw}}]
      filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: auth}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: ext, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules: [{backendRefs: [{name: outside, port: 443}]}]
"#
	);
	let p = plan(&yaml);
	let raw = |n: &str| p.raw_status.iter().find(|s| s.name == n).unwrap().clone();
	assert_eq!(cond(&raw("steal").conds, "Accepted").reason, "Invalid", "another Gateway's key");
	assert!(p.raw.iter().all(|r| r["listen_port"] != 8443));
	assert!(p.raw.iter().any(|r| r["listen_port"] == 9000));
	let mw = p.parents.iter().find(|x| x.name == "mw").unwrap();
	assert_eq!(cond(&mw.conds, "Accepted").reason, "UnsupportedValue", "a middleware naming /etc/shadow");
	let ext = p.parents.iter().find(|x| x.name == "ext").unwrap();
	assert!(!cond(&ext.conds, "ResolvedRefs").status, "ExternalName is off by default");
	assert!(!serde_json::to_string(&p.rules_json()).unwrap().contains("kubernetes.default"));
	// allowed by the controller's setting
	let mut w = world(&yaml);
	w.allow_external_name = true;
	let p2 = render_gateway(&w, &w.gateways[0], &Options::default());
	assert!(serde_json::to_string(&p2.rules_json()).unwrap().contains("kubernetes.default"));
	// fleet mode: RproxyRules off
	let w = world(&yaml);
	let p3 = render_gateway(&w, &w.gateways[0], &Options { raw_rules: false, ..Default::default() });
	assert!(p3.raw.is_empty());
	assert!(p3.raw_status.iter().all(|s| cond(&s.conds, "Accepted").reason == "NotAllowed"));
	// the class turns them off (policy.middlewares does not bound an RproxyRule), and so do invalid class parameters
	for (class, why) in [
		("{policy: {rproxyRules: false}}", "policy.rproxyRules: false"),
		("{pod: {labels: {app.kubernetes.io/x: v}}}", "parameters are invalid"),
	] {
		let w = world(&format!("{yaml}{}", class_with(class)));
		let p4 = render_gateway(&w, &w.gateways[0], &Options::default());
		assert!(p4.raw.is_empty(), "{class}");
		let c = cond(&raw_of(&p4, "plain").conds, "Accepted").clone();
		assert!(c.reason == "NotAllowed" && c.message.contains(why), "{class}: {c:?}");
	}
	let w = world(&format!("{yaml}{}", class_with("{policy: {rproxyRules: true}}")));
	assert!(render_gateway(&w, &w.gateways[0], &Options::default()).raw.iter().any(|r| r["listen_port"] == 9000));
}

fn raw_of<'a>(p: &'a GatewayPlan, name: &str) -> &'a policy::RawStatus {
	p.raw_status.iter().find(|s| s.name == name).unwrap()
}

#[test]
fn cross_namespace_secrets_can_be_turned_off() {
	let (crt, key) = crate::pem::tests::pair("example.com");
	let yaml = format!(
		"{BASE}\n---\napiVersion: v1\nkind: Secret\nmetadata: {{name: cert, namespace: other}}\nstringData:\n  tls.crt: |\n{}\n  tls.key: |\n{}\n---\napiVersion: gateway.networking.k8s.io/v1beta1\nkind: ReferenceGrant\nmetadata: {{name: g, namespace: other}}\nspec:\n  from: [{{group: gateway.networking.k8s.io, kind: Gateway, namespace: default}}]\n  to: [{{group: \"\", kind: Secret}}]\n{}",
		indent(&crt),
		indent(&key),
		gw("  - {name: https, port: 443, protocol: HTTPS, tls: {certificateRefs: [{name: cert, namespace: other}]}}")
	);
	let w = world(&yaml);
	let on = render_gateway(&w, &w.gateways[0], &Options::default());
	assert!(cond(&on.listeners[0].conds, "ResolvedRefs").status);
	let off = render_gateway(&w, &w.gateways[0], &Options { cross_namespace_secrets: false, ..Default::default() });
	assert_eq!(cond(&off.listeners[0].conds, "ResolvedRefs").reason, "RefNotPermitted");
	assert!(off.files.is_empty(), "no key copied");
}

/// v0.4.5: every backend gets passive health checks and connect timeouts (the controller's
/// `--backend-*`) unless an RproxyPolicy sets `outlierDetection`; connect_timeout only for L4 tcp
/// rules of an rproxy that has it.
#[test]
fn backends_get_health_checks_and_connect_timeouts() {
	let routes = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: pg, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: web, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: http}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#;
	let listeners = "  - {name: http, port: 80, protocol: HTTP}\n  - {name: pg, port: 5432, protocol: TCP}";
	let yaml = format!("{BASE}{L4_BASE}{}{routes}", gw(listeners));
	let w = world(&yaml);
	let opts = Options { backends: BackendDefaults::standard(), ..Options::default() };
	let rules = render_gateway(&w, &w.gateways[0], &opts).rules_json();
	let rule = |rules: &[Value], port: u16| rules.iter().find(|r| r["listen_port"] == port).unwrap().clone();
	let pg = rule(&rules, 5432);
	assert_eq!(pg["outlier_detection"], json!({"consecutive_failures": 1, "ejection_time": "10s", "max_ejection_time": "1m"}));
	assert_eq!(pg["connect_timeout"], "1s");
	let svc = &rule(&rules, 80)["http"]["services"]["default/web/r0"];
	assert_eq!(svc["outlier_detection"]["consecutive_gateway_failures"], 3);
	assert_eq!(svc["outlier_detection"]["max_ejected_percent"], 50);
	assert_eq!(svc["timeouts"], json!({"connect": "1s", "response": "30s"}));
	assert!(rule(&rules, 80).get("outlier_detection").is_none() && rule(&rules, 80).get("connect_timeout").is_none(), "not on http rules");
	// an rproxy without connect_timeout (before v0.4.3)
	let old = Options { features: Features { connect_timeout: false, ..Features::default() }, ..opts.clone() };
	let rules = render_gateway(&w, &w.gateways[0], &old).rules_json();
	assert!(rule(&rules, 5432).get("connect_timeout").is_none());
	assert!(rule(&rules, 5432).get("outlier_detection").is_some());
	// an RproxyPolicy's outlierDetection wins (here: off for the Gateway's rules)
	let policy = r#"
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyPolicy
metadata: {name: no-ejection, namespace: default}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gw}]
  outlierDetection: {max_ejected_percent: 0}
"#;
	let w = world(&format!("{yaml}{policy}"));
	let rules = render_gateway(&w, &w.gateways[0], &opts).rules_json();
	assert_eq!(rule(&rules, 5432)["outlier_detection"], json!({"max_ejected_percent": 0}));
	assert_eq!(rule(&rules, 80)["http"]["services"]["default/web/r0"]["outlier_detection"], json!({"max_ejected_percent": 0}));
	// none (the controller's flags set to ""): nothing added
	let rules = render_gateway(&world(&yaml), &world(&yaml).gateways[0], &Options::default()).rules_json();
	assert!(rule(&rules, 5432).get("outlier_detection").is_none());
}

/// EndpointSlice conditions: ready endpoints only; terminating ones that still serve only when
/// none is ready.
#[test]
fn endpoints_follow_their_conditions() {
	let slices = |extra: &str| {
		format!(
			r#"
apiVersion: v1
kind: Service
metadata: {{name: app, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: app-1, namespace: default, labels: {{kubernetes.io/service-name: app}}}}
addressType: IPv4
ports: [{{name: http, port: 8080}}]
endpoints:
  - addresses: [10.9.0.1]
    conditions: {{ready: false, serving: true, terminating: true}}
  - addresses: [10.9.0.2]
    conditions: {{ready: false, serving: false, terminating: true}}
  - addresses: [10.9.0.3]
    conditions: {{ready: false}}
{extra}"#
		)
	};
	let b = crate::k8s::gateway::BackendRef { name: "app".into(), port: Some(80), ..Default::default() };
	let addrs =
		|yaml: &str| backends::resolve(&world(yaml), "HTTPRoute", "default", &b).unwrap().into_iter().map(|e| e.addr).collect::<Vec<_>>();
	assert_eq!(addrs(&slices("")), vec!["10.9.0.1"], "only draining ones: the serving one takes traffic");
	let ready = "  - addresses: [10.9.0.4]\n    conditions: {ready: true}\n  - addresses: [10.9.0.5]\n";
	assert_eq!(addrs(&slices(ready)), vec!["10.9.0.4", "10.9.0.5"], "ready ones (unset: ready); no terminating one");
}

/// fleet listening on addresses: the rules listen on the Gateway's addresses (IPv4 first, IPv6 as an extra
/// address) with `listen_freebind`, and their keys carry the VIP.
#[test]
fn rules_listen_on_the_addresses_given() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("    - {name: tcp, port: 9000, protocol: TCP}\n    - {name: udp, port: 5353, protocol: UDP}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1alpha2
kind: TCPRoute
metadata: {name: t, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: tcp}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1alpha2
kind: UDPRoute
metadata: {name: u, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: udp}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#
	);
	let w = world(&yaml);
	let opts = Options { listen_addrs: vec!["192.0.2.10".into(), "2001:db8::10".into()], listen_freebind: true, ..Options::default() };
	let p = render_gateway(&w, &w.gateways[0], &opts);
	let keys: Vec<String> = p.rules.iter().map(|r| r.key()).collect();
	assert_eq!(keys, vec!["tcp/192.0.2.10:9000", "udp/192.0.2.10:5353"], "{:?}", p.rules);
	for r in &p.rules {
		assert_eq!(r.extra_listen_addrs, vec!["2001:db8::10"]);
		let v = serde_json::to_value(r).unwrap();
		assert_eq!(v["listen_freebind"], true, "{v}");
	}
	assert_eq!(p.listeners.iter().filter_map(|l| l.rule_key.clone()).collect::<Vec<_>>(), keys);
	// the default (wildcard) does not send it
	let p = render_gateway(&w, &w.gateways[0], &Options::default());
	assert!(serde_json::to_value(&p.rules[0]).unwrap().get("listen_freebind").is_none());
}

/// v0.4.5: the default response timeout goes on HTTPRoute services without their own `timeouts`,
/// not on GRPCRoute services; an RproxyPolicy's `connectTimeout` / `responseTimeout` replace the
/// defaults (an HTTPRoute rule's own timeouts still win); a wrong duration makes the policy invalid.
#[test]
fn route_and_policy_timeouts() {
	let routes = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: web, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: http}]
  rules:
    - backendRefs: [{name: web, port: 80}]
    - matches: [{path: {type: PathPrefix, value: /slow}}]
      timeouts: {backendRequest: 5m}
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: GRPCRoute
metadata: {name: rpc, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: grpc}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: pg, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
"#;
	let listeners =
		"  - {name: http, port: 80, protocol: HTTP}\n  - {name: grpc, port: 81, protocol: HTTP}\n  - {name: pg, port: 5432, protocol: TCP}";
	let yaml = format!("{BASE}{L4_BASE}{}{routes}", gw(listeners));
	let opts = Options { backends: BackendDefaults::standard(), ..Options::default() };
	let services = |extra: &str| {
		let w = world(&format!("{yaml}{extra}"));
		let p = render_gateway(&w, &w.gateways[0], &opts);
		let rules = p.rules_json();
		let rule = |port: u16| rules.iter().find(|r| r["listen_port"] == port).unwrap().clone();
		(rule(80)["http"]["services"].clone(), rule(81)["http"]["services"].clone(), rule(5432), p.policies)
	};
	let (web, rpc, pg, _) = services("");
	assert_eq!(web["default/web/r0"]["timeouts"], json!({"connect": "1s", "response": "30s"}), "{web}");
	assert!(web["default/web/r1"]["timeouts"].get("response").is_none(), "the rule's backendRequest wins: {web}");
	let rpc_svc = rpc.as_object().unwrap().values().next().unwrap().clone();
	assert_eq!(rpc_svc["timeouts"], json!({"connect": "1s"}), "no default response timeout for gRPC: {rpc}");
	assert_eq!(pg["connect_timeout"], "1s");
	let policy = r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: slow, namespace: default}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gw}]
  connectTimeout: 3s
  responseTimeout: 2m
"#;
	let (web, rpc, pg, st) = services(policy);
	assert_eq!(web["default/web/r0"]["timeouts"], json!({"connect": "3s", "response": "2m"}), "{web}");
	assert!(web["default/web/r1"]["timeouts"].get("response").is_none(), "{web}");
	let rpc_svc = rpc.as_object().unwrap().values().next().unwrap().clone();
	assert_eq!(rpc_svc["timeouts"], json!({"connect": "3s", "response": "2m"}), "an explicit policy applies to gRPC too");
	assert_eq!(pg["connect_timeout"], "3s");
	assert!(cond(&st[0].conds, "Accepted").status);
	// on a Service: only what sends to it
	let on_db = r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: db, namespace: default}
spec:
  targetRefs: [{group: "", kind: Service, name: db}]
  connectTimeout: 250ms
"#;
	let (web, _, pg, _) = services(on_db);
	assert_eq!(pg["connect_timeout"], "250ms");
	assert_eq!(web["default/web/r0"]["timeouts"]["connect"], "1s");
	let wrong = policy.replace("responseTimeout: 2m", "responseTimeout: soon");
	let (web, _, _, st) = services(&wrong);
	let c = cond(&st[0].conds, "Accepted");
	assert_eq!((c.status, c.reason.as_str()), (false, "Invalid"));
	assert!(c.message.contains("responseTimeout"), "{}", c.message);
	assert_eq!(web["default/web/r0"]["timeouts"]["connect"], "1s", "an invalid policy is not used");
}

/// #108: an RproxyPolicy's `idleTimeout` / `halfCloseTimeout` go on L4 tcp rules (TCPRoute, TLSRoute
/// passthrough) as rproxy's `idle_timeout` / `half_close_timeout`, never on http rules nor UDP; an
/// rproxy without `features.tcp_idle_timeout` gets nothing (the policy says so, its other settings stay);
/// a wrong value makes the policy invalid.
#[test]
fn policy_relay_timeouts() {
	let routes = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: web, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: http}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: pg, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TLSRoute
metadata: {name: t, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: sni}]
  hostnames: [a.example.com]
  rules: [{backendRefs: [{name: tls, port: 443}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: UDPRoute
metadata: {name: dns, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: dns}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
"#;
	let listeners = r#"  - {name: http, port: 80, protocol: HTTP}
  - {name: pg, port: 5432, protocol: TCP}
  - {name: sni, port: 8443, protocol: TLS, hostname: "*.example.com", tls: {mode: Passthrough}}
  - {name: dns, port: 53, protocol: UDP}"#;
	let yaml = format!("{BASE}{L4_BASE}{}{routes}", gw(listeners));
	let render = |extra: &str, features: Features| {
		let w = world(&format!("{yaml}{extra}"));
		let opts = Options { backends: BackendDefaults::standard(), features, ..Options::default() };
		let p = render_gateway(&w, &w.gateways[0], &opts);
		let rules = p.rules_json();
		let rule = |port: u16| rules.iter().find(|r| r["listen_port"] == port).unwrap().clone();
		([rule(80), rule(5432), rule(8443), rule(53)], p.policies)
	};
	// none: rproxy's own (1h, 1m)
	let ([web, pg, sni, dns], _) = render("", Features::default());
	for r in [&web, &pg, &sni, &dns] {
		assert!(r.get("idle_timeout").is_none() && r.get("half_close_timeout").is_none(), "{r}");
	}
	let policy = r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: long, namespace: default}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gw}]
  idleTimeout: 8h
  halfCloseTimeout: 0s
  allowFrom: [10.0.0.0/8]
"#;
	let ([web, pg, sni, dns], st) = render(policy, Features::default());
	assert_eq!((pg["idle_timeout"].as_str(), pg["half_close_timeout"].as_str()), (Some("28800s"), Some("0s")), "{pg}");
	assert_eq!((sni["idle_timeout"].as_str(), sni["half_close_timeout"].as_str()), (Some("28800s"), Some("0s")), "passthrough: {sni}");
	assert!(web.get("idle_timeout").is_none(), "not on http rules (global.http.timeouts): {web}");
	assert!(dns.get("idle_timeout").is_none(), "not on UDP (udp_idle_secs): {dns}");
	assert!(cond(&st[0].conds, "Accepted").status);
	let c = cond(&st[0].conds, policy::RELAY_CONDITION);
	assert_eq!((c.status, c.reason.as_str()), (true, "Applied"));
	// on a Service: only the L4 rules sending to it; a policy on an HTTP Service gets no relay condition
	let on_db = r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: db, namespace: default}
spec:
  targetRefs: [{group: "", kind: Service, name: db}]
  idleTimeout: 1500ms
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: web, namespace: default}
spec:
  targetRefs: [{group: "", kind: Service, name: web}]
  idleTimeout: 10m
"#;
	let ([web, pg, sni, _], st) = render(on_db, Features::default());
	assert_eq!(pg["idle_timeout"], "1500ms");
	assert!(pg.get("half_close_timeout").is_none());
	assert!(sni.get("idle_timeout").is_none() && web.get("idle_timeout").is_none());
	let web_st = st.iter().find(|s| s.name == "web").unwrap();
	assert!(web_st.conds.iter().all(|c| c.kind != policy::RELAY_CONDITION), "{:?}", web_st.conds);
	// two policies on the listener: the older one wins, the newer one is not said to be applied
	let two = r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: first, namespace: default, creationTimestamp: "2026-01-01T00:00:00Z"}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gw, sectionName: pg}]
  idleTimeout: 2h
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {name: second, namespace: default, creationTimestamp: "2026-02-01T00:00:00Z"}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gw, sectionName: pg}]
  idleTimeout: 3h
"#;
	let ([_, pg, _, _], st) = render(two, Features::default());
	assert_eq!(pg["idle_timeout"], "7200s");
	let relay = |name: &str| st.iter().find(|s| s.name == name).unwrap().conds.iter().any(|c| c.kind == policy::RELAY_CONDITION);
	assert!(relay("first") && !relay("second"));
	// an rproxy before v0.4.20: not sent (it would refuse the rule set), the rest of the policy applies
	let old = Features { tcp_idle_timeout: false, ..Features::default() };
	let ([_, pg, sni, _], st) = render(policy, old);
	assert!(pg.get("idle_timeout").is_none() && sni.get("half_close_timeout").is_none(), "{pg}");
	assert_eq!(pg["allow_from"], json!(["10.0.0.0/8"]));
	assert!(cond(&st[0].conds, "Accepted").status);
	let c = cond(&st[0].conds, policy::RELAY_CONDITION);
	assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedRproxy"));
	assert!(c.message.contains("tcp_idle_timeout"), "{}", c.message);
	// wrong values: the policy is not used
	for bad in ["idleTimeout: 500ms", "idleTimeout: soon", "idleTimeout: 9000h", "halfCloseTimeout: 1ms"] {
		let wrong =
			if bad.starts_with("half") { policy.replace("halfCloseTimeout: 0s", bad) } else { policy.replace("idleTimeout: 8h", bad) };
		let ([_, pg, _, _], st) = render(&wrong, Features::default());
		let c = cond(&st[0].conds, "Accepted");
		assert_eq!((c.status, c.reason.as_str()), (false, "Invalid"), "{bad}");
		let field = bad.split(':').next().unwrap();
		assert!(c.message.contains(field), "{bad}: {}", c.message);
		assert!(pg.get("allow_from").is_none(), "{bad}: an invalid policy is not used");
	}
}

#[test]
fn proxy_protocol_on_tcp_rules() {
	let class = |spec: &str| {
		format!(
			r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata: {{name: rproxy}}
spec:
  controllerName: rproxy.max3584.net/gateway-controller
  parametersRef: {{group: rproxy.max3584.net, kind: RproxyGatewayParameters, name: rproxy-default, namespace: rproxy-gateway-system}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyGatewayParameters
metadata: {{name: rproxy-default, namespace: rproxy-gateway-system}}
spec: {spec}
"#
		)
	};
	let gateway = gw(r#"  - {name: web, port: 80, protocol: HTTP, hostname: a.example.com}
  - {name: web2, port: 80, protocol: HTTP, hostname: b.example.com}
  - {name: pg, port: 5432, protocol: TCP}
  - {name: other, port: 6000, protocol: TCP}
  - {name: dns, port: 53, protocol: UDP}"#);
	let routes = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: web, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: pg, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: pg}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {name: other, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: other}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: UDPRoute
metadata: {name: dns, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: dns}]
  rules: [{backendRefs: [{name: db, port: 5432}]}]
"#;
	let render = |class_spec: &str, extra: &str, opts: &Options| {
		let w = world(&format!("{BASE}{L4_BASE}{}{}{routes}{extra}", class(class_spec), gateway));
		render_gateway(&w, &w.gateways[0], opts)
	};
	let pp = |p: &GatewayPlan, proto: &str, port: u16| {
		p.rules_json().iter().find(|r| r["protocol"] == proto && r["listen_port"] == port).map(|r| r["proxy_protocol"].clone())
	};
	let want = json!({"from": ["10.0.0.0/8"], "required": true});

	// every TCP port by default, never UDP
	let p = render("{proxyProtocol: {from: [10.0.0.0/8]}}", "", &Options::default());
	assert!(p.accepted(), "{:?}", p.conds);
	assert_eq!(pp(&p, "tcp", 80), Some(want.clone()));
	assert_eq!(pp(&p, "tcp", 5432), Some(want.clone()));
	assert_eq!(pp(&p, "tcp", 6000), Some(want.clone()));
	assert_eq!(pp(&p, "udp", 53), Some(Value::Null));
	let c = cond(&p.conds, proxy_protocol::CONDITION);
	assert!(c.status && c.reason == "Applied" && c.message.contains("80, 5432, 6000"), "{c:?}");

	// named listeners: their ports only (web2 shares web's rule); UDP and unknown names are reported
	let p = render(
		"{proxyProtocol: {from: [10.0.0.0/8, 192.0.2.7], required: false, listeners: [web2, pg, dns, nope]}}",
		"",
		&Options::default(),
	);
	let want2 = json!({"from": ["10.0.0.0/8", "192.0.2.7"], "required": false});
	assert_eq!(pp(&p, "tcp", 80), Some(want2.clone()), "one port is one rule");
	assert_eq!(pp(&p, "tcp", 5432), Some(want2));
	assert_eq!(pp(&p, "tcp", 6000), Some(Value::Null));
	assert_eq!(pp(&p, "udp", 53), Some(Value::Null));
	let c = cond(&p.conds, proxy_protocol::CONDITION);
	assert!(!c.status && c.reason == "InvalidListeners", "{c:?}");
	assert!(c.message.contains("no listener nope") && c.message.contains("dns: UDP") && c.message.contains("80, 5432"), "{c:?}");
	assert!(p.accepted(), "the Gateway is still accepted");

	// an rproxy without features.proxy_protocol_in: nothing sent, the condition says so
	let old = Options { features: Features { proxy_protocol_in: false, ..Default::default() }, ..Default::default() };
	let p = render("{proxyProtocol: {from: [10.0.0.0/8]}}", "", &old);
	assert!(p.rules_json().iter().all(|r| r.get("proxy_protocol").is_none()));
	let c = cond(&p.conds, proxy_protocol::CONDITION);
	assert!(!c.status && c.reason == "UnsupportedRproxy" && c.message.contains("proxy_protocol_in"), "{c:?}");

	// without proxyProtocol: no condition, nothing sent
	let p = render("{replicas: 1}", "", &Options::default());
	assert!(status::get(&p.conds, proxy_protocol::CONDITION).is_none());
	assert!(p.rules_json().iter().all(|r| r.get("proxy_protocol").is_none()));

	// a Gateway's own proxyProtocol: only where the class's policy opens it
	let reference = "  infrastructure: {parametersRef: {group: rproxy.max3584.net, kind: RproxyGatewayParameters, name: web}}\n";
	let own = r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyGatewayParameters
metadata: {name: web, namespace: default}
spec: {proxyProtocol: {from: [172.16.0.0/12], listeners: [pg]}}
"#;
	let render_own = |class_spec: &str| {
		let g = gateway.replace("  listeners:\n", &format!("{reference}  listeners:\n"));
		let w = world(&format!("{BASE}{L4_BASE}{}{g}{routes}{own}", class(class_spec)));
		render_gateway(&w, &w.gateways[0], &Options::default())
	};
	let p = render_own("{proxyProtocol: {from: [10.0.0.0/8]}}");
	assert!(!p.accepted());
	assert!(cond(&p.conds, "Accepted").message.contains("spec.proxyProtocol: not allowed by the GatewayClass"), "{:?}", p.conds);
	// the class's own keeps applying (a Gateway that keeps its rproxy still gets its rule set)
	assert_eq!(pp(&p, "tcp", 80), Some(want.clone()));
	let p = render_own("{replicas: 1}");
	assert!(p.rules_json().iter().all(|r| r.get("proxy_protocol").is_none()), "no class proxyProtocol to fall back on");
	let p = render_own("{proxyProtocol: {from: [10.0.0.0/8]}, policy: {gatewayOverrides: [proxyProtocol]}}");
	assert!(p.accepted(), "{:?}", p.conds);
	assert_eq!(pp(&p, "tcp", 5432), Some(json!({"from": ["172.16.0.0/12"], "required": true})), "the Gateway's replaces the class's");
	assert_eq!(pp(&p, "tcp", 80), Some(Value::Null));
}

/// One tenant's bad value (a regular expression rproxy cannot compile, a header value with CR/LF,
/// a malformed RproxyMiddleware) leaves out that route only: the other routes on the shared port go on (#92).
#[test]
fn one_route_with_a_bad_value_leaves_the_port_up() {
	let (crt, key) = crate::pem::tests::pair("example.com");
	let secret = format!(
		"\n---\napiVersion: v1\nkind: Secret\nmetadata: {{name: cert, namespace: default}}\ntype: kubernetes.io/tls\nstringData:\n  tls.crt: |\n{}\n  tls.key: |\n{}\n",
		indent(&crt),
		indent(&key)
	);
	let routes = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: good, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [good.example.com]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: regex, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{path: {type: RegularExpression, value: "/a("}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: header, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - matches: [{headers: [{type: RegularExpression, name: x-a, value: "[z"}]}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: inject, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - filters: [{type: RequestHeaderModifier, requestHeaderModifier: {set: [{name: x-a, value: "1\r\nx-evil: 1"}]}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyMiddleware
metadata: {name: two, namespace: default}
spec: {headers: {}, retry: {attempts: 2}}
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyMiddleware
metadata: {name: unknown-field, namespace: default}
spec: {retry: {attempts: 2, bogus: true}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: field, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: unknown-field}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: mw, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: two}}]
      backendRefs: [{name: web, port: 80}]
"#;
	let yaml =
		format!("{BASE}{secret}{}{routes}", gw("  - {name: https, port: 443, protocol: HTTPS, tls: {certificateRefs: [{name: cert}]}}"));
	let p = plan(&yaml);
	let rules = p.rules_json();
	let rule = rules.iter().find(|r| r["listen_port"] == 443).expect("the port is still served");
	let names: Vec<&str> = rule["http"]["routes"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
	assert_eq!(names, ["default/good/r0/m0/h0"]);
	let text = serde_json::to_string(rule).unwrap();
	assert!(!text.contains("x-evil") && !text.contains("/a("), "{text}");
	for bad in ["regex", "header", "inject", "mw", "field"] {
		let parent = p.parents.iter().find(|x| x.name == bad).unwrap();
		let c = cond(&parent.conds, "Accepted");
		assert_eq!((c.status, c.reason.as_str()), (false, "UnsupportedValue"), "{bad}: {c:?}");
	}
	assert!(cond(&p.parents.iter().find(|x| x.name == "good").unwrap().conds, "Accepted").status);
	assert!(p.listeners[0].conds.iter().all(|c| c.kind != "Accepted" || c.status));
}

/// Hostnames of more specific listeners (a ListenerSet's) become `!Host` terms: past rproxy's limit
/// of matchers in one expression the route is left out, not the port.
#[test]
fn too_many_terms_leave_out_the_route() {
	let mut listeners = String::from("  - {name: any, port: 80, protocol: HTTP}\n");
	for i in 0..300 {
		listeners.push_str(&format!("  - {{name: h{i}, port: 80, protocol: HTTP, hostname: h{i}.example.com}}\n"));
	}
	let routes = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: wide, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: any}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: narrow, namespace: default}
spec:
  parentRefs: [{name: gw, sectionName: h1}]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#;
	let p = plan(&format!("{BASE}{}{routes}", gw(listeners.trim_end())));
	let rules = p.rules_json();
	let names: Vec<&str> = rules[0]["http"]["routes"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
	assert_eq!(names, ["default/narrow/r0/m0/h0"]);
	let wide = p.parents.iter().find(|x| x.name == "wide").unwrap();
	let c = cond(&wide.conds, "Accepted");
	assert!(!c.status && c.message.contains("more than 256"), "{c:?}");
}

/// An RproxyMiddleware using what the rproxy pods do not take yet (an older rproxy) is refused on
/// its route, not sent: rproxy would refuse the whole set (#95).
#[test]
fn rproxy_middleware_fields_follow_the_pods() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: rproxy.max3584.net/v1alpha1
kind: RproxyMiddleware
metadata: {name: auth, namespace: default}
spec: {forward_auth: {service: r0, path: /check}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: auth, namespace: default}
spec:
  parentRefs: [{name: gw}]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: auth}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: plain, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [plain.example.com]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#
	);
	let w = world(&yaml);
	let new = render_gateway(&w, &w.gateways[0], &Options::default());
	assert!(cond(&new.parents.iter().find(|p| p.name == "auth").unwrap().conds, "Accepted").status);
	let old = Options { features: Features { fa_service: false, ..Default::default() }, ..Default::default() };
	let p = render_gateway(&w, &w.gateways[0], &old);
	let c = cond(&p.parents.iter().find(|p| p.name == "auth").unwrap().conds, "Accepted");
	assert!(!c.status && c.message.contains("forward_auth service"), "{c:?}");
	assert!(cond(&p.parents.iter().find(|p| p.name == "plain").unwrap().conds, "Accepted").status);
	let text = serde_json::to_string(&p.rules_json()).unwrap();
	assert!(!text.contains("forward_auth") && text.contains("plain.example.com"), "{text}");
}

/// The GatewayClass `rproxy` with parameters whose spec is `spec` (in the controller's namespace).
fn class_with(spec: &str) -> String {
	format!(
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata: {{name: rproxy}}
spec:
  controllerName: rproxy.max3584.net/gateway-controller
  parametersRef: {{group: rproxy.max3584.net, kind: RproxyGatewayParameters, name: rproxy-default, namespace: rproxy-gateway-system}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyGatewayParameters
metadata: {{name: rproxy-default, namespace: rproxy-gateway-system}}
spec: {spec}
"#
	)
}

/// An RproxyMiddleware names services of its own route only: another tenant's service on the shared
/// port is refused (the route is left out), the route's own rules are rewritten to their rproxy names,
/// and a rule without a backend answers 500 instead of making rproxy refuse the set (#94).
#[test]
fn rproxy_middleware_services_stay_in_the_route() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP, allowedRoutes: {namespaces: {from: All}}}"),
		r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: api, namespace: other}
spec:
  parentRefs: [{name: gw, namespace: default}]
  hostnames: [api.example.com]
  rules: [{backendRefs: [{name: api, port: 8000}]}]
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: steal, namespace: default}
spec: {mirror: {service: other/api/r0}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: pages, namespace: default}
spec: {errors: {status: ["500-599"], service: pages, path: /error.html}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: auth, namespace: default}
spec: {forward_auth: {service: r1, path: /check}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: thief, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [thief.example.com]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: steal}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: site, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [site.example.com]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: pages}}]
      backendRefs: [{name: web, port: 80}]
    - name: pages
      matches: [{path: {type: PathPrefix, value: /error}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: guarded, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [guarded.example.com]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: auth}}]
      backendRefs: [{name: web, port: 80}]
    - matches: [{path: {type: PathPrefix, value: /auth}}]
      backendRefs: [{name: missing, port: 80}]
"#
	);
	let p = plan(&yaml);
	let accepted = |name: &str| cond(&p.parents.iter().find(|x| x.name == name).unwrap().conds, "Accepted").clone();
	let c = accepted("thief");
	assert!(!c.status && c.message.contains("mirror.service \"other/api/r0\": only this route's own rules"), "{c:?}");
	let http = &p.rules_json()[0]["http"];
	let text = serde_json::to_string(http).unwrap();
	assert!(!text.contains("thief.example.com") && text.contains("api.example.com"), "{text}");
	// the route's own rule, by its name
	assert!(accepted("site").status);
	let mws = http["middlewares"].as_object().unwrap();
	assert!(mws.values().any(|m| m["errors"]["service"] == "default/site/r1"), "{mws:?}");
	// a rule without a backend: its name answers 500 (the auth fails closed)
	assert!(accepted("guarded").status);
	assert!(mws.values().any(|m| m["forward_auth"]["service"] == "default/guarded/r1"), "{mws:?}");
	assert_eq!(http["services"]["default/guarded/r1"]["servers"], json!([{"status": 500}]));
}

/// URLs rproxy calls out to (`forward_auth.address`, `oidc.issuer`) and the kinds tenants' RproxyMiddlewares
/// may use follow the GatewayClass's `policy.middlewares` (by default no URL out); middlewares migrated from
/// Traefik (the administrator's) only with `applyToMigrated` (#94).
#[test]
fn middleware_urls_out_follow_the_class() {
	let routes = format!(
		"{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: ext, namespace: default}
spec: {forward_auth: {address: "http://auth.example.com/check"}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: ext, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [ext.example.com]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: ext}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: traefik.io/v1alpha1
kind: Middleware
metadata: {name: fa, namespace: default}
spec: {forwardAuth: {address: "http://auth.example.com/verify"}}
---
apiVersion: traefik.io/v1alpha1
kind: IngressRoute
metadata: {name: legacy, namespace: default}
spec:
  entryPoints: [web]
  routes:
    - match: Host(`legacy.example.com`)
      middlewares: [{name: fa}]
      services: [{name: web, port: 80}]
"#
	);
	let run = |class: &str| {
		let w = world(&format!("{BASE}{class}{routes}"));
		render_gateway(&w, &w.gateways[0], &migrate_opts())
	};
	let accepted = |p: &GatewayPlan| cond(&p.parents.iter().find(|x| x.name == "ext").unwrap().conds, "Accepted").clone();
	// by default: refused, and the migrated route is left out (not sent without its auth)
	let p = run("");
	let c = accepted(&p);
	// by default: a tenant's RproxyMiddleware is refused; the migrated (administrator's) middleware keeps its URL
	assert!(!c.status && c.message.contains("forward_auth.address") && c.message.contains("outboundHosts"), "{c:?}");
	let text = serde_json::to_string(&p.rules_json()).unwrap();
	assert!(!text.contains("http://auth.example.com/check") && !text.contains("ext.example.com"), "{text}");
	assert!(text.contains("http://auth.example.com/verify") && text.contains("legacy.example.com"), "{text}");
	// allowed by the class
	let p = run(&class_with("{policy: {middlewares: {outboundHosts: [auth.example.com]}}}"));
	assert!(accepted(&p).status, "{:?}", accepted(&p));
	let text = serde_json::to_string(&p.rules_json()).unwrap();
	assert!(text.contains("http://auth.example.com/check") && text.contains("legacy.example.com"), "{text}");
	// another host is not
	let p = run(&class_with("{policy: {middlewares: {outboundHosts: [\"*.internal\"]}}}"));
	assert!(!accepted(&p).status);
	// applyToMigrated: the migrated middleware follows outboundHosts too, and its route is left out (not served without its auth)
	let p = run(&class_with("{policy: {middlewares: {applyToMigrated: true}}}"));
	let text = serde_json::to_string(&p.rules_json()).unwrap();
	assert!(!text.contains("auth.example.com") && !text.contains("legacy.example.com"), "{text}");
	assert!(p.notes.iter().any(|n| n.contains("IngressRoute default/legacy") && n.contains("outboundHosts")), "{:?}", p.notes);
	let p = run(&class_with("{policy: {middlewares: {applyToMigrated: true, outboundHosts: [auth.example.com]}}}"));
	assert!(serde_json::to_string(&p.rules_json()).unwrap().contains("legacy.example.com"));
	// a kind the class does not allow (tenants only, without applyToMigrated)
	let p = run(&class_with("{policy: {middlewares: {allowedKinds: [headers], outboundHosts: [\"*\"]}}}"));
	assert!(accepted(&p).message.contains("allowedKinds"), "{:?}", accepted(&p));
	assert!(serde_json::to_string(&p.rules_json()).unwrap().contains("legacy.example.com"));
	// a policy that names no kind of rproxy makes the class's parameters invalid
	let p = run(&class_with("{policy: {middlewares: {allowedKinds: [nope]}}}"));
	assert!(cond(&p.conds, "Accepted").message.contains("allowedKinds: nope"), "{:?}", p.conds);
}

/// A GRPCRoute's RproxyMiddleware names its own rules too, written as `r<i>`, a rule's name or the
/// prefixed rproxy name (`grpc:<ns>/<route>/r<i>`): all become the route's `grpc:` service, apart from
/// an HTTPRoute of the same name (#94).
#[test]
fn grpc_route_middlewares_name_their_own_rules() {
	let yaml = format!(
		"{BASE}{}{}",
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: pages, namespace: default}
spec: {errors: {status: ["500-599"], service: "grpc:default/grpc/r1", path: /error}}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: copy, namespace: default}
spec: {mirror: {service: shadow}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: GRPCRoute
metadata: {name: grpc, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [grpc.example.com]
  rules:
    - matches: [{method: {service: echo.Echo}}]
      filters:
        - {type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: pages}}
        - {type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: copy}}
      backendRefs: [{name: web, port: 80}]
    - name: shadow
      matches: [{method: {service: shadow.Shadow}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: grpc, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [web.example.com]
  rules:
    - backendRefs: [{name: web, port: 80}]
    - backendRefs: [{name: web, port: 80}]
"#
	);
	let p = plan(&yaml);
	for x in &p.parents {
		assert!(cond(&x.conds, "Accepted").status, "{}: {:?}", x.name, x.conds);
	}
	let http = &p.rules_json()[0]["http"];
	let mws = http["middlewares"].as_object().unwrap();
	assert!(mws.values().any(|m| m["errors"]["service"] == "grpc:default/grpc/r1"), "{mws:?}");
	assert!(mws.values().any(|m| m["mirror"]["service"] == "grpc:default/grpc/r1"), "{mws:?}");
	assert!(http["services"].get("grpc:default/grpc/r1").is_some());
	// an HTTPRoute cannot write the GRPCRoute's names
	let yaml = yaml.replace("kind: GRPCRoute\nmetadata: {name: grpc", "kind: GRPCRoute\nmetadata: {name: other").replace(
		"rules:\n    - backendRefs: [{name: web, port: 80}]",
		"rules:\n    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: pages}}]\n      backendRefs: [{name: web, port: 80}]",
	);
	let p = plan(&yaml);
	let http_route = p.parents.iter().find(|x| x.kind == RouteKind::Http).unwrap();
	let c = cond(&http_route.conds, "Accepted");
	assert!(!c.status && c.message.contains("only this route's own rules"), "{c:?}");
}

/// While the GatewayClass's parameters are invalid (the Gateway keeps running), no RproxyMiddleware or
/// migrated middleware is taken: a mistake elsewhere in the class must not open its policy (#94).
#[test]
fn invalid_class_parameters_refuse_tenant_middlewares() {
	let yaml = format!(
		"{BASE}{}{}{}",
		class_with("{pod: {labels: {app.kubernetes.io/x: v}}, policy: {middlewares: {allowedKinds: [headers]}}}"),
		gw("  - {name: http, port: 80, protocol: HTTP}"),
		r#"
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {name: limit, namespace: default}
spec: {rate_limit: {average: 10}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: limited, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [limited.example.com]
  rules:
    - filters: [{type: ExtensionRef, extensionRef: {group: rproxy.max3584.net, kind: RproxyMiddleware, name: limit}}]
      backendRefs: [{name: web, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: plain, namespace: default}
spec:
  parentRefs: [{name: gw}]
  hostnames: [plain.example.com]
  rules: [{backendRefs: [{name: web, port: 80}]}]
"#
	);
	let w = world(&yaml);
	let p = render_gateway(&w, &w.gateways[0], &Options::default());
	assert!(!cond(&p.conds, "Accepted").status, "the class's parameters are invalid: {:?}", p.conds);
	let c = cond(&p.parents.iter().find(|x| x.name == "limited").unwrap().conds, "Accepted");
	assert!(!c.status && c.message.contains("parameters are invalid"), "{c:?}");
	let text = serde_json::to_string(&p.rules_json()).unwrap();
	assert!(!text.contains("rate_limit") && !text.contains("limited.example.com"), "{text}");
	assert!(text.contains("plain.example.com"), "{text}");
}

/// Gateway API v1.7 `GatewayRouteHostnameIntersectionPrecedence`: routes meeting a listener in the
/// same host name are ordered by the route's own host name (exact before wildcard, the longer
/// wildcard first) before paths and age.
#[test]
fn route_hostname_precedence_over_the_intersection() {
	// host "": the route names no host
	let route = |name: &str, created: &str, host: &str, path: &str| {
		let hostnames = if host.is_empty() { "[]".to_string() } else { format!("[\"{host}\"]") };
		format!(
			r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: {name}, namespace: default, creationTimestamp: "{created}"}}
spec:
  parentRefs: [{{name: gw}}]
  hostnames: {hostnames}
  rules: [{{matches: [{{path: {{type: PathPrefix, value: {path}}}}}], backendRefs: [{{name: web, port: 80}}]}}]
"#
		)
	};
	// listener "": the listener names no host
	let order = |listener: &str, routes: &str| -> Vec<String> {
		let hostname = if listener.is_empty() { String::new() } else { format!(", hostname: \"{listener}\"") };
		let yaml = format!("{BASE}{}{routes}", gw(&format!("  - {{name: http, port: 80, protocol: HTTP{hostname}}}")));
		let p = plan(&yaml);
		let rules = p.rules_json();
		let mut routes: Vec<(i64, String)> = rules[0]["http"]["routes"]
			.as_array()
			.unwrap()
			.iter()
			.map(|r| (r["priority"].as_i64().unwrap(), r["name"].as_str().unwrap().split('/').nth(1).unwrap().to_string()))
			.collect();
		routes.sort_by_key(|a| std::cmp::Reverse(a.0));
		routes.into_iter().map(|(_, n)| n).collect()
	};
	// the exact route wins over the older wildcard route, despite the wildcard's longer prefix
	let exact = format!(
		"{}{}",
		route("wc-older", "2026-01-01T00:00:00Z", "*.example.com", "/path/prefix"),
		route("exact-newer", "2026-01-02T00:00:00Z", "abc.example.com", "/path")
	);
	assert_eq!(order("abc.example.com", &exact), ["exact-newer", "wc-older"]);
	// the longer wildcard wins over the shorter one
	let wildcards = format!(
		"{}{}",
		route("short-older", "2026-01-01T00:00:00Z", "*.com", "/path/prefix"),
		route("long-newer", "2026-01-02T00:00:00Z", "*.example.com", "/path")
	);
	assert_eq!(order("*.example.com", &wildcards), ["long-newer", "short-older"]);
	// different names after the intersection: the more specific name first, as before
	assert_eq!(order("*.example.com", &exact), ["exact-newer", "wc-older"]);
	let wc_listener = format!(
		"{}{}",
		route("exact-older", "2026-01-01T00:00:00Z", "abc.example.com", "/"),
		route("wc-newer", "2026-01-02T00:00:00Z", "*.example.com", "/path/prefix")
	);
	assert_eq!(order("*.example.com", &wc_listener), ["exact-older", "wc-newer"]);
	// a route naming no host counts as naming the listener's name: against a route naming that name,
	// paths and age decide as before (not always last)
	let none = |path_none: &str, path_exact: &str| {
		format!(
			"{}{}",
			route("none-older", "2026-01-01T00:00:00Z", "", path_none),
			route("exact-newer", "2026-01-02T00:00:00Z", "abc.example.com", path_exact)
		)
	};
	assert_eq!(order("abc.example.com", &none("/path/prefix", "/path")), ["none-older", "exact-newer"], "the longer prefix");
	assert_eq!(order("abc.example.com", &none("/path", "/path/prefix")), ["exact-newer", "none-older"], "the longer prefix");
	assert_eq!(order("abc.example.com", &none("/path", "/path")), ["none-older", "exact-newer"], "the older route");
	// and before a wildcard the listener narrows
	let none_wc = format!(
		"{}{}",
		route("wc-older", "2026-01-01T00:00:00Z", "*.example.com", "/path/prefix"),
		route("none-newer", "2026-01-02T00:00:00Z", "", "/path")
	);
	assert_eq!(order("abc.example.com", &none_wc), ["none-newer", "wc-older"]);
	// a listener naming no host: nothing is narrowed, the order is as before (host name, then path, then age)
	let same = format!(
		"{}{}",
		route("wc-a-older", "2026-01-01T00:00:00Z", "*.example.com", "/path/prefix"),
		route("wc-b-newer", "2026-01-02T00:00:00Z", "*.example.com", "/path")
	);
	assert_eq!(order("", &same), ["wc-a-older", "wc-b-newer"]);
	assert_eq!(order("", &none("/path/prefix", "/path")), ["exact-newer", "none-older"], "a host name before any host");
	assert_eq!(order("", &exact), ["exact-newer", "wc-older"]);
}

/// The same for TLSRoutes: rproxy takes the route written first of the same name, so the route
/// naming the listener's name itself goes first, then the longer wildcard, then the oldest.
#[test]
fn tls_route_hostname_precedence_over_the_intersection() {
	let route = |name: &str, created: &str, hosts: &str, backend: &str| {
		format!(
			r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: TLSRoute
metadata: {{name: {name}, namespace: default, creationTimestamp: "{created}"}}
spec:
  parentRefs: [{{name: gw}}]
  hostnames: {hosts}
  rules: [{{backendRefs: [{{name: {backend}, port: 443}}]}}]
"#
		)
	};
	let services = r#"
---
apiVersion: v1
kind: Service
metadata: {name: one, namespace: default}
spec: {clusterIP: 10.96.0.1, ports: [{port: 443}]}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: one-1, namespace: default, labels: {kubernetes.io/service-name: one}}
addressType: IPv4
ports: [{port: 8443}]
endpoints: [{addresses: [10.0.4.1]}]
---
apiVersion: v1
kind: Service
metadata: {name: two, namespace: default}
spec: {clusterIP: 10.96.0.2, ports: [{port: 443}]}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: two-1, namespace: default, labels: {kubernetes.io/service-name: two}}
addressType: IPv4
ports: [{port: 8443}]
endpoints: [{addresses: [10.0.4.2]}]
"#;
	let routes = |listener: &str, routes: &str| -> serde_json::Value {
		let yaml = format!(
			"{BASE}{services}{}{routes}",
			gw(&format!("  - {{name: tls, port: 443, protocol: TLS, hostname: \"{listener}\", tls: {{mode: Passthrough}}}}"))
		);
		let w = world(&yaml);
		let opts = Options { features: Features { tls_route_targets: false, ..Default::default() }, ..Default::default() };
		let p = render_gateway(&w, &w.gateways[0], &opts);
		let rules = p.rules_json();
		json!(
			rules[0]["tls"]["routes"].as_array().unwrap().iter().map(|r| json!([r["server_names"], r["remote_addr"]])).collect::<Vec<_>>()
		)
	};
	// an older wildcard route and a newer exact one (names before: the older first)
	let exact = format!(
		"{}{}",
		route("a-wc-older", "2026-01-01T00:00:00Z", r#"["*.example.com"]"#, "one"),
		route("b-exact-newer", "2026-01-02T00:00:00Z", r#"["abc.example.com"]"#, "two")
	);
	assert_eq!(routes("abc.example.com", &exact), json!([[["abc.example.com"], "10.96.0.2"], [["abc.example.com"], "10.96.0.1"]]));
	let wildcards = format!(
		"{}{}",
		route("a-short-older", "2026-01-01T00:00:00Z", r#"["*.com"]"#, "one"),
		route("b-long-newer", "2026-01-02T00:00:00Z", r#"["*.example.com"]"#, "two")
	);
	assert_eq!(routes("*.example.com", &wildcards), json!([[["**.example.com"], "10.96.0.2"], [["**.example.com"], "10.96.0.1"]]));
	// a route's own names stay together; only the name the listener narrows it to goes apart
	let mixed = format!(
		"{}{}",
		route("a-mixed", "2026-01-01T00:00:00Z", r#"["a.example.com", "x.example.com", "*.com"]"#, "one"),
		route("b-own", "2026-01-02T00:00:00Z", r#"["*.example.com"]"#, "two")
	);
	assert_eq!(
		routes("*.example.com", &mixed),
		json!([[["a.example.com", "x.example.com"], "10.96.0.1"], [["**.example.com"], "10.96.0.2"], [["**.example.com"], "10.96.0.1"]])
	);
	// a route naming no host counts as naming the listener's name: the older route of the two
	let none = format!(
		"{}{}",
		route("b-none-older", "2026-01-01T00:00:00Z", "[]", "one"),
		route("a-exact-newer", "2026-01-02T00:00:00Z", r#"["abc.example.com"]"#, "two")
	);
	assert_eq!(routes("abc.example.com", &none), json!([[["abc.example.com"], "10.96.0.1"], [["abc.example.com"], "10.96.0.2"]]));
	// two listeners on one port: a name the more specific listener narrows a route to goes before the
	// same name another route names itself on the wildcard listener (the name goes to the specific listener)
	let yaml = format!(
		r#"{BASE}{services}{}
---
apiVersion: gateway.networking.k8s.io/v1
kind: TLSRoute
metadata: {{name: a-on-wc-older, namespace: default, creationTimestamp: "2026-01-01T00:00:00Z"}}
spec:
  parentRefs: [{{name: gw, sectionName: wc}}]
  hostnames: [abc.example.com]
  rules: [{{backendRefs: [{{name: one, port: 443}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TLSRoute
metadata: {{name: b-on-exact-newer, namespace: default, creationTimestamp: "2026-01-02T00:00:00Z"}}
spec:
  parentRefs: [{{name: gw, sectionName: exact}}]
  hostnames: ["*.example.com"]
  rules: [{{backendRefs: [{{name: two, port: 443}}]}}]
"#,
		gw(r#"  - {name: wc, port: 443, protocol: TLS, hostname: "*.example.com", tls: {mode: Passthrough}}
  - {name: exact, port: 443, protocol: TLS, hostname: abc.example.com, tls: {mode: Passthrough}}"#)
	);
	let w = world(&yaml);
	let opts = Options { features: Features { tls_route_targets: false, ..Default::default() }, ..Default::default() };
	let p = render_gateway(&w, &w.gateways[0], &opts);
	let rules = p.rules_json();
	let got: Vec<_> = rules[0]["tls"]["routes"].as_array().unwrap().iter().map(|r| json!([r["server_names"], r["remote_addr"]])).collect();
	assert_eq!(json!(got), json!([[["abc.example.com"], "10.96.0.2"], [["abc.example.com"], "10.96.0.1"]]));
}

/// Listeners of one port are compared by their filters as built: a Gateway's and a ListenerSet's listener
/// with the same list, where only the Gateway may reach the ExternalAuth Service (a ReferenceGrant from
/// Gateways), cannot share one `pre_routing`.
#[test]
fn listener_filters_compared_as_built() {
	let f = "filters: {requests: [{type: ExternalAuth, externalAuth: {protocol: HTTP, backendRef: {name: api, namespace: other, port: 8000}, http: {}}}]}";
	let yaml = format!(
		r#"{BASE}
---
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {{name: gateways, namespace: other}}
spec:
  from: [{{group: gateway.networking.k8s.io, kind: Gateway, namespace: default}}]
  to: [{{group: "", kind: Service}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default}}
spec:
  gatewayClassName: rproxy
  allowedListeners: {{namespaces: {{from: Same}}}}
  listeners:
    - {{name: main, port: 8080, protocol: HTTP, hostname: gw.example.com, {f}}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: ListenerSet
metadata: {{name: ls, namespace: default}}
spec:
  parentRef: {{name: gw}}
  listeners:
    - {{name: set, port: 8080, protocol: HTTP, hostname: set.example.com, {f}}}
"#
	);
	let p = plan_pre_routing(&yaml);
	let c = cond(&p.listeners[0].conds, "Accepted");
	assert!(!c.status && c.message.contains("do not all have the same filters.requests"), "{}", c.message);
	let set = &p.listener_sets[0].listeners[0];
	assert!(!cond(&set.conds, "Accepted").status, "{:?}", set.conds);
	assert_eq!(cond(&set.conds, "ResolvedRefs").reason, "RefNotPermitted");
	// on ports of their own, the Gateway's listener resolves and the ListenerSet's answers 500
	let apart = plan_pre_routing(&yaml.replace("{name: set, port: 8080", "{name: set, port: 8081"));
	assert!(cond(&apart.listeners[0].conds, "Accepted").status, "{:?}", apart.listeners[0].conds);
	let rules = apart.rules_json();
	let mw = |port: u16| rules.iter().find(|r| r["listen_port"] == port).unwrap()["http"]["middlewares"]["listener:f0"].clone();
	assert!(mw(8080).get("forward_auth").is_some() && mw(8081).get("respond").is_some());
}
