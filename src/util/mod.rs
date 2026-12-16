pub use http_client::http_client;

pub mod crypto;
pub mod http_client;
pub mod rate_limit;
pub mod session;

use futures_util::StreamExt;
use std::future::Future;

pub async fn fetch_concurrently<T, F, Fut, R>(items: Vec<T>, concurrency: usize, f: F) -> Vec<R>
where
	F: Fn(T) -> Fut,
	Fut: Future<Output = Option<R>>,
{
	futures_util::stream::iter(items)
		.map(f)
		.buffered(concurrency)
		.filter_map(std::future::ready)
		.collect()
		.await
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
	let len_diff = a.len() ^ b.len();
	let max_len = a.len().max(b.len());
	let mut diff = 0u8;
	for i in 0..max_len {
		let x = a.get(i).copied().unwrap_or(0);
		let y = b.get(i).copied().unwrap_or(0);
		diff |= std::hint::black_box(x ^ y);
	}
	std::hint::black_box(diff) == 0 && len_diff == 0
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn constant_time_eq_compares_bytes_accurately() {
		assert!(constant_time_eq(b"secret123", b"secret123"));
		assert!(!constant_time_eq(b"secret123", b"secret124"));
		assert!(!constant_time_eq(b"aecret123", b"secret123"));
		assert!(!constant_time_eq(b"secret", b"secret123"));
		assert!(!constant_time_eq(b"secret123", b"secret"));
		assert!(!constant_time_eq(b"", b"a"));
		assert!(!constant_time_eq(b"a", b""));
		assert!(constant_time_eq(b"", b""));
		assert!(constant_time_eq(&[0x00, 0xff, 0x42], &[0x00, 0xff, 0x42]));
		assert!(!constant_time_eq(&[0x00, 0xff, 0x42], &[0x00, 0xfe, 0x42]));
	}
}
