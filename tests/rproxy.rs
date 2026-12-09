//! The controller against a real rproxy (`RPROXY_BIN`, rproxy-api v0.4 with rule
//! sets): rendered rule sets are accepted as they are, traffic follows the
//! Gateway API semantics, and a restarted rproxy gets its set again.
//!
//! Skipped without `RPROXY_BIN` (fails instead with `RPROXY_TEST_REQUIRE=1`, as
//! in CI).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use rproxy_gateway::controller::provision::Endpoint;
use rproxy_gateway::controller::status::PodSync;
use rproxy_gateway::controller::{Applied, sync_pod};
use rproxy_gateway::render::{self, world::World};
use rproxy_gateway::rproxy::client::Client;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TOKEN: &str = "test-token-0123456789";
/// The UI's read-only token (docs/DESIGN-v0.4.x.md 4.): in the same token file, as the controller writes it.
const UI_TOKEN: &str = "ui-token-0123456789";

fn rproxy_bin() -> Option<PathBuf> {
	match std::env::var_os("RPROXY_BIN") {
		Some(p) => Some(PathBuf::from(p)),
		None if std::env::var("RPROXY_TEST_REQUIRE").as_deref() == Ok("1") => panic!("RPROXY_BIN is not set"),
		None => {
			eprintln!("RPROXY_BIN not set; skipped");
			None
		}
	}
}

/// `N` distinct free ports. The listeners are all held until every port is known: binding and
/// dropping one at a time can hand out the same port twice, and two listeners of the Gateway on one
/// port conflict (one rule fewer in the set).
fn free_ports<const N: usize>() -> [u16; N] {
	let held: Vec<std::net::TcpListener> = (0..N).map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap()).collect();
	std::array::from_fn(|i| held[i].local_addr().unwrap().port())
}

struct Rproxy {
	child: Child,
	api: u16,
	dir: PathBuf,
}

impl Rproxy {
	fn start(bin: &Path, dir: &Path, api: u16) -> Rproxy {
		Rproxy::start_with(bin, dir, api, false)
	}

	/// `freebind`: the token file says `allow_freebind: true` (rproxy v0.4.20, `features.control_limits`).
	fn start_with(bin: &Path, dir: &Path, api: u16, freebind: bool) -> Rproxy {
		Rproxy::start_allowing(bin, dir, api, rproxy_gateway::controller::bootstrap::FLEET_RULESETS, freebind)
	}

	/// The controller's token may change the rule sets under `allow_rulesets` (a managed Gateway's: its own set).
	fn start_allowing(bin: &Path, dir: &Path, api: u16, allow_rulesets: &str, freebind: bool) -> Rproxy {
		Rproxy::start_env(bin, dir, api, allow_rulesets, freebind, &[])
	}

	/// With more environment variables (`RPROXY_CONFIG`).
	fn start_env(bin: &Path, dir: &Path, api: u16, allow_rulesets: &str, freebind: bool, env: &[(&str, &Path)]) -> Rproxy {
		let tokens = dir.join("tokens.yaml");
		use rproxy_gateway::controller::bootstrap;
		std::fs::write(&tokens, bootstrap::token_file(TOKEN, allow_rulesets, freebind) + &bootstrap::ui_token_entry(UI_TOKEN)).unwrap();
		let log = std::fs::File::create(dir.join(format!("rproxy-{api}.log"))).unwrap();
		let child = Command::new(bin)
			.env("RPROXY_API_ADDR", "127.0.0.1")
			.env("RPROXY_API_PORT", api.to_string())
			.env("RPROXY_TOKEN_FILE", &tokens)
			.env("RPROXY_LOG_LEVEL", "info")
			.envs(env.iter().map(|(k, v)| (*k, *v)))
			.stdout(Stdio::from(log.try_clone().unwrap()))
			.stderr(Stdio::from(log))
			.spawn()
			.expect("start rproxy");
		Rproxy { child, api, dir: dir.to_path_buf() }
	}

