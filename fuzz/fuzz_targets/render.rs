//! Manifests (a YAML stream, or JSON) as `rproxy-gateway render` reads them (`World::read_manifests`),
//! then every Gateway rendered (`render::render_gateway`) as the controller would: with the default
//! options, and with migration (Ingress, Traefik's IngressRoute, Middleware, TLSOption) into the
//! Gateway, raw RproxyRules, and the features of an rproxy that has none of the newer ones. The rules
//! must serialize, and rendering twice must give the same rules (else the controller would PUT
//! again on every pass).
//!
//! Input: the manifests (UTF-8).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rproxy_gateway::render::{self, Features, Options, migrate, world::World};
use rproxy_gateway::rproxy::model::Capabilities;

fuzz_target!(|data: &[u8]| {
	let Ok(text) = std::str::from_utf8(data) else { return };
	let mut world = World::default();
	if world.read_manifests(text).is_err() {
		return;
	}
	for gw in world.gateways.iter().take(4) {
		let key = (gw.metadata.namespace.clone().unwrap_or_default(), gw.metadata.name.clone().unwrap_or_default());
		let plain = Options::default();
		let migrating = Options {
			migration: Some(migrate::Settings {
				gateway: key,
				entry_points: migrate::Settings::default_entry_points(),
				ingress_class: "rproxy".into(),
				allow_cross_namespace: true,
			}),
			features: Features::of(&Capabilities::default()),
			..Options::default()
		};
		for opts in [&plain, &migrating] {
			let plan = render::render_gateway(&world, gw, opts);
			let rules = plan.rules_json();
			let _ = plan.ports();
			let again = render::render_gateway(&world, gw, opts);
			assert_eq!(rules, again.rules_json(), "rendering is deterministic");
			assert_eq!(plan.files, again.files);
		}
	}
});
