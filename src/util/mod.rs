pub use http_client::http_client;

pub mod crypto;
pub mod http_client;
pub mod rate_limit;
pub mod session;

use futures_util::StreamExt;
use std::future::Future;

pub async fn fetch_concurrently_iter<I, F, Fut, R>(items: I, concurrency: usize, f: F) -> Vec<R>
where
	I: IntoIterator,
	F: FnMut(I::Item) -> Fut,
	Fut: Future<Output = Option<R>>,
{
	let iter = items.into_iter();
	let (lower, upper) = iter.size_hint();
	if upper == Some(0) {
		return Vec::new();
	}

	let effective_concurrency = match upper {
		Some(max_items) => concurrency.max(1).min(max_items),
		None => concurrency.max(1),
	};

	let mut results = Vec::with_capacity(lower.min(4096));
	let mut stream = futures_util::stream::iter(iter)
		.map(f)
		.buffered(effective_concurrency);
	while let Some(item) = stream.next().await {
		if let Some(value) = item {
			results.push(value);
		}
	}
	results
}

pub async fn fetch_concurrently<T, F, Fut, R>(items: Vec<T>, concurrency: usize, f: F) -> Vec<R>
where
	F: Fn(T) -> Fut,
	Fut: Future<Output = Option<R>>,
{
	fetch_concurrently_iter(items, concurrency, f).await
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

	#[tokio::test]
	async fn fetch_concurrently_iter_preserves_order_and_clamps_concurrency() {
		let empty: Vec<i32> =
			fetch_concurrently_iter(std::iter::empty::<i32>(), 0, |x| async move { Some(x) }).await;
		assert!(empty.is_empty());

		let results =
			fetch_concurrently_iter(0..6, 0, |n| async move { (n % 2 == 0).then_some(n * 10) })
				.await;
		assert_eq!(results, vec![0, 20, 40]);

		let via_vec = fetch_concurrently(vec![1, 2, 3], 100, |n| async move { Some(n + 1) }).await;
		assert_eq!(via_vec, vec![2, 3, 4]);
	}
}