	async fn wait(&self) {
		for _ in 0..100 {
			if tokio::net::TcpStream::connect(("127.0.0.1", self.api)).await.is_ok() {
				return;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		panic!("rproxy did not start: {}", std::fs::read_to_string(self.dir.join(format!("rproxy-{}.log", self.api))).unwrap_or_default());
	}
}

impl Drop for Rproxy {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

/// A backend answering with what it got: `<path>|<host>|<x-test header>`.
async fn echo_backend() -> u16 {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(async move {
		loop {
			let Ok((tcp, _)) = listener.accept().await else { continue };
			tokio::spawn(async move {
				let svc = hyper::service::service_fn(|req: hyper::Request<hyper::body::Incoming>| async move {
					let h = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
					let body = format!("{}|{}|{}", req.uri().path(), h("host"), h("x-test"));
					Ok::<_, std::convert::Infallible>(hyper::Response::new(http_body_util::Full::new(hyper::body::Bytes::from(body))))
				});
				let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(tcp), svc).await;
			});
		}
	});
	port
}

/// An HTTP auth server (Envoy's ext_authz over HTTP): 200 with `x-test: <path>` for
/// `authorization: allow`, 403 for anything else.
async fn auth_backend() -> u16 {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(async move {
		loop {
			let Ok((tcp, _)) = listener.accept().await else { continue };
			tokio::spawn(async move {
				let svc = hyper::service::service_fn(|req: hyper::Request<hyper::body::Incoming>| async move {
					let allowed = req.headers().get("authorization").is_some_and(|v| v == "allow");
					let resp = hyper::Response::builder()
						.status(if allowed { 200 } else { 403 })
						.header("x-test", format!("checked {}", req.uri().path()))
						.body(http_body_util::Full::new(hyper::body::Bytes::from("auth")))
						.unwrap();
					Ok::<_, std::convert::Infallible>(resp)
				});
				let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(tcp), svc).await;
			});
		}
	});
	port
}

/// A UDP echo.
async fn udp_echo() -> u16 {
	let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let port = sock.local_addr().unwrap().port();
	tokio::spawn(async move {
		let mut buf = [0u8; 2048];
		loop {
			if let Ok((n, from)) = sock.recv_from(&mut buf).await {
				let _ = sock.send_to(&buf[..n], from).await;
			}
		}
	});
	port
}

/// One HTTP/1.1 request over a plain connection: (status, headers + body text).
async fn get(port: u16, host: &str, path: &str) -> (u16, String) {
	get_with(port, host, path, "").await
}

/// `get` with more header lines (`extra`, each ending in CRLF).
async fn get_with(port: u16, host: &str, path: &str, extra: &str) -> (u16, String) {
	let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
	tcp.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n").as_bytes()).await.unwrap();
	let mut out = vec![];
	tcp.read_to_end(&mut out).await.unwrap();
	let text = String::from_utf8_lossy(&out).to_string();
	let status = text.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
	(status, text)
}

/// A control API request with a token: the status.
async fn api_status(port: u16, method: &str, path: &str, token: &str, body: &str) -> u16 {
	let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
	let req = format!(
		"{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
		body.len()
	);
	tcp.write_all(req.as_bytes()).await.unwrap();
	let mut out = vec![];
	tcp.read_to_end(&mut out).await.unwrap();
	String::from_utf8_lossy(&out).split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn indent(s: &str) -> String {
	s.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn rule_sets_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-e2e-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	let certs = dir.join("certs");
	std::fs::create_dir_all(&certs).unwrap();

	let backend = echo_backend().await;
	let auth = auth_backend().await;
	let udp = udp_echo().await;
	let [http_port, https_port, tcp_port, udp_port, api] = free_ports();
	let key = rcgen::KeyPair::generate().unwrap();
	let cert = rcgen::CertificateParams::new(vec!["secure.example.com".to_string()]).unwrap().self_signed(&key).unwrap();
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: default, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: auth, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: auth-1, namespace: default, labels: {{kubernetes.io/service-name: auth}}}}
addressType: IPv4
ports: [{{name: http, port: {auth}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: udp, namespace: default}}
spec: {{ports: [{{port: 53, protocol: UDP}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: udp-1, namespace: default, labels: {{kubernetes.io/service-name: udp}}}}
addressType: IPv4
ports: [{{port: {udp}, protocol: UDP}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: v1
kind: Secret
metadata: {{name: cert, namespace: default}}
stringData:
  tls.crt: |
{crt}
  tls.key: |
{key}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners:
    - {{name: http, port: {http_port}, protocol: HTTP}}
    - {{name: https, port: {https_port}, protocol: HTTPS, tls: {{certificateRefs: [{{name: cert}}]}}}}
    - {{name: tcp, port: {tcp_port}, protocol: TCP}}
    - {{name: udp, port: {udp_port}, protocol: UDP}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: web, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: http}}, {{name: gw, sectionName: https}}]
  hostnames: [web.example.com, secure.example.com]
  rules:
    - matches: [{{path: {{type: PathPrefix, value: /app}}}}]
      filters: [{{type: RequestHeaderModifier, requestHeaderModifier: {{set: [{{name: X-Test, value: added}}]}}}}]
      backendRefs: [{{name: echo, port: 80}}]
    - matches: [{{path: {{type: Exact, value: /old}}}}]
      filters: [{{type: RequestRedirect, requestRedirect: {{scheme: https, statusCode: 301}}}}]
    - matches: [{{path: {{type: PathPrefix, value: /rewrite}}}}]
      filters: [{{type: URLRewrite, urlRewrite: {{path: {{type: ReplacePrefixMatch, replacePrefixMatch: /new}}}}}}]
      backendRefs: [{{name: echo, port: 80}}]
    - matches: [{{path: {{type: PathPrefix, value: /none}}}}]
      backendRefs: [{{name: missing, port: 80}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: newer, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: http}}]
  hostnames: [newer.example.com]
  rules:
    - matches: [{{path: {{type: PathPrefix, value: /add}}}}]
      filters:
        - {{type: RequestHeaderModifier, requestHeaderModifier: {{set: [{{name: X-Test, value: one}}]}}}}
        - {{type: RequestHeaderModifier, requestHeaderModifier: {{add: [{{name: X-Test, value: two}}]}}}}
      backendRefs: [{{name: echo, port: 80}}]
    - matches: [{{path: {{type: PathPrefix, value: /see-other}}}}]
      filters: [{{type: RequestRedirect, requestRedirect: {{path: {{type: ReplaceFullPath, replaceFullPath: /elsewhere}}, statusCode: 303}}}}]
    - matches: [{{path: {{type: PathPrefix, value: /host}}}}]
      filters: [{{type: URLRewrite, urlRewrite: {{hostname: rewritten.example.com}}}}]
      backendRefs: [{{name: echo, port: 80}}]
    - matches: [{{path: {{type: PathPrefix, value: /partial}}}}]
      backendRefs: [{{name: echo, port: 80}}, {{name: missing, port: 80}}]
    - matches: [{{path: {{type: PathPrefix, value: /guarded}}}}]
      filters:
        - type: ExternalAuth
          externalAuth: {{protocol: HTTP, backendRef: {{name: auth, port: 80}}, http: {{path: /check, allowedResponseHeaders: [x-test]}}}}
      backendRefs: [{{name: echo, port: 80}}]
    - matches: [{{path: {{type: PathPrefix, value: /per-backend}}}}]
      backendRefs:
        - name: echo
          port: 80
          filters: [{{type: RequestRedirect, requestRedirect: {{hostname: elsewhere.example.com, statusCode: 302}}}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {{name: tcp, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: tcp}}]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: UDPRoute
metadata: {{name: udp, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: udp}}]
  rules: [{{backendRefs: [{{name: udp, port: 53}}]}}]
"#,
		crt = indent(&cert.pem()),
		key = indent(&key.serialize_pem()),
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	assert!(caps.feature("rulesets"), "this rproxy has no rule sets: {caps:?}");
	// rendered for what this rproxy takes, as the controller does
	let features = render::Features::of(&caps);
	let opts = render::Options {
		listen_addrs: vec!["127.0.0.1".into()],
		cert_dir: certs.display().to_string(),
		features: features.clone(),
		// the controller's defaults: passive health checks, connect timeouts (rproxy takes their shapes)
		backends: render::BackendDefaults::standard(),
		..Default::default()
	};
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	for (name, content) in &plan.files {
		std::fs::write(certs.join(name), content).unwrap();
		// as the kubelet mounts the Secret (mode 0440): keys readable by nobody else
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			std::fs::set_permissions(certs.join(name), std::fs::Permissions::from_mode(0o440)).unwrap();
		}
	}
	// certsync's GET /files (the directory the kubelet mounts the Secret into)
	let certsync = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let certsync_port = certsync.local_addr().unwrap().port();
	tokio::spawn(rproxy_gateway::certsync::serve(certsync, certs.clone()));
	let ep = Endpoint {
		pod: "rproxy".into(),
		uid: "1".into(),
		ip: "127.0.0.1".into(),
		host_ip: None,
		api_port: api,
		certsync_port,
		certs: None,
		..Default::default()
	};
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, _) = r else { panic!("{r:?}\nrules: {}", serde_json::to_string_pretty(&plan.rules_json()).unwrap()) };
	for v in &views {
		assert_eq!(v.state, "running", "{} {:?} {:?}", v.key(), v.error, v.conditions);
		assert_eq!(v.condition("Programmed").status, "True", "{}", v.key());
	}
	let keys: Vec<String> = views.iter().map(|v| v.key()).collect();
	assert_eq!(views.len(), 4, "rules on rproxy: {keys:?}\nthe Gateway: {:?}\nlisteners: {:?}", plan.conds, plan.listeners);

