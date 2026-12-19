//! The PEM of the Secrets that `certificateRefs` and CA references name (`pem::check_pair`,
//! `pem::check_certs`) and the files made from them (`render::cert_files`, `render::ca_file`).
//!
//! Input: the first byte splits the rest into `tls.crt` and `tls.key` (at that fraction of its length).
#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use rproxy_gateway::{pem, render};

fuzz_target!(|data: &[u8]| {
	let [split, rest @ ..] = data else { return };
	let at = rest.len() * usize::from(*split) / 255;
	let (crt, key) = rest.split_at(at);
	let opts = render::Options::default();
	let mut files = BTreeMap::new();
	if pem::check_pair(crt, key).is_ok() {
		let (c, k) = render::cert_files(crt, key, &mut files, &opts);
		assert_ne!(c, k);
	}
	if let Ok(n) = pem::check_certs(rest) {
		assert!(n > 0);
		render::ca_file(rest, &mut files, &opts);
	}
	assert_eq!(pem::short_hash(rest).len(), 16);
});
