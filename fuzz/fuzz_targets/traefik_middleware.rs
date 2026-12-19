//! A Traefik `Middleware`'s spec (`render::traefik_mw::convert`, rproxy-api's `rproxy-traefik`):
//! what a tenant writes in a namespace whose Traefik resources are migrated. Each converted
//! middleware must pass rproxy's checks the controller makes (`validate::middleware`) or be
//! refused there, never panic.
//!
//! Input: the spec as JSON (an object `{type: settings}`).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rproxy_gateway::render::traefik_mw::{self, Converted, Sink};
use rproxy_gateway::render::validate;
use serde_json::Value;

struct Collect(Vec<String>);

impl Sink for Collect {
	fn note(&mut self, text: String) {
		self.0.push(text);
	}
	fn users_file(&mut self, namespace: &str, secret: &str) -> Option<String> {
		(!secret.contains('/')).then(|| format!("/var/run/rproxy-gateway/certs/{namespace}-{secret}.users"))
	}
	fn errors_service(&mut self, namespace: &str, service: &Value) -> Option<String> {
		service["name"].as_str().map(|n| format!("{namespace}-{n}"))
	}
}

fuzz_target!(|data: &[u8]| {
	let Ok(Value::Object(spec)) = serde_json::from_slice::<Value>(data) else { return };
	let mut sink = Collect(vec![]);
	if let Converted::One(v) = traefik_mw::convert("default", "fuzz", &spec, &mut sink) {
		let _ = validate::middleware(&v);
	}
});