	// the UI's token reads rules and metrics, and writes nothing
	assert_eq!(api_status(api, "GET", "/rules", UI_TOKEN, "").await, 200);
	assert_eq!(api_status(api, "GET", "/metrics", UI_TOKEN, "").await, 200);
	assert_eq!(api_status(api, "PUT", &format!("/rulesets/{}", plan.ruleset), UI_TOKEN, "{\"generation\": 99, \"rules\": []}").await, 403);
	let v = &views[0];
	assert_eq!(
		api_status(api, "DELETE", &format!("/rules/{}/{}/{}", v.protocol.as_str(), v.listen_addr, v.listen_port), UI_TOKEN, "").await,
		403
	);
	assert_eq!(api_status(api, "GET", &format!("/rulesets/{}", plan.ruleset), TOKEN, "").await, 200, "the set is still there");

	// HTTP: host and path prefix (at a / boundary), a header, 404, a redirect, a rewrite, 500
	let (s, body) = get(http_port, "web.example.com", "/app/x").await;
	assert_eq!(s, 200, "{body}");
	assert!(body.ends_with("/app/x|web.example.com|added"), "{body}");
	assert_eq!(get(http_port, "web.example.com", "/app").await.0, 200);
	assert_eq!(get(http_port, "web.example.com", "/appx").await.0, 404);
	assert_eq!(get(http_port, "other.example.com", "/app").await.0, 404);
	let (s, body) = get(http_port, "web.example.com", "/old?q=1").await;
	assert_eq!(s, 301, "{body}");
	assert!(body.to_ascii_lowercase().contains("location: https://web.example.com/old?q=1"), "{body}");
	let (_, body) = get(http_port, "web.example.com", "/rewrite/a").await;
	assert!(body.contains("/new/a|"), "{body}");
	let (_, body) = get(http_port, "web.example.com", "/rewrite").await;
	assert!(body.contains("/new|"), "{body}");
	assert_eq!(get(http_port, "web.example.com", "/none").await.0, 500);

	// the newer settings (rproxy-api docs/API.md, "Gateway API 向け"), where this rproxy has them
	if features.headers_add && features.redirect_status && features.replace_host && features.server_status {
		let (_, body) = get(http_port, "newer.example.com", "/add").await;
		assert!(body.ends_with("/add|newer.example.com|one,two"), "{body}");
		let (s, body) = get(http_port, "newer.example.com", "/see-other").await;
		assert_eq!(s, 303, "{body}");
		assert!(body.to_ascii_lowercase().contains(&format!("location: http://newer.example.com:{http_port}/elsewhere")), "{body}");
		let (_, body) = get(http_port, "newer.example.com", "/host").await;
		assert!(body.contains("/host|rewritten.example.com|"), "{body}");
		// half the requests go to the backend, the invalid backendRef's half is answered with 500
		let mut codes = std::collections::BTreeSet::new();
		for _ in 0..8 {
			codes.insert(get(http_port, "newer.example.com", "/partial").await.0);
		}
		assert_eq!(codes, [200, 500].into());
	} else {
		eprintln!("this rproxy lacks the newer settings ({features:?}); not tested");
	}
	// rproxy v0.4.3: ExternalAuth (Envoy's HTTP ext_authz) and filters on a backendRef
	if features.ext_auth_http && features.server_redirect {
		let (s, body) = get(http_port, "newer.example.com", "/guarded/x").await;
		assert_eq!(s, 403, "{body}");
		let (s, body) = get_with(http_port, "newer.example.com", "/guarded/x?q=1", "Authorization: allow\r\n").await;
		assert_eq!(s, 200, "{body}");
		assert!(
			body.ends_with("/guarded/x|newer.example.com|checked /check/guarded/x"),
			"the auth server's header, asked at the prefixed path: {body}"
		);
		let (s, body) = get(http_port, "newer.example.com", "/per-backend").await;
		assert_eq!(s, 302, "{body}");
		assert!(body.to_ascii_lowercase().contains("location: http://elsewhere.example.com"), "{body}");
	} else {
		eprintln!("this rproxy lacks the v0.4.3 settings ({features:?}); not tested");
	}

	// HTTPS with SNI
	{
		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert.der().clone()).unwrap();
		let config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
		let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
		let tcp = tokio::net::TcpStream::connect(("127.0.0.1", https_port)).await.unwrap();
		let mut s = tls.connect(rustls_pki_types::ServerName::try_from("secure.example.com").unwrap(), tcp).await.unwrap();
		s.write_all(b"GET /app/s HTTP/1.1\r\nHost: secure.example.com\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut out = vec![];
		let _ = s.read_to_end(&mut out).await;
		let text = String::from_utf8_lossy(&out);
		assert!(text.starts_with("HTTP/1.1 200"), "{text}");
		assert!(text.contains("/app/s|secure.example.com|added"), "{text}");
	}

	// TCP and UDP
	let (_, body) = get(tcp_port, "anything", "/via-tcp").await;
	assert!(body.contains("/via-tcp|anything|"), "{body}");
	let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	sock.send_to(b"ping", ("127.0.0.1", udp_port)).await.unwrap();
	let mut buf = [0u8; 64];
	let (n, _) = tokio::time::timeout(Duration::from_secs(5), sock.recv_from(&mut buf)).await.expect("UDP echo").unwrap();
	assert_eq!(&buf[..n], b"ping");

	// nothing changed: no PUT; the set still has the etag of the last PUT
	let (r, again) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	assert!(matches!(r, PodSync::Synced(..)) && !again);

	// rproxy restarts: the set is gone and is PUT again
	drop(rp);
	let rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	assert!(matches!(&r, PodSync::Synced(v, _) if v.iter().all(|v| v.state == "running")), "{r:?}");
	assert_eq!(get(http_port, "web.example.com", "/app/again").await.0, 200);
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}

