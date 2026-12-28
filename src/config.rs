use serde::Deserialize;
use std::net::IpAddr;

const DEFAULT_MAX_HTTP_WORKERS: usize = 4;
const DEFAULT_DB_MAX_CONNECTIONS: u32 = 10;
const DEFAULT_DB_IDLE_TIMEOUT_SECS: u64 = 120;

fn env_flag_enabled(value: Option<&str>) -> bool {
	value.is_some_and(|value| {
		let trimmed = value.trim();
		trimmed == "1"
			|| trimmed.eq_ignore_ascii_case("true")
			|| trimmed.eq_ignore_ascii_case("yes")
	})
}

fn default_http_workers() -> usize {
	std::thread::available_parallelism().map_or(2, |parallelism| {
		parallelism.get().clamp(1, DEFAULT_MAX_HTTP_WORKERS)
	})
}

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
	pub database_url: String,
	pub host: String,
	pub port: u16,
	pub http_workers: usize,
	pub http_connections_per_worker: usize,
	pub db_max_connections: u32,
	pub db_idle_timeout_secs: u64,
	pub default_country_code: String,
	pub request_timeout_secs: u64,
	pub max_http_retries: u32,
	pub dash_stream_concurrency: usize,
	pub cache_ttl_secs: u64,
	pub prometheus_enabled: bool,
	pub prometheus_port: u16,
	pub trusted_proxy_ips: Vec<IpAddr>,
}

fn parse_positive_env<T>(key: &str, default: T) -> T
where
	T: std::str::FromStr + PartialOrd + Default,
{
	std::env::var(key)
		.ok()
		.and_then(|value| value.trim().parse::<T>().ok())
		.filter(|value| *value > T::default())
		.unwrap_or(default)
}

fn parse_trusted_proxy_ips(value: Option<&str>) -> Vec<IpAddr> {
	value
		.into_iter()
		.flat_map(|value| value.split(','))
		.filter_map(|value| value.trim().parse().ok())
		.collect()
}

impl AppConfig {
	pub fn from_env() -> Self {
		Self {
			database_url: std::env::var("DATABASE_URL")
				.unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/tss".into()),
			host: std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into()),
			port: parse_positive_env("PORT", 3000),
			http_connections_per_worker: parse_positive_env("HTTP_CONNECTIONS_PER_WORKER", 20),
			http_workers: parse_positive_env("HTTP_WORKERS", default_http_workers()),
			db_max_connections: parse_positive_env(
				"DB_MAX_CONNECTIONS",
				DEFAULT_DB_MAX_CONNECTIONS,
			),
			db_idle_timeout_secs: parse_positive_env(
				"DB_IDLE_TIMEOUT_SECS",
				DEFAULT_DB_IDLE_TIMEOUT_SECS,
			),
			default_country_code: std::env::var("DEFAULT_COUNTRY_CODE")
				.unwrap_or_else(|_| "US".into()),
			request_timeout_secs: parse_positive_env("REQUEST_TIMEOUT_SECS", 15),
			max_http_retries: std::env::var("MAX_HTTP_RETRIES")
				.ok()
				.and_then(|value| value.trim().parse().ok())
				.unwrap_or(3),
			dash_stream_concurrency: parse_positive_env("DASH_STREAM_CONCURRENCY", 15),
			cache_ttl_secs: parse_positive_env("CACHE_TTL_SECS", 300),
			prometheus_enabled: env_flag_enabled(
				std::env::var("PROMETHEUS_ENABLED").ok().as_deref(),
			),
			prometheus_port: parse_positive_env("PROMETHEUS_PORT", 9090),
			trusted_proxy_ips: parse_trusted_proxy_ips(
				std::env::var("TRUSTED_PROXY_IPS").ok().as_deref(),
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_app_config_from_env_defaults() {
		let config = AppConfig::from_env();
		assert!(!config.host.is_empty());
		assert!(config.port > 0);
		assert!(!config.default_country_code.is_empty());
		assert!(config.request_timeout_secs > 0);
		assert!(config.dash_stream_concurrency > 0);
		assert!(config.cache_ttl_secs > 0);
		assert!(config.prometheus_port > 0);
		assert!(config.http_workers >= 1);
		assert!(config.db_max_connections >= 1);
		assert!(config.db_idle_timeout_secs >= 1);
	}

	#[test]
	fn test_env_flag_accepts_enabled_values() {
		for value in ["1", "true", "TRUE", "yes", " Yes "] {
			assert!(env_flag_enabled(Some(value)));
		}
	}

	#[test]
	fn test_env_flag_rejects_disabled_or_invalid_values() {
		for value in [None, Some("0"), Some("false"), Some("no"), Some("")] {
			assert!(!env_flag_enabled(value));
		}
	}

	#[test]
	fn test_trusted_proxy_ips_parse_valid_addresses_only() {
		let proxies = parse_trusted_proxy_ips(Some("127.0.0.1, 10.0.0.2, invalid, 2001:db8::1"));
		assert_eq!(
			proxies,
			vec![
				"127.0.0.1".parse::<IpAddr>().expect("IPv4 address"),
				"10.0.0.2".parse::<IpAddr>().expect("IPv4 address"),
				"2001:db8::1".parse::<IpAddr>().expect("IPv6 address"),
			]
		);
	}
}
