use actix_web::HttpRequest;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TRACKED_CLIENTS: usize = 10_000;
const SHARD_COUNT: usize = 8;
const MAX_PER_SHARD: usize = MAX_TRACKED_CLIENTS / SHARD_COUNT;
const GC_MIN_ENTRIES: usize = 64;

#[derive(Clone, Copy)]
struct RateEntry {
	count: u32,
	window_start: Instant,
}

struct Shard {
	entries: HashMap<Box<str>, RateEntry>,
	next_gc_at: Instant,
}

impl Shard {
	fn new(now: Instant, window: Duration) -> Self {
		Self {
			entries: HashMap::new(),
			next_gc_at: now + window,
		}
	}

	fn sweep_expired(&mut self, now: Instant, window: Duration) {
		self.entries
			.retain(|_, entry| now.saturating_duration_since(entry.window_start) < window);
		self.next_gc_at = now + window;
		let target_cap = self.entries.len().saturating_mul(2).max(GC_MIN_ENTRIES);
		if self.entries.capacity() > target_cap.saturating_mul(2) {
			self.entries.shrink_to(target_cap);
		}
	}
}

struct RateLimiterInner {
	shards: [Mutex<Shard>; SHARD_COUNT],
	max_requests: u32,
	window: Duration,
}

#[derive(Clone)]
pub struct RateLimiter {
	inner: Arc<RateLimiterInner>,
}

fn shard_index(key: &str) -> usize {
	let mut hash: u64 = 0xcbf29ce484222325;
	for byte in key.as_bytes() {
		hash ^= u64::from(*byte);
		hash = hash.wrapping_mul(0x100000001b3);
	}
	(hash as usize) & (SHARD_COUNT - 1)
}

impl RateLimiter {
	pub fn new(max_requests: u32, window_secs: u64) -> Self {
		let window = Duration::from_secs(window_secs);
		let now = Instant::now();
		let shards = std::array::from_fn(|_| Mutex::new(Shard::new(now, window)));
		Self {
			inner: Arc::new(RateLimiterInner {
				shards,
				max_requests,
				window,
			}),
		}
	}

	pub fn check_and_increment(&self, key: &str) -> bool {
		if self.inner.max_requests == 0 {
			return false;
		}
		let now = Instant::now();
		let window = self.inner.window;
		let mut shard = self.inner.shards[shard_index(key)]
			.lock()
			.unwrap_or_else(|e| e.into_inner());

		if let Some(entry) = shard.entries.get_mut(key) {
			if now.saturating_duration_since(entry.window_start) >= window {
				entry.window_start = now;
				entry.count = 1;
				return true;
			}
			if entry.count >= self.inner.max_requests {
				return false;
			}
			entry.count = entry.count.saturating_add(1);
			return true;
		}

		if shard.entries.len() >= GC_MIN_ENTRIES && now >= shard.next_gc_at {
			shard.sweep_expired(now, window);
		}

		if shard.entries.len() >= MAX_PER_SHARD {
			shard.sweep_expired(now, window);
			if shard.entries.len() >= MAX_PER_SHARD
				&& let Some(oldest_key) = shard
					.entries
					.iter()
					.min_by_key(|(_, entry)| entry.window_start)
					.map(|(k, _)| k.clone())
			{
				shard.entries.remove(&oldest_key);
			}
		}

		shard.entries.insert(
			Box::from(key),
			RateEntry {
				count: 1,
				window_start: now,
			},
		);
		true
	}

	pub fn clear(&self, key: &str) {
		let mut shard = self.inner.shards[shard_index(key)]
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		shard.entries.remove(key);
	}

	#[cfg(test)]
	pub(crate) fn tracked_len(&self) -> usize {
		self.inner
			.shards
			.iter()
			.map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).entries.len())
			.sum()
	}
}

/// Stack-allocated peer IP key (fits any IPv4/IPv6 address or `"unknown"` without heap allocation).
pub struct PeerKeyBuf {
	buf: [u8; 46],
	len: usize,
}

impl PeerKeyBuf {
	pub fn as_str(&self) -> &str {
		std::str::from_utf8(&self.buf[..self.len]).unwrap_or("unknown")
	}
}

struct StackBufWriter<'a> {
	buf: &'a mut [u8],
	len: usize,
}

impl std::fmt::Write for StackBufWriter<'_> {
	fn write_str(&mut self, s: &str) -> std::fmt::Result {
		let bytes = s.as_bytes();
		if self.len + bytes.len() > self.buf.len() {
			return Err(std::fmt::Error);
		}
		self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
		self.len += bytes.len();
		Ok(())
	}
}

pub fn client_peer_ip(req: &HttpRequest) -> Option<IpAddr> {
	let peer_ip = req.peer_addr()?.ip();
	let trusted_proxy = req
		.app_data::<actix_web::web::Data<crate::config::AppConfig>>()
		.is_some_and(|config| config.trusted_proxy_ips.contains(&peer_ip));
	if trusted_proxy
		&& let Some(forwarded_ip) = req
			.connection_info()
			.realip_remote_addr()
			.and_then(parse_ip_address)
	{
		return Some(forwarded_ip);
	}
	Some(peer_ip)
}