/// fleet listening on addresses (rproxy v0.4.3 `listen_freebind`): two Gateways' sets on the same port on
/// two addresses not on the host both run; a third set on one of them is refused for that rule.
#[tokio::test]
async fn two_gateways_on_one_port_on_two_addresses() {
	let Some(bin) = rproxy_bin() else { return };
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-vips-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = echo_backend().await;
	let [port, api] = free_ports();
	let mut rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	if !caps.feature("listen_freebind") {
		eprintln!("rproxy {} has no listen_freebind (v0.4.3); skipped", caps.version);
		drop(rp);
		let _ = std::fs::remove_dir_all(&dir);
		return;
	}
	let limits = caps.feature("control_limits");
	let log = || std::fs::read_to_string(dir.join(format!("rproxy-{api}.log"))).unwrap();
	let gateways: String = ["a", "b", "c"]
		.iter()
		.map(|n| {
			format!(
				r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: {n}, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: tcp, port: {port}, protocol: TCP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {{name: {n}, namespace: default}}
spec:
  parentRefs: [{{name: {n}}}]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
"#
			)
		})
		.collect();
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: default, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
{gateways}"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let opts = |vip: &str| render::Options {
		listen_addrs: vec![vip.to_string()],
		listen_freebind: true,
		features: render::Features::of(&caps),
		..Default::default()
	};
	if limits {
		// a token file without the field (before the controller knows every pod has control_limits):
		// rproxy v0.4.20 sets listen_freebind for the token's rule sets anyway (allow_rulesets), and warns
		let plan = render::render_gateway(&world, &world.gateways[0], &opts("203.0.113.20"));
		let (r, _) = sync_pod(&client, &ep, &plan, &mut Applied::new(), &mut HashMap::new()).await;
		assert!(matches!(r, PodSync::Synced(..)), "{r:?}");
		assert!(log().contains("token.freebind"), "{}", log());
		// the controller's file once it knows (#105): started again with it
		drop(rp);
		std::fs::remove_file(dir.join(format!("rproxy-{api}.log"))).unwrap();
		rp = Rproxy::start_with(&bin, &dir, api, true);
		rp.wait().await;
	}
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	// TEST-NET-3 addresses: on no interface of the test host
	for (i, vip) in ["203.0.113.20", "203.0.113.21", "203.0.113.20"].iter().enumerate() {
		let plan = render::render_gateway(&world, &world.gateways[i], &opts(vip));
		let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
		let PodSync::Synced(views, _) = r else { panic!("{r:?}") };
		let key = format!("tcp/{vip}:{port}");
		let v = views.iter().find(|v| v.key() == key).unwrap_or_else(|| panic!("{key}: {views:?}"));
		if i < 2 {
			assert_eq!(v.state, "running", "{key}: {:?}", v.error);
		} else {
			// the controller leaves it out first (fleet_conflicts); rproxy refuses it too
			assert_eq!(v.state, "failed", "{key}");
			assert!(v.error.as_deref().unwrap_or("").contains("k8s/default/a"), "{:?}", v.error);
		}
	}
	// with `allow_freebind: true` in the file: no warning
	if limits {
		assert!(!log().contains("token.freebind"), "{}", log());
	}
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}

/// A backend answering with the client address it was given: `<x-forwarded-for>`.
async fn forwarded_backend() -> u16 {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(async move {
		loop {
			let Ok((tcp, _)) = listener.accept().await else { continue };
			tokio::spawn(async move {
				let svc = hyper::service::service_fn(|req: hyper::Request<hyper::body::Incoming>| async move {
					let xff = req.headers().get("x-forwarded-for").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
					Ok::<_, std::convert::Infallible>(hyper::Response::new(http_body_util::Full::new(hyper::body::Bytes::from(xff))))
				});
				let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(tcp), svc).await;
			});
		}
	});
	port
}

/// `bytes` then an HTTP/1.1 request over a plain connection: the answer (empty when rproxy closes it).
async fn request_after(port: u16, bytes: &[u8], host: &str) -> String {
	let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
	let mut req = bytes.to_vec();
	req.extend_from_slice(format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes());
	if tcp.write_all(&req).await.is_err() {
		return String::new();
	}
	let mut out = vec![];
	let _ = tokio::time::timeout(Duration::from_secs(10), tcp.read_to_end(&mut out)).await;
	String::from_utf8_lossy(&out).to_string()
}

/// RproxyGatewayParameters `proxyProtocol` (rproxy v0.4.13 `proxy_protocol`): the rendered rules are
/// taken, the client in a PROXY header from a front end in `from` reaches the backend, a listener left
/// out reads no header.
#[tokio::test]
async fn proxy_protocol_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-ppin-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = forwarded_backend().await;
	let [http_port, tcp_port, udp_port, api] = free_ports();
	let rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	if !caps.feature("proxy_protocol_in") {
		eprintln!("rproxy {} has no proxy_protocol_in (v0.4.13); skipped", caps.version);
		return;
	}
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: default, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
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
spec:
  proxyProtocol: {{from: [127.0.0.0/8], listeners: [http, udp]}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners:
    - {{name: http, port: {http_port}, protocol: HTTP}}
    - {{name: tcp, port: {tcp_port}, protocol: TCP}}
    - {{name: udp, port: {udp_port}, protocol: UDP}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: web, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: http}}]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {{name: tcp, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: tcp}}]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: UDPRoute
metadata: {{name: udp, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: udp}}]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let opts = render::Options { listen_addrs: vec!["127.0.0.1".into()], features: render::Features::of(&caps), ..Default::default() };
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	let c = plan.conds.iter().find(|c| c.kind == render::proxy_protocol::CONDITION).expect("the condition");
	assert!(!c.status && c.message.contains("udp: UDP"), "{c:?}");
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, _) = r else { panic!("{r:?}\nrules: {}", serde_json::to_string_pretty(&plan.rules_json()).unwrap()) };
	assert_eq!(views.len(), 3);
	for v in &views {
		assert_eq!(v.state, "running", "{} {:?}", v.key(), v.error);
	}
	// the client in the header (v1 here; rproxy tells v1 and v2 apart) reaches the backend
	let body = request_after(http_port, b"PROXY TCP4 203.0.113.7 127.0.0.1 40000 80\r\n", "any").await;
	assert!(body.starts_with("HTTP/1.1 200") && body.ends_with("203.0.113.7"), "{body}");
	// required (the default): a front end in from without a header is refused
	let body = request_after(http_port, b"", "any").await;
	assert!(!body.starts_with("HTTP/1.1 200"), "{body}");
	// the TCP listener is not listed: a plain client is served, a header is not read (it reaches the backend as data)
	let body = request_after(tcp_port, b"", "any").await;
	assert!(body.starts_with("HTTP/1.1 200"), "{body}");
	let body = request_after(tcp_port, b"PROXY TCP4 203.0.113.7 127.0.0.1 40000 80\r\n", "any").await;
	assert!(!body.contains("203.0.113.7"), "{body}");
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}

/// One tenant's bad value does not take the shared port down (#92): a route with a regular
/// expression rproxy cannot compile is left out while rendering, and a route rproxy refuses
/// anyway (put into the rule here, past the checks) is left out of the rule rproxy took, the
/// other routes on the port served.
#[tokio::test]
async fn a_bad_route_leaves_the_port_up_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-isolate-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = echo_backend().await;
	let [port, api] = free_ports();
	let rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: default, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: {port}, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: good, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  hostnames: [good.example.com]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: regex, namespace: tenant}}
