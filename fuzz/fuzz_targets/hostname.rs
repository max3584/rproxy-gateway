//! Gateway API host names (`render::hostname`): a listener's and a route's names, matched,
//! intersected and ordered. Checks the relations between the functions, not only that they return.
//!
//! Input: names separated by NUL (UTF-8); the first is the listener's (empty: none), the
//! second the name `matches` is asked about, the rest the route's. Names that are not Gateway API
//! host names (the CRDs' pattern, which the API server enforces) are left out: `*.` or `a..b`
//! have no labels to match.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rproxy_gateway::render::hostname::{self, NoMatch};

/// Gateway API's `Hostname` (`^(\*\.)?[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$`),
/// in either case (the functions compare without it).
fn valid(name: &str) -> bool {
	let name = name.strip_prefix("*.").unwrap_or(name);
	!name.is_empty()
		&& name.len() <= 253
		&& name.split('.').all(|l| {
			let b = l.as_bytes();
			!b.is_empty() && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-') && b[0] != b'-' && b[b.len() - 1] != b'-'
		})
}

fuzz_target!(|data: &[u8]| {
	let Ok(text) = std::str::from_utf8(data) else { return };
	let mut parts = text.split('\0');
	let listener = parts.next().filter(|l| !l.is_empty());
	let name = parts.next().unwrap_or_default();
	let route: Vec<String> = parts.take(16).map(str::to_string).collect();
	if !listener.is_none_or(valid) || !route.iter().all(|r| valid(r)) || !(name.is_empty() || valid(name)) {
		return;
	}

	for r in &route {
		// a name or pattern covers itself (ASCII case aside)
		assert!(hostname::covers(r, r), "{r:?} covers itself");
		let _ = hostname::matches(r, name);
		let _ = hostname::to_rproxy(r);
		let _ = hostname::specificity(Some(r));
		if let Some(l) = listener {
			let i = hostname::intersect(l, r);
			assert_eq!(i, hostname::intersect(r, l), "intersect({l:?}, {r:?}) is symmetric");
			if let Some(i) = i {
				assert!(hostname::covers(l, &i) && hostname::covers(r, &i), "{i:?} is in both {l:?} and {r:?}");
			}
			if !name.starts_with("*.") && hostname::matches(l, name) && hostname::matches(r, name) {
				assert!(hostname::intersect(l, r).is_some(), "{name:?} is in both {l:?} and {r:?}");
			}
		}
	}
	match hostname::effective(listener, &route) {
		Ok(None) => assert!(listener.is_none() && route.is_empty()),
		Ok(Some(names)) => {
			assert!(!names.is_empty());
			for n in &names {
				if let Some(l) = listener {
					assert!(hostname::covers(l, n), "{n:?} is within the listener's {l:?}");
				}
				let _ = hostname::original(n, &route);
			}
		}
		Err(NoMatch) => assert!(listener.is_some() && !route.is_empty()),
	}
});
