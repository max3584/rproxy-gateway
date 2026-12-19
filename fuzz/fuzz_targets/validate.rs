//! rproxy's checks made while rendering (`render::validate`): a route's `match` expression, regular
//! expressions, header names and values, and one middleware as rproxy reads it (RproxyMiddleware,
//! filters), with whether its kind is supported by every feature and by none.
//!
//! Input: the first byte picks the check (0 expression, 1 regex, 2 header name, 3 header value,
//! otherwise a middleware as JSON), then the text (UTF-8).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rproxy_gateway::render::{Features, validate};
use rproxy_gateway::rproxy::model::Capabilities;

fuzz_target!(|data: &[u8]| {
	let [kind, text @ ..] = data else { return };
	let Ok(text) = std::str::from_utf8(text) else { return };
	match kind % 5 {
		0 => {
			let _ = validate::expression(text);
		}
		1 => {
			let _ = validate::regex("fuzz", text);
		}
		2 => {
			let _ = validate::header_name(text);
		}
		3 => {
			let _ = validate::header_value(text);
		}
		_ => {
			let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return };
			let _ = validate::middleware(&v);
			// rproxy v0.4.0 and later have every feature
			assert!(validate::supported(&v, &Features::default()).is_ok(), "{v} with every feature");
			let _ = validate::supported(&v, &Features::of(&Capabilities::default()));
		}
	}
});