spec:
  parentRefs: [{{name: gw, namespace: default}}]
  rules:
    - matches: [{{path: {{type: RegularExpression, value: "/a("}}}}]
      backendRefs: [{{name: echo, namespace: default, port: 80}}]
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let opts = render::Options { listen_addrs: vec!["127.0.0.1".into()], features: render::Features::of(&caps), ..Default::default() };
	let mut plan = render::render_gateway(&world, &world.gateways[0], &opts);
	let regex = plan.parents.iter().find(|p| p.name == "regex").unwrap();
	assert!(regex.conds.iter().any(|c| c.kind == "Accepted" && !c.status), "{:?}", regex.conds);
	// past the checks: rproxy refuses the rule, the controller leaves out this route only
	let http = plan.rules[0].http.as_mut().unwrap();
	http.routes.push(rproxy_gateway::rproxy::model::HttpRoute {
		name: "tenant/evil/r0/m0/h0".into(),
		rule: "PathRegexp(`(`)".into(),
		priority: Some(100),
		service: http.routes[0].service.clone(),
		..Default::default()
	});
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, excluded) = &r else { panic!("{r:?}\nrules: {}", serde_json::to_string(&plan.rules_json()).unwrap()) };
	assert!(views.iter().all(|v| v.state == "running"), "{views:?}");
	assert_eq!(excluded.iter().map(|e| e.owner.as_str()).collect::<Vec<_>>(), ["tenant/evil"], "{excluded:?}");
	// found by the name at the head of rproxy's answer (what the controller trusts)
	assert!(excluded[0].message.starts_with("route tenant/evil/r0/m0/h0: "), "{excluded:?}");
	let (status, body) = get(port, "good.example.com", "/x").await;
	assert_eq!(status, 200, "{body}");
	assert!(body.ends_with("/x|good.example.com|"), "{body}");
}

/// RproxyMiddlewares name their own route's rules (#94): rproxy takes the rewritten names, the auth
/// server of the route's own rule is asked, and a rule without a backend answers 500 (the auth fails
/// closed) instead of making rproxy refuse the set.
#[tokio::test]
async fn rproxy_middleware_services_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-own-services-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = echo_backend().await;
	let auth = auth_backend().await;
	let [port, api] = free_ports();
	let rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: default, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: authz, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: authz-1, namespace: default, labels: {{kubernetes.io/service-name: authz}}}}
addressType: IPv4
ports: [{{name: http, port: {auth}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: {port}, protocol: HTTP}}]
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {{name: auth, namespace: default}}
spec: {{forward_auth: {{service: authz, path: /check}}}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: guarded, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  hostnames: [guarded.example.com, broken.example.com]
  rules:
    - matches: [{{headers: [{{name: host, value: guarded.example.com}}]}}]
      filters: [{{type: ExtensionRef, extensionRef: {{group: rproxy.max3584.net, kind: RproxyMiddleware, name: auth}}}}]
      backendRefs: [{{name: echo, port: 80}}]
    - name: authz
      matches: [{{path: {{type: Exact, value: /no-route-here}}, headers: [{{name: x-never, value: "1"}}]}}]
      backendRefs: [{{name: authz, port: 80}}]
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {{name: closed, namespace: default}}
spec: {{forward_auth: {{service: r1, path: /check}}}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: closed, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  hostnames: [closed.example.com]
  rules:
    - filters: [{{type: ExtensionRef, extensionRef: {{group: rproxy.max3584.net, kind: RproxyMiddleware, name: closed}}}}]
      backendRefs: [{{name: echo, port: 80}}]
    - matches: [{{path: {{type: Exact, value: /no-route-here}}, headers: [{{name: x-never, value: "1"}}]}}]
      backendRefs: [{{name: missing, port: 80}}]
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let opts = render::Options { listen_addrs: vec!["127.0.0.1".into()], features: render::Features::of(&caps), ..Default::default() };
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	for p in &plan.parents {
		assert!(p.conds.iter().any(|c| c.kind == "Accepted" && c.status), "{}: {:?}", p.name, p.conds);
	}
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, excluded) = &r else { panic!("{r:?}\nrules: {}", serde_json::to_string(&plan.rules_json()).unwrap()) };
	assert!(views.iter().all(|v| v.state == "running") && excluded.is_empty(), "{views:?} {excluded:?}");
	// the route's own rule `authz` is the auth server
	let (status, body) = get_with(port, "guarded.example.com", "/x", "Authorization: allow\r\n").await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = get(port, "guarded.example.com", "/x").await;
	assert_eq!(status, 403, "{body}");
	// `r1` has no backend: nothing gets through
	let (status, body) = get_with(port, "closed.example.com", "/x", "Authorization: allow\r\n").await;
	assert_ne!(status, 200, "{body}");
}

/// A Gateway named past rproxy's 253 bytes of a rule set name (#111): its set is applied under the
/// hashed name, with a managed Gateway's token that may change that set only.
#[tokio::test]
async fn a_long_gateway_name_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-long-name-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = echo_backend().await;
	let [port, api] = free_ports();
	let (ns, name) = ("n".repeat(63), "g".repeat(253));
	let set = render::ruleset_name(&ns, &name);
	assert_ne!(set, format!("k8s/{ns}/{name}"));
	let rp = Rproxy::start_allowing(&bin, &dir, api, &set, false);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: {ns}}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: {ns}, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: {name}, namespace: {ns}, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: {port}, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: web, namespace: {ns}}}
spec:
  parentRefs: [{{name: {name}}}]
  hostnames: [long.example.com]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let opts = render::Options { listen_addrs: vec!["127.0.0.1".into()], features: render::Features::of(&caps), ..Default::default() };
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	assert_eq!(plan.ruleset, set);
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, _) = &r else { panic!("{r:?}") };
	assert!(views.iter().all(|v| v.state == "running"), "{views:?}");
	let (status, body) = get(port, "long.example.com", "/x").await;
	assert_eq!(status, 200, "{body}");
	// the token's allow_rulesets is the set's own name: another Gateway's set in the namespace is refused
	let other = render::ruleset_name(&ns, &format!("{}x", &name[..252]));
	assert_eq!(api_status(api, "PUT", &format!("/rulesets/{other}"), TOKEN, "{\"generation\": 1, \"rules\": []}").await, 403);
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}

/// A TCP backend sending back what it gets.
async fn tcp_echo() -> u16 {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(async move {
		loop {
			let Ok((mut tcp, _)) = listener.accept().await else { continue };
			tokio::spawn(async move {
				let (mut r, mut w) = tcp.split();
				let _ = tokio::io::copy(&mut r, &mut w).await;
			});
		}
	});
	port
}