pub fn client_peer_key_buf(req: &HttpRequest) -> PeerKeyBuf {
	let mut buf = [0u8; 46];
	if let Some(ip) = client_peer_ip(req) {
		let mut writer = StackBufWriter {
			buf: &mut buf,
			len: 0,
		};
		if write!(writer, "{ip}").is_ok() {
			let len = writer.len;
			return PeerKeyBuf { buf, len };
		}
	}
	const UNKNOWN: &[u8] = b"unknown";
	buf[..UNKNOWN.len()].copy_from_slice(UNKNOWN);
	PeerKeyBuf {
		buf,
		len: UNKNOWN.len(),
	}
}

pub fn client_peer_key(req: &HttpRequest) -> String {
	client_peer_key_buf(req).as_str().to_owned()
}

fn parse_ip_address(value: &str) -> Option<IpAddr> {
	value
		.parse()
		.ok()
		.or_else(|| value.parse::<SocketAddr>().ok().map(|address| address.ip()))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::net::{IpAddr, Ipv4Addr, SocketAddr};
	use std::thread;

	#[test]
	fn test_rate_limiter_allows_under_limit() {
		let limiter = RateLimiter::new(3, 60);
		assert!(limiter.check_and_increment("user1"));
		assert!(limiter.check_and_increment("user1"));
		assert!(limiter.check_and_increment("user1"));
		assert!(!limiter.check_and_increment("user1"));
	}

	#[test]
	fn test_rate_limiter_independent_keys() {
		let limiter = RateLimiter::new(1, 60);
		assert!(limiter.check_and_increment("user1"));
		assert!(!limiter.check_and_increment("user1"));
		assert!(limiter.check_and_increment("user2"));
	}

	#[test]
	fn test_rate_limiter_can_clear_a_key() {
		let limiter = RateLimiter::new(1, 60);
		assert!(limiter.check_and_increment("user1"));
		assert!(!limiter.check_and_increment("user1"));
		limiter.clear("user1");
		assert!(limiter.check_and_increment("user1"));
	}

	#[test]
	fn test_rejected_attempt_does_not_extend_window() {
		let limiter = RateLimiter::new(1, 1);
		assert!(limiter.check_and_increment("user1"));
		thread::sleep(Duration::from_millis(600));
		assert!(!limiter.check_and_increment("user1"));
		thread::sleep(Duration::from_millis(600));
		assert!(limiter.check_and_increment("user1"));
	}

	#[test]
	fn client_peer_key_ignores_forwarding_headers() {
		let request = actix_web::test::TestRequest::default()
			.peer_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080))
			.insert_header(("X-Forwarded-For", "203.0.113.10"))
			.to_http_request();
		assert_eq!(client_peer_key(&request), "127.0.0.1");
	}

	#[test]
	fn client_peer_key_accepts_headers_from_trusted_proxy() {
		let mut config = crate::config::AppConfig::from_env();
		config.trusted_proxy_ips = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
		let request = actix_web::test::TestRequest::default()
			.peer_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080))
			.insert_header(("X-Forwarded-For", "203.0.113.10"))
			.app_data(actix_web::web::Data::new(config))
			.to_http_request();
		assert_eq!(client_peer_key(&request), "203.0.113.10");
		assert_eq!(client_peer_key_buf(&request).as_str(), "203.0.113.10");
	}

	#[test]
	fn test_rate_limiter_bounds_memory_and_zero_limit() {
		let zero_limiter = RateLimiter::new(0, 60);
		assert!(!zero_limiter.check_and_increment("blocked"));
		assert_eq!(zero_limiter.tracked_len(), 0);

		let limiter = RateLimiter::new(5, 60);
		for i in 0..(MAX_TRACKED_CLIENTS + 2_000) {
			let key = format!("client-{i}");
			assert!(limiter.check_and_increment(&key));
		}
		assert!(limiter.tracked_len() <= MAX_TRACKED_CLIENTS);
	}

	#[test]
	fn test_client_peer_key_buf_handles_ipv6_and_missing_peer() {
		let missing_peer = actix_web::test::TestRequest::default().to_http_request();
		assert_eq!(client_peer_key_buf(&missing_peer).as_str(), "unknown");

		let ipv6_addr: IpAddr = "2001:db8:85a3::8a2e:370:7334".parse().expect("ipv6");
		let ipv6_req = actix_web::test::TestRequest::default()
			.peer_addr(SocketAddr::new(ipv6_addr, 443))
			.to_http_request();
		assert_eq!(
			client_peer_key_buf(&ipv6_req).as_str(),
			"2001:db8:85a3::8a2e:370:7334"
		);
	}
}
