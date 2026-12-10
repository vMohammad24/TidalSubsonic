use actix_web::HttpRequest;
use moka::ops::compute::Op;
use moka::sync::Cache;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

const MAX_TRACKED_CLIENTS: u64 = 10_000;

#[derive(Clone)]
pub struct RateLimiter {
	cache: Cache<String, u32>,
	max_requests: u32,
}

impl RateLimiter {
	pub fn new(max_requests: u32, window_secs: u64) -> Self {
		Self {
			cache: Cache::builder()
				.max_capacity(MAX_TRACKED_CLIENTS)
				.time_to_live(Duration::from_secs(window_secs))
				.build(),
			max_requests,
		}
	}

	pub fn check_and_increment(&self, key: &str) -> bool {
		let mut allowed = false;
		self.cache.entry(key.to_string()).and_compute_with(|entry| {
			let Some(entry) = entry else {
				allowed = self.max_requests > 0;
				return if allowed { Op::Put(1) } else { Op::Nop };
			};
			let current = *entry.value();
			if current >= self.max_requests {
				return Op::Nop;
			}
			allowed = true;
			Op::Put(current.saturating_add(1))
		});
		allowed
	}

	pub fn clear(&self, key: &str) {
		self.cache.invalidate(key);
	}
}

pub fn client_peer_key(req: &HttpRequest) -> String {
	let Some(peer_ip) = req.peer_addr().map(|address| address.ip()) else {
		return "unknown".to_string();
	};
	let trusted_proxy = req
		.app_data::<actix_web::web::Data<crate::config::AppConfig>>()
		.is_some_and(|config| config.trusted_proxy_ips.contains(&peer_ip));
	if trusted_proxy
		&& let Some(forwarded_ip) = req
			.connection_info()
			.realip_remote_addr()
			.and_then(parse_ip_address)
	{
		return forwarded_ip.to_string();
	}
	peer_ip.to_string()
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
	}
}