/// Whether rproxy closes a connection left silent (within `within`).
async fn closed_within(tcp: &mut tokio::net::TcpStream, within: Duration) -> bool {
	let mut buf = [0u8; 16];
	matches!(tokio::time::timeout(within, tcp.read(&mut buf)).await, Ok(Ok(0)) | Ok(Err(_)))
}

/// #108 and #109: an RproxyPolicy's `idleTimeout` / `halfCloseTimeout` (rproxy v0.4.20 `idle_timeout`,
/// `half_close_timeout`) are taken on the TCPRoute's rule and close a silent relayed connection, and the
/// settings file the controller writes for RproxyGatewayParameters `rproxy.http` (`global.http.timeouts`)
/// starts rproxy and is in force on the HTTP listener.
#[tokio::test]
async fn relay_timeouts_and_http_settings_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-timeouts-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = echo_backend().await;
	let tcp_backend = tcp_echo().await;
	let [http_port, tcp_port, tcp2_port, api, probe_api] = free_ports();
	// an older rproxy would not start with the settings file: ask a plain one first
	{
		let probe = Rproxy::start(&bin, &dir, probe_api);
		probe.wait().await;
		let caps = Client::new(None, TOKEN).unwrap().capabilities(SocketAddr::from(([127, 0, 0, 1], probe_api))).await.unwrap();
		if !caps.feature("tcp_idle_timeout") || !caps.feature("http_stream_limits") {
			eprintln!("rproxy {} has no tcp_idle_timeout / http_stream_limits (v0.4.20); skipped", caps.version);
			drop(probe);
			let _ = std::fs::remove_dir_all(&dir);
			return;
		}
	}
	let params = r#"
---
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata: {name: rproxy}
spec:
  controllerName: rproxy.max3584.net/gateway-controller
  parametersRef: {group: rproxy.max3584.net, kind: RproxyGatewayParameters, name: rproxy-default, namespace: rproxy-gateway-system}
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyGatewayParameters
metadata: {name: rproxy-default, namespace: rproxy-gateway-system}
spec:
  rproxy:
    http:
      http2MaxStreams: 1000
      timeouts: {firstByte: 1s, writeStall: 2m, upgradedIdle: 0s}
"#;
	let yaml = format!(
		r#"{params}
---
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: default, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: db, namespace: default}}
spec: {{ports: [{{name: tcp, port: 5432}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: db-1, namespace: default, labels: {{kubernetes.io/service-name: db}}}}
addressType: IPv4
ports: [{{name: tcp, port: {tcp_backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners:
    - {{name: http, port: {http_port}, protocol: HTTP}}
    - {{name: db, port: {tcp_port}, protocol: TCP}}
    - {{name: db2, port: {tcp2_port}, protocol: TCP}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: web, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: http}}]
  rules: [{{backendRefs: [{{name: echo, port: 80}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {{name: db, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: db}}]
  rules: [{{backendRefs: [{{name: db, port: 5432}}]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: TCPRoute
metadata: {{name: db2, namespace: default}}
spec:
  parentRefs: [{{name: gw, sectionName: db2}}]
  rules: [{{backendRefs: [{{name: db, port: 5432}}]}}]
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyPolicy
metadata: {{name: short, namespace: default}}
spec:
  targetRefs: [{{group: gateway.networking.k8s.io, kind: Gateway, name: gw, sectionName: db}}]
  idleTimeout: 1s
  halfCloseTimeout: 0s
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	// the settings file as the controller writes it into the control API Secret
	let spec = spec_with(&yaml, "", "");
	let file = dir.join(render::params::SETTINGS_FILE);
	std::fs::write(&file, render::params::settings_file(&spec).unwrap()).unwrap();
	// the settings file is checked every second here (10 s by default)
	let rp = Rproxy::start_env(
		&bin,
		&dir,
		api,
		rproxy_gateway::controller::bootstrap::FLEET_RULESETS,
		false,
		&[("RPROXY_CONFIG", &file), ("RPROXY_CONFIG_CHECK_SECS", Path::new("1"))],
	);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	let opts = render::Options { listen_addrs: vec!["127.0.0.1".into()], features: render::Features::of(&caps), ..Default::default() };
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	let st = &plan.policies[0];
	assert!(st.conds.iter().any(|c| c.kind == render::policy::RELAY_CONDITION && c.status), "{:?}", st.conds);
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, _) = r else { panic!("{r:?}\nrules: {}", serde_json::to_string_pretty(&plan.rules_json()).unwrap()) };
	for v in &views {
		assert_eq!(v.state, "running", "{} {:?}", v.key(), v.error);
	}
	// the policy's listener: a relayed connection silent for longer than idleTimeout is closed
	let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", tcp_port)).await.unwrap();
	tcp.write_all(b"ping").await.unwrap();
	let mut buf = [0u8; 4];
	tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut buf)).await.unwrap().unwrap();
	assert_eq!(&buf, b"ping");
	assert!(closed_within(&mut tcp, Duration::from_secs(5)).await, "idleTimeout 1s");
	// the other listener: rproxy's own (1h)
	let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", tcp2_port)).await.unwrap();
	tcp.write_all(b"ping").await.unwrap();
	tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut buf)).await.unwrap().unwrap();
	assert!(!closed_within(&mut tcp, Duration::from_secs(3)).await, "rproxy's default stays");
	// the settings file: firstByte 1s (rproxy's own is 10s) closes a connection that sends nothing
	let (status, body) = get(http_port, "any", "/x").await;
	assert!(status == 200 && body.ends_with("/x|any|"), "{body}");
	let mut idle = tokio::net::TcpStream::connect(("127.0.0.1", http_port)).await.unwrap();
	assert!(closed_within(&mut idle, Duration::from_secs(5)).await, "global.http.timeouts.first_byte 1s");
	// a changed file (the kubelet updating the Secret's file) is read again without a restart
	let longer = spec_with(&yaml, "firstByte: 1s", "firstByte: 30s");
	std::fs::write(&file, render::params::settings_file(&longer).unwrap()).unwrap();
	let mut taken = false;
	for _ in 0..20 {
		tokio::time::sleep(Duration::from_millis(500)).await;
		let mut idle = tokio::net::TcpStream::connect(("127.0.0.1", http_port)).await.unwrap();
		if !closed_within(&mut idle, Duration::from_secs(3)).await {
			taken = true;
			break;
		}
	}
	assert!(taken, "firstByte 30s after the file changed");
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}

/// The Gateway's merged parameters of `yaml` with `from` replaced by `to`.
fn spec_with(yaml: &str, from: &str, to: &str) -> rproxy_gateway::k8s::params::RproxyGatewayParametersSpec {
	let mut world = World::default();
	world.read_manifests(&if from.is_empty() { yaml.to_string() } else { yaml.replace(from, to) }).unwrap();
	render::params::gateway_parameters(&world, &world.gateways[0], &render::params::ParamsOptions::default()).unwrap().unwrap()
}

/// An h2c backend (a GRPCRoute's backends speak HTTP/2 without TLS) answering with the request
/// headers `x-a`, `x-b`, `x-c`: `<x-a>|<x-b>|<x-c>`.
async fn h2c_backend() -> u16 {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(async move {
		loop {
			let Ok((tcp, _)) = listener.accept().await else { continue };
			tokio::spawn(async move {
				let svc = hyper::service::service_fn(|req: hyper::Request<hyper::body::Incoming>| async move {
					let h = |n: &str| req.headers().get_all(n).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(",");
					let body = format!("{}|{}|{}", h("x-a"), h("x-b"), h("x-c"));
					Ok::<_, std::convert::Infallible>(hyper::Response::new(http_body_util::Full::new(hyper::body::Bytes::from(body))))
				});
				let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
					.serve_connection(hyper_util::rt::TokioIo::new(tcp), svc)
					.await;
			});
		}
	});
	port
}

/// GRPCRouteRequestHeaderModifier (Gateway API v1.7): a GRPCRoute's RequestHeaderModifier (set, add,
/// remove) reaches the h2c backend through a real rproxy.
#[tokio::test]
async fn grpc_route_request_header_modifier_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-grpc-headers-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = h2c_backend().await;
	let [port, api] = free_ports();
	let rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: grpc, namespace: default}}
spec: {{ports: [{{name: grpc, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: grpc-1, namespace: default, labels: {{kubernetes.io/service-name: grpc}}}}
addressType: IPv4
ports: [{{name: grpc, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: {port}, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: GRPCRoute
metadata: {{name: grpc, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  hostnames: [grpc.example.com]
  rules:
    - matches: [{{method: {{service: echo.Echo, method: Hello}}}}]
      filters:
        - type: RequestHeaderModifier
          requestHeaderModifier:
            set: [{{name: X-A, value: set}}]
            add: [{{name: X-B, value: added}}]
            remove: [X-C]
      backendRefs: [{{name: grpc, port: 80}}]
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let opts = render::Options { listen_addrs: vec!["127.0.0.1".into()], features: render::Features::of(&caps), ..Default::default() };
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, _) = &r else { panic!("{r:?}") };
	assert!(views.iter().all(|v| v.state == "running"), "{views:?}");
	let (status, body) = get_with(port, "grpc.example.com", "/echo.Echo/Hello", "X-A: original\r\nX-B: original\r\nX-C: removed\r\n").await;
	assert_eq!(status, 200, "{body}");
	assert!(body.ends_with("set|original,added|"), "set, add (appended), remove: {body}");
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}

/// Listener filters (GEP-5224) as rproxy's `http.pre_routing` (rproxy v0.4.22): an ExternalAuth that
/// refuses before any route is chosen (also for a path no route has), then an RproxyMiddleware whose
/// header the route matches on, in the listener's order. Skipped on an rproxy without
/// `http_options.pre_routing`, where the listener is not accepted and nothing is served.
#[tokio::test]
async fn listener_filters_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-listener-filters-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let backend = echo_backend().await;
	let auth = auth_backend().await;
	let [port, api] = free_ports();
	let rp = Rproxy::start(&bin, &dir, api);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	let yaml = format!(
		r#"
apiVersion: v1
kind: Service
metadata: {{name: echo, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: echo-1, namespace: default, labels: {{kubernetes.io/service-name: echo}}}}
addressType: IPv4
ports: [{{name: http, port: {backend}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: authz, namespace: default}}
spec: {{ports: [{{name: http, port: 80}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: authz-1, namespace: default, labels: {{kubernetes.io/service-name: authz}}}}
addressType: IPv4
ports: [{{name: http, port: {auth}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: rproxy.max3584.net/v1beta1
kind: RproxyMiddleware
metadata: {{name: tag, namespace: default}}
spec: {{headers: {{request: {{set: {{x-test: tagged}}}}}}}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners:
    - name: http
      port: {port}
      protocol: HTTP
      filters:
        requests:
          - type: ExternalAuth
            externalAuth: {{protocol: HTTP, backendRef: {{name: authz, port: 80}}, http: {{path: /check}}}}
          - type: ExtensionRef
            extensionRef: {{group: rproxy.max3584.net, kind: RproxyMiddleware, name: tag}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: tagged, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules:
    - matches: [{{path: {{type: PathPrefix, value: /x}}, headers: [{{name: x-test, value: tagged}}]}}]
      backendRefs: [{{name: echo, port: 80}}]
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	let kinds = caps.names("pre_routing_kinds");
	let pre_routing = if caps.has(render::listener_filters::FEATURE) {
		render::PreRouting::Known { kinds, ports: None }
	} else {
		render::PreRouting::Lacking { place: true }
	};
	let opts = render::Options {
		listen_addrs: vec!["127.0.0.1".into()],
		features: render::Features::of(&caps),
		pre_routing: pre_routing.clone(),
		..Default::default()
	};
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	let accepted = plan.listeners[0].conds.iter().any(|c| c.kind == "Accepted" && c.status);
	if pre_routing != (render::PreRouting::Known { kinds: caps.names("pre_routing_kinds"), ports: None }) {
		// never served without its filters (the Gateway stays placed: its pod answered)
		assert!(!accepted && plan.rules.is_empty() && plan.accepted(), "{:?}", plan.listeners[0].conds);
		eprintln!("rproxy {} has no http_options pre_routing (v0.4.22); skipped", caps.version);
		drop(rp);
		let _ = std::fs::remove_dir_all(&dir);
		return;
	}
	assert!(accepted, "{:?}", plan.listeners[0].conds);
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, excluded) = &r else { panic!("{r:?}\nrules: {}", serde_json::to_string(&plan.rules_json()).unwrap()) };
	assert!(views.iter().all(|v| v.state == "running") && excluded.is_empty(), "{views:?} {excluded:?}");
	// what the controller reads to keep the filters while a new pod is not known (`kept_pre_routing`)
	let set = client.get_ruleset(SocketAddr::from(([127, 0, 0, 1], api)), &plan.ruleset).await.unwrap().unwrap();
	assert!(
		set.rules.iter().any(|r| r.http.as_ref().is_some_and(|h| h["pre_routing"] == serde_json::json!(["listener:f0", "listener:f1"]))),
		"{:?}",
		set.rules
	);
	// refused before routing: for a route's path and for a path no route has (not 404)
	let (status, body) = get(port, "any.example.com", "/x").await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = get(port, "any.example.com", "/nothing-here").await;
	assert_eq!(status, 403, "{body}");
	// allowed: the auth server's x-test is copied in, then the RproxyMiddleware sets it (the listener's
	// order), and the route matches the header the filters left
	let (status, body) = get_with(port, "any.example.com", "/x", "Authorization: allow\r\n").await;
	assert_eq!(status, 200, "{body}");
	assert!(body.ends_with("/x|any.example.com|tagged"), "{body}");
	// allowed, no route: 404 after the filters
	let (status, body) = get_with(port, "any.example.com", "/nothing-here", "Authorization: allow\r\n").await;
	assert_eq!(status, 404, "{body}");
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}

/// A TLS backend that only reads the ClientHello rproxy sends it, and tells the length of its
/// handshake message (then closes: rproxy answers 502).
async fn client_hello_backend() -> (u16, tokio::sync::mpsc::UnboundedReceiver<usize>) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
	tokio::spawn(async move {
		loop {
			let Ok((mut tcp, _)) = listener.accept().await else { continue };
			let tx = tx.clone();
			tokio::spawn(async move {
				// a TLS record (type 22, handshake) holding the ClientHello (type 1) and its 24-bit length
				let mut head = [0u8; 9];
				if tcp.read_exact(&mut head).await.is_ok() && head[0] == 22 && head[5] == 1 {
					let _ = tx.send(u32::from_be_bytes([0, head[6], head[7], head[8]]) as usize);
				}
			});
		}
	});
	(port, rx)
}

/// #139: the key exchange rproxy offers its TLS backends. The process-wide one from the parameters'
/// rproxy.tlsClient (RPROXY_TLS_CLIENT_KEY_EXCHANGE, as the controller puts it in the pod) and a
/// BackendTLSPolicy's option rproxy.max3584.net/key-exchange, which wins for its backend: classic is a
/// small ClientHello (an X25519 key share), post-quantum carries X25519MLKEM768's (about 1.2 KB more).
#[tokio::test]
async fn backend_tls_key_exchange_on_a_real_rproxy() {
	let Some(bin) = rproxy_bin() else { return };
	let dir = std::env::temp_dir().join(format!("rproxy-gateway-kx-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	let (classic_port, mut classic_rx) = client_hello_backend().await;
	let (pq_port, mut pq_rx) = client_hello_backend().await;
	let [http_port, api] = free_ports();
	let yaml = format!(
		r#"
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
spec:
  rproxy: {{tlsClient: {{keyExchange: Classic}}}}
---
apiVersion: v1
kind: Service
metadata: {{name: old, namespace: default}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: old-1, namespace: default, labels: {{kubernetes.io/service-name: old}}}}
addressType: IPv4
ports: [{{name: https, port: {classic_port}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: v1
kind: Service
metadata: {{name: new, namespace: default}}
spec: {{ports: [{{name: https, port: 443}}]}}
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {{name: new-1, namespace: default, labels: {{kubernetes.io/service-name: new}}}}
addressType: IPv4
ports: [{{name: https, port: {pq_port}}}]
endpoints: [{{addresses: [127.0.0.1]}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: old, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: old}}]
  validation: {{wellKnownCACertificates: System, hostname: old.example.com}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: BackendTLSPolicy
metadata: {{name: new, namespace: default}}
spec:
  targetRefs: [{{group: "", kind: Service, name: new}}]
  validation: {{wellKnownCACertificates: System, hostname: new.example.com}}
  options: {{rproxy.max3584.net/key-exchange: post-quantum}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {{name: gw, namespace: default, generation: 1}}
spec:
  gatewayClassName: rproxy
  listeners: [{{name: http, port: {http_port}, protocol: HTTP}}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {{name: web, namespace: default}}
spec:
  parentRefs: [{{name: gw}}]
  rules:
    - matches: [{{path: {{type: PathPrefix, value: /old}}}}]
      backendRefs: [{{name: old, port: 443}}]
    - matches: [{{path: {{type: PathPrefix, value: /new}}}}]
      backendRefs: [{{name: new, port: 443}}]
"#
	);
	let mut world = World::default();
	world.read_manifests(&yaml).unwrap();
	// the pod's environment as the controller makes it from the parameters
	let env: Vec<(String, String)> =
		render::params::rproxy_env(&spec_with(&yaml, "", "")).into_iter().map(|e| (e.name, e.value.unwrap_or_default())).collect();
	assert_eq!(env, [("RPROXY_TLS_CLIENT_KEY_EXCHANGE".to_string(), "classic".to_string())]);
	let env: Vec<(&str, &Path)> = env.iter().map(|(k, v)| (k.as_str(), Path::new(v.as_str()))).collect();
	let rp = Rproxy::start_env(&bin, &dir, api, rproxy_gateway::controller::bootstrap::FLEET_RULESETS, false, &env);
	rp.wait().await;
	let client = Client::new(None, TOKEN).unwrap();
	let caps = client.capabilities(SocketAddr::from(([127, 0, 0, 1], api))).await.unwrap();
	if !caps.feature("tls_key_exchange") {
		eprintln!("rproxy {} has no tls_key_exchange (v0.4.25); skipped", caps.version);
		drop(rp);
		let _ = std::fs::remove_dir_all(&dir);
		return;
	}
	let opts = render::Options { listen_addrs: vec!["127.0.0.1".into()], features: render::Features::of(&caps), ..Default::default() };
	let plan = render::render_gateway(&world, &world.gateways[0], &opts);
	for st in &plan.backend_tls {
		assert!(st.conds.iter().any(|c| c.kind == "Accepted" && c.status), "{}: {:?}", st.name, st.conds);
	}
	let ep = Endpoint { pod: "rproxy".into(), uid: "1".into(), ip: "127.0.0.1".into(), api_port: api, ..Default::default() };
	let mut applied = Applied::new();
	let mut caps_cache = HashMap::new();
	let (r, _) = sync_pod(&client, &ep, &plan, &mut applied, &mut caps_cache).await;
	let PodSync::Synced(views, _) = r else { panic!("{r:?}\nrules: {}", serde_json::to_string_pretty(&plan.rules_json()).unwrap()) };
	for v in &views {
		assert_eq!(v.state, "running", "{} {:?}", v.key(), v.error);
	}
	let hello = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<usize>| {
		let got = rx.try_recv();
		got.unwrap_or_else(|e| panic!("no ClientHello: {e}"))
	};
	let _ = get(http_port, "any", "/old").await;
	let _ = get(http_port, "any", "/new").await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	let (old, new) = (hello(&mut classic_rx), hello(&mut pq_rx));
	assert!(old < 600, "the process-wide classic (rproxy.tlsClient): a ClientHello of {old} bytes");
	assert!(new > 1100, "the policy's post-quantum wins over the process-wide one: a ClientHello of {new} bytes");
	drop(rp);
	let _ = std::fs::remove_dir_all(&dir);
}
